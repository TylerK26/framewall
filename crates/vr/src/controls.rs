//! The controllers as OpenXR actions, read once per frame into a plain
//! snapshot (pointer.rs decides what they do), plus haptics.

use anyhow::{Context, Result};
use openxr as xr;

use crate::fwlog;
use crate::math::Pose;
use crate::xr::Xr;

/// One controller this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HandInput {
    pub grip: bool,
    pub trigger: f32,
    pub bumper: bool,
    pub stick_click: bool,
    pub stick: (f32, f32),
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
    pub start: bool,
    pub back: bool,
    /// The aim pose, if tracked.
    pub aim: Option<Pose>,
}

/// Everything the pointer needs from one frame.
#[derive(Clone, Debug, Default)]
pub struct Controls {
    /// The app has the controllers (not the Steam menu or another app).
    pub focused: bool,
    pub hands: [HandInput; 2],
    pub head: Option<Pose>,
    /// Where the eyes look (a ray), if the headset tracks them.
    pub eyes: Option<Pose>,
}

pub struct Actions {
    set: xr::ActionSet,
    paths: [xr::Path; 2],
    aim: xr::Action<xr::Posef>,
    grip: xr::Action<bool>,
    trigger: xr::Action<f32>,
    bumper: xr::Action<bool>,
    stick_click: xr::Action<bool>,
    stick: xr::Action<xr::Vector2f>,
    buzz: xr::Action<xr::Haptic>,
    pad: [xr::Action<bool>; 10], // a b x y up down left right start back
    aim_spaces: [xr::Space; 2],
    gaze: Option<(xr::Action<xr::Posef>, xr::Space)>,
    rumble: [f32; 2],
    rumble_sent: [Option<std::time::Instant>; 2],
}

type Act<'a> = Box<dyn Fn(xr::Path) -> xr::Binding<'a> + 'a>;

fn act<'a, T: xr::ActionTy>(a: &'a xr::Action<T>) -> Act<'a> {
    Box::new(move |p| xr::Binding::new(a, p))
}

