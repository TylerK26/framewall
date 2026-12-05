// Foveated streaming (FOVEATED=1): the host sends a smaller stream than the
// wall, with the spot you look at kept at full resolution and the rest
// squeezed (the warp in fovea_math.h). The headset tells the host where you
// look (FoveaSender, UDP to Sunshine's port + 6) and undoes each frame's warp
// as it draws the wall (wallrender.cpp, wall.frag), reading the fovea centre
// the frame was made with from the strip under the picture.
//
// With an older host (no foveation patch) or before the first request
// arrives, Sunshine just scales the whole wall into the smaller stream
// (letterboxed); the headset notices the missing strip and draws that
// instead, only less sharp.
//
// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#pragma once

#include "fovea_math.h"

#include <cstdint>
#include <string>

// The sizes for one session.
struct FoveaPlan {
    bool on = false;
    int W = 0, H = 0;           // the wall (what the host captures)
    int w = 0, h_img = 0;       // the warped picture in the stream
    int h_total = 0;            // the stream: picture + the metadata strip
    int fx = 0, fy = 0;         // the fovea, wall pixels (1:1)

    // `scale`: the stream's size per axis (0.3..1), `fovea`: the fovea's
    // share of the stream per axis (0.2..0.8). Off when the wall is too small
    // to gain anything.
    static FoveaPlan make(int W, int H, float scale, float fovea);

    // The warp for a fovea centred on (cx, cy).
    fwfovea::Axis axis_x(int cx) const { return fwfovea::axis(W, w, fx, cx); }
    fwfovea::Axis axis_y(int cy) const { return fwfovea::axis(H, h_img, fy, cy); }

    // How Sunshine fits the whole wall into the stream when it isn't
    // foveating (and how it maps the mouse): scaled to fit, centred.
    float fit_scale() const;
    float fit_x() const { return (w - fit_scale() * W) / 2; }
    float fit_y() const { return (h_total - fit_scale() * H) / 2; }
};

// Sends where you look to the host: on change and every 100 ms (the host
// stops foveating 2 s after the last one). Main thread.
class FoveaSender {
public:
    FoveaSender(const FoveaPlan &plan, const std::string &host, int port);
    ~FoveaSender();

    // `have`: (gx, gy) is where you look on the wall, in wall pixels. The
    // fovea follows once the gaze leaves its middle half, in 16 px steps, so
    // small eye movements don't re-warp (and re-encode) the picture.
    void update(bool have, int gx, int gy, uint64_t now_ms);
    int cx() const { return cx_; }
    int cy() const { return cy_; }

private:
    void send();

    FoveaPlan plan_;
    int fd_ = -1;
    int cx_, cy_;
    uint64_t sent_ms_ = 0;
    bool dirty_ = true;
};

// The fovea centre from one decoded frame's strip: `luma` points at the
// first byte of the strip's middle row. False if it doesn't check out.
bool fovea_read_strip(const uint8_t *luma, int &cx, int &cy);
