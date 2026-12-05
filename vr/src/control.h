// Live link to the panel editor on the PC (host/framewall-panels): a small
// window with sliders for the panel sizes and placement.
//
// framewall-vr connects out to the editor, at the framewall host's address
// and Sunshine port + 5, so the PC needs no address for the headset. It keeps
// retrying in the background, so the editor can be opened and closed at any
// time. Protocol: see editor_snapshot() in settings.cpp.
//
// The link is TLS with Moonlight's pairing on both sides: the headset shows
// its Moonlight client certificate, which the editor accepts only if
// Sunshine paired it, and the editor shows Sunshine's certificate, which the
// headset checks against the one Moonlight saved before it reads or sends a
// thing. So nobody else on the network can move the panels, or pose as the
// PC.
//
// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#pragma once

#include <atomic>
#include <map>
#include <mutex>
#include <string>
#include <thread>

class ControlLink {
public:
    // `client_cert`, `client_key`: Moonlight's (PEM); `server_cert`: the
    // host's, as Moonlight paired with it (PEM).
    ControlLink(std::string host, int port, std::string client_cert, std::string client_key, std::string server_cert);
    ~ControlLink();
    ControlLink(const ControlLink &) = delete;
    ControlLink &operator=(const ControlLink &) = delete;

    // Since the last call: whether the editor (re)connected, which then
    // needs a snapshot, and the settings it changed (latest value per key).
    void poll(bool &connected_now, std::map<std::string, std::string> &sets);
    // Sends whole lines; dropped while not connected.
    void send(const std::string &text);

private:
    void run();
    void wake();

    const std::string host_;
    const int port_;
    const std::string cert_, key_, server_cert_;
    std::atomic<bool> stop_{false};
    int wake_fd_ = -1;           // eventfd: send() and the destructor wake the link thread
    std::mutex mu_;
    bool connected_ = false;     // guarded by mu_
    bool fresh_ = false;         // guarded by mu_
    std::string outbox_;         // guarded by mu_: written by the link thread
    std::map<std::string, std::string> pending_;  // guarded by mu_
    std::thread thread_;
};
