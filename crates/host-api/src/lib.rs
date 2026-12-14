//! What framewall's host core (`crates/host`) needs from a platform, and
//! the types they share.
//!
//! - [`Desktop`]: one per desktop (KWin, wlroots-style compositors, GNOME,
//!   Windows): virtual monitors, reading and moving screens, and which
//!   capture to use ([`CaptureSpec`]).
//! - [`VideoStream`]: capture + colour conversion (+ foveation warp) +
//!   hardware encoding, delivering [`EncodedFrame`]s to a [`FrameSink`].
//! - [`InputSink`]: the headset's mouse, keys and gamepad on the PC.
//! - Audio: 48 kHz stereo PCM to an [`AudioSink`].
//! - [`config`]: config.toml; [`plan`]: where every screen of a wall goes.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

pub mod config;
pub mod plan;

use std::time::Instant;

pub use framewall_proto as proto;
pub use proto::input::{GamepadState, MouseButton};
pub use proto::msg::Codec;
pub use proto::wall::{Preset, Rect};

pub use config::Config;
pub use plan::{Plan, Screen};

pub type Result<T> = anyhow::Result<T>;

/// A problem to tell the user about (shown without a backtrace).
pub fn user_error(msg: impl Into<String>) -> anyhow::Error {
    anyhow::anyhow!(msg.into())
}

/// A desktop: KWin, a wlroots-style compositor (niri, Sway, Hyprland, ...),
/// GNOME, or Windows. All methods run on the host's session thread.
pub trait Desktop: Send {
    /// "kwin", "wlr", "gnome", "windows".
    fn name(&self) -> &'static str;
    /// For messages: "KWin", "niri", "Mutter", "Windows".
    fn label(&self) -> String;

    /// Err if something this desktop needs is missing (with what to install).
    fn check(&mut self) -> Result<()>;

    /// Every enabled screen, physical and virtual, with its position
    /// (logical pixels on Linux, physical pixels on Windows).
    fn screens(&mut self) -> Result<Vec<Screen>>;

    /// Creates `preset.count` virtual monitors of the preset's size and
    /// refresh rate; returns their screen names (as [`Desktop::screens`]
    /// names them), once the desktop shows them.
    fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>>;

    /// Removes framewall's virtual monitors (none: nothing to do).
    fn remove_virtuals(&mut self) -> Result<()>;

    /// Desktop-specific changes to a plan before it's applied (e.g. Windows
    /// keeps the primary screen at 0,0: the plan is shifted).
    fn place(&mut self, plan: Plan, _preset: &Preset) -> Result<Plan> {
        Ok(plan)
    }

    /// Moves screens, all in one configuration. With a preset, also gives
    /// the virtual monitors named its mode (size and refresh rate).
    fn apply_positions(
        &mut self,
        positions: &[(String, i32, i32)],
        preset: Option<&Preset>,
        virtual_names: &[String],
    ) -> Result<()>;

    /// Warnings about the current screens (e.g. display scaling).
    fn warnings(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// How this desktop's pixels are captured.
    fn capture_spec(&self) -> CaptureSpec;

    /// Lines for `framewall status` (screens, virtual monitor source, ...).
    fn status(&mut self) -> String;
}

/// Which capture a desktop uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSpec {
    /// wlr-screencopy, one output at a time, combined on the GPU.
    WlrScreencopy,
    /// KWin's zkde_screencast stream_region: one PipeWire stream of the wall.
    KWinRegion,
    /// Mutter's ScreenCast RecordArea: one PipeWire stream of the wall.
    MutterArea,
    /// Windows Desktop Duplication, one display at a time, combined on the GPU.
    DesktopDuplication,
}

/// What to stream.
#[derive(Clone, Debug)]
pub struct VideoConfig {
    /// The wall, in desktop coordinates (what to capture).
    pub region: Rect,
    /// The screens as they are now (positions final), for capture that
    /// works per output.
    pub screens: Vec<Screen>,
    /// The picture to encode: the wall's size, or the foveated plan's.
    pub width: u32,
    pub height: u32,
    /// Foveated: warp each frame around the current fovea (`set_fovea`).
    pub fovea: Option<proto::fovea::FoveaPlan>,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
    /// config.toml's `encoder`, `adapter` and `vaapi_quality`.
    pub encoder: String,
    pub adapter: String,
    pub vaapi_quality: String,
}

/// One encoded access unit (Annex B, with parameter sets on keyframes).
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The fovea centre this frame was warped with (foveated streams).
    pub fovea: Option<(i32, i32)>,
    /// When the frame was captured (or composed, if that's later).
    pub captured: Instant,
}

/// Receives encoded frames, on the encoder's thread.
pub type FrameSink = Box<dyn FnMut(EncodedFrame) + Send>;

/// A running capture + encode pipeline. Dropping it stops it.
pub trait VideoStream: Send {
    /// The next frame will be a keyframe (IDR), even if the screen hasn't
    /// changed.
    fn request_keyframe(&self);
    /// Foveated: warp frames around this wall pixel from now on.
    fn set_fovea(&self, cx: i32, cy: i32);
    /// What encodes: "hevc_vaapi on /dev/dri/renderD128 (Intel)".
    fn describe(&self) -> String;
    /// Why the stream stopped, if it did (capture lost, encoder failure):
    /// the host then ends the session so the headset can reconnect.
    fn error(&self) -> Option<String> {
        None
    }
}

/// The headset's input on the PC. Coordinates are desktop coordinates
/// (the host core maps wall pixels with the wall's region).
pub trait InputSink: Send {
    /// The screens (all of them, not just the wall's) changed: absolute
    /// positions are relative to their bounding box.
    fn set_screens(&mut self, screens: &[Screen]);
    fn mouse_move(&mut self, x: i32, y: i32);
    fn mouse_button(&mut self, button: MouseButton, down: bool);
    /// 120 = one notch; vertical + = up, horizontal + = right.
    fn scroll(&mut self, vertical: i16, horizontal: i16);
    /// An evdev key code.
    fn key(&mut self, code: u16, down: bool);
    /// The gamepad's state; None unplugs it.
    fn gamepad(&mut self, state: Option<GamepadState>);
    /// A change in the PC's rumble for the gamepad since the last call
    /// (low, high: 0..65535).
    fn take_rumble(&mut self) -> Option<(u16, u16)>;
    /// Lets go of every key and button.
    fn release_all(&mut self);
}

/// Receives the PC's sound: 48 kHz, 2 channels, interleaved, any number of
/// frames per call, on the capture thread.
pub type AudioSink = Box<dyn FnMut(&[i16]) + Send>;

pub const AUDIO_RATE: u32 = 48000;
pub const AUDIO_CHANNELS: u16 = 2;

/// Something that runs until dropped (audio capture, ...).
pub trait Running: Send {}
impl<T: Send> Running for T {}
