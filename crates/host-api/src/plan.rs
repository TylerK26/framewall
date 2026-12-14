//! Where every screen of a wall goes. Platform neutral: desktops describe
//! their screens as [`Screen`]s and apply the positions.
//!
//! The wall is side by side: the physical screens in it keep their
//! arrangement (as one block), and the virtual monitors are split left and
//! right of that block, vertically centred (the same rule as
//! [`framewall_proto::wall::layout`], which describes the result to the
//! headset). Screens left out stay put, and the wall is placed to their
//! right.

use framewall_proto::wall::Rect;

#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    /// What the desktop calls it (KWin output name, \\.\DISPLAYn, ...).
    pub name: String,
    pub x: i32,
    pub y: i32,
    /// Logical size (mode size / scale, rotated).
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub physical: bool,
    pub primary: bool,
    /// A friendlier name to show, if any.
    pub label: String,
    /// One of framewall's own virtual monitors.
    pub ours: bool,
}

impl Screen {
    pub fn new(name: &str, x: i32, y: i32, width: i32, height: i32) -> Screen {
        Screen {
            name: name.into(),
            x,
            y,
            width,
            height,
            scale: 1.0,
            physical: true,
            primary: false,
            label: String::new(),
            ours: false,
        }
    }
    pub fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }
    pub fn display_name(&self) -> &str {
        if self.label.is_empty() { &self.name } else { &self.label }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Wall size (= stream size before foveation).
    pub wall: (i32, i32),
    /// Size of the physical screens' block.
    pub block: (i32, i32),
    /// The rectangle to capture, in desktop coordinates.
    pub region: Rect,
    /// Every screen of the wall: its new top-left.
    pub positions: Vec<(String, i32, i32)>,
    /// Original position of every physical screen.
    pub saved: Vec<(String, i32, i32)>,
    pub warnings: Vec<String>,
    /// The wall's screens, left to right.
    pub wall_names: Vec<String>,
    /// The physical screens in the wall with their rectangles in the wall.
    pub in_wall: Vec<(String, Rect)>,
}

impl Plan {
    pub fn position(&self, name: &str) -> Option<(i32, i32)> {
        self.positions.iter().find(|(n, _, _)| n == name).map(|(_, x, y)| (*x, *y))
    }

    /// The same plan moved by (dx, dy): for desktops that pin a screen at a
    /// position (Windows keeps the primary screen at 0,0).
    pub fn shifted(&self, dx: i32, dy: i32) -> Plan {
        let mut p = self.clone();
        for (_, x, y) in &mut p.positions {
            *x += dx;
            *y += dy;
        }
        p.region.x += dx;
        p.region.y += dy;
        p
    }
}

/// The physical screens `spec` selects: "all" | "primary" | "none" | "NAME ...".
pub fn select_physical<'a>(screens: &'a [Screen], spec: &str) -> (Vec<&'a Screen>, Vec<String>) {
    let mut warnings = Vec::new();
    let phys: Vec<&Screen> = screens.iter().filter(|s| s.physical).collect();
    let words: Vec<&str> = spec.split_whitespace().collect();
    match words.as_slice() {
        [] | ["all"] => return (phys, warnings),
        ["primary"] | ["auto"] => {
            let p = phys.iter().find(|s| s.primary).or(phys.first()).copied();
            return (p.into_iter().collect(), warnings);
        }
        ["none"] => return (Vec::new(), warnings),
        _ => {}
    }
    let mut names: Vec<&str> = screens.iter().map(|s| s.name.as_str()).collect();
    names.sort();
    for w in &words {
        if !names.contains(w) {
            warnings.push(format!("screen {w} not found (screens: {})", names.join(" ")));
        }
    }
    (screens.iter().filter(|s| words.contains(&s.name.as_str())).collect(), warnings)
}

