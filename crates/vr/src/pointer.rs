//! The laser pointer: what the controllers do, decided once per frame from
//! a plain snapshot (controls.rs), so it is testable without a headset.
//!
//!   - The laser starts off. A controller's grip toggles it: on that
//!     controller (moving it from the other one), or off if it's already
//!     there.
//!   - Both grips together open/close the menu (menu.rs); while it's open,
//!     both controllers point at it and nothing reaches the PC.
//!   - The laser controller's trigger (a light pull) or bumper is the left
//!     button, its stick click the right button; the stick scrolls.
//!   - With the laser off and the menu and keyboard closed, the controllers
//!     are one gamepad on the PC: sticks, triggers, bumpers, stick clicks,
//!     face buttons, d-pad, menu = Start, view = Back. The grips stay here.
//!   - The on-screen keyboard (keyboard.rs): while it's shown, both
//!     controllers point and type on it; the laser controller still drives
//!     the mouse when it points at the panels. B or Y shows/hides it while
//!     the laser is on (or it's shown). A pull on its bar moves it, and that
//!     controller's stick pushes it away / pulls it closer.
//!   - Editing the panels (edit.rs): the menu's edit page stays open; the
//!     lasers pull corners (resize) and panels (wall height; the stick sets
//!     the distance) instead of reaching the PC.
//!
//! Where the laser meets a panel becomes an absolute mouse position in the
//! wall, so the PC's cursor sits under the dot.

use framewall_proto::input::{pad, GamepadState, InputEvent, MouseButton};
use framewall_proto::wall::Rect;

use crate::controls::Controls;
use crate::edit::{find_corner, Change, CornerDrag, Drag, Editor, WallDrag};
use crate::fwlog;
use crate::keyboard::Keyboard;
use crate::layout::PanelPose;
use crate::math::{hit_panels, Pose, Quat, V3};
use crate::menu::Menu;

const CHORD_MS: u64 = 150; // both grips within this = the menu chord
pub const RAY_LENGTH: f32 = 3.0; // m, when it hits nothing
const STICK_DEADZONE: f32 = 0.2;
const TRIGGER_DOWN: f32 = 0.35; // a light pull clicks
const TRIGGER_UP: f32 = 0.2;
const NOTCHES_PER_SECOND: f64 = 14.0; // scroll speed at full deflection

/// The world this frame, for update().
pub struct Frame<'a> {
    pub controls: &'a Controls,
    pub now_ms: u64,
    /// Seconds since the last frame (capped).
    pub dt: f32,
    pub poses: &'a [PanelPose],
    pub cylinders: &'a [Pose],
    /// Each panel's rectangle in the wall.
    pub regions: &'a [Rect],
    pub radius: f32,
    /// For the editor: the wall's height and each panel's size setting now.
    pub height: f32,
    pub scales: &'a [f32],
}

/// What update() wants done.
#[derive(Debug, Default)]
pub struct Out {
    /// Both grips together: open or close the menu.
    pub chord: bool,
    /// Mouse events for the PC.
    pub events: Vec<InputEvent>,
    /// Controllers to tick.
    pub haptics: Vec<usize>,
}

/// What to draw for one controller this frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Visual {
    /// The ray: from, to.
    pub ray: Option<(V3, V3)>,
    /// The dot: where, facing.
    pub dot: Option<(V3, Quat)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Hand {
    grip: bool,
    left: bool,
    right: bool,
    kb_button: bool,
    /// A grip press waiting out the chord window.
    grip_down_ms: Option<u64>,
    trigger_down: bool,
}

#[derive(Default)]
pub struct Pointer {
    hands: [Hand; 2],
    pub visual: [Visual; 2],
    laser: Option<usize>,
    held: [bool; 2], // left, right button down on the PC
    last_xy: Option<(i32, i32)>,
    scroll_acc: [f64; 2],
    pad: GamepadState,
    gaze: Option<(i32, i32)>,
    gaze_eyes: Option<bool>,
    head: V3,
}

fn push_from_stick(y: f32) -> f32 {
    let m = y.abs();
    if m <= STICK_DEADZONE {
        return 0.0;
    }
    let k = (m - STICK_DEADZONE) / (1.0 - STICK_DEADZONE);
    y.signum() * k * k
}

