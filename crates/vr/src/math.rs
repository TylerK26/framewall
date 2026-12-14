//! Small vector/quaternion helpers, where each panel's cylinder layer goes,
//! and ray tests against cylinders and flat quads.
//!
//! Coordinates are OpenXR's: x right, y up, -z forward, metres.

use std::ops::{Add, Mul, Neg, Sub};

use crate::layout::PanelPose;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct V3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

pub const fn v3(x: f32, y: f32, z: f32) -> V3 {
    V3 { x, y, z }
}

impl Add for V3 {
    type Output = V3;
    fn add(self, b: V3) -> V3 {
        v3(self.x + b.x, self.y + b.y, self.z + b.z)
    }
}
impl Sub for V3 {
    type Output = V3;
    fn sub(self, b: V3) -> V3 {
        v3(self.x - b.x, self.y - b.y, self.z - b.z)
    }
}
impl Mul<f32> for V3 {
    type Output = V3;
    fn mul(self, s: f32) -> V3 {
        v3(self.x * s, self.y * s, self.z * s)
    }
}
impl Neg for V3 {
    type Output = V3;
    fn neg(self) -> V3 {
        v3(-self.x, -self.y, -self.z)
    }
}

impl V3 {
    pub fn dot(self, b: V3) -> f32 {
        self.x * b.x + self.y * b.y + self.z * b.z
    }
    pub fn cross(self, b: V3) -> V3 {
        v3(
            self.y * b.z - self.z * b.y,
            self.z * b.x - self.x * b.z,
            self.x * b.y - self.y * b.x,
        )
    }
    pub fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    pub fn normalize(self) -> V3 {
        let l = self.len();
        if l > 1e-6 {
            self * (1.0 / l)
        } else {
            v3(0.0, 0.0, 1.0)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Quat {
    fn default() -> Quat {
        Quat::IDENTITY
    }
}

impl Quat {
    pub const IDENTITY: Quat = Quat {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    };

    /// Rotates `v` by this unit quaternion.
    pub fn rotate(self, v: V3) -> V3 {
        let u = v3(self.x, self.y, self.z);
        let t = u.cross(v) * 2.0;
        v + t * self.w + u.cross(t)
    }
    pub fn conjugate(self) -> Quat {
        Quat {
            x: -self.x,
            y: -self.y,
            z: -self.z,
            w: self.w,
        }
    }
    /// `self` then `b` applied in self's frame: (a*b).rotate(v) == a.rotate(b.rotate(v)).
    pub fn mul(self, b: Quat) -> Quat {
        let a = self;
        Quat {
            x: a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
            y: a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
            z: a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
            w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        }
    }
    /// Rotation about the vertical axis (+ = to the left, counter-clockwise from above).
    pub fn yaw(a: f32) -> Quat {
        Quat {
            x: 0.0,
            y: (a / 2.0).sin(),
            z: 0.0,
            w: (a / 2.0).cos(),
        }
    }
    /// The rotation whose columns are x, y, z.
    pub fn from_axes(x: V3, y: V3, z: V3) -> Quat {
        let tr = x.x + y.y + z.z;
        if tr > 0.0 {
            let s = (tr + 1.0).sqrt() * 2.0;
            Quat {
                x: (y.z - z.y) / s,
                y: (z.x - x.z) / s,
                z: (x.y - y.x) / s,
                w: s / 4.0,
            }
        } else if x.x > y.y && x.x > z.z {
            let s = (1.0 + x.x - y.y - z.z).sqrt() * 2.0;
            Quat {
                x: s / 4.0,
                y: (y.x + x.y) / s,
                z: (z.x + x.z) / s,
                w: (y.z - z.y) / s,
            }
        } else if y.y > z.z {
            let s = (1.0 + y.y - x.x - z.z).sqrt() * 2.0;
            Quat {
                x: (y.x + x.y) / s,
                y: s / 4.0,
                z: (z.y + y.z) / s,
                w: (z.x - x.z) / s,
            }
        } else {
            let s = (1.0 + z.z - x.x - y.y).sqrt() * 2.0;
            Quat {
                x: (z.x + x.z) / s,
                y: (z.y + y.z) / s,
                z: s / 4.0,
                w: (x.y - y.x) / s,
            }
        }
    }
    /// The heading of this orientation's forward (-z), flattened: the yaw
    /// angle such that Quat::yaw(angle) faces the same way.
    pub fn heading(self) -> f32 {
        let f = self.rotate(v3(0.0, 0.0, -1.0));
        (-f.x).atan2(-f.z)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pose {
    pub orientation: Quat,
    pub position: V3,
}

impl Pose {
    pub fn forward(&self) -> V3 {
        self.orientation.rotate(v3(0.0, 0.0, -1.0)).normalize()
    }
    /// A point given in this pose's frame, in the outer frame.
    pub fn apply(&self, p: V3) -> V3 {
        self.position + self.orientation.rotate(p)
    }
    /// A point of the outer frame, in this pose's frame.
    pub fn inverse_apply(&self, p: V3) -> V3 {
        self.orientation.conjugate().rotate(p - self.position)
    }
}

/// The pose of each panel's cylinder layer (its axis): the visible arc is
/// centred on the cylinder's -Z, `radius` from the axis.
///
/// Normally all panels share one cylinder whose axis runs through the seated
/// origin, so each keeps its angle to the seat however the head moves. With
/// `head` (face_head), each panel stays where it is but turns about its own
/// centre (left/right and up/down, never rolling) to face the head.
pub fn cylinder_poses(poses: &[PanelPose], radius: f32, head: Option<V3>) -> Vec<Pose> {
    poses
        .iter()
        .map(|p| {
            let mut c = Pose {
                orientation: Quat::yaw(-p.theta),
                position: v3(0.0, p.y, 0.0),
            };
            let Some(head) = head else { return c };
            let centre = v3(radius * p.theta.sin(), p.y, -radius * p.theta.cos());
            let to_head = head - centre;
            if to_head.dot(to_head) < 0.05 * 0.05 {
                return c;
            }
            let z = to_head.normalize(); // the cylinder's +Z: from the panel towards the head
            let side = v3(0.0, 1.0, 0.0).cross(z);
            if side.dot(side) < 1e-4 {
                return c; // head straight above or below: keep it upright
            }
            let x = side.normalize();
            let y = z.cross(x);
            c.orientation = Quat::from_axes(x, y, z);
            c.position = centre + z * radius; // the axis, `radius` in front of the panel
            c
        })
        .collect()
}

/// Where a ray meets an (infinite, vertical) cylinder of `radius` around the
/// axis of `cyl`: the nearest hit in front, as the distance along the ray
/// and the point in the cylinder's frame. `accept` filters hits (by the
/// local point), e.g. to the panel's extent.
pub fn hit_cylinder(
    origin: V3,
    dir: V3,
    cyl: &Pose,
    radius: f32,
    accept: impl Fn(V3) -> bool,
) -> Option<(f32, V3)> {
    let o = cyl.inverse_apply(origin);
    let d = cyl.orientation.conjugate().rotate(dir);
    let a = d.x * d.x + d.z * d.z;
    let b = 2.0 * (o.x * d.x + o.z * d.z);
    let c = o.x * o.x + o.z * o.z - radius * radius;
    let disc = b * b - 4.0 * a * c;
    if a < 1e-6 || disc < 0.0 {
        return None;
    }
    let sq = disc.sqrt();
    for t in [(-b - sq) / (2.0 * a), (-b + sq) / (2.0 * a)] {
        if t <= 0.0 {
            continue;
        }
        let p = o + d * t;
        if accept(p) {
            return Some((t, p));
        }
    }
    None
}

/// The angle of a point in a cylinder's frame: + = right of the panel's centre.
pub fn cyl_angle(p: V3) -> f32 {
    p.x.atan2(-p.z)
}

/// A ray hit on a panel.
#[derive(Clone, Copy, Debug)]
pub struct PanelHit {
    pub panel: usize,
    /// 0..1 from the panel's top left.
    pub u: f32,
    pub v: f32,
    /// Distance along the ray.
    pub t: f32,
    /// The point on the panel, and a spot a few mm in front of it facing the
    /// cylinder's axis (for the pointer's dot).
    pub point: V3,
    pub dot_pos: V3,
    pub dot_rot: Quat,
}

/// Where a ray meets the panels: the nearest hit inside a panel. Each
/// panel's cylinder is tested in its own frame.
pub fn hit_panels(
    origin: V3,
    dir: V3,
    poses: &[PanelPose],
    cylinders: &[Pose],
    radius: f32,
) -> Option<PanelHit> {
    let mut best: Option<PanelHit> = None;
    for (i, (pose, cp)) in poses.iter().zip(cylinders).enumerate() {
        let half = pose.width_m / radius / 2.0;
        let inside = |p: V3| cyl_angle(p).abs() <= half && p.y.abs() <= pose.height_m / 2.0;
        let Some((t, p)) = hit_cylinder(origin, dir, cp, radius, inside) else {
            continue;
        };
        if best.as_ref().is_some_and(|b| t >= b.t) {
            continue;
        }
        let ang = cyl_angle(p);
        best = Some(PanelHit {
            panel: i,
            u: (ang + half) / (2.0 * half),
            v: (pose.height_m / 2.0 - p.y) / pose.height_m,
            t,
            point: cp.apply(p),
            dot_pos: cp.apply(p + v3(-ang.sin(), 0.0, ang.cos()) * 0.005),
            dot_rot: cp.orientation.mul(Quat::yaw(-ang)),
        });
    }
    best
}

/// A flat rectangle facing +z of its pose (an OpenXR quad layer).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quad {
    pub pose: Pose,
    pub width: f32,
    pub height: f32,
}

impl Quad {
    /// Where a ray meets the quad: u, v in 0..1 from the top left, and the
    /// distance along the ray.
    pub fn hit(&self, o: V3, d: V3) -> Option<(f32, f32, f32)> {
        let q = self.pose.orientation;
        let n = q.rotate(v3(0.0, 0.0, 1.0));
        let c = self.pose.position;
        let denom = d.dot(n);
        if denom.abs() < 1e-5 {
            return None;
        }
        let t = (c - o).dot(n) / denom;
        if t <= 0.0 {
            return None;
        }
        let p = o + d * t - c;
        let lx = p.dot(q.rotate(v3(1.0, 0.0, 0.0)));
        let ly = p.dot(q.rotate(v3(0.0, 1.0, 0.0)));
        let u = lx / self.width + 0.5;
        let v = 0.5 - ly / self.height;
        ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some((u, v, t))
    }

    /// A spot on the quad, a few mm in front of it.
    pub fn point(&self, u: f32, v: f32) -> V3 {
        let q = self.pose.orientation;
        let lx = (u - 0.5) * self.width;
        let ly = (0.5 - v) * self.height;
        self.pose.position + q.rotate(v3(lx, ly, 0.004))
    }

    /// Placed in front of `head` (turned about the vertical axis only, to
    /// face it), `distance` away and `drop` below eye level.
    pub fn in_front(head: &Pose, distance: f32, drop: f32, width: f32, height: f32) -> Quad {
        let yaw = head.orientation.heading();
        let flat = v3(-yaw.sin(), 0.0, -yaw.cos());
        Quad {
            pose: Pose {
                orientation: Quat::yaw(yaw),
                position: v3(
                    head.position.x + flat.x * distance,
                    head.position.y - drop,
                    head.position.z + flat.z * distance,
                ),
            },
            width,
            height,
        }
    }
}

/// The angle (-pi..pi] of `a`.
pub fn wrap_angle(mut a: f32) -> f32 {
    use std::f32::consts::PI;
    while a > PI {
        a -= 2.0 * PI;
    }
    while a <= -PI {
        a += 2.0 * PI;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: V3, b: V3) -> bool {
        (a - b).len() < 1e-4
    }

    #[test]
    fn rotation_basics() {
        let q = Quat::yaw(std::f32::consts::FRAC_PI_2);
        // Yaw +90°: forward (-z) turns to the left (-x).
        assert!(close(q.rotate(v3(0.0, 0.0, -1.0)), v3(-1.0, 0.0, 0.0)));
        assert!((q.heading() - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        let a = Quat::yaw(0.3);
        let b = Quat::yaw(0.5);
        assert!(close(
            a.mul(b).rotate(v3(1.0, 2.0, 3.0)),
            Quat::yaw(0.8).rotate(v3(1.0, 2.0, 3.0))
        ));
        let r = Quat::from_axes(v3(0.0, 0.0, -1.0), v3(0.0, 1.0, 0.0), v3(1.0, 0.0, 0.0));
        assert!(close(r.rotate(v3(1.0, 0.0, 0.0)), v3(0.0, 0.0, -1.0)));
    }

    fn pose(theta: f32, y: f32) -> PanelPose {
        PanelPose {
            width_m: 1.0,
            height_m: 0.6,
            theta,
            y,
            anchor_x: 0.0,
            anchor_y: 0.0,
        }
    }

    #[test]
    fn ray_hits_the_panel_ahead() {
        let poses = [pose(0.0, 0.0), pose(1.0, 0.0)];
        let cyl = cylinder_poses(&poses, 1.5, None);
        let h = hit_panels(V3::default(), v3(0.0, 0.0, -1.0), &poses, &cyl, 1.5).unwrap();
        assert_eq!(h.panel, 0);
        assert!((h.u - 0.5).abs() < 1e-4 && (h.v - 0.5).abs() < 1e-4);
        assert!((h.t - 1.5).abs() < 1e-4);
        // Up and to the right: towards the top right of panel 0.
        let d = v3(0.3, 0.15, -1.5).normalize();
        let h = hit_panels(V3::default(), d, &poses, &cyl, 1.5).unwrap();
        assert_eq!(h.panel, 0);
        assert!(h.u > 0.5 && h.v < 0.5);
        // The second panel, 1 rad to the right.
        let d = v3(1f32.sin(), 0.0, -1f32.cos());
        assert_eq!(
            hit_panels(V3::default(), d, &poses, &cyl, 1.5)
                .unwrap()
                .panel,
            1
        );
        // Straight up: nothing.
        assert!(hit_panels(V3::default(), v3(0.0, 1.0, 0.0), &poses, &cyl, 1.5).is_none());
    }

    #[test]
    fn panels_face_the_head() {
        let poses = [pose(0.5, 0.2)];
        let head = v3(0.3, 0.0, 0.2);
        let cyl = cylinder_poses(&poses, 1.5, Some(head));
        let centre = v3(1.5 * 0.5f32.sin(), 0.2, -1.5 * 0.5f32.cos());
        // The panel's centre stays put...
        assert!(close(cyl[0].apply(v3(0.0, 0.0, -1.5)), centre));
        // ...and the ray from the head to it hits it in the middle.
        let h = hit_panels(head, (centre - head).normalize(), &poses, &cyl, 1.5).unwrap();
        assert!((h.u - 0.5).abs() < 1e-3 && (h.v - 0.5).abs() < 1e-3);
    }

    #[test]
    fn quad_hit_and_point() {
        let head = Pose {
            orientation: Quat::yaw(0.4),
            position: v3(0.1, 1.2, 0.0),
        };
        let q = Quad::in_front(&head, 0.65, 0.12, 0.44, 0.6);
        let target = q.point(0.25, 0.75);
        let (u, v, t) = q
            .hit(head.position, (target - head.position).normalize())
            .unwrap();
        assert!(
            (u - 0.25).abs() < 1e-2 && (v - 0.75).abs() < 1e-2 && t > 0.5,
            "{u} {v} {t}"
        );
        assert!(q
            .hit(head.position, -(target - head.position).normalize())
            .is_none());
    }
}
