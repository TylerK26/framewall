//! Editing the panels in the headset (menu: "Edit panels").
//!
//! While editing, the lasers don't reach the PC. Handles show at the corners
//! of the panels you point at:
//!
//!   - pull the trigger on a corner and drag: that panel grows or shrinks
//!     (uniformly); the point place_panels keeps fixed for it (its edge
//!     against its neighbour, or its centre) stays put and its neighbours
//!     move to make room, live;
//!   - pull on a panel and move up or down: the whole wall follows;
//!   - while pulling, that controller's stick pushes the wall away or pulls
//!     it closer.
//!
//! The menu's edit page has Gap -/+, All panels -/+, Reset sizes and Done.
//! The changes go into the settings file once they settle (main.rs).

use crate::layout::PanelPose;
use crate::math::{cyl_angle, hit_cylinder, v3, Pose, Quat, V3};

/// Corner handle size (m), and bigger while pointed at.
pub const HANDLE_M: f32 = 0.06;
pub const HANDLE_HOT_M: f32 = 0.08;
pub const MIN_SCALE: f32 = 0.25;
pub const MAX_SCALE: f32 = 4.0;
pub const MIN_DISTANCE: f32 = 0.5;
pub const MAX_DISTANCE: f32 = 5.0;
pub const MIN_HEIGHT: f32 = -2.0;
pub const MAX_HEIGHT: f32 = 2.0;
const PUSH_SPEED: f32 = 1.0; // m/s, stick fully pushed

/// One corner of one panel: sx, sy = -1 (left, bottom) or +1 (right, top).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corner {
    pub panel: usize,
    pub sx: i8,
    pub sy: i8,
}

pub const CORNERS: [(i8, i8); 4] = [(-1, 1), (1, 1), (-1, -1), (1, -1)];

/// A corner's point on the panel, in its cylinder's frame.
pub fn corner_local(p: &PanelPose, radius: f32, sx: i8, sy: i8) -> V3 {
    let a = sx as f32 * p.width_m / radius / 2.0;
    v3(
        radius * a.sin(),
        sy as f32 * p.height_m / 2.0,
        -radius * a.cos(),
    )
}

/// The corner a ray points at: within a few cm of the ray (more further
/// away), the closest in angle wins.
pub fn find_corner(
    o: V3,
    d: V3,
    poses: &[PanelPose],
    cylinders: &[Pose],
    radius: f32,
) -> Option<Corner> {
    let mut best: Option<(f32, Corner)> = None;
    for (i, (p, cyl)) in poses.iter().zip(cylinders).enumerate() {
        for (sx, sy) in CORNERS {
            let c = cyl.apply(corner_local(p, radius, sx, sy));
            let t = (c - o).dot(d);
            if t <= 0.05 {
                continue;
            }
            let off = (c - (o + d * t)).len();
            if off > 0.035 + 0.02 * t {
                continue;
            }
            let ang = off / t;
            if best.is_none_or(|(b, _)| ang < b) {
                best = Some((ang, Corner { panel: i, sx, sy }));
            }
        }
    }
    best.map(|(_, c)| c)
}

/// Where a corner's handle goes: just inside the corner, a few mm in front
/// of the panel, facing like the panel there.
pub fn handle_pose(p: &PanelPose, cyl: &Pose, radius: f32, sx: i8, sy: i8, size: f32) -> Pose {
    let half = p.width_m / radius / 2.0;
    let a = sx as f32 * (half - size / 2.0 / radius).max(0.0);
    let y = sy as f32 * (p.height_m / 2.0 - size / 2.0).max(0.0);
    let r = radius - 0.004;
    Pose {
        orientation: cyl.orientation.mul(Quat::yaw(-a)),
        position: cyl.apply(v3(r * a.sin(), y, -r * a.cos())),
    }
}

/// A point on the infinite cylinder, unrolled: arc length (x, + = right)
/// and height (y, up), in the cylinder's frame.
fn unrolled(o: V3, d: V3, cyl: &Pose, radius: f32) -> Option<(f32, f32)> {
    hit_cylinder(o, d, cyl, radius, |_| true).map(|(_, p)| (cyl_angle(p) * radius, p.y))
}

/// Resizing one panel by a corner. Everything is measured on the panel's
/// cylinder as it was when the drag began, so the drag stays steady while
/// the panels move around it.
#[derive(Clone, Debug, PartialEq)]
pub struct CornerDrag {
    pub corner: Corner,
    cyl: Pose,
    radius: f32,
    p0: (f32, f32),
    /// How far the corner moves (unrolled m) per unit of scale.
    dir: (f32, f32),
    s0: f32,
}

