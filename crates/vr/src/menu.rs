//! The in-headset menu, opened and closed with both grips: a small panel in
//! front of you, used with the lasers (trigger or bumper picks).
//!
//!   Passthrough on/off · Recenter panels · Panels face you on/off ·
//!   Keyboard show/hide · Panels smaller / bigger · Edit panels ·
//!   Foveated streaming on/off (from the next start) · Quit framewall (pull
//!   twice) · Close · stream info
//!
//! "Edit panels" switches it to the editing page (see edit.rs), which stays
//! open while you edit: Gap -/+ · All panels -/+ · Reset sizes · Done.
//!
//! The hosts page is the computer picker: it opens at start (unless the
//! settings name a host) and from "Switch computer", and lists the
//! framewall hosts answering on the network.

use crate::canvas::{self, grey, rgb8, Canvas};
use crate::math::{Pose, Quad, Quat, V3};

pub const W: i32 = 640;
pub const H: i32 = 980; // the main and hosts pages; the edit page uses the top part
const EDIT_H: i32 = 480;
const WIDTH_M: f32 = 0.44;
const DISTANCE: f32 = 0.65; // m in front of the head
const DROP: f32 = 0.12; // m below eye level
const EDIT_DROP: f32 = 0.3; // the edit page sits lower, out of the way
const QUIT_ARM_MS: u64 = 3000; // the second pull must come within this
/// The hosts page: rows for this many hosts, under the note.
pub const MAX_HOSTS: usize = 6;
const HOSTS_Y0: i32 = 190;
const HOST_ROW_H: i32 = 84;
const HOST_STEP: i32 = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    TogglePassthrough,
    Recenter,
    ToggleFaceHead,
    ToggleKeyboard,
    Smaller,
    Bigger,
    EditPanels,
    ToggleFoveated,
    Quit,
    Close,
    GapLess,
    GapMore,
    ResetSizes,
    Done,
    /// Back to the computer picker.
    SwitchHost,
    /// The picker's row `n`.
    Pick(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Main,
    Edit,
    Hosts,
}

/// A row of the computer picker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostRow {
    pub name: String,
    /// The second line: address, paired or not.
    pub detail: String,
    /// It can be picked (not: another protocol version).
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Button {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    action: Action,
}

/// What the rows show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuState {
    pub passthrough: bool,
    pub face_head: bool,
    pub keyboard: bool,
    pub size: f32,
    pub gap: f32,
    /// The setting, and this session's stream.
    pub foveated: bool,
    pub foveated_now: bool,
    pub info: Vec<String>,
    /// The picker: its rows, and the line above them (what's happening, or
    /// why the last connection failed, with `error`).
    pub hosts: Vec<HostRow>,
    pub hosts_note: String,
    pub hosts_error: bool,
}

pub struct Menu {
    open: bool,
    page: Page,
    pub dirty: bool,
    hovered: Option<usize>,
    quit_armed_ms: Option<u64>,
    pending: Option<Action>,
    state: MenuState,
    pub quad: Quad,
}

fn buttons(page: Page, hosts: usize) -> Vec<Button> {
    let (x0, w, h, step) = (24, W - 48, 64, 76);
    let row = |y: i32, action| Button {
        x: x0,
        y,
        w,
        h,
        action,
    };
    let pair = |y: i32, less, more| {
        [
            Button {
                x: x0,
                y,
                w: 130,
                h,
                action: less,
            },
            Button {
                x: x0 + w - 130,
                y,
                w: 130,
                h,
                action: more,
            },
        ]
    };
    let mut v = Vec::new();
    let mut y = 84;
    match page {
        Page::Main => {
            for a in [
                Action::TogglePassthrough,
                Action::Recenter,
                Action::ToggleFaceHead,
                Action::ToggleKeyboard,
            ] {
                v.push(row(y, a));
                y += step;
            }
            v.extend(pair(y, Action::Smaller, Action::Bigger));
            y += step;
            for a in [
                Action::EditPanels,
                Action::ToggleFoveated,
                Action::SwitchHost,
                Action::Quit,
                Action::Close,
            ] {
                v.push(row(y, a));
                y += step;
            }
        }
        Page::Edit => {
            y = 84 + 3 * 22 + 16; // under the hints
            v.extend(pair(y, Action::GapLess, Action::GapMore));
            y += step;
            v.extend(pair(y, Action::Smaller, Action::Bigger));
            y += step;
            for a in [Action::ResetSizes, Action::Done] {
                v.push(row(y, a));
                y += step;
            }
        }
        Page::Hosts => {
            for i in 0..hosts.min(MAX_HOSTS) {
                v.push(Button {
                    x: x0,
                    y: HOSTS_Y0 + i as i32 * HOST_STEP,
                    w,
                    h: HOST_ROW_H,
                    action: Action::Pick(i),
                });
            }
            v.push(row(H - 24 - h, Action::Quit));
        }
    }
    v
}

