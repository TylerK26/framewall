// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#include "fovea.h"

#include "log.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <netdb.h>
#include <sys/socket.h>
#include <unistd.h>

namespace {

int floor16(float v) { return int(v) / 16 * 16; }

}  // namespace

FoveaPlan FoveaPlan::make(int W, int H, float scale, float fovea) {
    FoveaPlan p;
    p.W = W;
    p.H = H;
    scale = std::clamp(scale, 0.3f, 1.0f);
    fovea = std::clamp(fovea, 0.2f, 0.8f);
    p.w = floor16(W * scale);
    p.h_img = floor16(H * scale);
    p.h_total = p.h_img + fwfovea::kStripRows;
    // The strip needs kBits blocks across; the host refuses smaller streams.
    // A stream as big as the wall gains nothing.
    if (p.w < fwfovea::kBits * fwfovea::kBlock || p.h_img < 64 || p.w >= W || p.h_img >= H) return p;
    p.fx = std::max(16, int(p.w * fovea));
    p.fy = std::max(16, int(p.h_img * fovea));
    p.on = true;
    return p;
}

float FoveaPlan::fit_scale() const {
    return std::min(float(w) / float(W), float(h_total) / float(H));
}

FoveaSender::FoveaSender(const FoveaPlan &plan, const std::string &host, int port)
    : plan_(plan), cx_(plan.W / 2), cy_(plan.H / 2) {
    std::string h = host;
    if (h.size() > 2 && h.front() == '[' && h.back() == ']') h = h.substr(1, h.size() - 2);
    addrinfo hints{}, *res = nullptr;
    hints.ai_socktype = SOCK_DGRAM;
    if (getaddrinfo(h.c_str(), std::to_string(port).c_str(), &hints, &res) != 0 || !res) {
        fwlog("foveation: can't resolve %s", h.c_str());
        return;
    }
    for (addrinfo *a = res; a; a = a->ai_next) {
        fd_ = socket(a->ai_family, a->ai_socktype | SOCK_CLOEXEC | SOCK_NONBLOCK, a->ai_protocol);
        if (fd_ < 0) continue;
        if (connect(fd_, a->ai_addr, a->ai_addrlen) == 0) break;  // UDP: just sets the destination
        close(fd_);
        fd_ = -1;
    }
    freeaddrinfo(res);
    if (fd_ < 0) fwlog("foveation: no socket to %s:%d", h.c_str(), port);
    else fwlog("foveation: stream %dx%d (+%d strip) for the %dx%d wall, fovea %dx%d, requests to %s:%d", plan.w,
               plan.h_img, fwfovea::kStripRows, plan.W, plan.H, plan.fx, plan.fy, h.c_str(), port);
}

FoveaSender::~FoveaSender() {
    if (fd_ >= 0) close(fd_);
}

void FoveaSender::update(bool have, int gx, int gy, uint64_t now_ms) {
    if (have) {
        // Move once the gaze leaves the middle half of the fovea.
        if (std::abs(gx - cx_) > plan_.fx / 4 || std::abs(gy - cy_) > plan_.fy / 4) {
            const int nx = std::clamp((gx + 8) / 16 * 16, 0, plan_.W - 1);
            const int ny = std::clamp((gy + 8) / 16 * 16, 0, plan_.H - 1);
            if (nx != cx_ || ny != cy_) {
                cx_ = nx;
                cy_ = ny;
                dirty_ = true;
            }
        }
    }
    if (dirty_ || now_ms - sent_ms_ >= 100) {
        send();
        sent_ms_ = now_ms;
        dirty_ = false;
    }
}

void FoveaSender::send() {
    if (fd_ < 0) return;
    char buf[96];
    const int n = std::snprintf(buf, sizeof buf, "FWFV %d %d %d %d %d", fwfovea::kVersion, plan_.fx, plan_.fy, cx_, cy_);
    (void)::send(fd_, buf, size_t(n), MSG_DONTWAIT | MSG_NOSIGNAL);  // lost ones are resent within 100 ms
}

bool fovea_read_strip(const uint8_t *luma, int &cx, int &cy) {
    uint64_t bits = 0;
    for (int i = 0; i < fwfovea::kBits; i++)
        if (luma[i * fwfovea::kBlock + fwfovea::kBlock / 2] >= 128) bits |= uint64_t(1) << i;
    return fwfovea::unpack(bits, cx, cy);
}
