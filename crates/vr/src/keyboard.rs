//! The on-screen keyboard: a US keyboard floating low in front of you, typed
//! on with the lasers, its keys sent to the PC as real key presses (evdev
//! codes; the host maps them to its own keys).
//!
//!   - Shown/hidden from the menu (both grips), with the B or Y button while
//!     the laser is on, or with its own Hide key.
//!   - While it's shown, both controllers get a ray; a trigger (or bumper)
//!     pull on a key presses it, and the key is held until the trigger is let
//!     go (the PC repeats it). Two hands can type at once.
//!   - Shift, Ctrl, Alt and Meta are sticky: tap once for the next key only,
//!     twice quickly to lock (held down until tapped again), e.g. for Alt+Tab.
//!   - The laser controller keeps driving the mouse whenever it points at the
//!     panels instead of the keyboard.
//!   - The bar under the keys moves it: pull on the bar and the keyboard
//!     follows that controller's ray, turned to face you; its stick pushes the
//!     keyboard away (forward) or pulls it closer (back). Shown again, it comes
//!     back where you left it, unless that's far off to the side of where
//!     you're looking (then it opens low in front of you again).

use framewall_proto::input::key;

use crate::canvas::{grey, rgb8, Canvas};
use crate::fwlog;
use crate::math::{v3, wrap_angle, Pose, Quad, Quat, V3};

const UNIT: i32 = 64; // pixels: one key
const GAP: i32 = 6; // between keys
const MARGIN: i32 = 16; // around them
const COLS: i32 = 15;
const ROWS: i32 = 6;
const KEYS_H: i32 = ROWS * UNIT + 2 * MARGIN; // the keys' panel
const BAR_AREA: i32 = 44; // the move bar, below the keys on a clear strip
const BAR_W: i32 = 320;
const BAR_H: i32 = 16;
pub const W: i32 = COLS * UNIT + 2 * MARGIN;
pub const H: i32 = KEYS_H + BAR_AREA;
const BAR_X: i32 = (W - BAR_W) / 2;
const BAR_Y: i32 = KEYS_H + (BAR_AREA - BAR_H) / 2;
const WIDTH_M: f32 = 0.56;
const DISTANCE: f32 = 0.6; // m in front of the head
const DROP: f32 = 0.3; // m below eye level
const TILT: f32 = 0.52; // rad (30°): the top edge leans away, like a desk keyboard
const LOCK_TAP_MS: u64 = 400; // a second modifier tap within this locks it
const PUSH_SPEED: f32 = 1.2; // m/s along the ray, stick fully pushed
const MIN_DIST: f32 = 0.2;
const MAX_DIST: f32 = 3.0;
const REOPEN_ANGLE: f32 = 1.2; // rad (~70°): further off than this, it opens in front again

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Key,
    Modifier(usize),
    Caps,
    Hide,
}

#[derive(Clone, Debug)]
struct Key {
    label: String,
    shifted: String, // empty = same as label
    code: u16,
    kind: Kind,
    letter: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Mod {
    code: u16,
    state: u8, // 0 off, 1 the next key only, 2 locked
    tapped_ms: u64,
    sent: bool, // its key is down on the PC
}

const SHIFT: usize = 0;

pub struct Keyboard {
    open: bool,
    pub dirty: bool,
    keys: Vec<Key>,
    mods: [Mod; 4], // shift, ctrl, alt, meta
    caps: bool,     // as far as we know (only for the labels)
    hovered: [Option<usize>; 2],
    pressed: [Option<usize>; 2], // key held by each controller
    bar_hot: [bool; 2],
    move_hand: Option<usize>,
    move_u: f32,
    move_v: f32,
    move_dist: f32,
    moved: bool, // placed by hand: reopen there
    pub quad: Quad,
    /// Key events for the PC, in order: (evdev code, down).
    events: Vec<(u16, bool)>,
}

fn letter_code(c: char) -> u16 {
    let row1 = "qwertyuiop";
    let row2 = "asdfghjkl";
    let row3 = "zxcvbnm";
    if let Some(i) = row1.find(c) {
        key::Q + i as u16
    } else if let Some(i) = row2.find(c) {
        key::A + i as u16
    } else if let Some(i) = row3.find(c) {
        key::Z + i as u16
    } else {
        0
    }
}

impl Default for Keyboard {
    fn default() -> Self {
        Keyboard::new()
    }
}

impl Keyboard {
    pub fn new() -> Keyboard {
        let mut kb = Keyboard {
            open: false,
            dirty: true,
            keys: Vec::new(),
            mods: [
                Mod {
                    code: key::LEFTSHIFT,
                    ..Default::default()
                },
                Mod {
                    code: key::LEFTCTRL,
                    ..Default::default()
                },
                Mod {
                    code: key::LEFTALT,
                    ..Default::default()
                },
                Mod {
                    code: key::LEFTMETA,
                    ..Default::default()
                },
            ],
            caps: false,
            hovered: [None; 2],
            pressed: [None; 2],
            bar_hot: [false; 2],
            move_hand: None,
            move_u: 0.0,
            move_v: 0.0,
            move_dist: 0.0,
            moved: false,
            quad: Quad {
                width: WIDTH_M,
                height: WIDTH_M * H as f32 / W as f32,
                ..Default::default()
            },
            events: Vec::new(),
        };
        kb.build();
        kb
    }

