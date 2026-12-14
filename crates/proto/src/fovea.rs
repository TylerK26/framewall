//! Foveated streaming: the warp both ends agree on.
//!
//! The host captures the wall at full size (S pixels per axis) and encodes a
//! smaller picture (D pixels per axis). Around the fovea (where the headset
//! says you're looking) F source pixels per axis keep their full resolution
//! (1:1); the rest of the wall is squeezed evenly into what's left on either
//! side. The warp is separable (x and y independently) and piecewise linear,
//! so the host applies it in its colour conversion pass and the headset
//! undoes it as it draws the wall. Each frame's header carries the fovea
//! centre it was made with ([`crate::media::FrameMeta`]).

use serde::{Deserialize, Serialize};

/// One axis of the warp, in whole pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Axis {
    /// Source (wall) size.
    pub s: i32,
    /// Destination (stream picture) size.
    pub d: i32,
    /// First source pixel of the fovea.
    pub a: i32,
    /// Fovea size, the same in source and destination (1:1).
    pub f: i32,
    /// Destination pixels before the fovea.
    pub dl: i32,
}

/// The warp along one axis for a fovea of `f` source pixels centred on `c`.
pub fn axis(s: i32, d: i32, f: i32, c: i32) -> Axis {
    let mut x = Axis { s, d, ..Default::default() };
    if s <= 0 || d <= 0 {
        return x;
    }
    if d >= s {
        // Nothing to squeeze: a plain 1:1 copy.
        x.f = d;
        return x;
    }
    x.f = f.clamp(1, d - 2); // leave some room for the periphery
    x.a = (c - x.f / 2).clamp(0, s - x.f);
    let left = x.a as i64;
    let right = (s - x.a - x.f) as i64;
    let room = (d - x.f) as i64;
    x.dl = if left + right > 0 { ((room * left + (left + right) / 2) / (left + right)) as i32 } else { 0 };
    x
}

impl Axis {
    /// Source position (pixels, continuous) to destination position.
    pub fn to_dest(&self, s: f32) -> f32 {
        let (a, f, dl) = (self.a as f32, self.f as f32, self.dl as f32);
        let dr = self.d as f32 - dl - f;
        let sr = self.s as f32 - a - f;
        if s < a {
            if a > 0.0 { s * dl / a } else { 0.0 }
        } else if s < a + f {
            dl + (s - a)
        } else {
            dl + f + if sr > 0.0 { (s - a - f) * dr / sr } else { 0.0 }
        }
    }

    /// Destination position to source position.
    pub fn to_source(&self, d: f32) -> f32 {
        let (a, f, dl) = (self.a as f32, self.f as f32, self.dl as f32);
        let dr = self.d as f32 - dl - f;
        let sr = self.s as f32 - a - f;
        if d < dl {
            if dl > 0.0 { d * a / dl } else { 0.0 }
        } else if d < dl + f {
            a + (d - dl)
        } else {
            a + f + if dr > 0.0 { (d - dl - f) * sr / dr } else { 0.0 }
        }
    }

    /// The warp's three pieces as (source start, source len, dest start,
    /// dest len), empty pieces left out: each maps linearly, so a blitter
    /// can draw the warped picture as 3 x 3 scaled rectangles.
    pub fn pieces(&self) -> Vec<(i32, i32, i32, i32)> {
        let mut v = Vec::with_capacity(3);
        let dr = self.d - self.dl - self.f;
        let sr = self.s - self.a - self.f;
        if self.a > 0 && self.dl > 0 {
            v.push((0, self.a, 0, self.dl));
        }
        v.push((self.a, self.f, self.dl, self.f));
        if sr > 0 && dr > 0 {
            v.push((self.a + self.f, sr, self.dl + self.f, dr));
        }
        v
    }
}

/// What the headset asks for: the stream's size per axis as a share of the
/// wall (0.3..1), and the fovea's share of the stream per axis (0.2..0.8).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoveaParams {
    pub scale: f32,
    pub fovea: f32,
}