/// A spot on a panel (u, v in 0..1) in wall pixels.
pub fn wall_pixel(r: &Rect, u: f32, v: f32) -> (i32, i32) {
    (
        r.x + ((u * r.w as f32) as i32).clamp(0, r.w - 1),
        r.y + ((v * r.h as f32) as i32).clamp(0, r.h - 1),
    )
}

impl Pointer {
    pub fn new() -> Pointer {
        Pointer::default()
    }

    /// The gamepad as of the last update(): neutral while the laser is on,
    /// the menu or keyboard is open, or the app isn't focused.
    pub fn pad(&self) -> GamepadState {
        self.pad
    }

    #[cfg(test)]
    pub fn laser(&self) -> Option<usize> {
        self.laser
    }

    /// Where you look on the wall (pixels): the eyes if tracked, else
    /// straight ahead of the head. None until you've looked at a panel.
    pub fn gaze(&self) -> Option<(i32, i32)> {
        self.gaze
    }

    pub fn gaze_from_eyes(&self) -> bool {
        self.gaze_eyes == Some(true)
    }

    /// Releases the PC's buttons we hold.
    fn release_buttons(&mut self, out: &mut Out) {
        for (k, b) in [MouseButton::Left, MouseButton::Right]
            .into_iter()
            .enumerate()
        {
            if self.held[k] {
                out.events.push(InputEvent::MouseButton {
                    button: b,
                    down: false,
                });
            }
        }
        self.held = [false; 2];
    }

    /// Releases everything (exit, focus lost).
    pub fn release_all(&mut self, kb: &mut Keyboard) -> Out {
        let mut out = Out::default();
        self.release_buttons(&mut out);
        kb.release_all();
        out
    }

