//! framewall host on Windows 10/11.
//!
//! - [`detect`]: the desktop. Virtual monitors come from the SudoVDA driver
//!   (kept alive by pinging its watchdog while this process runs); screens
//!   are moved with ChangeDisplaySettingsEx, all in one apply.
//! - [`start_video`]: Desktop Duplication of every display in the wall on
//!   the capture GPU, composed into one picture with the mouse pointer,
//!   converted to NV12 (BT.709, limited range) by a D3D11 pass that also
//!   applies the foveation warp, and encoded by FFmpeg on that GPU (NVENC,
//!   AMF or Quick Sync, else x265/x264).
//! - [`input`]: SendInput for mouse and keyboard, ViGEmBus for the gamepad.
//! - [`start_audio`]: WASAPI loopback of the default output.
//! - [`service`]: `framewallw.exe serve` at login (the HKCU Run key).
//!
//! The platform-neutral parts (GPU and encoder choice, layout changes,
//! pointer shapes, audio conversion, Annex B fixing) build and are tested on
//! any OS; the rest only on Windows.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

#![cfg_attr(not(windows), allow(dead_code))]

pub mod annexb;
pub mod cursor;
pub mod layout;
pub mod resample;
pub mod warp;

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod input;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
mod video;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use framewall_host_api::{
        AudioSink, Config, Desktop, FrameSink, InputSink, Result, Running, VideoConfig, VideoStream,
    };

    /// The Windows desktop (capture_spec: DesktopDuplication).
    pub fn detect(cfg: &Config) -> Result<Box<dyn Desktop>> {
        Ok(Box::new(crate::desktop::WindowsDesktop::new(cfg)))
    }

    /// Captures, converts and encodes `cfg.region` until the stream is dropped.
    pub fn start_video(cfg: &VideoConfig, sink: FrameSink) -> Result<Box<dyn VideoStream>> {
        crate::video::start(cfg, sink)
    }

    /// One line for `framewall status`: the encoder config.toml's `encoder`
    /// and `adapter` give.
    pub fn describe_encoder(encoder: &str, adapter: &str) -> String {
        crate::video::describe_encoder(encoder, adapter)
    }

    /// Mouse, keyboard (SendInput) and gamepad (ViGEmBus, if installed).
    pub fn input() -> Result<Box<dyn InputSink>> {
        Ok(Box::new(crate::input::WinInput::new()))
    }

    /// The PC's sound (WASAPI loopback of the default output), until dropped.
    pub fn start_audio(sink: AudioSink) -> Result<Box<dyn Running>> {
        crate::audio::start(sink)
    }
}
