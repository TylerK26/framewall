// Small vector/quaternion helpers for OpenXR types, and where each panel's
// cylinder layer goes.
//
// Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
#pragma once

#include "layout.h"

#include <openxr/openxr.h>

#include <cmath>
#include <vector>

inline XrVector3f operator+(XrVector3f a, XrVector3f b) { return {a.x + b.x, a.y + b.y, a.z + b.z}; }
inline XrVector3f operator-(XrVector3f a, XrVector3f b) { return {a.x - b.x, a.y - b.y, a.z - b.z}; }
inline XrVector3f operator*(XrVector3f a, float s) { return {a.x * s, a.y * s, a.z * s}; }
inline float dot(XrVector3f a, XrVector3f b) { return a.x * b.x + a.y * b.y + a.z * b.z; }
inline XrVector3f cross(XrVector3f a, XrVector3f b) {
    return {a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x};
}
inline XrVector3f normalize(XrVector3f a) {
    const float l = std::sqrt(dot(a, a));
    return l > 1e-6f ? a * (1 / l) : XrVector3f{0, 0, 1};
}
// Rotates v by unit quaternion q.
inline XrVector3f rotate(XrQuaternionf q, XrVector3f v) {
    const XrVector3f u{q.x, q.y, q.z};
    const XrVector3f t = cross(u, v) * 2;
    return v + t * q.w + cross(u, t);
}
inline XrQuaternionf conjugate(XrQuaternionf q) { return {-q.x, -q.y, -q.z, q.w}; }
// a then b applied in a's frame: rotate(qmul(a, b), v) == rotate(a, rotate(b, v)).
inline XrQuaternionf qmul(XrQuaternionf a, XrQuaternionf b) {
    return {a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y, a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
            a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w, a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z};
}
inline XrQuaternionf yaw_quat(float a) { return {0, std::sin(a / 2), 0, std::cos(a / 2)}; }
// Quaternion of the rotation whose columns are x, y, z.
inline XrQuaternionf from_axes(XrVector3f x, XrVector3f y, XrVector3f z) {
    const float tr = x.x + y.y + z.z;
    XrQuaternionf q;
    if (tr > 0) {
        const float s = std::sqrt(tr + 1) * 2;
        q = {(y.z - z.y) / s, (z.x - x.z) / s, (x.y - y.x) / s, s / 4};
    } else if (x.x > y.y && x.x > z.z) {
        const float s = std::sqrt(1 + x.x - y.y - z.z) * 2;
        q = {s / 4, (y.x + x.y) / s, (z.x + x.z) / s, (y.z - z.y) / s};
    } else if (y.y > z.z) {
        const float s = std::sqrt(1 + y.y - x.x - z.z) * 2;
        q = {(y.x + x.y) / s, s / 4, (z.y + y.z) / s, (z.x - x.z) / s};
    } else {
        const float s = std::sqrt(1 + z.z - x.x - y.y) * 2;
        q = {(z.x + x.z) / s, (z.y + y.z) / s, s / 4, (x.y - y.x) / s};
    }
    return q;
}

// The pose of each panel's cylinder layer (its axis, in the seated space):
// the visible arc is centred on the cylinder's -Z, `radius` from the axis.
//
// Normally all panels share one cylinder whose axis runs through the seated
// origin, so each keeps its angle to the seat however the head moves. With
// `head` (FACE_HEAD=1), each panel stays where it is but turns about its own
// centre (left/right and up/down, never rolling) to face the head.
inline std::vector<XrPosef> cylinder_poses(const std::vector<PanelPose> &poses, float radius, const XrVector3f *head) {
    std::vector<XrPosef> out(poses.size());
    for (size_t i = 0; i < poses.size(); i++) {
        const PanelPose &p = poses[i];
        XrPosef &c = out[i];
        c.orientation = yaw_quat(-p.theta);  // +theta = to the right
        c.position = {0, p.y, 0};
        if (!head) continue;
        const XrVector3f centre{radius * std::sin(p.theta), p.y, -radius * std::cos(p.theta)};
        const XrVector3f to_head = *head - centre;
        if (dot(to_head, to_head) < 0.05f * 0.05f) continue;
        const XrVector3f z = normalize(to_head);  // the cylinder's +Z: from the panel towards the head
        const XrVector3f side = cross({0, 1, 0}, z);
        if (dot(side, side) < 1e-4f) continue;  // head straight above or below: keep it upright
        const XrVector3f x = normalize(side), y = cross(z, x);
        c.orientation = from_axes(x, y, z);
        c.position = centre + z * radius;  // the axis, `radius` in front of the panel
    }
    return out;
}