    pub fn update(
        &mut self,
        f: &Frame,
        menu: &mut Menu,
        kb: &mut Keyboard,
        ed: &mut Editor,
    ) -> Out {
        let mut out = Out::default();
        self.visual = [Visual::default(); 2];
        self.pad = GamepadState::default();
        let c = f.controls;
        if let Some(h) = c.head {
            self.head = h.position;
        }
        if !c.focused {
            // The Steam menu or another app has the controllers.
            self.release_buttons(&mut out);
            kb.release_all();
            kb.end_move();
            ed.drag = None;
            for h in &mut self.hands {
                *h = Hand::default();
            }
            return out;
        }
        let now = f.now_ms;
        let mut left_now = [false; 2];
        let mut kb_button_now = [false; 2];
        let mut pad_buttons = 0u16;
        let mut rays: [Option<(V3, V3)>; 2] = [None; 2];
        for i in 0..2 {
            let hi = &c.hands[i];
            let h = &mut self.hands[i];
            // Trigger: analog, with hysteresis, so a light pull clicks.
            h.trigger_down = if h.trigger_down {
                hi.trigger > TRIGGER_UP
            } else {
                hi.trigger > TRIGGER_DOWN
            };
            left_now[i] = h.trigger_down || hi.bumper;
            for (on, bit) in [
                (hi.a, pad::A),
                (hi.b, pad::B),
                (hi.x, pad::X),
                (hi.y, pad::Y),
                (hi.up, pad::UP),
                (hi.down, pad::DOWN),
                (hi.left, pad::LEFT),
                (hi.right, pad::RIGHT),
                (hi.start, pad::START),
                (hi.back, pad::BACK),
            ] {
                if on {
                    pad_buttons |= bit;
                }
            }
            kb_button_now[i] = hi.b || hi.y;
            rays[i] = hi.aim.map(|p| (p.position, p.forward().normalize()));
        }
        let right_now = [c.hands[0].stick_click, c.hands[1].stick_click];
        let stick = [c.hands[0].stick, c.hands[1].stick];

        self.update_gaze(f);

        // Grips: both together (within CHORD_MS) = the menu; one alone, once
        // the window has passed, toggles the laser on that controller.
        let mut chord = false;
        for i in 0..2 {
            let g = c.hands[i].grip;
            if g && !self.hands[i].grip {
                let o = &mut self.hands[1 - i];
                if o.grip_down_ms
                    .is_some_and(|t| now.saturating_sub(t) < CHORD_MS)
                {
                    o.grip_down_ms = None; // neither press counts on its own
                    chord = true;
                } else {
                    self.hands[i].grip_down_ms = Some(now);
                }
            }
            self.hands[i].grip = g;
        }
        out.chord = chord;
        if chord {
            self.release_buttons(&mut out);
            kb.release_all();
            kb.end_move();
            ed.drag = None;
        }

        // B or Y shows/hides the keyboard while the controllers aren't a gamepad.
        for i in 0..2 {
            if kb_button_now[i]
                && !self.hands[i].kb_button
                && !menu.is_open()
                && (self.laser.is_some() || kb.is_open())
            {
                if !kb.is_open() {
                    self.release_buttons(&mut out);
                }
                kb.toggle(c.head.as_ref());
                out.haptics.push(i);
            }
            self.hands[i].kb_button = kb_button_now[i];
        }

        // The gamepad, while the laser is off and the menu and keyboard closed.
        if self.laser.is_none() && !menu.is_open() && !kb.is_open() {
            let axis = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let trig = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            let mut b = pad_buttons;
            for (on, bit) in [
                (c.hands[0].bumper, pad::LB),
                (c.hands[1].bumper, pad::RB),
                (right_now[0], pad::LS),
                (right_now[1], pad::RS),
            ] {
                if on {
                    b |= bit;
                }
            }
            self.pad = GamepadState {
                buttons: b,
                lt: trig(c.hands[0].trigger),
                rt: trig(c.hands[1].trigger),
                lx: axis(stick[0].0),
                ly: axis(stick[0].1),
                rx: axis(stick[1].0),
                ry: axis(stick[1].1),
            };
        }
        for i in 0..2 {
            let Some(t) = self.hands[i].grip_down_ms else {
                continue;
            };
            if now.saturating_sub(t) < CHORD_MS {
                continue;
            }
            self.hands[i].grip_down_ms = None;
            if menu.is_open() {
                continue; // grips don't move the laser while the menu is up
            }
            self.release_buttons(&mut out);
            self.laser = if self.laser == Some(i) { None } else { Some(i) };
            fwlog!(
                "pointer: laser {}",
                match self.laser {
                    None => "off",
                    Some(0) => "on the left controller",
                    _ => "on the right controller",
                }
            );
            out.haptics.push(i);
        }

        let latch = |s: &mut Pointer| {
            for i in 0..2 {
                s.hands[i].left = left_now[i];
                s.hands[i].right = right_now[i];
            }
        };

        // Editing the panels: the edit page, corners and panels.
        if ed.active && !chord {
            self.release_buttons(&mut out);
            kb.release_all();
            kb.end_move();
            self.edit(f, menu, ed, &rays, &left_now, &stick, &mut out);
            latch(self);
            return out;
        }

        // The menu: both controllers point; trigger or bumper picks. Nothing
        // reaches the PC meanwhile.
        if menu.is_open() && !chord {
            self.release_buttons(&mut out);
            kb.release_all();
            kb.end_move();
            kb.hover(0, None);
            kb.hover(1, None);
            self.menu_rays(f, menu, &rays, &left_now, |_| true);
            latch(self);
            return out;
        }

        // The keyboard: both controllers point at it; a pull holds a key
        // until it's let go (or the ray leaves the keyboard), a pull on its
        // bar moves it until let go. The laser controller goes on to the
        // panels when it isn't pointing at (or moving) the keyboard.
        let mut laser_on_keyboard = false;
        if kb.is_open() && !chord {
            for i in 0..2 {
                if kb.moving_hand() == Some(i) {
                    if !left_now[i] {
                        kb.end_move();
                    } else {
                        if self.laser == Some(i) {
                            laser_on_keyboard = true;
                        }
                        let Some((o, d)) = rays[i] else { continue }; // holds still until tracking is back
                        kb.move_to(o, d, self.head, push_from_stick(stick[i].1), f.dt);
                        let p = kb.grab_point();
                        self.visual[i] = Visual {
                            ray: Some((o, p)),
                            dot: Some((p, kb.orientation())),
                        };
                        continue;
                    }
                }
                let hit = rays[i].and_then(|(o, d)| kb.hit(o, d).map(|h| (o, d, h)));
                let Some((o, d, (u, v, dist))) = hit else {
                    kb.hover(i, None);
                    kb.release(i);
                    if let Some((o, d)) = rays[i] {
                        if self.laser != Some(i) {
                            self.visual[i].ray = Some((o, o + d * RAY_LENGTH)); // a ray to aim with
                        }
                    }
                    continue;
                };
                if self.laser == Some(i) {
                    laser_on_keyboard = true;
                }
                self.visual[i] = Visual {
                    ray: Some((o, o + d * dist)),
                    dot: Some((kb.point(u, v), kb.orientation())),
                };
                kb.hover(i, Some((u, v)));
                if left_now[i] && !self.hands[i].left {
                    if kb.on_bar(u, v) {
                        if kb.moving_hand().is_none() {
                            kb.begin_move(i, u, v, dist);
                            out.haptics.push(i);
                        }
                    } else if kb.press(i, u, v, now) {
                        out.haptics.push(i);
                    }
                } else if !left_now[i] {
                    kb.release(i);
                }
            }
        }

        let Some(li) = self.laser else {
            latch(self);
            return out;
        };
        let Some((o, d)) = rays[li] else {
            self.release_buttons(&mut out);
            latch(self);
            return out;
        };
        if laser_on_keyboard {
            self.release_buttons(&mut out);
            latch(self);
            return out;
        }

        // The ray against each panel's cylinder; the nearest hit inside a panel wins.
        let n = f.regions.len().min(f.poses.len());
        let hit = hit_panels(o, d, &f.poses[..n], f.cylinders, f.radius);
        self.visual[li].ray = Some((o, hit.map_or(o + d * RAY_LENGTH, |h| h.point)));
        if let Some(h) = &hit {
            self.visual[li].dot = Some((h.dot_pos, h.dot_rot));
            let xy = wall_pixel(&f.regions[h.panel], h.u, h.v);
            if self.last_xy != Some(xy) {
                out.events.push(InputEvent::MouseMove { x: xy.0, y: xy.1 });
                self.last_xy = Some(xy);
            }
        }

        // Left: trigger or bumper. Right: stick click. A press needs the
        // laser on a panel; a release always goes through.
        let now_down = [left_now[li], right_now[li]];
        let was_down = [self.hands[li].left, self.hands[li].right];
        for (k, button) in [MouseButton::Left, MouseButton::Right]
            .into_iter()
            .enumerate()
        {
            if now_down[k] && !was_down[k] && hit.is_some() && !self.held[k] {
                self.held[k] = true;
                out.events
                    .push(InputEvent::MouseButton { button, down: true });
            } else if !now_down[k] && self.held[k] {
                self.held[k] = false;
                out.events.push(InputEvent::MouseButton {
                    button,
                    down: false,
                });
            }
        }
        latch(self);

        // Stick: scroll, faster the further it's pushed.
        if hit.is_some() {
            let s = [stick[li].1, stick[li].0];
            let mut amount = [0i32; 2];
            for k in 0..2 {
                let m = s[k].abs();
                if m < STICK_DEADZONE {
                    self.scroll_acc[k] = 0.0;
                    continue;
                }
                let speed = ((m - STICK_DEADZONE) / (1.0 - STICK_DEADZONE)) as f64;
                self.scroll_acc[k] +=
                    s[k].signum() as f64 * speed * speed * NOTCHES_PER_SECOND * 120.0 * f.dt as f64;
                amount[k] = self.scroll_acc[k] as i32;
                self.scroll_acc[k] -= amount[k] as f64;
            }
            if amount != [0, 0] {
                out.events.push(InputEvent::Scroll {
                    vertical: amount[0] as i16,
                    horizontal: amount[1] as i16,
                });
            }
        } else {
            self.scroll_acc = [0.0; 2];
        }
        out
    }