/// `s` cut to `max_w` pixels at `scale`, ending in "..." when cut.
fn clip(s: &str, scale: i32, max_w: i32) -> String {
    let max = (max_w / (8 * scale)).max(3) as usize;
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

impl Default for Menu {
    fn default() -> Self {
        Menu::new()
    }
}

impl Menu {
    pub fn new() -> Menu {
        Menu {
            open: false,
            page: Page::Main,
            dirty: true,
            hovered: None,
            quit_armed_ms: None,
            pending: None,
            state: MenuState {
                size: 1.0,
                ..Default::default()
            },
            quad: Quad::default(),
        }
    }

    pub fn page_height(&self) -> i32 {
        match self.page {
            Page::Main | Page::Hosts => H,
            Page::Edit => EDIT_H,
        }
    }

    pub fn page(&self) -> Page {
        self.page
    }

    fn buttons(&self) -> Vec<Button> {
        buttons(self.page, self.state.hosts.len())
    }

    /// Opens `page` in front of the head, turned to face it.
    pub fn open(&mut self, page: Page, head: &Pose) {
        self.page = page;
        let (drop, h) = match page {
            Page::Main | Page::Hosts => (DROP, H),
            Page::Edit => (EDIT_DROP, EDIT_H),
        };
        self.quad = Quad::in_front(head, DISTANCE, drop, WIDTH_M, WIDTH_M * h as f32 / W as f32);
        self.open = true;
        self.hovered = None;
        self.quit_armed_ms = None;
        self.pending = None;
        self.dirty = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn hit(&self, o: V3, d: V3) -> Option<(f32, f32, f32)> {
        if !self.open {
            return None;
        }
        self.quad.hit(o, d)
    }

    pub fn point(&self, u: f32, v: f32) -> V3 {
        self.quad.point(u, v)
    }

    pub fn orientation(&self) -> Quat {
        self.quad.pose.orientation
    }

    fn button_at(&self, u: f32, v: f32) -> Option<usize> {
        let (x, y) = (u * W as f32, v * self.page_height() as f32);
        self.buttons().iter().position(|b| {
            x >= b.x as f32 && x < (b.x + b.w) as f32 && y >= b.y as f32 && y < (b.y + b.h) as f32
        })
    }

    /// None: nothing hovered.
    pub fn hover(&mut self, at: Option<(f32, f32)>) {
        let b = at.and_then(|(u, v)| self.button_at(u, v));
        if b != self.hovered {
            self.hovered = b;
            self.dirty = true;
        }
    }

    /// A pick at (u, v); the action, if any, comes out of take_action().
    pub fn click(&mut self, u: f32, v: f32, now_ms: u64) {
        let Some(b) = self.button_at(u, v) else {
            return;
        };
        let a = self.buttons()[b].action;
        if let Action::Pick(i) = a {
            if !self.state.hosts.get(i).is_some_and(|h| h.enabled) {
                return;
            }
        }
        if a == Action::Quit && !self.quit_armed(now_ms) {
            self.quit_armed_ms = Some(now_ms); // first pull: ask again
            self.dirty = true;
            return;
        }
        self.quit_armed_ms = None;
        self.pending = Some(a);
        self.dirty = true;
    }

    fn quit_armed(&self, now_ms: u64) -> bool {
        self.quit_armed_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= QUIT_ARM_MS)
    }

    pub fn take_action(&mut self) -> Option<Action> {
        self.pending.take()
    }

    pub fn set_state(&mut self, s: MenuState) {
        if s != self.state {
            self.state = s;
            self.dirty = true;
        }
    }

    /// Call every frame: the quit button falls back to its first state.
    pub fn tick(&mut self, now_ms: u64) {
        if self.quit_armed_ms.is_some() && !self.quit_armed(now_ms) {
            self.quit_armed_ms = None;
            self.dirty = true;
        }
    }

    pub fn draw(&self, c: &mut Canvas, now_ms: u64) {
        let s = &self.state;
        let ph = self.page_height();
        c.clear(0);
        c.fill(0, 0, W, ph, rgb8(22, 24, 30));
        c.fill(0, 0, W, 4, rgb8(90, 140, 220)); // accent line
        let title = match self.page {
            Page::Main => "framewall",
            Page::Edit => "Edit panels",
            Page::Hosts => "Pick a computer",
        };
        c.text(title, 24, 28, 4, grey(235));
        if self.page == Page::Edit {
            let hints = [
                "Pull a corner: resize that panel",
                "Pull a panel: move the wall up/down",
                "Stick while pulling: nearer/further",
            ];
            for (i, h) in hints.iter().enumerate() {
                c.text(h, 28, 84 + i as i32 * 22, 2, grey(185));
            }
        }
        if self.page == Page::Hosts {
            // Up to 4 lines between the title and the first row.
            let colour = if s.hosts_error {
                rgb8(240, 160, 140)
            } else {
                grey(185)
            };
            let lines = canvas::wrap(&s.hosts_note, 2, W - 56);
            let n = lines.len();
            for (i, line) in lines.into_iter().take(4).enumerate() {
                let line = if i == 3 && n > 4 {
                    clip(&format!("{line} ..."), 2, W - 56)
                } else {
                    line
                };
                c.text(&line, 28, 84 + i as i32 * 22, 2, colour);
            }
        }
        let armed = self.quit_armed(now_ms);
        let bs = self.buttons();
        for (i, b) in bs.iter().enumerate() {
            if let Action::Pick(n) = b.action {
                let row = s.hosts.get(n).cloned().unwrap_or_default();
                let base: u8 = if Some(i) == self.hovered && row.enabled {
                    70
                } else {
                    44
                };
                c.fill(b.x, b.y, b.w, b.h, rgb8(base, base + 3, base + 10));
                let (name, detail) = if row.enabled {
                    (grey(240), grey(175))
                } else {
                    (grey(130), grey(120))
                };
                c.text(&clip(&row.name, 3, b.w - 40), b.x + 20, b.y + 14, 3, name);
                c.text(
                    &clip(&row.detail, 2, b.w - 40),
                    b.x + 20,
                    b.y + 52,
                    2,
                    detail,
                );
                continue;
            }
            let base: u8 = if Some(i) == self.hovered { 70 } else { 44 };
            let col = if b.action == Action::Quit {
                rgb8(base + if armed { 70 } else { 30 }, base - 10, base - 10)
            } else {
                rgb8(base, base + 3, base + 10)
            };
            c.fill(b.x, b.y, b.w, b.h, col);
            let ty = b.y + (b.h - 24) / 2;
            let on_off = |on: bool| if on { "ON" } else { "OFF" };
            let label = match b.action {
                Action::TogglePassthrough => format!("Passthrough: {}", on_off(s.passthrough)),
                Action::Recenter => "Recenter panels".into(),
                Action::ToggleFaceHead => format!("Panels face you: {}", on_off(s.face_head)),
                Action::ToggleKeyboard => if s.keyboard {
                    "Hide keyboard"
                } else {
                    "Show keyboard"
                }
                .into(),
                Action::Smaller | Action::GapLess => "-".into(),
                Action::Bigger | Action::GapMore => "+".into(),
                Action::EditPanels => "Edit panels".into(),
                Action::ToggleFoveated if s.foveated == s.foveated_now => {
                    format!("Foveated: {}", on_off(s.foveated))
                }
                Action::ToggleFoveated => format!("Foveated: {} next start", on_off(s.foveated)),
                Action::Quit => if armed {
                    "Pull again to quit"
                } else {
                    "Quit framewall"
                }
                .into(),
                Action::Close => "Close menu".into(),
                Action::ResetSizes => "Reset sizes".into(),
                Action::Done => "Done".into(),
                Action::SwitchHost => "Switch computer".into(),
                Action::Pick(_) => String::new(),
            };
            c.text_centred(&label, b.x, b.w, ty, 3, grey(235));
            // The value between - and +.
            let value = match b.action {
                Action::Smaller => Some(format!("Panels {}%", (s.size * 100.0).round() as i32)),
                Action::GapLess => Some(format!("Gap {} cm", (s.gap * 100.0).round() as i32)),
                _ => None,
            };
            if let Some(v) = value {
                c.text_centred(&v, b.x + b.w, W - 48 - 2 * b.w, ty, 3, grey(200));
            }
        }
        if self.page == Page::Main {
            let last = bs.last().unwrap();
            let mut y = last.y + last.h + 22;
            for line in s.info.iter().flat_map(|l| canvas::wrap(l, 2, W - 56)) {
                c.text(&line, 28, y, 2, grey(165));
                y += 22;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn centre(page: Page, a: Action) -> (f32, f32) {
        let b = buttons(page, MAX_HOSTS)
            .into_iter()
            .find(|b| b.action == a)
            .unwrap();
        let h = if page == Page::Edit { EDIT_H } else { H };
        (
            (b.x + b.w / 2) as f32 / W as f32,
            (b.y + b.h / 2) as f32 / h as f32,
        )
    }

    #[test]
    fn buttons_fit_and_hit() {
        for (page, h) in [(Page::Main, H), (Page::Edit, EDIT_H), (Page::Hosts, H)] {
            let mut m = Menu::new();
            m.set_state(MenuState {
                hosts: vec![host("pc", true); MAX_HOSTS],
                ..Default::default()
            });
            m.open(page, &Pose::default());
            for b in buttons(page, MAX_HOSTS) {
                assert!(b.y + b.h <= h - 10, "{:?} below the page", b.action);
                let (u, v) = centre(page, b.action);
                m.click(u, v, 0);
                m.click(u, v, 100); // Quit needs a second pull
                assert_eq!(m.take_action(), Some(b.action));
            }
            // Between buttons: nothing.
            m.click(0.01, 0.5, 0);
            assert_eq!(m.take_action(), None);
        }
        // The main page's info lines fit under the last row.
        let last = buttons(Page::Main, 0).last().copied().unwrap();
        assert!(last.y + last.h + 22 + 5 * 22 <= H);
        // The hosts page: rows under the note, above Quit.
        let hb = buttons(Page::Hosts, MAX_HOSTS);
        assert!(hb[0].y >= 84 + 4 * 22);
        assert!(hb[MAX_HOSTS - 1].y + hb[MAX_HOSTS - 1].h < hb[MAX_HOSTS].y);
    }

    fn host(name: &str, enabled: bool) -> HostRow {
        HostRow {
            name: name.into(),
            detail: "10.0.0.2, paired".into(),
            enabled,
        }
    }

    #[test]
    fn picker_rows_follow_the_hosts() {
        let mut m = Menu::new();
        m.set_state(MenuState {
            hosts: vec![host("desk wall", true), host("old pc", false)],
            hosts_note: "2 computers".into(),
            ..Default::default()
        });
        m.open(Page::Hosts, &Pose::default());
        // Two rows and Quit.
        assert_eq!(m.buttons().len(), 3);
        let (u, v) = centre(Page::Hosts, Action::Pick(0));
        m.click(u, v, 0);
        assert_eq!(m.take_action(), Some(Action::Pick(0)));
        // Another protocol version: can't be picked.
        let (u, v) = centre(Page::Hosts, Action::Pick(1));
        m.click(u, v, 0);
        assert_eq!(m.take_action(), None);
        // A row that isn't there.
        let (u, v) = centre(Page::Hosts, Action::Pick(4));
        m.click(u, v, 0);
        assert_eq!(m.take_action(), None);
        let mut c = Canvas::new(W, H);
        m.draw(&mut c, 0);
        assert_eq!(clip("a long computer name", 1, 80), "a long ...");
        assert_eq!(clip("short", 1, 80), "short");
    }

    #[test]
    fn quit_needs_two_pulls_in_time() {
        let mut m = Menu::new();
        m.open(Page::Main, &Pose::default());
        let (u, v) = centre(Page::Main, Action::Quit);
        m.click(u, v, 1000);
        assert_eq!(m.take_action(), None);
        m.click(u, v, 5000); // too late: armed again
        assert_eq!(m.take_action(), None);
        m.click(u, v, 6000);
        assert_eq!(m.take_action(), Some(Action::Quit));
    }

    #[test]
    fn hit_through_the_quad() {
        let mut m = Menu::new();
        let head = Pose::default();
        m.open(Page::Edit, &head);
        let (u, v) = centre(Page::Edit, Action::Done);
        let p = m.point(u, v);
        let (hu, hv, _) = m
            .hit(head.position, (p - head.position).normalize())
            .unwrap();
        m.click(hu, hv, 0);
        assert_eq!(m.take_action(), Some(Action::Done));
        let mut c = Canvas::new(W, H);
        m.draw(&mut c, 0);
    }
}