impl CornerDrag {
    /// `scale`: the panel's own size setting now. None if the ray misses the
    /// cylinder (it can't, if it hit the corner).
    pub fn begin(
        corner: Corner,
        p: &PanelPose,
        cyl: &Pose,
        radius: f32,
        scale: f32,
        o: V3,
        d: V3,
    ) -> Option<CornerDrag> {
        let p0 = unrolled(o, d, cyl, radius)?;
        let c = (
            corner.sx as f32 * p.width_m / 2.0,
            corner.sy as f32 * p.height_m / 2.0,
        );
        let anchor = (p.anchor_x * p.width_m, p.anchor_y * p.height_m);
        let mut dir = ((c.0 - anchor.0) / scale, (c.1 - anchor.1) / scale);
        if dir.0.hypot(dir.1) < 1e-3 {
            // The corner is the fixed point itself: drag it outwards from the centre.
            dir = (c.0 / scale, c.1 / scale);
        }
        Some(CornerDrag {
            corner,
            cyl: *cyl,
            radius,
            p0,
            dir,
            s0: scale,
        })
    }

    /// The panel's size setting for the ray now.
    pub fn scale(&self, o: V3, d: V3) -> f32 {
        let Some(p) = unrolled(o, d, &self.cyl, self.radius) else {
            return self.s0;
        };
        let (dx, dy) = (p.0 - self.p0.0, p.1 - self.p0.1);
        let n = self.dir.0 * self.dir.0 + self.dir.1 * self.dir.1;
        (self.s0 + (dx * self.dir.0 + dy * self.dir.1) / n).clamp(MIN_SCALE, MAX_SCALE)
    }
}

/// Moving the wall up and down (and nearer or further with the stick).
#[derive(Clone, Debug, PartialEq)]
pub struct WallDrag {
    cyl: Pose,
    radius: f32,
    y0: f32,
    height0: f32,
    pub distance: f32,
}

impl WallDrag {
    pub fn begin(cyl: &Pose, radius: f32, height: f32, o: V3, d: V3) -> Option<WallDrag> {
        let (_, y0) = unrolled(o, d, cyl, radius)?;
        Some(WallDrag {
            cyl: *cyl,
            radius,
            y0,
            height0: height,
            distance: radius,
        })
    }

    /// The wall's height for the ray now.
    pub fn height(&self, o: V3, d: V3) -> f32 {
        match unrolled(o, d, &self.cyl, self.radius) {
            Some((_, y)) => (self.height0 + y - self.y0).clamp(MIN_HEIGHT, MAX_HEIGHT),
            None => self.height0,
        }
    }

    /// The distance after `dt` s with the stick at `push` (-1..1, + = away).
    pub fn push(&mut self, push: f32, dt: f32) -> f32 {
        self.distance = (self.distance + push * PUSH_SPEED * dt).clamp(MIN_DISTANCE, MAX_DISTANCE);
        self.distance
    }
}