    /// Both controllers on the menu (those `use_hand` allows); returns which
    /// hands are on it.
    fn menu_rays(
        &mut self,
        f: &Frame,
        menu: &mut Menu,
        rays: &[Option<(V3, V3)>; 2],
        left_now: &[bool; 2],
        use_hand: impl Fn(usize) -> bool,
    ) -> [bool; 2] {
        let mut on = [false; 2];
        let mut hovering: Option<(usize, f32, f32)> = None;
        for i in 0..2 {
            let Some((o, d)) = rays[i] else { continue };
            if !use_hand(i) {
                continue;
            }
            match menu.hit(o, d) {
                Some((u, v, dist)) => {
                    on[i] = true;
                    self.visual[i].ray = Some((o, o + d * dist));
                    if hovering.is_none() || Some(i) == self.laser {
                        hovering = Some((i, u, v));
                    }
                    if left_now[i] && !self.hands[i].left {
                        menu.click(u, v, f.now_ms);
                    }
                }
                None => self.visual[i].ray = Some((o, o + d * RAY_LENGTH)),
            }
        }
        menu.hover(hovering.map(|(_, u, v)| (u, v)));
        if let Some((i, u, v)) = hovering {
            self.visual[i].dot = Some((menu.point(u, v), menu.orientation()));
        }
        on
    }

