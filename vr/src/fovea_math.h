// framewall foveated streaming: the warp both ends agree on.
//
// The host captures the wall at full size (S pixels per axis) and encodes a
// smaller stream (D pixels per axis). Around the fovea (where the headset
// says you're looking) F source pixels per axis keep their full resolution
// (1:1); the rest of the wall is squeezed evenly into what's left on either
// side. The warp is separable (x and y independently) and piecewise linear,
// so it is cheap to apply on the host and to undo on the headset.
//
// Under the picture, kStripRows extra rows carry the fovea centre the frame
// was made with, as black/white kBlock x kBlock blocks (one bit each), so the
// headset undoes exactly the warp of each frame whatever the encoder does.
//
// This file is shared: framewall's vr/src/fovea_math.h and the Sunshine patch
// (sunshine/0003-*.patch, moved to src/framewall_fovea_math.h by 0005) must stay
// identical.
//
// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#pragma once

#include <cstdint>

namespace fwfovea {

constexpr int kStripRows = 16;  // metadata rows under the picture
constexpr int kBlock = 16;      // pixels per metadata bit (square blocks)
constexpr int kBits = 48;       // magic 8 + x 16 + y 16 + check 8
constexpr int kVersion = 1;     // of the UDP request ("FWFV 1 ...")

// One axis of the warp, in whole pixels.
struct Axis {
    int S = 0;   // source (wall) size
    int D = 0;   // destination (stream picture) size
    int a = 0;   // first source pixel of the fovea
    int F = 0;   // fovea size, the same in source and destination (1:1)
    int dl = 0;  // destination pixels before the fovea
};

inline int clampi(int v, int lo, int hi) { return v < lo ? lo : v > hi ? hi : v; }

// The warp along one axis for a fovea of `F` source pixels centred on `c`.
// Expects D < S (the stream is smaller than the wall).
inline Axis axis(int S, int D, int F, int c) {
    Axis x;
    x.S = S;
    x.D = D;
    if (S <= 0 || D <= 0) return x;
    if (D >= S) {  // nothing to squeeze
        x.F = D;
        return x;
    }
    x.F = clampi(F, 1, D - 2);  // leave some room for the periphery
    x.a = clampi(c - x.F / 2, 0, S - x.F);
    const int left = x.a, right = S - x.a - x.F, room = D - x.F;
    x.dl = left + right > 0 ? int((int64_t(room) * left + (left + right) / 2) / (left + right)) : 0;
    return x;
}

// Source position (pixels, continuous) -> destination position.
inline float to_dest(const Axis &x, float s) {
    const float a = float(x.a), F = float(x.F), dl = float(x.dl);
    const float dr = float(x.D) - dl - F, sr = float(x.S) - a - F;
    if (s < a) return a > 0 ? s * dl / a : 0.0f;
    if (s < a + F) return dl + (s - a);
    return dl + F + (sr > 0 ? (s - a - F) * dr / sr : 0.0f);
}

// Destination position -> source position.
inline float to_source(const Axis &x, float d) {
    const float a = float(x.a), F = float(x.F), dl = float(x.dl);
    const float dr = float(x.D) - dl - F, sr = float(x.S) - a - F;
    if (d < dl) return dl > 0 ? d * a / dl : 0.0f;
    if (d < dl + F) return a + (d - dl);
    return a + F + (dr > 0 ? (d - dl - F) * sr / dr : 0.0f);
}

// The metadata bits for a fovea centre (bit i = block i from the left).
inline uint64_t pack(int cx, int cy) {
    const uint64_t x = uint64_t(clampi(cx, 0, 65535)), y = uint64_t(clampi(cy, 0, 65535));
    const uint64_t check = (0xA5 ^ x ^ (x >> 8) ^ y ^ (y >> 8) ^ 0x3C) & 0xff;
    return 0xA5 | (x << 8) | (y << 24) | (check << 40);
}

// Back from the bits; false if they don't check out (a damaged strip).
inline bool unpack(uint64_t bits, int &cx, int &cy) {
    if ((bits & 0xff) != 0xA5) return false;
    const int x = int((bits >> 8) & 0xffff), y = int((bits >> 24) & 0xffff);
    if (pack(x, y) != (bits & ((uint64_t(1) << kBits) - 1))) return false;
    cx = x;
    cy = y;
    return true;
}

}  // namespace fwfovea