/// What a drag changed this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    PanelScale { panel: usize, scale: f32 },
    Height(f32),
    Distance(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Drag {
    Corner { hand: usize, drag: CornerDrag },
    Wall { hand: usize, drag: WallDrag },
}

impl Drag {
    pub fn hand(&self) -> usize {
        match self {
            Drag::Corner { hand, .. } | Drag::Wall { hand, .. } => *hand,
        }
    }
}

/// The edit mode's state.
#[derive(Default)]
pub struct Editor {
    pub active: bool,
    pub drag: Option<Drag>,
    /// Per hand: the corner pointed at, and the panel pointed at.
    pub hot_corner: [Option<Corner>; 2],
    pub hot_panel: [Option<usize>; 2],
    pub changes: Vec<Change>,
}

impl Editor {
    pub fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    /// The panels whose handles show: pointed at or being resized.
    pub fn handle_panels(&self) -> Vec<usize> {
        let mut v: Vec<usize> = Vec::new();
        if let Some(Drag::Corner { drag, .. }) = &self.drag {
            v.push(drag.corner.panel);
        }
        for h in 0..2 {
            for p in [self.hot_corner[h].map(|c| c.panel), self.hot_panel[h]]
                .into_iter()
                .flatten()
            {
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
        v
    }

    /// Whether a corner is highlighted (pointed at or dragged).
    pub fn is_hot(&self, c: Corner) -> bool {
        self.hot_corner.contains(&Some(c))
            || matches!(&self.drag, Some(Drag::Corner { drag, .. }) if drag.corner == c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{place_panels, sorted_panels, Placement};
    use crate::math::cylinder_poses;
    use framewall_proto::wall::{layout, Preset};

    fn setup(scales: &[f32]) -> (Vec<PanelPose>, Vec<Pose>, Placement) {
        let (w, h, panels) = layout(
            &Preset {
                count: 2,
                width: 1920,
                height: 1080,
                hz: 90,
            },
            (1920, 1080),
        );
        let panels = sorted_panels(&panels);
        let p = Placement::default();
        let poses = place_panels(w as i32, h as i32, &panels, &p, scales);
        let cyl = cylinder_poses(&poses, p.radius, None);
        (poses, cyl, p)
    }

    fn ray_to(target: V3) -> (V3, V3) {
        let o = v3(0.0, 0.0, 0.0);
        (o, (target - o).normalize())
    }

    #[test]
    fn finds_the_corner_pointed_at() {
        let (poses, cyl, p) = setup(&[]);
        let c = cyl[2].apply(corner_local(&poses[2], p.radius, 1, -1));
        let (o, d) = ray_to(c + v3(0.01, 0.01, 0.0));
        assert_eq!(
            find_corner(o, d, &poses, &cyl, p.radius),
            Some(Corner {
                panel: 2,
                sx: 1,
                sy: -1
            })
        );
        // The middle of a panel is no corner.
        let (o, d) = ray_to(cyl[1].apply(v3(0.0, 0.0, -p.radius)));
        assert_eq!(find_corner(o, d, &poses, &cyl, p.radius), None);
    }

    #[test]
    fn dragging_a_corner_scales_about_the_anchor() {
        let (poses, cyl, p) = setup(&[]);
        // The right panel's top right corner; its anchor is its left edge.
        let corner = Corner {
            panel: 2,
            sx: 1,
            sy: 1,
        };
        let c = cyl[2].apply(corner_local(&poses[2], p.radius, 1, 1));
        let (o, d) = ray_to(c);
        let drag = CornerDrag::begin(corner, &poses[2], &cyl[2], p.radius, 1.0, o, d).unwrap();
        assert!((drag.scale(o, d) - 1.0).abs() < 1e-4);
        // Where the corner would be at scale 1.5 with the left edge fixed.
        let (poses15, cyl15, _) = setup(&[1.0, 1.0, 1.5]);
        let c15 = cyl15[2].apply(corner_local(&poses15[2], p.radius, 1, 1));
        let (o, d) = ray_to(c15);
        assert!(
            (drag.scale(o, d) - 1.5).abs() < 0.02,
            "{}",
            drag.scale(o, d)
        );
        // And it clamps.
        let (o, d) = ray_to(v3(-5.0, -5.0, -1.0));
        assert_eq!(drag.scale(o, d), MIN_SCALE);
    }

    #[test]
    fn the_screens_scale_about_their_centre() {
        let (poses, cyl, p) = setup(&[]);
        let corner = Corner {
            panel: 1,
            sx: -1,
            sy: -1,
        };
        let c = cyl[1].apply(corner_local(&poses[1], p.radius, -1, -1));
        let (o, d) = ray_to(c);
        let drag = CornerDrag::begin(corner, &poses[1], &cyl[1], p.radius, 1.0, o, d).unwrap();
        let (poses2, cyl2, _) = setup(&[1.0, 0.8, 1.0]);
        let c2 = cyl2[1].apply(corner_local(&poses2[1], p.radius, -1, -1));
        let (o, d) = ray_to(c2);
        assert!((drag.scale(o, d) - 0.8).abs() < 0.02);
    }

    #[test]
    fn dragging_the_wall_moves_it_up() {
        let (_, cyl, p) = setup(&[]);
        let (o, d) = ray_to(cyl[1].apply(v3(0.0, 0.0, -p.radius)));
        let mut drag = WallDrag::begin(&cyl[1], p.radius, p.height, o, d).unwrap();
        let (o2, d2) = ray_to(cyl[1].apply(v3(0.0, 0.25, -p.radius)));
        assert!((drag.height(o2, d2) - (p.height + 0.25)).abs() < 1e-3);
        assert!((drag.push(1.0, 0.5) - (p.radius + 0.5)).abs() < 1e-5);
        assert_eq!(drag.push(-1.0, 100.0), MIN_DISTANCE);
    }

    #[test]
    fn handles_sit_inside_the_corners() {
        let (poses, cyl, p) = setup(&[]);
        let h = handle_pose(&poses[1], &cyl[1], p.radius, 1, 1, HANDLE_M);
        let c = cyl[1].apply(corner_local(&poses[1], p.radius, 1, 1));
        assert!((h.position - c).len() < HANDLE_M);
        assert!(h.position.x < c.x && h.position.y < c.y);
    }
}
