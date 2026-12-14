//! framewall's host settings: config.toml, its defaults and where things
//! live.
//!
//! Linux:   ~/.config/framewall/config.toml
//! Windows: %APPDATA%\framewall\config.toml
//!
//! The same folder holds the host's key (identity.key), the paired headsets
//! (paired.toml) and the log.

use std::path::{Path, PathBuf};

use framewall_proto::wall::Preset;
use serde::Deserialize;

pub const DEFAULT_PRESETS: [&str; 4] = ["2 1920x1080 144", "2 1920x1080 120", "2 1920x1080 108", "2 1920x1080 90"];

/// The settings folder.
pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData/Roaming"));
        base.join("framewall")
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"));
        base.join("framewall")
    }
}

pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// Where the service keeps runtime files (the control socket, state of
/// virtual monitors): $XDG_RUNTIME_DIR on Linux, the config folder on Windows.
pub fn runtime_dir() -> PathBuf {
    if cfg!(windows) {
        return config_dir();
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe_getuid())))
}

#[cfg(unix)]
fn unsafe_getuid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}
#[cfg(not(unix))]
fn unsafe_getuid() -> u32 {
    0
}

fn default_name() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_else(|| "framewall".into());
    format!("{} wall", host.trim().split('.').next().unwrap_or("framewall"))
}

#[derive(Clone, Debug)]
pub struct Config {
    /// How this PC shows up in the headset. Default "<computer name> wall".
    pub name: String,
    /// TCP (control) and UDP (media) port.
    pub port: u16,
    /// auto | vaapi | nvenc | vulkan | software (Linux);
    /// auto | nvenc | amf | qsv | software (Windows).
    pub encoder: String,
    /// Linux: the GPU's render node; Windows: its name as in Task Manager.
    pub adapter: String,
    /// Linux, vaapi: speed | balanced | quality | auto.
    pub vaapi_quality: String,
    /// Reed-Solomon parity shards per 100 video shards.
    pub fec_percent: u32,
    /// Physical screens in the wall: all | primary | "NAME NAME..." | none.
    pub physical: String,
    pub presets: Vec<Preset>,
    /// The highest video bitrate the host will use (the headset asks for
    /// one, or the host picks one from the stream size).
    pub max_bitrate_kbps: u32,
    /// Stream the PC's sound.
    pub audio: bool,
    /// The file it was read from.
    pub path: Option<PathBuf>,
    /// Settings that were ignored (from older versions), for a warning.
    pub ignored: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            name: default_name(),
            port: framewall_proto::DEFAULT_PORT,
            encoder: "auto".into(),
            adapter: String::new(),
            vaapi_quality: "speed".into(),
            fec_percent: 20,
            physical: "all".into(),
            presets: DEFAULT_PRESETS.iter().map(|p| p.parse().unwrap()).collect(),
            max_bitrate_kbps: 200_000,
            audio: true,
            path: None,
            ignored: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StrOrList {
    One(String),
    Many(Vec<String>),
}

impl StrOrList {
    fn into_vec(self) -> Vec<String> {
        match self {
            StrOrList::One(s) => vec![s],
            StrOrList::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IntOrStr {
    Int(i64),
    Str(String),
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: Option<String>,
    port: Option<u16>,
    encoder: Option<String>,
    adapter: Option<String>,
    vaapi_quality: Option<String>,
    fec_percent: Option<IntOrStr>,
    physical: Option<StrOrList>,
    presets: Option<StrOrList>,
    max_bitrate_kbps: Option<u32>,
    audio: Option<bool>,
    // From the Sunshine-based versions: read and ignored.
    sunshine: Option<toml::Value>,
    sunshine_dir: Option<toml::Value>,
    extra_sunshine_config: Option<toml::Value>,
}

impl Config {
    pub fn default_path() -> PathBuf {
        config_dir().join("config.toml")
    }

    /// Reads config.toml (`path`, else the default one). A missing file
    /// gives the defaults.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config> {
        let path = path.map(PathBuf::from).unwrap_or_else(Config::default_path);
        let mut cfg = Config::default();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
            Err(e) => anyhow::bail!("can't read {}: {e}", path.display()),
        };
        cfg.apply(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        cfg.path = Some(path);
        Ok(cfg)
    }

    /// Applies config.toml text over the current values.
    pub fn apply(&mut self, text: &str) -> anyhow::Result<()> {
        let raw: Raw = toml::from_str(text)?;
        if let Some(v) = raw.name {
            self.name = v;
        }
        if let Some(v) = raw.port {
            self.port = v;
        }
        if let Some(v) = raw.encoder {
            self.encoder = v.trim().to_lowercase();
        }
        if let Some(v) = raw.adapter {
            self.adapter = v;
        }
        if let Some(v) = raw.vaapi_quality {
            self.vaapi_quality = v.trim().to_lowercase();
        }
        match raw.fec_percent {
            Some(IntOrStr::Int(v)) => self.fec_percent = v.clamp(0, 200) as u32,
            Some(IntOrStr::Str(s)) if s.trim().is_empty() => {}
            Some(IntOrStr::Str(s)) => self.fec_percent = s.trim().parse::<u32>()?.min(200),
            None => {}
        }
        if let Some(v) = raw.physical {
            self.physical = v.into_vec().join(" ");
        }
        if let Some(v) = raw.presets {
            self.presets = v.into_vec().iter().map(|p| p.parse()).collect::<Result<_, String>>().map_err(anyhow::Error::msg)?;
        }
        if let Some(v) = raw.max_bitrate_kbps {
            self.max_bitrate_kbps = v.clamp(1000, 2_000_000);
        }
        if let Some(v) = raw.audio {
            self.audio = v;
        }
        for (k, v) in [
            ("sunshine", raw.sunshine.is_some()),
            ("sunshine_dir", raw.sunshine_dir.is_some()),
            ("extra_sunshine_config", raw.extra_sunshine_config.is_some()),
        ] {
            if v {
                self.ignored.push(k.to_string());
            }
        }
        Ok(())
    }

    /// The paired headsets' file.
    pub fn paired_path(&self) -> PathBuf {
        self.dir().join("paired.toml")
    }
    pub fn identity_path(&self) -> PathBuf {
        self.dir().join("identity.key")
    }
    pub fn log_path(&self) -> PathBuf {
        self.dir().join("framewall.log")
    }
    /// The folder of the config file (the default folder when there is none).
    pub fn dir(&self) -> PathBuf {
        self.path.as_ref().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_else(config_dir)
    }
}

/// The example config, written by `framewall install` when there's none.
pub const EXAMPLE: &str = include_str!("../config.example.toml");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_parses() {
        let mut c = Config::default();
        c.apply(EXAMPLE).unwrap();
        assert_eq!(c.presets.len(), 4);
        assert!(c.ignored.is_empty());
    }

    #[test]
    fn old_config_still_loads() {
        let mut c = Config::default();
        c.apply(
            "port = 48389\nsunshine = \"/x\"\nfec_percent = \"\"\nphysical = [\"DP-1\", \"DP-2\"]\npresets = \"1 1280x720 60\"\n",
        )
        .unwrap();
        assert_eq!(c.ignored, vec!["sunshine"]);
        assert_eq!(c.physical, "DP-1 DP-2");
        assert_eq!(c.presets.len(), 1);
        assert_eq!(c.fec_percent, 20);
    }

    #[test]
    fn unknown_key_fails() {
        assert!(Config::default().apply("colour = 1").is_err());
    }
}