/// Plans a wall of `virtual_names.len()` WIDTH x HEIGHT virtual monitors
/// around the physical screens `physical` selects. `screens` is the
/// arrangement before the virtual monitors were added (framewall's own
/// ones in it are ignored; other virtual screens count as screens left out
/// of the wall).
pub fn plan(screens: &[Screen], virtual_names: &[String], width: i32, height: i32, physical: &str) -> Plan {
    let screens: Vec<Screen> =
        screens.iter().filter(|s| !s.ours && !virtual_names.contains(&s.name)).cloned().collect();
    let (inc, mut warnings) = select_physical(&screens, physical);
    let inc: Vec<Screen> = inc.into_iter().cloned().collect();
    let excluded: Vec<&Screen> = screens.iter().filter(|s| !inc.iter().any(|i| i.name == s.name)).collect();

    for s in &inc {
        if (s.scale - 1.0).abs() > 1e-3 {
            warnings.push(format!(
                "{} uses {}% scaling; the wall assumes 100%",
                s.display_name(),
                (s.scale * 100.0).round()
            ));
        }
    }
    let (bx0, by0, bw, bh) = if inc.is_empty() {
        (0, 0, 0, 0)
    } else {
        let x0 = inc.iter().map(|s| s.x).min().unwrap();
        let y0 = inc.iter().map(|s| s.y).min().unwrap();
        (x0, y0, inc.iter().map(|s| s.right()).max().unwrap() - x0, inc.iter().map(|s| s.bottom()).max().unwrap() - y0)
    };

    let n = virtual_names.len();
    let left = n / 2;
    let h = (if n > 0 { height } else { 0 }).max(bh);
    let mut rel: Vec<(String, i32, i32)> = Vec::new();
    let mut x = 0;
    for v in &virtual_names[..left] {
        rel.push((v.clone(), x, (h - height) / 2));
        x += width;
    }
    let bpos = (x, (h - bh) / 2);
    x += bw;
    for v in &virtual_names[left..] {
        rel.push((v.clone(), x, (h - height) / 2));
        x += width;
    }
    let w = x;

    let ox = excluded.iter().map(|s| s.right()).max().unwrap_or(0);
    let oy = 0;
    let mut positions = Vec::new();
    let mut saved = Vec::new();
    let mut in_wall = Vec::new();
    for s in &inc {
        let px = ox + bpos.0 + s.x - bx0;
        let py = oy + bpos.1 + s.y - by0;
        positions.push((s.name.clone(), px, py));
        saved.push((s.name.clone(), s.x, s.y));
        in_wall.push((s.name.clone(), Rect::new(px - ox, py - oy, s.width, s.height)));
    }
    for s in &excluded {
        // The desktop may nudge these too; put them back as well.
        saved.push((s.name.clone(), s.x, s.y));
    }
    for (v, rx, ry) in &rel {
        positions.push((v.clone(), ox + rx, oy + ry));
    }
    let mut phys_names: Vec<&Screen> = inc.iter().collect();
    phys_names.sort_by_key(|s| {
        let (_, px, py) = positions.iter().find(|(n, _, _)| *n == s.name).unwrap();
        (*px, *py)
    });
    let mut wall_names: Vec<String> = virtual_names[..left].to_vec();
    wall_names.extend(phys_names.iter().map(|s| s.name.clone()));
    wall_names.extend(virtual_names[left..].iter().cloned());
    Plan {
        wall: (w, h),
        block: (bw, bh),
        region: Rect::new(ox, oy, w, h),
        positions,
        saved,
        warnings,
        wall_names,
        in_wall,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn virt(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("virtual{i}")).collect()
    }

    #[test]
    fn one_screen_two_virtual() {
        let screens = [Screen { primary: true, ..Screen::new("eDP-1", 0, 0, 2560, 1600) }];
        let p = plan(&screens, &virt(2), 1920, 1080, "all");
        assert_eq!(p.wall, (1920 * 2 + 2560, 1600));
        assert_eq!(p.block, (2560, 1600));
        assert_eq!(p.region, Rect::new(0, 0, 6400, 1600));
        assert_eq!(p.position("virtual1"), Some((0, 260)));
        assert_eq!(p.position("eDP-1"), Some((1920, 0)));
        assert_eq!(p.position("virtual2"), Some((4480, 260)));
        assert_eq!(p.wall_names, ["virtual1", "eDP-1", "virtual2"]);
        assert_eq!(p.saved, vec![("eDP-1".to_string(), 0, 0)]);
        // The headset's description of it agrees.
        let preset = Preset { count: 2, width: 1920, height: 1080, hz: 60 };
        let (w, h, panels) = framewall_proto::wall::layout(&preset, (2560, 1600));
        assert_eq!((w as i32, h as i32), p.wall);
        assert_eq!(panels[1].rect, Rect::new(1920, 0, 2560, 1600));
    }

    use framewall_proto::wall::Preset;

    #[test]
    fn excluded_screen_stays_left() {
        let screens = [Screen::new("DP-1", 0, 0, 1920, 1080), Screen::new("DP-2", 1920, 0, 1920, 1080)];
        let p = plan(&screens, &virt(1), 1280, 720, "DP-2");
        assert_eq!(p.region.x, 1920);
        assert_eq!(p.position("DP-2"), Some((1920, 0)));
        assert_eq!(p.position("virtual1"), Some((1920 + 1920, 180)));
        assert_eq!(p.saved.len(), 2);
    }

    #[test]
    fn unknown_screen_warns() {
        let screens = [Screen::new("DP-1", 0, 0, 1920, 1080)];
        let p = plan(&screens, &virt(2), 1280, 720, "HDMI-9");
        assert_eq!(p.warnings.len(), 1);
        assert_eq!(p.block, (0, 0));
        assert_eq!(p.wall, (2560, 720));
    }

    #[test]
    fn shifted_keeps_primary() {
        let screens = [Screen { primary: true, ..Screen::new("A", 0, 0, 1920, 1080) }];
        let p = plan(&screens, &virt(2), 1920, 1080, "all");
        let (x, y) = p.position("A").unwrap();
        let s = p.shifted(-x, -y);
        assert_eq!(s.position("A"), Some((0, 0)));
        assert_eq!(s.region.x, -1920);
    }
}
