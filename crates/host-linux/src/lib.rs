//! framewall's host on Linux: the desktops (KWin, wlroots-style
//! compositors, GNOME) with their virtual monitors and screen layout,
//! uinput input, PipeWire audio, and the systemd user service.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

pub mod audio;
pub mod gnome;
pub mod kwin;
pub mod pw;
pub mod service;
pub mod uinput;
pub mod util;
pub mod vkms;
pub mod wayland;
pub mod wlr;

use framewall_host_api::{user_error, AudioSink, Config, Desktop, InputSink, Result, Running};

/// Which desktop this is: "kwin", "wlr" or "gnome". FRAMEWALL_BACKEND
/// overrides it; the service sets FRAMEWALL_DEFAULT_BACKEND (the desktop
/// `framewall install` ran on) for when the session's variables don't say.
pub fn detect_name() -> String {
    detect_from(&|k| util::env(k))
}

/// [`detect_name`] with the environment given (tests).
pub fn detect_from(env: &dyn Fn(&str) -> Option<String>) -> String {
    if let Some(b) = env("FRAMEWALL_BACKEND") {
        return b.to_lowercase();
    }
    // XDG_CURRENT_DESKTOP first: the service's environment can keep an
    // earlier session's XDG_SESSION_DESKTOP (e.g. KDE in a niri login).
    let desk = env("XDG_CURRENT_DESKTOP").or_else(|| env("XDG_SESSION_DESKTOP")).unwrap_or_default().to_lowercase();
    if desk.contains("kde") || desk.contains("plasma") {
        return "kwin".into();
    }
    if desk.contains("gnome") {
        return "gnome".into();
    }
    let wlr_desks = ["niri", "sway", "hyprland", "labwc", "wayfire", "river", "cosmic"];
    if env("NIRI_SOCKET").is_some()
        || env("SWAYSOCK").is_some()
        || env("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || wlr_desks.iter().any(|d| desk.contains(d))
    {
        return "wlr".into();
    }
    // e.g. a service without the session's variables
    env("FRAMEWALL_DEFAULT_BACKEND").map(|b| b.to_lowercase()).unwrap_or_else(|| "kwin".into())
}

/// The desktop framewall runs on.
pub fn detect(_cfg: &Config) -> Result<Box<dyn Desktop>> {
    match detect_name().as_str() {
        "kwin" => Ok(Box::new(kwin::KWinDesktop::new())),
        "wlr" => Ok(Box::new(wlr::WlrDesktop::new())),
        "gnome" => Ok(Box::new(gnome::GnomeDesktop::new())),
        other => Err(user_error(format!(
            "the {other} desktop isn't supported (KDE Plasma, GNOME, niri, Sway, Hyprland and other \
             wlroots-style compositors are; FRAMEWALL_BACKEND=kwin|wlr|gnome picks one)"
        ))),
    }
}

/// The headset's mouse, keys and gamepad, as uinput devices.
pub fn input() -> Result<Box<dyn InputSink>> {
    uinput::open()
}

/// Captures the PC's sound (the default output's monitor), 48 kHz stereo.
pub fn start_audio(sink: AudioSink) -> Result<Box<dyn Running>> {
    audio::start(sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn detect_with(vars: &[(&str, &str)]) -> String {
        let m: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        detect_from(&|k| m.get(k).cloned())
    }

    #[test]
    fn detection() {
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "KDE")]), "kwin");
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")]), "gnome");
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "niri")]), "wlr");
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), "wlr");
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "labwc:wlroots")]), "wlr");
        assert_eq!(detect_with(&[("SWAYSOCK", "/run/user/1000/sway-ipc.sock")]), "wlr");
        // XDG_CURRENT_DESKTOP beats a stale XDG_SESSION_DESKTOP
        assert_eq!(detect_with(&[("XDG_CURRENT_DESKTOP", "niri"), ("XDG_SESSION_DESKTOP", "KDE")]), "wlr");
        assert_eq!(detect_with(&[("XDG_SESSION_DESKTOP", "KDE")]), "kwin");
        assert_eq!(detect_with(&[("FRAMEWALL_BACKEND", "gnome"), ("XDG_CURRENT_DESKTOP", "KDE")]), "gnome");
        assert_eq!(detect_with(&[("FRAMEWALL_DEFAULT_BACKEND", "wlr")]), "wlr");
        assert_eq!(detect_with(&[]), "kwin");
    }
}
