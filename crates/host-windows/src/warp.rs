//! The colour conversion pass's warp constants (`cbuffer warp` in
//! video/shaders.hlsl) from framewall_proto's foveation plan.

use framewall_host_api::proto::fovea::{axis, Axis, FoveaPlan};

/// fov_x, fov_y, fov_d as the shader reads them.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct WarpParams {
    pub x: [f32; 4],
    pub y: [f32; 4],
    pub d: [f32; 4],
}

fn pack(a: &Axis) -> [f32; 4] {
    [a.s as f32, a.d as f32, a.a as f32, a.f as f32]
}

/// The warp for a picture of `w` x `h`: around (cx, cy) with a foveation
/// plan, else the identity (a 1:1 copy of a `w` x `h` wall).
pub fn params(plan: Option<&FoveaPlan>, w: u32, h: u32, fovea: (i32, i32)) -> WarpParams {
    let (ax, ay) = match plan {
        Some(p) => (p.axis_x(fovea.0), p.axis_y(fovea.1)),
        None => (
            axis(w as i32, w as i32, w as i32, 0),
            axis(h as i32, h as i32, h as i32, 0),
        ),
    };
    WarpParams {
        x: pack(&ax),
        y: pack(&ay),
        d: [ax.dl as f32, ay.dl as f32, 0.0, 0.0],
    }
}

/// shaders.hlsl's fov_src, for the tests.
#[cfg(test)]
fn fov_src(d: f32, p: [f32; 4], dl: f32) -> f32 {
    let dr = p[1] - dl - p[3];
    let sr = p[0] - p[2] - p[3];
    if d < dl {
        return if dl > 0.0 { d * p[2] / dl } else { 0.0 };
    }
    if d < dl + p[3] {
        return p[2] + (d - dl);
    }
    p[2] + p[3]
        + if dr > 0.0 {
            (d - dl - p[3]) * sr / dr
        } else {
            0.0
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use framewall_host_api::proto::fovea::FoveaParams;

    #[test]
    fn shader_matches_proto() {
        let plan = FoveaPlan::make(5760, 1080, FoveaParams::default()).unwrap();
        let w = params(Some(&plan), plan.w as u32, plan.h as u32, (4000, 300));
        let ax = plan.axis_x(4000);
        let ay = plan.axis_y(300);
        for d in [0.5f32, 100.5, 1000.5, 2000.5, 3000.5, 4031.5] {
            assert!(
                (fov_src(d, w.x, w.d[0]) - ax.to_source(d)).abs() < 1e-2,
                "x {d}"
            );
        }
        for d in [0.5f32, 200.5, 500.5, 755.5] {
            assert!(
                (fov_src(d, w.y, w.d[1]) - ay.to_source(d)).abs() < 1e-2,
                "y {d}"
            );
        }
        assert_eq!(std::mem::size_of::<WarpParams>(), 48);
    }

    #[test]
    fn identity_without_plan() {
        let w = params(None, 3840, 1080, (0, 0));
        for d in [0.5f32, 1919.5, 3839.5] {
            assert_eq!(fov_src(d, w.x, w.d[0]), d);
        }
        assert_eq!(fov_src(540.5, w.y, w.d[1]), 540.5);
    }
}