/// Suggests bindings for a profile: each candidate path alone first (one
/// unsupported path fails a whole suggestion), keeping the first that works
/// per action and hand.
fn suggest(instance: &xr::Instance, profile: &str, candidates: &[(Act<'_>, &[&str])]) {
    let Ok(prof) = instance.string_to_path(profile) else {
        return;
    };
    let mut good: Vec<xr::Binding> = Vec::new();
    for (proto, paths) in candidates {
        for hand in ["/user/hand/left", "/user/hand/right"] {
            for p in paths.iter() {
                let Ok(path) = instance.string_to_path(&format!("{hand}{p}")) else {
                    continue;
                };
                let b = proto(path);
                if instance
                    .suggest_interaction_profile_bindings(prof, &[b])
                    .is_ok()
                {
                    good.push(b);
                    break;
                }
            }
        }
    }
    if good.is_empty() {
        fwlog!("pointer: no bindings accepted for {profile}");
        return;
    }
    let r = instance.suggest_interaction_profile_bindings(prof, &good);
    fwlog!(
        "pointer: {} bindings for {profile}{}",
        good.len(),
        if r.is_err() { " (rejected)" } else { "" }
    );
}

impl Actions {
    pub fn new(xr: &Xr) -> Result<Actions> {
        let inst = &xr.instance;
        let set = inst
            .create_action_set("framewall", "framewall", 0)
            .context("action set")?;
        let paths = [
            inst.string_to_path("/user/hand/left")?,
            inst.string_to_path("/user/hand/right")?,
        ];
        let aim = set.create_action::<xr::Posef>("aim", "Laser aim", &paths)?;
        let grip = set.create_action::<bool>("laser", "Laser on/off (grip)", &paths)?;
        let trigger = set.create_action::<f32>("click", "Left click (trigger)", &paths)?;
        let bumper = set.create_action::<bool>("click_bumper", "Left click (bumper)", &paths)?;
        let stick_click =
            set.create_action::<bool>("right_click", "Right click (stick click)", &paths)?;
        let stick = set.create_action::<xr::Vector2f>("scroll", "Scroll (stick)", &paths)?;
        let buzz = set.create_action::<xr::Haptic>("buzz", "Haptics", &paths)?;
        let names = [
            ("pad_a", "Gamepad A"),
            ("pad_b", "Gamepad B"),
            ("pad_x", "Gamepad X"),
            ("pad_y", "Gamepad Y"),
            ("pad_up", "Gamepad d-pad up"),
            ("pad_down", "Gamepad d-pad down"),
            ("pad_left", "Gamepad d-pad left"),
            ("pad_right", "Gamepad d-pad right"),
            ("pad_start", "Gamepad Start (menu)"),
            ("pad_back", "Gamepad Back (view)"),
        ];
        let mut pad = Vec::new();
        for (n, l) in names {
            pad.push(set.create_action::<bool>(n, l, &paths)?);
        }
        let pad: [xr::Action<bool>; 10] = pad.try_into().map_err(|_| anyhow::anyhow!("actions"))?;
        // The Steam Frame's own profile (names tried in order), then the Index
        // controller's, which SteamVR can map onto any controller.
        if xr.frame_controller {
            suggest(
                inst,
                "/interaction_profiles/valve/frame_controller",
                &[
                    (act(&aim), &["/input/aim/pose"]),
                    (
                        act(&grip),
                        &[
                            "/input/squeeze/click",
                            "/input/grip/click",
                            "/input/squeeze/value",
                            "/input/grip/value",
                        ],
                    ),
                    (act(&trigger), &["/input/trigger/value"]),
                    (
                        act(&bumper),
                        &["/input/bumper/click", "/input/shoulder/click"],
                    ),
                    (
                        act(&stick_click),
                        &["/input/thumbstick/click", "/input/joystick/click"],
                    ),
                    (act(&stick), &["/input/thumbstick", "/input/joystick"]),
                    (act(&buzz), &["/output/haptic"]),
                    (act(&pad[0]), &["/input/a/click"]),
                    (act(&pad[1]), &["/input/b/click"]),
                    (act(&pad[2]), &["/input/x/click"]),
                    (act(&pad[3]), &["/input/y/click"]),
                    (
                        act(&pad[4]),
                        &["/input/dpad_up/click", "/input/dpad/up/click"],
                    ),
                    (
                        act(&pad[5]),
                        &["/input/dpad_down/click", "/input/dpad/down/click"],
                    ),
                    (
                        act(&pad[6]),
                        &["/input/dpad_left/click", "/input/dpad/left/click"],
                    ),
                    (
                        act(&pad[7]),
                        &["/input/dpad_right/click", "/input/dpad/right/click"],
                    ),
                    (act(&pad[8]), &["/input/menu/click", "/input/start/click"]),
                    (
                        act(&pad[9]),
                        &[
                            "/input/view/click",
                            "/input/back/click",
                            "/input/select/click",
                        ],
                    ),
                ],
            );
        }
        suggest(
            inst,
            "/interaction_profiles/valve/index_controller",
            &[
                (act(&aim), &["/input/aim/pose"]),
                (
                    act(&grip),
                    &["/input/squeeze/force", "/input/squeeze/value"],
                ),
                (act(&trigger), &["/input/trigger/value"]),
                (act(&stick_click), &["/input/thumbstick/click"]),
                (act(&stick), &["/input/thumbstick"]),
                (act(&buzz), &["/output/haptic"]),
                (act(&pad[0]), &["/input/a/click"]),
                (act(&pad[1]), &["/input/b/click"]),
            ],
        );
        suggest(
            inst,
            "/interaction_profiles/khr/simple_controller",
            &[
                (act(&aim), &["/input/aim/pose"]),
                (act(&bumper), &["/input/select/click"]),
                (act(&buzz), &["/output/haptic"]),
            ],
        );
        let aim_spaces = [
            aim.create_space(&xr.session, paths[0], xr::Posef::IDENTITY)?,
            aim.create_space(&xr.session, paths[1], xr::Posef::IDENTITY)?,
        ];
        // Eye gaze: a pose action on its own profile (no hands).
        let mut gaze = None;
        if xr.eye_gaze {
            let g =
                set.create_action::<xr::Posef>("eye_gaze", "Eye gaze (foveated streaming)", &[])?;
            let ok = inst
                .string_to_path("/interaction_profiles/ext/eye_gaze_interaction")
                .and_then(|prof| {
                    let path = inst.string_to_path("/user/eyes_ext/input/gaze_ext/pose")?;
                    inst.suggest_interaction_profile_bindings(prof, &[xr::Binding::new(&g, path)])
                });
            fwlog!(
                "pointer: eye gaze binding {}",
                if ok.is_ok() {
                    "accepted".to_string()
                } else {
                    format!("{ok:?}")
                }
            );
            if ok.is_ok() {
                if let Ok(space) = g.create_space(&xr.session, xr::Path::NULL, xr::Posef::IDENTITY)
                {
                    gaze = Some((g, space));
                }
            }
        }
        xr.session
            .attach_action_sets(&[&set])
            .context("attaching the pointer's actions")?;
        Ok(Actions {
            set,
            paths,
            aim,
            grip,
            trigger,
            bumper,
            stick_click,
            stick,
            buzz,
            pad,
            aim_spaces,
            gaze,
            rumble: [0.0; 2],
            rumble_sent: [None; 2],
        })
    }

    pub fn has_eye_gaze(&self) -> bool {
        self.gaze.is_some()
    }

    /// This frame's controls (only when focused; else neutral).
    pub fn read(&self, xr: &Xr, t: xr::Time) -> Controls {
        let mut c = Controls {
            focused: xr.focused(),
            head: xr.head(t),
            ..Default::default()
        };
        if !c.focused
            || xr
                .session
                .sync_actions(&[xr::ActiveActionSet::new(&self.set)])
                .is_err()
        {
            c.focused = false;
            return c;
        }
        let s = &xr.session;
        for i in 0..2 {
            let p = self.paths[i];
            let bool_ = |a: &xr::Action<bool>| {
                a.state(s, p)
                    .map(|st| st.is_active && st.current_state)
                    .unwrap_or(false)
            };
            let h = &mut c.hands[i];
            h.grip = bool_(&self.grip);
            h.bumper = bool_(&self.bumper);
            h.stick_click = bool_(&self.stick_click);
            h.trigger = self
                .trigger
                .state(s, p)
                .map(|st| if st.is_active { st.current_state } else { 0.0 })
                .unwrap_or(0.0);
            if let Ok(st) = self.stick.state(s, p) {
                if st.is_active {
                    h.stick = (st.current_state.x, st.current_state.y);
                }
            }
            let pb: Vec<bool> = self.pad.iter().map(bool_).collect();
            (
                h.a, h.b, h.x, h.y, h.up, h.down, h.left, h.right, h.start, h.back,
            ) = (
                pb[0], pb[1], pb[2], pb[3], pb[4], pb[5], pb[6], pb[7], pb[8], pb[9],
            );
            h.aim = xr.locate(&self.aim_spaces[i], xr.space(), t);
        }
        if let Some((g, space)) = &self.gaze {
            if g.is_active(s, xr::Path::NULL).unwrap_or(false) {
                c.eyes = xr.locate(space, xr.space(), t);
            }
        }
        let _ = &self.aim;
        c
    }

    /// A short tick on one controller.
    pub fn haptic(&self, xr: &Xr, hand: usize) {
        let v = xr::HapticVibration::new()
            .duration(xr::Duration::from_nanos(15_000_000))
            .frequency(xr::FREQUENCY_UNSPECIFIED)
            .amplitude(0.4);
        let _ = self.buzz.apply_feedback(&xr.session, self.paths[hand], &v);
    }

    /// The PC's rumble (0..1 per motor): low on the left controller, high on
    /// the right. Call every frame: OpenXR haptics have a duration, so the
    /// vibration is renewed while it lasts and stopped when it ends.
    pub fn rumble(&mut self, xr: &Xr, low: f32, high: f32) {
        let want = [low, high];
        let now = std::time::Instant::now();
        for i in 0..2 {
            if want[i] <= 0.01 {
                if self.rumble[i] > 0.01 {
                    let _ = self.buzz.stop_feedback(&xr.session, self.paths[i]);
                }
                self.rumble[i] = 0.0;
                continue;
            }
            let recent =
                self.rumble_sent[i].is_some_and(|t| now.duration_since(t).as_millis() < 80);
            if (want[i] - self.rumble[i]).abs() < 0.02 && recent {
                continue;
            }
            let v = xr::HapticVibration::new()
                .duration(xr::Duration::from_nanos(150_000_000)) // renewed every 80 ms while it lasts
                .frequency(xr::FREQUENCY_UNSPECIFIED)
                .amplitude(want[i].clamp(0.0, 1.0));
            let _ = self.buzz.apply_feedback(&xr.session, self.paths[i], &v);
            self.rumble[i] = want[i];
            self.rumble_sent[i] = Some(now);
        }
    }
}
