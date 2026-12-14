//! Wall presets and the wall's layout: where each monitor sits in the
//! stream. The host plans the wall (its screens plus N virtual monitors) and
//! sends the result ([`WallDesc`]); the headset shows each panel's rectangle.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A wall preset: COUNT virtual monitors of WIDTHxHEIGHT at REFRESH Hz,
/// written "COUNT WIDTHxHEIGHT REFRESH" (e.g. "2 1920x1080 144").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Preset {
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}x{} {}", self.count, self.width, self.height, self.hz)
    }
}

impl std::str::FromStr for Preset {
    type Err = String;
    fn from_str(s: &str) -> Result<Preset, String> {
        let bad = || format!("bad preset '{s}' (expected: COUNT WIDTHxHEIGHT REFRESH, e.g. \"2 1920x1080 144\")");
        let words: Vec<&str> = s.split_whitespace().collect();
        // Older configs named the (only) layout: "2 1920x1080 144 row".
        let words = match words.as_slice() {
            [a, b, c, "row"] => vec![*a, *b, *c],
            w => w.to_vec(),
        };
        let [count, size, hz] = words.as_slice() else { return Err(bad()) };
        let (w, h) = size.split_once('x').ok_or_else(bad)?;
        let p = Preset {
            count: count.parse().map_err(|_| bad())?,
            width: w.parse().map_err(|_| bad())?,
            height: h.parse().map_err(|_| bad())?,
            hz: hz.parse().map_err(|_| bad())?,
        };
        if p.count > 16 || (p.count > 0 && (p.width < 320 || p.height < 200)) || p.width > 8192 || p.height > 8192 {
            return Err(format!("preset '{s}': up to 16 virtual monitors, 320x200 to 8192x8192"));
        }
        if !(1..=1000).contains(&p.hz) {
            return Err(format!("preset '{s}': refresh rate {} out of range", p.hz));
        }
        Ok(p)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
    /// The bounding box of several rectangles.
    pub fn bbox<'a>(rects: impl IntoIterator<Item = &'a Rect>) -> Option<Rect> {
        let mut it = rects.into_iter();
        let first = *it.next()?;
        let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.right(), first.bottom());
        for r in it {
            x0 = x0.min(r.x);
            y0 = y0.min(r.y);
            x1 = x1.max(r.right());
            y1 = y1.max(r.bottom());
        }
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanelKind {
    /// Virtual monitor n (1-based, left to right).
    Virtual(u32),
    /// The block of physical screens in the wall, kept in their arrangement.
    Screens,
}

/// One panel in VR: a rectangle of the wall.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    /// "Virtual 1", "Screens": also the key for the panel's size setting.
    pub name: String,
    pub kind: PanelKind,
    /// Where it is in the wall (the stream, before foveation), pixels.
    pub rect: Rect,
}

/// The wall the host set up: its size (the stream's, unless foveated), its
/// refresh rate, and its panels (left to right).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WallDesc {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub panels: Vec<Panel>,
    /// The physical screens inside the Screens panel (name, rectangle in the
    /// wall), for information.
    pub screens: Vec<(String, Rect)>,
}

/// The wall's layout for a preset: the virtual monitors split left and
/// right of the block of physical screens (BW x BH; 0 x 0 for none), all
/// vertically centred. Returns the wall size and the panels, left to right.
/// The host uses the same rule to place the monitors (its `plan`).
pub fn layout(preset: &Preset, block: (u32, u32)) -> (u32, u32, Vec<Panel>) {
    let n = preset.count as i32;
    let (vw, vh) = (preset.width as i32, preset.height as i32);
    let (bw, bh) = (block.0 as i32, block.1 as i32);
    let left = n / 2;
    let h = (if n > 0 { vh } else { 0 }).max(bh);
    let mut panels = Vec::new();
    let mut x = 0;
    for i in 0..left {
        panels.push(Panel {
            name: format!("Virtual {}", i + 1),
            kind: PanelKind::Virtual(i as u32 + 1),
            rect: Rect::new(x, (h - vh) / 2, vw, vh),
        });
        x += vw;
    }
    if bw > 0 && bh > 0 {
        panels.push(Panel { name: "Screens".into(), kind: PanelKind::Screens, rect: Rect::new(x, (h - bh) / 2, bw, bh) });
        x += bw;
    }
    for i in left..n {
        panels.push(Panel {
            name: format!("Virtual {}", i + 1),
            kind: PanelKind::Virtual(i as u32 + 1),
            rect: Rect::new(x, (h - vh) / 2, vw, vh),
        });
        x += vw;
    }
    (x as u32, h as u32, panels)
}

/// The preset to stream: the one named, else the one closest to the
/// headset's refresh rate (ties: the first in the list).
pub fn pick_preset(presets: &[Preset], want: Option<&Preset>, display_hz: f32) -> Option<Preset> {
    if let Some(w) = want {
        if presets.contains(w) {
            return Some(*w);
        }
    }
    presets
        .iter()
        .min_by(|a, b| {
            let da = (a.hz as f32 - display_hz).abs();
            let db = (b.hz as f32 - display_hz).abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_parse() {
        let p: Preset = "2 1920x1080 144".parse().unwrap();
        assert_eq!(p, Preset { count: 2, width: 1920, height: 1080, hz: 144 });
        assert_eq!(p.to_string(), "2 1920x1080 144");
        assert_eq!("2 1920x1080 144 row".parse::<Preset>().unwrap(), p);
        assert!("2 1920x1080".parse::<Preset>().is_err());
        assert!("2 1920x1080 144 grid".parse::<Preset>().is_err());
    }

    #[test]
    fn layout_side_by_side() {
        let p = Preset { count: 3, width: 1920, height: 1080, hz: 90 };
        let (w, h, panels) = layout(&p, (2560, 1440));
        assert_eq!((w, h), (1920 * 3 + 2560, 1440));
        let names: Vec<_> = panels.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Virtual 1", "Screens", "Virtual 2", "Virtual 3"]);
        assert_eq!(panels[0].rect, Rect::new(0, 180, 1920, 1080));
        assert_eq!(panels[1].rect, Rect::new(1920, 0, 2560, 1440));
        assert_eq!(panels[3].rect.x, 1920 + 2560 + 1920);
    }

    #[test]
    fn layout_no_screens() {
        let p = Preset { count: 2, width: 1280, height: 720, hz: 60 };
        let (w, h, panels) = layout(&p, (0, 0));
        assert_eq!((w, h, panels.len()), (2560, 720, 2));
    }

    #[test]
    fn pick_by_rate() {
        let ps: Vec<Preset> = ["2 1920x1080 144", "2 1920x1080 90"].iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(pick_preset(&ps, None, 120.0).unwrap().hz, 144);
        assert_eq!(pick_preset(&ps, None, 72.0).unwrap().hz, 90);
        assert_eq!(pick_preset(&ps, Some(&ps[1]), 144.0).unwrap().hz, 90);
    }
}