impl Default for FoveaParams {
    fn default() -> Self {
        FoveaParams { scale: 0.7, fovea: 0.5 }
    }
}

/// The sizes for one foveated session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoveaPlan {
    /// The wall (what the host captures).
    pub wall_w: i32,
    pub wall_h: i32,
    /// The warped picture (the stream).
    pub w: i32,
    pub h: i32,
    /// The fovea, in wall pixels (1:1).
    pub fx: i32,
    pub fy: i32,
}

impl FoveaPlan {
    /// None when the wall is too small to gain anything.
    pub fn make(wall_w: i32, wall_h: i32, p: FoveaParams) -> Option<FoveaPlan> {
        let scale = p.scale.clamp(0.3, 1.0);
        let fovea = p.fovea.clamp(0.2, 0.8);
        let floor16 = |v: f32| (v as i32) / 16 * 16;
        let w = floor16(wall_w as f32 * scale);
        let h = floor16(wall_h as f32 * scale);
        if w < 256 || h < 64 || w >= wall_w || h >= wall_h {
            return None;
        }
        Some(FoveaPlan {
            wall_w,
            wall_h,
            w,
            h,
            fx: 16.max((w as f32 * fovea) as i32),
            fy: 16.max((h as f32 * fovea) as i32),
        })
    }

    pub fn axis_x(&self, cx: i32) -> Axis {
        axis(self.wall_w, self.w, self.fx, cx)
    }
    pub fn axis_y(&self, cy: i32) -> Axis {
        axis(self.wall_h, self.h, self.fy, cy)
    }

    /// Where the fovea should go for a gaze point (wall pixels), given where
    /// it is now: it follows once the gaze leaves its middle half, in 16 px
    /// steps, so small eye movements don't re-warp (and re-encode) the
    /// picture.
    pub fn follow(&self, current: (i32, i32), gaze: (i32, i32)) -> (i32, i32) {
        let (cx, cy) = current;
        let (gx, gy) = gaze;
        if (gx - cx).abs() > self.fx / 4 || (gy - cy).abs() > self.fy / 4 {
            (((gx + 8) / 16 * 16).clamp(0, self.wall_w - 1), ((gy + 8) / 16 * 16).clamp(0, self.wall_h - 1))
        } else {
            current
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warp_round_trip() {
        let x = axis(5760, 4032, 2016, 3000);
        assert_eq!(x.f, 2016);
        for s in [0.0f32, 10.5, 1991.0, 2500.0, 4007.9, 5000.0, 5759.0] {
            let d = x.to_dest(s);
            assert!((x.to_source(d) - s).abs() < 0.01, "{s} -> {d}");
            assert!((0.0..=4032.0).contains(&d));
        }
        // 1:1 inside the fovea
        assert!((x.to_dest(x.a as f32 + 100.0) - (x.dl as f32 + 100.0)).abs() < 1e-3);
        let total: i32 = x.pieces().iter().map(|p| p.3).sum();
        assert_eq!(total, 4032);
        let src: i32 = x.pieces().iter().map(|p| p.1).sum();
        assert_eq!(src, 5760);
    }

    #[test]
    fn fovea_at_edges() {
        let x = axis(1000, 600, 300, 0);
        assert_eq!((x.a, x.dl), (0, 0));
        assert_eq!(x.pieces().len(), 2);
        let x = axis(1000, 600, 300, 999);
        assert_eq!(x.a, 700);
        assert_eq!(x.dl, 300);
    }

    #[test]
    fn plan() {
        let p = FoveaPlan::make(5760, 1080, FoveaParams::default()).unwrap();
        assert_eq!((p.w, p.h), (4032, 752));
        assert!(FoveaPlan::make(300, 200, FoveaParams::default()).is_none());
        assert_eq!(p.follow((2880, 540), (2900, 545)), (2880, 540));
        assert_eq!(p.follow((2880, 540), (4000, 545)), (4000, 544));
    }
}
