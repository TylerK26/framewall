//! Where the wlr desktop's virtual monitors come from.
//!
//! - Sway and Hyprland make virtual outputs themselves (`swaymsg
//!   create_output`, `hyprctl output create headless`): no root helper.
//! - Everywhere else (niri, labwc, Wayfire, ...): vkms, through framewall's
//!   helper ([`crate::vkms`]).
//!
//! FRAMEWALL_VIRTUAL=vkms uses vkms on Sway and Hyprland too.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use framewall_host_api::{user_error, Result};
use serde::Deserialize;

use crate::{util, vkms};

const T: Duration = Duration::from_secs(15);

/// Sway's IPC socket: $SWAYSOCK, else the one of a running Sway in the
/// runtime dir (a service may not have the variable).
pub fn sway_socket() -> Option<String> {
    if let Some(s) = util::env("SWAYSOCK") {
        if std::path::Path::new(&s).exists() {
            return Some(s);
        }
    }
    let uid = unsafe { libc::getuid() };
    let prefix = format!("sway-ipc.{uid}.");
    let mut found: Vec<PathBuf> = std::fs::read_dir(util::runtime_dir())
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n.starts_with(&prefix) && n.ends_with(".sock") && util::alive(n.split('.').nth(2).unwrap_or(""))
        })
        .collect();
    found.sort();
    found.first().map(|p| p.to_string_lossy().into_owned())
}

/// Hyprland's instance: $HYPRLAND_INSTANCE_SIGNATURE, else the newest
/// running one in $XDG_RUNTIME_DIR/hypr.
pub fn hyprland_signature() -> Option<String> {
    if let Some(s) = util::env("HYPRLAND_INSTANCE_SIGNATURE") {
        return Some(s);
    }
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(util::runtime_dir().join("hypr"))
        .ok()?
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    dirs.into_iter().map(|(_, d)| d).find_map(|d| {
        let lock = std::fs::read_to_string(d.join("hyprland.lock")).ok()?;
        let pid = lock.split_whitespace().next()?;
        if !(util::alive(pid) && d.join(".socket.sock").exists()) {
            return None;
        }
        Some(d.file_name()?.to_string_lossy().into_owned())
    })
}

pub enum Virtuals {
    Vkms,
    Sway { sock: String },
    Hyprland { signature: String },
}

pub const HYPR_PREFIX: &str = "FRAMEWALL-";

#[derive(Deserialize)]
struct NamedOutput {
    name: String,
}

#[derive(Deserialize)]
struct HyprMonitor {
    name: String,
    #[serde(default)]
    width: i32,
    #[serde(default)]
    height: i32,
}

/// Sway's outputs (names) from `swaymsg -t get_outputs -r`.
pub fn parse_sway_outputs(json: &str) -> Result<Vec<String>> {
    let v: Vec<NamedOutput> = serde_json::from_str(json).map_err(|e| user_error(format!("swaymsg: {e}")))?;
    Ok(v.into_iter().map(|o| o.name).collect())
}

/// Hyprland's monitors (name, size) from `hyprctl -j monitors all`.
pub fn parse_hypr_monitors(json: &str) -> Result<Vec<(String, i32, i32)>> {
    let v: Vec<HyprMonitor> = serde_json::from_str(json).map_err(|e| user_error(format!("hyprctl: {e}")))?;
    Ok(v.into_iter().map(|m| (m.name, m.width, m.height)).collect())
}

fn sway_state() -> PathBuf {
    util::runtime_dir().join("framewall-sway-outputs")
}

impl Virtuals {
    /// The virtual monitor source for the running compositor.
    pub fn pick() -> Virtuals {
        let force_vkms = util::env("FRAMEWALL_VIRTUAL").map(|v| v.eq_ignore_ascii_case("vkms")).unwrap_or(false);
        if !force_vkms && util::env("NIRI_SOCKET").is_none() {
            if let Some(signature) = hyprland_signature() {
                return Virtuals::Hyprland { signature };
            }
            if let Some(sock) = sway_socket() {
                return Virtuals::Sway { sock };
            }
        }
        Virtuals::Vkms
    }