    /// Row widths in quarter units (each should be 60).
    fn build(&mut self) {
        // (label, shifted, code, quarter units, kind)
        type K = (&'static str, &'static str, u16, i32, Kind);
        let k = |l: &'static str, s: &'static str, c: u16, q: i32| -> K { (l, s, c, q, Kind::Key) };
        let letters = |s: &'static str| -> Vec<K> {
            s.char_indices()
                .map(|(i, _)| {
                    (
                        &s[i..i + 1],
                        "",
                        letter_code(s[i..].chars().next().unwrap()),
                        4,
                        Kind::Key,
                    )
                })
                .collect()
        };
        let mut rows: Vec<Vec<K>> = vec![Vec::new(); ROWS as usize];
        rows[0].push(k("Esc", "", key::ESC, 6));
        const F: [&str; 12] = [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        ];
        for (i, f) in F.iter().enumerate() {
            rows[0].push(k(f, "", key::f(i as u16 + 1), 4));
        }
        rows[0].push(k("Del", "", key::DELETE, 6));
        rows[1].push(k("`", "~", key::GRAVE, 4));
        const SHIFTED_DIGITS: [&str; 10] = [")", "!", "@", "#", "$", "%", "^", "&", "*", "("];
        const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        for d in [1u16, 2, 3, 4, 5, 6, 7, 8, 9, 0] {
            rows[1].push(k(
                DIGITS[d as usize],
                SHIFTED_DIGITS[d as usize],
                key::digit(d),
                4,
            ));
        }
        rows[1].extend([
            k("-", "_", key::MINUS, 4),
            k("=", "+", key::EQUAL, 4),
            k("Bksp", "", key::BACKSPACE, 8),
        ]);
        rows[2].push(k("Tab", "", key::TAB, 6));
        rows[2].extend(letters("qwertyuiop"));
        rows[2].extend([
            k("[", "{", key::LEFTBRACE, 4),
            k("]", "}", key::RIGHTBRACE, 4),
            k("\\", "|", key::BACKSLASH, 6),
        ]);
        rows[3].push(("Caps", "", key::CAPSLOCK, 7, Kind::Caps));
        rows[3].extend(letters("asdfghjkl"));
        rows[3].extend([
            k(";", ":", key::SEMICOLON, 4),
            k("'", "\"", key::APOSTROPHE, 4),
            k("Enter", "", key::ENTER, 9),
        ]);
        rows[4].push(("Shift", "", 0, 9, Kind::Modifier(SHIFT)));
        rows[4].extend(letters("zxcvbnm"));
        rows[4].extend([
            k(",", "<", key::COMMA, 4),
            k(".", ">", key::DOT, 4),
            k("/", "?", key::SLASH, 4),
            ("Shift", "", 0, 7, Kind::Modifier(SHIFT)),
            k("^", "", key::UP, 4),
        ]);
        rows[5] = vec![
            ("Ctrl", "", 0, 6, Kind::Modifier(1)),
            ("Meta", "", 0, 5, Kind::Modifier(3)),
            ("Alt", "", 0, 5, Kind::Modifier(2)),
            k("", "", key::SPACE, 24),
            ("Hide", "", 0, 8, Kind::Hide),
            k("<", "", key::LEFT, 4),
            k("v", "", key::DOWN, 4),
            k(">", "", key::RIGHT, 4),
        ];
        self.keys.clear();
        for (r, row) in rows.iter().enumerate() {
            let mut q = 0;
            for &(label, shifted, code, quarters, kind) in row {
                let letter = label.len() == 1 && label.as_bytes()[0].is_ascii_lowercase();
                self.keys.push(Key {
                    label: label.to_string(),
                    shifted: if letter {
                        label.to_uppercase()
                    } else {
                        shifted.to_string()
                    },
                    code,
                    kind,
                    letter,
                    x: MARGIN + q * UNIT / 4 + GAP / 2,
                    y: MARGIN + r as i32 * UNIT + GAP / 2,
                    w: quarters * UNIT / 4 - GAP,
                    h: UNIT - GAP,
                });
                q += quarters;
            }
            if q != COLS * 4 {
                fwlog!("keyboard: row {r} is {q} quarter units wide");
            }
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Shows it low in front of `head`, facing it, tilted back (or where it
    /// was left, if that's still roughly where you're looking).
    pub fn open(&mut self, head: &Pose) {
        let yaw = head.orientation.heading();
        let mut keep = false;
        if self.moved {
            let c = self.quad.pose.position;
            let h = head.position;
            let d = wrap_angle((-(c.x - h.x)).atan2(-(c.z - h.z)) - yaw);
            keep = d.abs() < REOPEN_ANGLE;
        }
        if !keep {
            self.moved = false;
            self.orient(yaw, TILT);
            // The keys' centre low in front of you (the quad's centre is a bit
            // lower: the bar's strip hangs under the keys).
            let flat = v3(-yaw.sin(), 0.0, -yaw.cos());
            let down = self.quad.pose.orientation.rotate(v3(
                0.0,
                -0.5 * BAR_AREA as f32 * WIDTH_M / W as f32,
                0.0,
            ));
            self.quad.pose.position = v3(
                head.position.x + flat.x * DISTANCE + down.x,
                head.position.y - DROP + down.y,
                head.position.z + flat.z * DISTANCE + down.z,
            );
        }
        self.open = true;
        self.move_hand = None;
        self.bar_hot = [false; 2];
        self.hovered = [None; 2];
        self.dirty = true;
        fwlog!("keyboard: shown");
    }

    pub fn close(&mut self) {
        if !self.open {
            return;
        }
        self.release_all();
        self.move_hand = None;
        self.open = false;
        fwlog!("keyboard: hidden");
    }

    pub fn toggle(&mut self, head: Option<&Pose>) {
        if self.open {
            self.close();
        } else if let Some(h) = head {
            self.open(h);
        }
    }

    /// Faces the quad along `yaw` (about y), tilted back by `tilt`.
    fn orient(&mut self, yaw: f32, tilt: f32) {
        let pitch = Quat {
            x: (-tilt / 2.0).sin(),
            y: 0.0,
            z: 0.0,
            w: (-tilt / 2.0).cos(),
        };
        self.quad.pose.orientation = Quat::yaw(yaw).mul(pitch);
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

    pub fn on_bar(&self, u: f32, v: f32) -> bool {
        // A generous target: the bar plus some room around it, on the clear strip.
        let (x, y) = (u * W as f32, v * H as f32);
        y >= KEYS_H as f32 && x >= (BAR_X - 40) as f32 && x < (BAR_X + BAR_W + 40) as f32
    }

    pub fn begin_move(&mut self, hand: usize, u: f32, v: f32, dist: f32) {
        self.release(hand);
        self.move_hand = Some(hand);
        self.move_u = u;
        self.move_v = v;
        self.move_dist = dist;
        self.dirty = true;
    }

    /// Each frame while the pull lasts: the bar's grabbed spot stays on the
    /// ray, `push` (-1..1) moves it along the ray, the keyboard faces `head`.
    pub fn move_to(&mut self, o: V3, d: V3, head: V3, push: f32, dt: f32) {
        if self.move_hand.is_none() {
            return;
        }
        self.move_dist = (self.move_dist + push * PUSH_SPEED * dt).clamp(MIN_DIST, MAX_DIST);
        let p = o + d * self.move_dist;
        let (dx, dz) = (p.x - head.x, p.z - head.z);
        let flat = (dx * dx + dz * dz).sqrt().max(0.05);
        self.orient(
            (-dx).atan2(-dz),
            (head.y - p.y).atan2(flat).clamp(-1.2, 1.2),
        );
        // The grabbed spot stays under the ray.
        let q = self.quad.pose.orientation;
        let lx = (self.move_u - 0.5) * self.quad.width;
        let ly = (0.5 - self.move_v) * self.quad.height;
        self.quad.pose.position = p - q.rotate(v3(lx, ly, 0.0));
        self.moved = true;
    }

    pub fn end_move(&mut self) {
        if self.move_hand.take().is_some() {
            self.dirty = true;
        }
    }

    pub fn moving_hand(&self) -> Option<usize> {
        self.move_hand
    }

    pub fn grab_point(&self) -> V3 {
        self.point(self.move_u, self.move_v)
    }

    fn key_at(&self, u: f32, v: f32) -> Option<usize> {
        // Gaps count as the nearest key in the row, so a pull never falls through.
        let (x, y) = (u * W as f32, v * H as f32);
        let g = GAP / 2;
        self.keys.iter().position(|k| {
            x >= (k.x - g) as f32
                && x < (k.x + k.w + g) as f32
                && y >= (k.y - g) as f32
                && y < (k.y + k.h + g) as f32
        })
    }

    fn send(&mut self, code: u16, down: bool) {
        self.events.push((code, down));
    }

    /// Presses/releases modifier keys to match their state.
    fn sync_mods(&mut self) {
        for i in 0..self.mods.len() {
            let want = self.mods[i].state != 0;
            if want != self.mods[i].sent {
                self.mods[i].sent = want;
                let code = self.mods[i].code;
                self.send(code, want);
            }
        }
    }

    /// Per controller (0 = left, 1 = right); None: pointing elsewhere.
    pub fn hover(&mut self, hand: usize, at: Option<(f32, f32)>) {
        let k = at.and_then(|(u, v)| self.key_at(u, v));
        let bar = at.is_some_and(|(u, v)| self.on_bar(u, v));
        if k != self.hovered[hand] || bar != self.bar_hot[hand] {
            self.hovered[hand] = k;
            self.bar_hot[hand] = bar;
            self.dirty = true;
        }
    }

    /// A pull at (u, v): true if it landed on a key (for a haptic tick).
    pub fn press(&mut self, hand: usize, u: f32, v: f32, now_ms: u64) -> bool {
        if !self.open {
            return false;
        }
        let Some(i) = self.key_at(u, v) else {
            return false;
        };
        self.release(hand);
        self.dirty = true;
        match self.keys[i].kind {
            Kind::Hide => self.close(),
            Kind::Modifier(m) => {
                // off -> next key only -> (a quick second tap) locked -> off
                let md = &mut self.mods[m];
                md.state = match md.state {
                    0 => 1,
                    1 if now_ms.saturating_sub(md.tapped_ms) < LOCK_TAP_MS => 2,
                    _ => 0,
                };
                md.tapped_ms = now_ms;
                self.sync_mods();
            }
            Kind::Caps | Kind::Key => {
                if self.keys[i].kind == Kind::Caps {
                    self.caps = !self.caps;
                }
                let code = self.keys[i].code;
                self.send(code, true);
                self.pressed[hand] = Some(i);
            }
        }
        true
    }

    /// The pull ended (or the ray left the keyboard): lets its key go.
    pub fn release(&mut self, hand: usize) {
        let Some(i) = self.pressed[hand].take() else {
            return;
        };
        self.dirty = true;
        let code = self.keys[i].code;
        self.send(code, false);
        // A typed key uses up the one-shot modifiers, once no key is held.
        if self.keys[i].kind != Kind::Key || self.pressed.iter().any(|p| p.is_some()) {
            return;
        }
        for m in &mut self.mods {
            if m.state == 1 {
                m.state = 0;
            }
        }
        self.sync_mods();
    }

    /// Lets every key go, the sticky modifiers included.
    pub fn release_all(&mut self) {
        for h in 0..2 {
            if let Some(i) = self.pressed[h].take() {
                let code = self.keys[i].code;
                self.send(code, false);
            }
        }
        for m in &mut self.mods {
            m.state = 0;
        }
        self.sync_mods();
        self.dirty = true;
    }

    /// Key events since the last call.
    pub fn take_events(&mut self) -> Vec<(u16, bool)> {
        std::mem::take(&mut self.events)
    }

    pub fn draw(&self, c: &mut Canvas) {
        c.clear(0); // the bar's strip is clear (premultiplied: all zero)
        c.fill(0, 0, W, KEYS_H, rgb8(18, 20, 26));
        c.fill(0, 0, W, 3, rgb8(90, 140, 220)); // accent line, like the menu's
        let shift = self.mods[SHIFT].state != 0;
        for (i, k) in self.keys.iter().enumerate() {
            let hot = self.hovered.contains(&Some(i));
            let down = self.pressed.contains(&Some(i));
            let mod_state = match k.kind {
                Kind::Modifier(m) => self.mods[m].state,
                _ => 0,
            };
            let (mut r, mut g, mut b) = if k.kind == Kind::Hide {
                (58u8, 46u8, 48u8)
            } else {
                (44, 47, 54)
            };
            if hot {
                (r, g, b) = (r + 26, g + 26, b + 26);
            }
            if down || mod_state == 2 || (k.kind == Kind::Caps && self.caps) {
                (r, g, b) = (90, 140, 220);
            } else if mod_state == 1 {
                (r, g, b) = (60, 92, 150);
            }
            c.fill(k.x, k.y, k.w, k.h, rgb8(r, g, b));
            if mod_state == 2 {
                c.fill(k.x + 8, k.y + k.h - 7, k.w - 16, 3, rgb8(235, 240, 255));
                // locked: underlined
            }
            let mut s = k.label.as_str();
            if !k.shifted.is_empty() && (if k.letter { shift != self.caps } else { shift }) {
                s = &k.shifted;
            }
            // Characters at 3x the 8x8 font, words at 2x (1x if they don't fit).
            let len = s.chars().count() as i32;
            let scale = if len == 1 {
                3
            } else if len * 16 <= k.w - 8 {
                2
            } else {
                1
            };
            c.text(
                s,
                k.x + (k.w - len * 8 * scale) / 2,
                k.y + (k.h - 8 * scale) / 2,
                scale,
                grey(235),
            );
        }
        // The move bar: brighter when pointed at, blue while moving.
        let hot = self.bar_hot[0] || self.bar_hot[1];
        let v: u8 = if hot { 215 } else { 135 };
        let col = if self.move_hand.is_some() {
            rgb8(90, 140, 220)
        } else {
            rgb8(v, v + 4, v.saturating_add(12))
        };
        c.fill(BAR_X, BAR_Y, BAR_W, BAR_H, col);
        c.fill(BAR_X - 3, BAR_Y + 3, 3, BAR_H - 6, col); // rounded-ish ends
        c.fill(BAR_X + BAR_W, BAR_Y + 3, 3, BAR_H - 6, col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn centre_of(kb: &Keyboard, label: &str) -> (f32, f32) {
        let k = kb.keys.iter().find(|k| k.label == label).unwrap();
        (
            (k.x + k.w / 2) as f32 / W as f32,
            (k.y + k.h / 2) as f32 / H as f32,
        )
    }

    fn opened() -> Keyboard {
        let mut kb = Keyboard::new();
        kb.open(&Pose::default());
        kb
    }

    #[test]
    fn rows_are_full_width() {
        let kb = Keyboard::new();
        assert_eq!(kb.keys.len(), 14 + 14 + 14 + 13 + 13 + 8);
        // Every row ends at the same right edge (60 quarter units).
        for r in 0..ROWS {
            let y = MARGIN + r * UNIT + GAP / 2;
            let right = kb
                .keys
                .iter()
                .filter(|k| k.y == y)
                .map(|k| k.x + k.w + GAP / 2)
                .max()
                .unwrap();
            assert_eq!(right, MARGIN + COLS * UNIT, "row {r}");
        }
        assert_eq!(
            kb.keys.iter().find(|k| k.label == "q").unwrap().code,
            key::Q
        );
        assert_eq!(
            kb.keys.iter().find(|k| k.label == "m").unwrap().code,
            key::M
        );
        assert_eq!(
            kb.keys.iter().find(|k| k.label == "l").unwrap().code,
            key::L
        );
        assert_eq!(kb.keys.iter().find(|k| k.label == "0").unwrap().code, 11);
        assert_eq!(
            kb.keys.iter().find(|k| k.label == "F12").unwrap().code,
            key::F12
        );
    }

    #[test]
    fn plain_key_press_and_release() {
        let mut kb = opened();
        let (u, v) = centre_of(&kb, "a");
        assert!(kb.press(1, u, v, 0));
        kb.release(1);
        assert_eq!(kb.take_events(), vec![(key::A, true), (key::A, false)]);
    }

    #[test]
    fn sticky_shift_for_one_key() {
        let mut kb = opened();
        let (su, sv) = centre_of(&kb, "Shift");
        let (au, av) = centre_of(&kb, "a");
        kb.press(0, su, sv, 1000);
        kb.release(0);
        kb.press(0, au, av, 2000);
        kb.release(0);
        assert_eq!(
            kb.take_events(),
            vec![
                (key::LEFTSHIFT, true),
                (key::A, true),
                (key::A, false),
                (key::LEFTSHIFT, false)
            ]
        );
    }

    #[test]
    fn double_tap_locks_until_tapped_again() {
        let mut kb = opened();
        let (cu, cv) = centre_of(&kb, "Ctrl");
        let (au, av) = centre_of(&kb, "a");
        kb.press(0, cu, cv, 1000);
        kb.press(0, cu, cv, 1200); // within 400 ms: locked
        kb.press(1, au, av, 1300);
        kb.release(1);
        kb.press(1, au, av, 1400);
        kb.release(1);
        assert_eq!(
            kb.take_events(),
            vec![
                (key::LEFTCTRL, true),
                (key::A, true),
                (key::A, false),
                (key::A, true),
                (key::A, false)
            ]
        );
        kb.press(0, cu, cv, 3000); // off
        assert_eq!(kb.take_events(), vec![(key::LEFTCTRL, false)]);
        // A slow second tap turns it off instead of locking.
        kb.press(0, cu, cv, 5000);
        kb.press(0, cu, cv, 6000);
        assert_eq!(
            kb.take_events(),
            vec![(key::LEFTCTRL, true), (key::LEFTCTRL, false)]
        );
    }

    #[test]
    fn two_hands_and_release_all() {
        let mut kb = opened();
        let (su, sv) = centre_of(&kb, "Shift");
        let (au, av) = centre_of(&kb, "a");
        let (bu, bv) = centre_of(&kb, "b");
        kb.press(0, su, sv, 0);
        kb.press(0, au, av, 10);
        kb.press(1, bu, bv, 20);
        kb.release(0); // b still held: shift stays
        assert_eq!(
            kb.take_events(),
            vec![
                (key::LEFTSHIFT, true),
                (key::A, true),
                (key::B, true),
                (key::A, false)
            ]
        );
        kb.release_all();
        assert_eq!(
            kb.take_events(),
            vec![(key::B, false), (key::LEFTSHIFT, false)]
        );
    }

    #[test]
    fn hide_key_and_bar() {
        let mut kb = opened();
        assert!(kb.on_bar(0.5, (KEYS_H + 20) as f32 / H as f32));
        assert!(!kb.on_bar(0.5, 0.5));
        let (u, v) = centre_of(&kb, "Hide");
        assert!(kb.press(0, u, v, 0));
        assert!(!kb.is_open());
    }

    #[test]
    fn gaps_count_as_the_nearest_key() {
        let kb = Keyboard::new();
        let a = kb.keys.iter().position(|k| k.label == "a").unwrap();
        let k = &kb.keys[a];
        let u = (k.x + k.w + 1) as f32 / W as f32; // just right of "a"
        let v = (k.y + k.h / 2) as f32 / H as f32;
        assert_eq!(kb.key_at(u, v), Some(a));
    }

    #[test]
    fn reopens_where_it_was_left() {
        let mut kb = opened();
        kb.begin_move(0, 0.5, 0.9, 0.8);
        kb.move_to(
            v3(0.0, -0.2, 0.0),
            v3(0.2, -0.3, -1.0).normalize(),
            V3::default(),
            0.0,
            0.01,
        );
        kb.end_move();
        let at = kb.quad.pose.position;
        kb.close();
        kb.open(&Pose::default());
        assert_eq!(kb.quad.pose.position, at);
        // Looking the other way: back in front.
        kb.close();
        kb.open(&Pose {
            orientation: Quat::yaw(3.0),
            position: V3::default(),
        });
        assert_ne!(kb.quad.pose.position, at);
    }
}
