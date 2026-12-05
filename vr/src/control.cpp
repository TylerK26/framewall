// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#include "control.h"

#include "log.h"

#include <openssl/err.h>
#include <openssl/pem.h>
#include <openssl/ssl.h>
#include <openssl/x509.h>

#include <cerrno>
#include <chrono>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <unistd.h>

namespace {

// Connects with a timeout; -1 if nobody is listening. The socket is left
// non-blocking.
int connect_to(const std::string &host, int port, int timeout_ms) {
    addrinfo hints{}, *res = nullptr;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(host.c_str(), std::to_string(port).c_str(), &hints, &res) != 0) return -1;
    int fd = -1;
    for (addrinfo *a = res; a && fd < 0; a = a->ai_next) {
        fd = socket(a->ai_family, a->ai_socktype | SOCK_CLOEXEC | SOCK_NONBLOCK, a->ai_protocol);
        if (fd < 0) continue;
        int rc = connect(fd, a->ai_addr, a->ai_addrlen);
        if (rc != 0 && errno == EINPROGRESS) {
            pollfd p{fd, POLLOUT, 0};
            int err = 0;
            socklen_t len = sizeof err;
            rc = poll(&p, 1, timeout_ms) == 1 && getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &len) == 0 && err == 0 ? 0 : -1;
        }
        if (rc != 0) { close(fd); fd = -1; }
    }
    freeaddrinfo(res);
    if (fd >= 0) {
        const int one = 1;
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    }
    return fd;
}

X509 *read_cert(const std::string &pem) {
    BIO *b = BIO_new_mem_buf(pem.data(), int(pem.size()));
    X509 *x = b ? PEM_read_bio_X509(b, nullptr, nullptr, nullptr) : nullptr;
    if (b) BIO_free(b);
    return x;
}

EVP_PKEY *read_key(const std::string &pem) {
    BIO *b = BIO_new_mem_buf(pem.data(), int(pem.size()));
    EVP_PKEY *k = b ? PEM_read_bio_PrivateKey(b, nullptr, nullptr, nullptr) : nullptr;
    if (b) BIO_free(b);
    return k;
}

// A TLS client context with our certificate; the server's is checked by
// hand after the handshake (it's self-signed: pinned, not chained).
SSL_CTX *make_ctx(const std::string &cert_pem, const std::string &key_pem, std::string &err) {
    SSL_CTX *ctx = SSL_CTX_new(TLS_client_method());
    if (!ctx) { err = "TLS context"; return nullptr; }
    SSL_CTX_set_min_proto_version(ctx, TLS1_2_VERSION);
    SSL_CTX_set_verify(ctx, SSL_VERIFY_NONE, nullptr);
    X509 *cert = read_cert(cert_pem);
    EVP_PKEY *key = read_key(key_pem);
    const bool ok = cert && key && SSL_CTX_use_certificate(ctx, cert) == 1 && SSL_CTX_use_PrivateKey(ctx, key) == 1 &&
                    SSL_CTX_check_private_key(ctx) == 1;
    if (cert) X509_free(cert);
    if (key) EVP_PKEY_free(key);
    if (!ok) {
        err = "Moonlight's client certificate or key doesn't load";
        SSL_CTX_free(ctx);
        return nullptr;
    }
    return ctx;
}

}  // namespace

ControlLink::ControlLink(std::string host, int port, std::string client_cert, std::string client_key,
                         std::string server_cert)
    : host_(std::move(host)), port_(port), cert_(std::move(client_cert)), key_(std::move(client_key)),
      server_cert_(std::move(server_cert)), wake_fd_(eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)),
      thread_([this] { run(); }) {}

ControlLink::~ControlLink() {
    stop_ = true;
    wake();
    thread_.join();
    if (wake_fd_ >= 0) close(wake_fd_);
}

void ControlLink::wake() {
    if (wake_fd_ < 0) return;
    const uint64_t one = 1;
    (void)!write(wake_fd_, &one, sizeof one);
}

void ControlLink::poll(bool &connected_now, std::map<std::string, std::string> &sets) {
    std::lock_guard<std::mutex> l(mu_);
    connected_now = fresh_;
    fresh_ = false;
    sets.swap(pending_);
    pending_.clear();
}

void ControlLink::send(const std::string &text) {
    {
        std::lock_guard<std::mutex> l(mu_);
        if (!connected_ || outbox_.size() > (1u << 20)) return;
        outbox_ += text;
    }
    wake();
}