    #[allow(clippy::too_many_arguments)]
    fn edit(
        &mut self,
        f: &Frame,
        menu: &mut Menu,
        ed: &mut Editor,
        rays: &[Option<(V3, V3)>; 2],
        left_now: &[bool; 2],
        stick: &[(f32, f32); 2],
        out: &mut Out,
    ) {
        // A drag ends when its pull does (or tracking is lost).
        if let Some(drag) = &ed.drag {
            let h = drag.hand();
            if !left_now[h] || rays[h].is_none() {
                ed.drag = None;
            }
        }
        let dragging = ed.drag.as_ref().map(|d| d.hand());
        // The edit page, for hands not dragging.
        let on_menu = self.menu_rays(f, menu, rays, left_now, |i| Some(i) != dragging);
        let n = f.regions.len().min(f.poses.len()).min(f.cylinders.len());
        let (poses, cyls) = (&f.poses[..n], &f.cylinders[..n]);
        for i in 0..2 {
            ed.hot_corner[i] = None;
            ed.hot_panel[i] = None;
            let Some((o, d)) = rays[i] else { continue };
            if on_menu[i] {
                continue;
            }
            let hit = hit_panels(o, d, poses, cyls, f.radius);
            let end = hit.map_or(o + d * RAY_LENGTH, |h| h.point);
            self.visual[i].ray = Some((o, end));
            if let Some(drag) = &mut ed.drag {
                if drag.hand() == i {
                    match drag {
                        Drag::Corner { drag, .. } => {
                            ed.changes.push(Change::PanelScale {
                                panel: drag.corner.panel,
                                scale: drag.scale(o, d),
                            });
                        }
                        Drag::Wall { drag, .. } => {
                            ed.changes.push(Change::Height(drag.height(o, d)));
                            let push = push_from_stick(stick[i].1);
                            if push != 0.0 {
                                ed.changes.push(Change::Distance(drag.push(push, f.dt)));
                            }
                        }
                    }
                    if let Some(h) = &hit {
                        self.visual[i].dot = Some((h.dot_pos, h.dot_rot));
                    }
                    continue;
                }
            }
            let corner = find_corner(o, d, poses, cyls, f.radius);
            ed.hot_corner[i] = corner;
            if corner.is_none() {
                ed.hot_panel[i] = hit.map(|h| h.panel);
                if let Some(h) = &hit {
                    self.visual[i].dot = Some((h.dot_pos, h.dot_rot));
                }
            }
            let pressed = left_now[i] && !self.hands[i].left;
            if !pressed || ed.drag.is_some() {
                continue;
            }
            if let Some(c) = corner {
                let scale = f.scales.get(c.panel).copied().unwrap_or(1.0);
                if let Some(drag) =
                    CornerDrag::begin(c, &poses[c.panel], &cyls[c.panel], f.radius, scale, o, d)
                {
                    ed.drag = Some(Drag::Corner { hand: i, drag });
                    out.haptics.push(i);
                }
            } else if let Some(h) = hit {
                if let Some(drag) = WallDrag::begin(&cyls[h.panel], f.radius, f.height, o, d) {
                    ed.drag = Some(Drag::Wall { hand: i, drag });
                    out.haptics.push(i);
                }
            }
        }
    }

