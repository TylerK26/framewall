//! Where each monitor's panel goes in VR.
//!
//! The host says where every monitor is in the wall stream (WallDesc); the
//! panels keep that arrangement on a vertical cylinder around you:
//! left/right becomes angle around you, up/down stays.

use framewall_proto::wall::{Panel, PanelKind};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// m from the head to the panels.
    pub radius: f32,
    /// Width of 1920 pixels, in m.
    pub meters_1920: f32,
    /// m of the wall's centre relative to eye level.
    pub height: f32,
    /// m between neighbouring panels.
    pub gap: f32,
    /// Each panel turns to face the head (see math::cylinder_poses).
    pub face_head: bool,
}

impl Default for Placement {
    fn default() -> Placement {
        Placement {
            radius: 1.5,
            meters_1920: 1.25,
            height: -0.10,
            gap: 0.03,
            face_head: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PanelPose {
    pub width_m: f32,
    pub height_m: f32,
    /// Centre on the cylinder: angle (rad, + = right) and height (m).
    pub theta: f32,
    pub y: f32,
    /// The point of the panel that stays put when it is resized (its edge
    /// against its neighbour, or its centre), in panel units: -0.5..0.5, y up.
    pub anchor_x: f32,
    pub anchor_y: f32,
}

/// The panels in a stable order: left to right, then top to bottom.
pub fn sorted_panels(panels: &[Panel]) -> Vec<Panel> {
    let mut v = panels.to_vec();
    v.sort_by_key(|p| (p.rect.x, p.rect.y));
    v
}

/// Panels on a vertical cylinder of `p.radius` around the seated origin,
/// keeping the monitors' arrangement. `scales` (one per panel, default 1)
/// resizes panels individually: the physical screens stay where they are and
/// the other panels move outwards so that neighbours never overlap.
pub fn place_panels(
    wall_w: i32,
    wall_h: i32,
    panels: &[Panel],
    p: &Placement,
    scales: &[f32],
) -> Vec<PanelPose> {
    let n = panels.len();
    let mut out = vec![PanelPose::default(); n];
    if n == 0 {
        return out;
    }
    let ppm = 1920.0 / p.meters_1920; // pixels per metre at scale 1
    let rect = |i: usize| panels[i].rect;

    // Sizes, and the original centres in metres (x right, y down, wall centre = 0).
    let mut w = vec![0f32; n];
    let mut h = vec![0f32; n];
    let mut ox = vec![0f32; n];
    let mut cx = vec![0f32; n];
    let mut cy = vec![0f32; n];
    let mut ax = vec![0f32; n];
    let mut ay = vec![0f32; n];
    for i in 0..n {
        let r = rect(i);
        let s = scales.get(i).copied().filter(|s| *s > 0.0).unwrap_or(1.0);
        w[i] = r.w as f32 / ppm * s;
        h[i] = r.h as f32 / ppm * s;
        ox[i] = (r.x as f32 + r.w as f32 / 2.0 - wall_w as f32 / 2.0) / ppm;
    }
    // The anchor: the physical screens, else the panel nearest the middle.
    let screens = |i: usize| panels[i].kind == PanelKind::Screens;
    let mut anchor = 0;
    for i in 0..n {
        if screens(i) || (!screens(anchor) && ox[i].abs() < ox[anchor].abs()) {
            anchor = i;
        }
    }

    // Rows: bands of panels whose vertical extents overlap in the wall.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| rect(i).y); // stable, like std::sort on distinct keys
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut bands: Vec<(i32, i32)> = Vec::new(); // top, bottom in wall pixels
    let mut row_of = vec![0usize; n];
    for &i in &order {
        let r = rect(i);
        if rows.is_empty() || r.y >= bands.last().unwrap().1 {
            rows.push(Vec::new());
            bands.push((r.y, r.y + r.h));
        }
        rows.last_mut().unwrap().push(i);
        let b = bands.last_mut().unwrap();
        b.1 = b.1.max(r.y + r.h);
        row_of[i] = rows.len() - 1;
    }

    // Horizontal: chain each row outwards from its fixed point.
    for row in &mut rows {
        row.sort_by_key(|&i| rect(i).x);
        let mut k: Option<usize> = row.iter().position(|&i| i == anchor); // a panel that stays centred
        let mid = if let Some(k) = k {
            ox[row[k]]
        } else {
            let x0 = rect(row[0]).x;
            let last = rect(*row.last().unwrap());
            let mid = ((x0 + last.x + last.w) as f32 / 2.0 - wall_w as f32 / 2.0) / ppm;
            for (j, &i) in row.iter().enumerate() {
                if (ox[i] - mid).abs() < 1e-3 {
                    k = Some(j);
                }
            }
            mid
        };
        let (mut right_edge, mut left_edge, first_right, last_left);
        if let Some(k) = k {
            let i = row[k];
            cx[i] = mid;
            ax[i] = 0.0;
            right_edge = mid + w[i] / 2.0;
            left_edge = mid - w[i] / 2.0;
            first_right = k + 1;
            last_left = k;
        } else {
            // Split between the panels left and right of the middle.
            right_edge = mid - p.gap / 2.0;
            left_edge = mid + p.gap / 2.0;
            let mut fr = 0;
            while fr < row.len() && ox[row[fr]] < mid {
                fr += 1;
            }
            first_right = fr;
            last_left = fr;
        }
        for &i in &row[first_right..] {
            cx[i] = right_edge + p.gap + w[i] / 2.0;
            ax[i] = -0.5; // left edge, against its neighbour
            right_edge = cx[i] + w[i] / 2.0;
        }
        for &i in row[..last_left].iter().rev() {
            cx[i] = left_edge - p.gap - w[i] / 2.0;
            ax[i] = 0.5;
            left_edge = cx[i] - w[i] / 2.0;
        }
    }

    // Vertical (y down): the anchor's row keeps its centre; rows above sit on
    // top of it, rows below hang under it.
    let ra = row_of[anchor];
    let row_h: Vec<f32> = rows
        .iter()
        .map(|r| r.iter().map(|&i| h[i]).fold(0.0, f32::max))
        .collect();
    let centre = ((bands[ra].0 + bands[ra].1) as f32 / 2.0 - wall_h as f32 / 2.0) / ppm;
    for &i in &rows[ra] {
        cy[i] = centre;
        ay[i] = 0.0;
    }
    let mut edge = centre - row_h[ra] / 2.0;
    for r in (0..ra).rev() {
        let bottom = edge - p.gap;
        for &i in &rows[r] {
            cy[i] = bottom - h[i] / 2.0;
            ay[i] = -0.5; // bottom edge fixed
        }
        edge = bottom - row_h[r];
    }
    edge = centre + row_h[ra] / 2.0;
    for r in ra + 1..rows.len() {
        let top = edge + p.gap;
        for &i in &rows[r] {
            cy[i] = top + h[i] / 2.0;
            ay[i] = 0.5; // top edge fixed
        }
        edge = top + row_h[r];
    }

    for i in 0..n {
        out[i] = PanelPose {
            // Arc length cx along the cylinder -> angle to the right of forward.
            theta: cx[i] / p.radius,
            y: p.height - cy[i],
            width_m: w[i],
            height_m: h[i],
            anchor_x: ax[i],
            anchor_y: ay[i],
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use framewall_proto::wall::{layout, Preset, Rect};

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    fn wall(count: u32, block: (u32, u32)) -> (i32, i32, Vec<Panel>) {
        let (w, h, panels) = layout(
            &Preset {
                count,
                width: 1920,
                height: 1080,
                hz: 90,
            },
            block,
        );
        (w as i32, h as i32, sorted_panels(&panels))
    }

    #[test]
    fn screens_in_the_middle() {
        let (w, h, panels) = wall(2, (1920, 1080));
        let p = Placement::default();
        let poses = place_panels(w, h, &panels, &p, &[]);
        assert_eq!(panels[1].kind, PanelKind::Screens);
        // 1920 px = 1.25 m; the screens straight ahead, neighbours a gap away.
        assert!(approx(poses[1].theta, 0.0) && approx(poses[1].width_m, 1.25));
        assert!(approx(poses[0].theta * p.radius, -(1.25 + 0.03)));
        assert!(approx(poses[2].theta * p.radius, 1.25 + 0.03));
        assert_eq!(
            (poses[0].anchor_x, poses[1].anchor_x, poses[2].anchor_x),
            (0.5, 0.0, -0.5)
        );
        for pose in &poses {
            assert!(approx(pose.y, p.height) && pose.anchor_y == 0.0);
        }
    }

    #[test]
    fn resizing_keeps_the_anchor_edges() {
        let (w, h, panels) = wall(2, (1920, 1080));
        let p = Placement::default();
        let poses = place_panels(w, h, &panels, &p, &[1.0, 1.5, 1.0]);
        // The screens grow about their centre; the neighbours move out, keeping the gap.
        assert!(approx(poses[1].theta, 0.0) && approx(poses[1].width_m, 1.875));
        let left_edge_of_right = poses[2].theta * p.radius - poses[2].width_m / 2.0;
        assert!(approx(left_edge_of_right, 1.875 / 2.0 + 0.03));
        // A side panel grows away from its neighbour.
        let poses2 = place_panels(w, h, &panels, &p, &[2.0, 1.0, 1.0]);
        let right_edge_of_left = poses2[0].theta * p.radius + poses2[0].width_m / 2.0;
        assert!(approx(right_edge_of_left, -(1.25 / 2.0 + 0.03)));
        assert!(approx(poses2[0].width_m, 2.5));
    }

    #[test]
    fn no_screens_anchors_the_panel_nearest_the_middle() {
        // Two equally near: the first keeps its place left of the middle,
        // the second chains a gap to its right (as the old app did).
        let (w, h, panels) = wall(2, (0, 0));
        let p = Placement::default();
        let poses = place_panels(w, h, &panels, &p, &[]);
        assert!(approx(poses[0].theta * p.radius, -0.625));
        assert!(approx(poses[1].theta * p.radius, 0.625 + 0.03));
        assert_eq!((poses[0].anchor_x, poses[1].anchor_x), (0.0, -0.5));
    }

    #[test]
    fn odd_count_centres_the_middle_one() {
        let (w, h, panels) = wall(3, (0, 0));
        let poses = place_panels(w, h, &panels, &Placement::default(), &[]);
        assert!(approx(poses[1].theta, 0.0) && poses[1].anchor_x == 0.0);
    }

    #[test]
    fn rows_stack_above_and_below() {
        // A screen block with a monitor above it (two rows).
        let panels = vec![
            Panel {
                name: "Virtual 1".into(),
                kind: PanelKind::Virtual(1),
                rect: Rect::new(0, 0, 1920, 1080),
            },
            Panel {
                name: "Screens".into(),
                kind: PanelKind::Screens,
                rect: Rect::new(0, 1080, 1920, 1080),
            },
        ];
        let p = Placement::default();
        let poses = place_panels(1920, 2160, &panels, &p, &[]);
        // Screens keep their place (lower half of the wall), the other sits on top.
        assert!(approx(
            poses[1].y,
            p.height - 1080.0 / 2.0 / (1920.0 / 1.25)
        ));
        assert!(approx(
            poses[0].y - poses[1].y,
            1080.0 / (1920.0 / 1.25) + p.gap
        ));
        assert_eq!((poses[0].anchor_y, poses[1].anchor_y), (-0.5, 0.0));
        // Taller top panel: still sits on the same edge.
        let poses = place_panels(1920, 2160, &panels, &p, &[2.0, 1.0]);
        let bottom_of_top = poses[0].y - poses[0].height_m / 2.0;
        let top_of_screens = poses[1].y + poses[1].height_m / 2.0;
        assert!(approx(bottom_of_top - top_of_screens, p.gap));
    }
}