void ControlLink::run() {
    auto nap = [this](int ms) {
        for (int t = 0; t < ms && !stop_; t += 100) std::this_thread::sleep_for(std::chrono::milliseconds(100));
    };
    std::string err;
    SSL_CTX *ctx = make_ctx(cert_, key_, err);
    X509 *expected = read_cert(server_cert_);
    if (!ctx || !expected) {
        fwlog("panel editor: off (%s)", ctx ? "no valid certificate saved for the host" : err.c_str());
        if (ctx) SSL_CTX_free(ctx);
        if (expected) X509_free(expected);
        return;
    }
    bool warned_impostor = false;
    while (!stop_) {
        const int fd = connect_to(host_, port_, 1000);
        if (fd < 0) { nap(2000); continue; }  // editor not open: try again quietly

        // TLS handshake (non-blocking, 5 s at most), then check that it's
        // the paired PC before anything else.
        SSL *ssl = SSL_new(ctx);
        SSL_set_fd(ssl, fd);
        bool up = false;
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
        while (!stop_ && std::chrono::steady_clock::now() < deadline) {
            const int r = SSL_connect(ssl);
            if (r == 1) { up = true; break; }
            const int e = SSL_get_error(ssl, r);
            if (e != SSL_ERROR_WANT_READ && e != SSL_ERROR_WANT_WRITE) break;
            pollfd p{fd, short(e == SSL_ERROR_WANT_READ ? POLLIN : POLLOUT), 0};
            ::poll(&p, 1, 200);
        }
        if (up) {
            X509 *peer = SSL_get1_peer_certificate(ssl);
            up = peer && X509_cmp(peer, expected) == 0;
            if (peer) X509_free(peer);
            if (!up && !warned_impostor) {
                fwlog("panel editor: %s:%d isn't the paired PC (its certificate doesn't match); not using it", host_.c_str(), port_);
                warned_impostor = true;
            }
        }
        ERR_clear_error();
        if (!up) {
            SSL_free(ssl);
            close(fd);
            nap(3000);
            continue;
        }
        {
            std::lock_guard<std::mutex> l(mu_);
            connected_ = true;
            fresh_ = true;
            outbox_.clear();
        }
        fwlog("panel editor: connected (%s:%d)", host_.c_str(), port_);

        std::string buf, out;
        char chunk[4096];
        bool alive = true;
        while (alive && !stop_) {
            {
                std::lock_guard<std::mutex> l(mu_);
                out += outbox_;
                outbox_.clear();
            }
            pollfd p[2] = {{fd, short(POLLIN | (out.empty() ? 0 : POLLOUT)), 0}, {wake_fd_, POLLIN, 0}};
            if (SSL_pending(ssl) == 0 && ::poll(p, 2, 500) < 0 && errno != EINTR) break;
            if (p[1].revents & POLLIN) {
                uint64_t n;
                (void)!read(wake_fd_, &n, sizeof n);
            }
            // Write what's queued.
            while (!out.empty()) {
                const int n = SSL_write(ssl, out.data(), int(out.size()));
                if (n > 0) { out.erase(0, size_t(n)); continue; }
                const int e = SSL_get_error(ssl, n);
                if (e != SSL_ERROR_WANT_READ && e != SSL_ERROR_WANT_WRITE) alive = false;
                break;
            }
            // Read everything available.
            while (alive) {
                const int n = SSL_read(ssl, chunk, sizeof chunk);
                if (n <= 0) {
                    const int e = SSL_get_error(ssl, n);
                    if (e != SSL_ERROR_WANT_READ && e != SSL_ERROR_WANT_WRITE) alive = false;
                    break;
                }
                buf.append(chunk, size_t(n));
                if (buf.size() > 65536) { alive = false; break; }  // not the editor
                size_t nl;
                while ((nl = buf.find('\n')) != std::string::npos) {
                    std::string line = buf.substr(0, nl);
                    buf.erase(0, nl + 1);
                    if (!line.empty() && line.back() == '\r') line.pop_back();
                    // set KEY VALUE
                    if (line.compare(0, 4, "set ") != 0) continue;
                    const auto sp = line.find(' ', 4);
                    if (sp == std::string::npos) continue;
                    std::lock_guard<std::mutex> l(mu_);
                    pending_[line.substr(4, sp - 4)] = line.substr(sp + 1);
                }
            }
            ERR_clear_error();
        }
        {
            std::lock_guard<std::mutex> l(mu_);
            connected_ = false;
            outbox_.clear();
        }
        SSL_shutdown(ssl);
        SSL_free(ssl);
        close(fd);
        if (!stop_) fwlog("panel editor: disconnected");
        nap(1000);
    }
    X509_free(expected);
    SSL_CTX_free(ctx);
}