    pub fn label(&self) -> &'static str {
        match self {
            Virtuals::Vkms => "vkms",
            Virtuals::Sway { .. } => "Sway headless outputs",
            Virtuals::Hyprland { .. } => "Hyprland headless outputs",
        }
    }

    fn swaymsg(sock: &str, args: &[&str]) -> Result<std::process::Output> {
        util::run_env("swaymsg", args, &[("SWAYSOCK", sock)], T)
    }

    fn hyprctl(sig: &str, args: &[&str]) -> Result<std::process::Output> {
        util::run_env("hyprctl", args, &[("HYPRLAND_INSTANCE_SIGNATURE", sig)], T)
    }

    fn sway_outputs(sock: &str) -> Result<Vec<String>> {
        let o = Self::swaymsg(sock, &["-t", "get_outputs", "-r"])?;
        if !o.status.success() {
            return Err(user_error(format!("swaymsg failed: {}", util::complaint(&o))));
        }
        parse_sway_outputs(&util::stdout(&o))
    }

    fn hypr_monitors(sig: &str) -> Result<Vec<(String, i32, i32)>> {
        let o = Self::hyprctl(sig, &["-j", "monitors", "all"])?;
        if !o.status.success() {
            return Err(user_error(format!("hyprctl failed: {}", util::complaint(&o))));
        }
        parse_hypr_monitors(&util::stdout(&o))
    }

    /// framewall's virtual outputs that exist now.
    pub fn ours(&self) -> Vec<String> {
        match self {
            Virtuals::Vkms => vkms::connectors(false),
            Virtuals::Sway { .. } => {
                let mut v: Vec<String> =
                    std::fs::read_to_string(sway_state()).unwrap_or_default().split_whitespace().map(String::from).collect();
                util::sort_natural(&mut v);
                v
            }
            Virtuals::Hyprland { signature } => Self::hypr_monitors(signature)
                .map(|m| m.into_iter().map(|(n, _, _)| n).filter(|n| n.starts_with(HYPR_PREFIX)).collect())
                .unwrap_or_default(),
        }
    }

    pub fn add(&self, count: u32) -> Result<()> {
        match self {
            Virtuals::Vkms => vkms::plug(count),
            Virtuals::Sway { sock } => {
                let before = Self::sway_outputs(sock)?;
                let mut made: Vec<String> = Vec::new();
                let mut result = Ok(());
                for _ in 0..count {
                    let o = Self::swaymsg(sock, &["create_output"])?;
                    if !o.status.success() {
                        result = Err(user_error(format!(
                            "Sway couldn't create a virtual output: {}",
                            util::complaint(&o)
                        )));
                        break;
                    }
                    let mut new: Vec<String> = Self::sway_outputs(sock)?
                        .into_iter()
                        .filter(|n| !before.contains(n) && !made.contains(n))
                        .collect();
                    util::sort_natural(&mut new);
                    made.extend(new);
                }
                if !made.is_empty() {
                    std::fs::write(sway_state(), made.join("\n") + "\n")?;
                }
                result
            }
            Virtuals::Hyprland { signature } => {
                for i in 1..=count {
                    let name = format!("{HYPR_PREFIX}{i}");
                    let o = Self::hyprctl(signature, &["output", "create", "headless", &name])?;
                    if !o.status.success() || !util::stdout(&o).contains("ok") {
                        return Err(user_error(format!(
                            "Hyprland couldn't create a virtual output: {}",
                            util::complaint(&o)
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    /// The names the first `count` virtual outputs have (once they're up).
    pub fn expected(&self, count: u32) -> Vec<String> {
        match self {
            Virtuals::Vkms => vkms::connectors(true).into_iter().take(count as usize).collect(),
            Virtuals::Sway { .. } => self.ours().into_iter().take(count as usize).collect(),
            Virtuals::Hyprland { .. } => (1..=count).map(|i| format!("{HYPR_PREFIX}{i}")).collect(),
        }
    }

    pub fn remove(&self) -> Result<()> {
        match self {
            Virtuals::Vkms => {
                if vkms::available() {
                    vkms::unplug()?;
                }
            }
            Virtuals::Sway { sock } => {
                for name in self.ours() {
                    let _ = Self::swaymsg(sock, &["output", &name, "unplug"]);
                }
                let _ = std::fs::remove_file(sway_state());
            }
            Virtuals::Hyprland { signature } => {
                for name in self.ours() {
                    let _ = Self::hyprctl(signature, &["output", "remove", &name]);
                }
            }
        }
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        match self {
            Virtuals::Vkms => {
                if !vkms::available() {
                    return Err(user_error(
                        "framewall's virtual monitor helper isn't installed: run scripts/linux/install.sh and say yes to the vkms helper",
                    ));
                }
                Ok(())
            }
            Virtuals::Sway { sock } => Self::sway_outputs(sock).map(|_| ()),
            Virtuals::Hyprland { signature } => Self::hypr_monitors(signature).map(|_| ()),
        }
    }

    /// Sizes of virtual outputs that wlr-output-management lists without a
    /// mode (Hyprland's headless outputs).
    pub fn sizes(&self) -> HashMap<String, (i32, i32)> {
        match self {
            Virtuals::Hyprland { signature } => Self::hypr_monitors(signature)
                .map(|m| {
                    m.into_iter().filter(|(n, _, _)| n.starts_with(HYPR_PREFIX)).map(|(n, w, h)| (n, (w, h))).collect()
                })
                .unwrap_or_default(),
            _ => HashMap::new(),
        }
    }

    /// Hyprland: a mode it has never seen goes through its monitor rules
    /// rather than wlr-output-management: `keyword monitor` with a hyprlang
    /// config, hl.monitor{} with a Lua one (Hyprland 0.57+, where `keyword`
    /// is an "unknown request").
    pub fn hypr_set_mode(&self, name: &str, w: u32, h: u32, hz: u32, x: i32, y: i32) -> Result<bool> {
        let Virtuals::Hyprland { signature } = self else { return Ok(false) };
        let r = Self::hyprctl(signature, &["keyword", "monitor", &format!("{name},{w}x{h}@{hz},{x}x{y},1")])?;
        if r.status.success() && util::stdout(&r).trim() == "ok" {
            return Ok(true);
        }
        let lua =
            format!("hl.monitor({{output = \"{name}\", mode = \"{w}x{h}@{hz}\", position = \"{x}x{y}\", scale = 1}})");
        let r2 = Self::hyprctl(signature, &["eval", &lua])?;
        if r2.status.success() && util::stdout(&r2).trim() == "ok" {
            return Ok(true);
        }
        Err(user_error(format!(
            "Hyprland couldn't set {name} to {w}x{h}@{hz}: {}; {}",
            util::complaint(&r),
            util::complaint(&r2)
        )))
    }

    pub fn status(&self) -> String {
        match self {
            Virtuals::Vkms => {
                if !vkms::available() {
                    return "vkms helper: not installed".into();
                }
                match vkms::request("status") {
                    Ok(s) => match s.trim() {
                        "" => "vkms helper: ok".into(),
                        "absent" => "vkms helper: ready (no virtual monitors plugged)".into(),
                        s => match s.strip_prefix("connected=") {
                            Some(n) => format!("vkms helper: {n} virtual monitors plugged"),
                            None => format!("vkms helper: {s}"),
                        },
                    },
                    Err(e) => e.to_string(),
                }
            }
            _ => format!("virtual monitors: {}", self.label()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sway_json() {
        let j = r#"[{"id":3,"type":"output","name":"eDP-1","active":true,"rect":{"x":0,"y":0,"width":1920,"height":1080}},
                    {"name":"HEADLESS-1","active":true}]"#;
        assert_eq!(parse_sway_outputs(j).unwrap(), ["eDP-1", "HEADLESS-1"]);
        assert!(parse_sway_outputs("nope").is_err());
    }

    #[test]
    fn hypr_json() {
        let j = r#"[{"id":0,"name":"eDP-1","description":"BOE","width":2560,"height":1600,"refreshRate":165.0,"x":0,"y":0,"scale":1.25},
                    {"id":1,"name":"FRAMEWALL-1","width":1920,"height":1080,"x":2048,"y":0}]"#;
        assert_eq!(
            parse_hypr_monitors(j).unwrap(),
            [("eDP-1".to_string(), 2560, 1600), ("FRAMEWALL-1".to_string(), 1920, 1080)]
        );
    }
}
