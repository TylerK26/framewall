//! Where each monitor's panel goes in VR.
//!
//! The host says where every monitor is in the wall stream (WallDesc); the
//! panels keep that arrangement on a vertical cylinder around you:
//! left/right becomes angle around you, up/down stays. Every monitor is a
//! panel of its own, physical screens included (split_screens).

use framewall_proto::wall::{Panel, PanelKind, Rect, WallDesc};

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

/// The wall's panels with every physical screen a panel of its own. The
/// host describes its physical screens as one Screens panel (the block,
/// in their arrangement) and lists where each screen is in the wall; each
/// becomes a panel named after the screen (its size setting's key). Without
/// that list, the block stays one panel.
pub fn split_screens(wall: &WallDesc) -> Vec<Panel> {
    let mut v = Vec::new();
    for p in &wall.panels {
        if p.kind == PanelKind::Screens {
            let inside: Vec<(String, Rect)> = wall
                .screens
                .iter()
                .filter_map(|(name, r)| p.rect.intersect(r).map(|r| (name.clone(), r)))
                .filter(|(_, r)| r.w > 0 && r.h > 0)
                .collect();
            if !inside.is_empty() {
                v.extend(inside.into_iter().map(|(name, rect)| Panel {
                    name,
                    kind: PanelKind::Screens,
                    rect,
                }));
                continue;
            }
        }
        v.push(p.clone());
    }
    sorted_panels(&v)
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
    // The anchor: the physical screen nearest the middle (the biggest of
    // those, as with screens stacked above each other), else the panel
    // nearest the middle.
    let screens = |i: usize| panels[i].kind == PanelKind::Screens;
    let area = |i: usize| rect(i).w as i64 * rect(i).h as i64;
    let mut anchor = 0;
    for i in 1..n {
        let better = match (screens(i), screens(anchor)) {
            (true, false) => true,
            (false, true) => false,
            _ => {
                let (d, da) = (ox[i].abs(), ox[anchor].abs());
                d < da - 1e-3 || ((d - da).abs() <= 1e-3 && area(i) > area(anchor))
            }
        };
        if better {
            anchor = i;
        }
    }

    // Rows: bands of panels whose vertical extents overlap in the wall. With
    // physical screens, the bands are theirs (screens above each other stay
    // above each other) and the virtual monitors, which the host centres on
    // the whole block, join the anchor's row.
    let has_screens = (0..n).any(screens);
    let mut order: Vec<usize> = (0..n).filter(|&i| !has_screens || screens(i)).collect();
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
    if has_screens {
        // The others: the anchor's row if they reach into it, else a row
        // they reach into, else a row of their own; rows top to bottom.
        let overlaps = |i: usize, b: (i32, i32)| rect(i).y < b.1 && rect(i).y + rect(i).h > b.0;
        let ra = row_of[anchor];
        let mut others: Vec<usize> = (0..n).filter(|&i| !screens(i)).collect();
        others.sort_by_key(|&i| rect(i).y);
        for i in others {
            let r = if overlaps(i, bands[ra]) {
                ra
            } else if let Some(r) = (0..rows.len()).find(|&r| overlaps(i, bands[r])) {
                r
            } else {
                rows.push(Vec::new());
                bands.push((rect(i).y, rect(i).y + rect(i).h));
                rows.len() - 1
            };
            rows[r].push(i);
        }
        let mut by_top: Vec<usize> = (0..rows.len()).collect();
        by_top.sort_by_key(|&r| bands[r].0);
        rows = by_top
            .iter()
            .map(|&r| std::mem::take(&mut rows[r]))
            .collect();
        bands = by_top.iter().map(|&r| bands[r]).collect();
        for (r, row) in rows.iter().enumerate() {
            for &i in row {
                row_of[i] = r;
            }
        }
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

    fn desc(count: u32, screens: &[(&str, Rect)]) -> WallDesc {
        let x0 = screens.iter().map(|(_, r)| r.x).min().unwrap_or(0);
        let y0 = screens.iter().map(|(_, r)| r.y).min().unwrap_or(0);
        let bw = screens.iter().map(|(_, r)| r.x + r.w).max().unwrap_or(0) - x0;
        let bh = screens.iter().map(|(_, r)| r.y + r.h).max().unwrap_or(0) - y0;
        let preset = Preset {
            count,
            width: 1920,
            height: 1080,
            hz: 90,
        };
        let (w, h, panels) = layout(&preset, (bw as u32, bh as u32));
        let block = panels
            .iter()
            .find(|p| p.kind == PanelKind::Screens)
            .map(|p| p.rect)
            .unwrap();
        WallDesc {
            width: w,
            height: h,
            hz: 90,
            panels,
            screens: screens
                .iter()
                .map(|(n, r)| {
                    (
                        n.to_string(),
                        Rect::new(block.x + r.x - x0, block.y + r.y - y0, r.w, r.h),
                    )
                })
                .collect(),
        }
    }

    fn names(panels: &[Panel]) -> Vec<&str> {
        panels.iter().map(|p| p.name.as_str()).collect()
    }

    /// No two poses overlap (in metres, on the unrolled cylinder).
    fn no_overlaps(poses: &[PanelPose], radius: f32) {
        for (i, a) in poses.iter().enumerate() {
            for b in &poses[i + 1..] {
                let dx = (a.theta - b.theta).abs() * radius;
                let dy = (a.y - b.y).abs();
                assert!(
                    dx + 1e-3 >= (a.width_m + b.width_m) / 2.0
                        || dy + 1e-3 >= (a.height_m + b.height_m) / 2.0,
                    "{a:?} overlaps {b:?}"
                );
            }
        }
    }

    #[test]
    fn side_by_side_screens_are_panels() {
        let d = desc(
            2,
            &[
                ("DP-1", Rect::new(0, 0, 2560, 1440)),
                ("DP-2", Rect::new(2560, 0, 1920, 1080)),
            ],
        );
        let panels = split_screens(&d);
        assert_eq!(names(&panels), ["Virtual 1", "DP-1", "DP-2", "Virtual 2"]);
        let pl = Placement::default();
        let poses = place_panels(d.width as i32, d.height as i32, &panels, &pl, &[1.0; 4]);
        // One row, left to right.
        assert!(poses.windows(2).all(|w| w[0].theta < w[1].theta));
        no_overlaps(&poses, pl.radius);
        // A screen bigger: still no overlaps, and its neighbour moves out.
        let bigger = place_panels(
            d.width as i32,
            d.height as i32,
            &panels,
            &pl,
            &[1.0, 1.0, 1.5, 1.0],
        );
        no_overlaps(&bigger, pl.radius);
        assert!(bigger[3].theta > poses[3].theta);
    }

    #[test]
    fn stacked_screens_stay_stacked() {
        // A laptop under a bigger monitor.
        let d = desc(
            2,
            &[
                ("DP-1", Rect::new(0, 0, 2560, 1440)),
                ("eDP-1", Rect::new(320, 1440, 1920, 1200)),
            ],
        );
        let panels = split_screens(&d);
        let i = |n: &str| panels.iter().position(|p| p.name == n).unwrap();
        let pl = Placement::default();
        let poses = place_panels(d.width as i32, d.height as i32, &panels, &pl, &[1.0; 4]);
        no_overlaps(&poses, pl.radius);
        let (mon, lap) = (poses[i("DP-1")], poses[i("eDP-1")]);
        assert!(
            lap.y < mon.y - mon.height_m / 2.0,
            "the laptop is below the monitor"
        );
        assert!(approx(lap.theta, mon.theta), "and under it");
        // The virtual monitors are beside the monitor, at its height.
        for v in ["Virtual 1", "Virtual 2"] {
            assert!(approx(poses[i(v)].y, mon.y));
        }
        assert!(poses[i("Virtual 1")].theta < mon.theta && poses[i("Virtual 2")].theta > mon.theta);
    }

    #[test]
    fn without_the_screen_list_the_block_stays_one_panel() {
        let mut d = desc(2, &[("DP-1", Rect::new(0, 0, 1920, 1080))]);
        d.screens.clear();
        assert_eq!(
            names(&split_screens(&d)),
            ["Virtual 1", "Screens", "Virtual 2"]
        );
        // A wall with no physical screens.
        let (w, h, panels) = layout(
            &Preset {
                count: 3,
                width: 1920,
                height: 1080,
                hz: 90,
            },
            (0, 0),
        );
        let d = WallDesc {
            width: w,
            height: h,
            hz: 90,
            panels,
            screens: Vec::new(),
        };
        assert_eq!(
            names(&split_screens(&d)),
            ["Virtual 1", "Virtual 2", "Virtual 3"]
        );
    }
}