    fn update_gaze(&mut self, f: &Frame) {
        let c = f.controls;
        let eyes = c.eyes.is_some();
        let Some(ray) = c.eyes.or(c.head) else { return };
        let n = f.regions.len().min(f.poses.len());
        if let Some(h) = hit_panels(
            ray.position,
            ray.forward().normalize(),
            &f.poses[..n],
            f.cylinders,
            f.radius,
        ) {
            self.gaze = Some(wall_pixel(&f.regions[h.panel], h.u, h.v));
        }
        if self.gaze_eyes != Some(eyes) {
            self.gaze_eyes = Some(eyes);
            fwlog!(
                "gaze: {}",
                if eyes {
                    "eye tracking"
                } else {
                    "head direction"
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::HandInput;
    use crate::layout::{place_panels, sorted_panels, Placement};
    use crate::math::{cylinder_poses, v3};
    use framewall_proto::wall::{layout, Preset};

    struct World {
        poses: Vec<PanelPose>,
        cyl: Vec<Pose>,
        regions: Vec<Rect>,
        place: Placement,
    }

    fn world() -> World {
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
        let place = Placement::default();
        let poses = place_panels(w as i32, h as i32, &panels, &place, &[]);
        let cyl = cylinder_poses(&poses, place.radius, None);
        World {
            poses,
            cyl,
            regions: panels.iter().map(|p| p.rect).collect(),
            place,
        }
    }

    /// A controller at the origin aiming at `target`.
    fn aiming(target: V3) -> Option<Pose> {
        let d = target.normalize();
        let yaw = (-d.x).atan2(-d.z);
        let pitch = d.y.asin();
        let q = Quat::yaw(yaw).mul(Quat {
            x: (pitch / 2.0).sin(),
            y: 0.0,
            z: 0.0,
            w: (pitch / 2.0).cos(),
        });
        Some(Pose {
            orientation: q,
            position: V3::default(),
        })
    }

    fn frame<'a>(w: &'a World, c: &'a Controls, now_ms: u64) -> Frame<'a> {
        Frame {
            controls: c,
            now_ms,
            dt: 1.0 / 90.0,
            poses: &w.poses,
            cylinders: &w.cyl,
            regions: &w.regions,
            radius: w.place.radius,
            height: w.place.height,
            scales: &[1.0, 1.0, 1.0],
        }
    }

    fn controls(right: HandInput) -> Controls {
        Controls {
            focused: true,
            hands: [HandInput::default(), right],
            head: None,
            eyes: None,
        }
    }

    #[test]
    fn grip_toggles_the_laser_and_trigger_clicks() {
        let w = world();
        let (mut p, mut m, mut kb, mut ed) = (
            Pointer::new(),
            Menu::new(),
            Keyboard::new(),
            Editor::default(),
        );
        // The middle panel's centre is straight ahead at the wall height.
        let aim = aiming(v3(0.0, w.place.height, -w.place.radius));
        let mut hand = HandInput {
            grip: true,
            aim,
            ..Default::default()
        };
        p.update(&frame(&w, &controls(hand), 0), &mut m, &mut kb, &mut ed);
        hand.grip = false;
        let out = p.update(&frame(&w, &controls(hand), 200), &mut m, &mut kb, &mut ed);
        assert_eq!(p.laser(), Some(1));
        assert_eq!(out.haptics, vec![1]);
        // The cursor goes to the middle of the screens' panel.
        let r = w.regions[1];
        assert!(
            matches!(out.events[..], [InputEvent::MouseMove { x, y }] if (x - (r.x + r.w / 2)).abs() <= 1 && (y - (r.y + r.h / 2)).abs() <= 1),
            "{:?}",
            out.events
        );
        // A light pull clicks, a release lets go.
        hand.trigger = 0.4;
        let out = p.update(&frame(&w, &controls(hand), 220), &mut m, &mut kb, &mut ed);
        assert_eq!(
            out.events,
            vec![InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true
            }]
        );
        hand.trigger = 0.3; // hysteresis: still down
        assert!(p
            .update(&frame(&w, &controls(hand), 230), &mut m, &mut kb, &mut ed)
            .events
            .is_empty());
        hand.trigger = 0.1;
        let out = p.update(&frame(&w, &controls(hand), 240), &mut m, &mut kb, &mut ed);
        assert_eq!(
            out.events,
            vec![InputEvent::MouseButton {
                button: MouseButton::Left,
                down: false
            }]
        );
        // The pad is neutral while the laser is on.
        assert_eq!(p.pad(), GamepadState::default());
    }

    #[test]
    fn both_grips_are_the_menu_chord() {
        let w = world();
        let (mut p, mut m, mut kb, mut ed) = (
            Pointer::new(),
            Menu::new(),
            Keyboard::new(),
            Editor::default(),
        );
        let mut c = controls(HandInput {
            grip: true,
            ..Default::default()
        });
        p.update(&frame(&w, &c, 0), &mut m, &mut kb, &mut ed);
        c.hands[0].grip = true;
        let out = p.update(&frame(&w, &c, 50), &mut m, &mut kb, &mut ed);
        assert!(out.chord);
        c.hands = [HandInput::default(); 2];
        p.update(&frame(&w, &c, 400), &mut m, &mut kb, &mut ed);
        assert_eq!(p.laser(), None); // neither grip counted alone
    }

    #[test]
    fn gamepad_when_the_laser_is_off() {
        let w = world();
        let (mut p, mut m, mut kb, mut ed) = (
            Pointer::new(),
            Menu::new(),
            Keyboard::new(),
            Editor::default(),
        );
        let mut c = controls(HandInput {
            a: true,
            bumper: true,
            trigger: 1.0,
            stick: (0.0, 1.0),
            ..Default::default()
        });
        c.hands[0].stick_click = true;
        p.update(&frame(&w, &c, 0), &mut m, &mut kb, &mut ed);
        let pad = p.pad();
        assert_eq!(pad.buttons, pad::A | pad::RB | pad::LS);
        assert_eq!((pad.rt, pad.ry, pad.lt), (255, 32767, 0));
    }

    #[test]
    fn scroll_accumulates_notches() {
        let w = world();
        let (mut p, mut m, mut kb, mut ed) = (
            Pointer::new(),
            Menu::new(),
            Keyboard::new(),
            Editor::default(),
        );
        let aim = aiming(v3(0.0, w.place.height, -w.place.radius));
        p.laser = Some(1);
        let hand = HandInput {
            aim,
            stick: (0.0, 1.0),
            ..Default::default()
        };
        let mut total = 0i32;
        for k in 0..90 {
            for e in p
                .update(
                    &frame(&w, &controls(hand), k * 11),
                    &mut m,
                    &mut kb,
                    &mut ed,
                )
                .events
            {
                if let InputEvent::Scroll { vertical, .. } = e {
                    total += vertical as i32;
                }
            }
        }
        // One second at full deflection: 14 notches.
        assert!((total - 14 * 120).abs() <= 120, "{total}");
    }

    #[test]
    fn editing_drags_a_corner_and_the_wall() {
        let w = world();
        let (mut p, mut m, mut kb, mut ed) = (
            Pointer::new(),
            Menu::new(),
            Keyboard::new(),
            Editor::default(),
        );
        ed.active = true;
        // The screens' panel's top right corner.
        let corner = w.cyl[1].apply(crate::edit::corner_local(&w.poses[1], w.place.radius, 1, 1));
        let mut hand = HandInput {
            aim: aiming(corner),
            ..Default::default()
        };
        p.update(&frame(&w, &controls(hand), 0), &mut m, &mut kb, &mut ed);
        assert_eq!(ed.hot_corner[1].map(|c| c.panel), Some(1));
        hand.trigger = 1.0;
        let out = p.update(&frame(&w, &controls(hand), 10), &mut m, &mut kb, &mut ed);
        assert!(matches!(ed.drag, Some(Drag::Corner { hand: 1, .. })));
        assert!(out.events.is_empty());
        // Pull the corner up and out: the panel grows.
        hand.aim = aiming(corner + v3(0.1, 0.1, 0.0));
        p.update(&frame(&w, &controls(hand), 20), &mut m, &mut kb, &mut ed);
        let ch = ed.take_changes();
        assert!(
            matches!(ch.last(), Some(Change::PanelScale { panel: 1, scale }) if *scale > 1.05),
            "{ch:?}"
        );
        hand.trigger = 0.0;
        p.update(&frame(&w, &controls(hand), 30), &mut m, &mut kb, &mut ed);
        assert!(ed.drag.is_none());
        // Pull the panel's middle and raise it: the wall moves up.
        let mid = v3(0.0, w.place.height, -w.place.radius);
        hand = HandInput {
            aim: aiming(mid),
            trigger: 1.0,
            ..Default::default()
        };
        p.update(&frame(&w, &controls(hand), 40), &mut m, &mut kb, &mut ed);
        assert!(matches!(ed.drag, Some(Drag::Wall { .. })));
        hand.aim = aiming(mid + v3(0.0, 0.2, 0.0));
        hand.stick = (0.0, 1.0);
        p.update(&frame(&w, &controls(hand), 50), &mut m, &mut kb, &mut ed);
        let ch = ed.take_changes();
        assert!(
            ch.iter().any(
                |c| matches!(c, Change::Height(h) if (*h - (w.place.height + 0.2)).abs() < 0.02)
            ),
            "{ch:?}"
        );
        assert!(
            ch.iter()
                .any(|c| matches!(c, Change::Distance(d) if *d > w.place.radius)),
            "{ch:?}"
        );
    }
}
