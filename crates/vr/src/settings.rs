//! framewall-vr's settings: ~/.config/framewall-vr/settings.toml (see
//! settings.example.toml), written with every setting on the first run.
//! The panel settings also change live, from the headset's panel editor;
//! those changes are written back into the file, keeping its comments.
//!
//! The old ~/.config/framewall-vr.conf (KEY=VALUE) is imported on the first
//! run if it exists.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use framewall_proto::wall::Preset;
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::fwlog;
use crate::layout::Placement;

pub const TEMPLATE: &str = include_str!("../settings.example.toml");

/// 1920 pixels are this wide at size 1 (a 1080p monitor 1.25 m wide at 1.5 m).
const METERS_1920: f32 = 1.25;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub host: String,
    pub preset: Option<Preset>,
    /// 0 = automatic.
    pub bitrate_kbps: u32,
    pub audio: bool,
    pub quit_on_exit: bool,
    /// The room around the panels instead of the dark void.
    pub passthrough: bool,
    /// A smaller stream, sharp where you look.
    pub foveated: bool,
    pub foveated_scale: f32,
    pub fovea: f32,
    /// Every panel at once.
    pub size: f32,
    pub place: Placement,
    /// Panel name -> its own size.
    pub panel_size: BTreeMap<String, f32>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            host: String::new(),
            preset: None,
            bitrate_kbps: 0,
            audio: true,
            quit_on_exit: true,
            passthrough: false,
            foveated: false,
            foveated_scale: 0.7,
            fovea: 0.5,
            size: 1.0,
            place: Placement::default(),
            panel_size: BTreeMap::new(),
        }
    }
}

/// The settings that can be saved one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Size,
    Distance,
    Height,
    Gap,
    FaceHead,
    PanelSizes,
    Passthrough,
    Foveated,
    Host,
    Preset,
    BitrateKbps,
    Audio,
    QuitOnExit,
    FoveatedScale,
    Fovea,
}

#[cfg(test)]
pub const PANEL_KEYS: [Key; 6] = [
    Key::Size,
    Key::Distance,
    Key::Height,
    Key::Gap,
    Key::FaceHead,
    Key::PanelSizes,
];
const ALL_KEYS: [Key; 15] = [
    Key::Size,
    Key::Distance,
    Key::Height,
    Key::Gap,
    Key::FaceHead,
    Key::PanelSizes,
    Key::Passthrough,
    Key::Foveated,
    Key::Host,
    Key::Preset,
    Key::BitrateKbps,
    Key::Audio,
    Key::QuitOnExit,
    Key::FoveatedScale,
    Key::Fovea,
];

fn as_f32(v: &Value) -> Option<f32> {
    v.as_float()
        .map(|f| f as f32)
        .or_else(|| v.as_integer().map(|i| i as f32))
}

fn as_bool(v: &Value) -> Option<bool> {
    v.as_bool().or_else(|| match v.as_integer() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    })
}

/// A tidy number for the file.
fn num(v: f32) -> f64 {
    (v as f64 * 1000.0).round() / 1000.0
}

impl Settings {
    /// A panel's own size (1 unless set).
    pub fn panel_scale(&self, name: &str) -> f32 {
        self.panel_size.get(name).copied().unwrap_or(1.0)
    }

    pub fn set_size(&mut self, size: f32) {
        self.size = size;
        self.place.meters_1920 = METERS_1920 * size;
    }

    /// Applies one setting from the file; false if the key is unknown or the
    /// value doesn't fit.
    fn apply(&mut self, key: &str, v: &Value) -> bool {
        match key {
            "size" => match as_f32(v) {
                Some(f) if f > 0.05 => self.set_size(f),
                _ => return false,
            },
            "distance" => match as_f32(v) {
                Some(f) if f >= 0.3 => self.place.radius = f,
                _ => return false,
            },
            "height" => match as_f32(v) {
                Some(f) => self.place.height = f,
                _ => return false,
            },
            "gap" => match as_f32(v) {
                Some(f) if f >= 0.0 => self.place.gap = f,
                _ => return false,
            },
            "face_head" => match as_bool(v) {
                Some(b) => self.place.face_head = b,
                _ => return false,
            },
            "host" => match v.as_str() {
                Some(s) => self.host = s.trim().to_string(),
                _ => return false,
            },
            "preset" => match v.as_str().map(str::trim) {
                Some("") => self.preset = None,
                Some(s) => match s.parse() {
                    Ok(p) => self.preset = Some(p),
                    Err(e) => {
                        fwlog!("settings: {e}");
                        return false;
                    }
                },
                _ => return false,
            },
            "bitrate_kbps" => match v.as_integer() {
                Some(n) if (0..=2_000_000).contains(&n) => self.bitrate_kbps = n as u32,
                _ => return false,
            },
            "audio" => match as_bool(v) {
                Some(b) => self.audio = b,
                _ => return false,
            },
            "quit_on_exit" => match as_bool(v) {
                Some(b) => self.quit_on_exit = b,
                _ => return false,
            },
            "passthrough" => match as_bool(v) {
                Some(b) => self.passthrough = b,
                _ => return false,
            },
            "foveated" => match as_bool(v) {
                Some(b) => self.foveated = b,
                _ => return false,
            },
            "foveated_scale" => match as_f32(v) {
                Some(f) if (0.3..=1.0).contains(&f) => self.foveated_scale = f,
                _ => return false,
            },
            "fovea" => match as_f32(v) {
                Some(f) if (0.2..=0.8).contains(&f) => self.fovea = f,
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    fn apply_doc(&mut self, doc: &DocumentMut) {
        for (k, item) in doc.iter() {
            if k == "panel_size" {
                let Some(t) = item.as_table_like() else {
                    fwlog!("settings: panel_size should be a table");
                    continue;
                };
                for (name, item) in t.iter() {
                    match item.as_value().and_then(as_f32) {
                        Some(f) if f > 0.05 => {
                            self.panel_size.insert(name.to_string(), f);
                        }
                        _ => fwlog!("settings: ignoring panel_size \"{name}\""),
                    }
                }
                continue;
            }
            match item.as_value() {
                Some(v) if self.apply(k, v) => {}
                Some(v) => fwlog!("settings: ignoring {k} = {}", v.to_string().trim()),
                None => fwlog!("settings: unknown section [{k}]"),
            }
        }
    }

    fn value(&self, key: Key) -> (&'static str, Value) {
        match key {
            Key::Size => ("size", num(self.size).into()),
            Key::Distance => ("distance", num(self.place.radius).into()),
            Key::Height => ("height", num(self.place.height).into()),
            Key::Gap => ("gap", num(self.place.gap).into()),
            Key::FaceHead => ("face_head", self.place.face_head.into()),
            Key::Passthrough => ("passthrough", self.passthrough.into()),
            Key::Foveated => ("foveated", self.foveated.into()),
            Key::Host => ("host", self.host.as_str().into()),
            Key::Preset => (
                "preset",
                self.preset
                    .map(|p| p.to_string())
                    .unwrap_or_default()
                    .into(),
            ),
            Key::BitrateKbps => ("bitrate_kbps", (self.bitrate_kbps as i64).into()),
            Key::Audio => ("audio", self.audio.into()),
            Key::QuitOnExit => ("quit_on_exit", self.quit_on_exit.into()),
            Key::FoveatedScale => ("foveated_scale", num(self.foveated_scale).into()),
            Key::Fovea => ("fovea", num(self.fovea).into()),
            Key::PanelSizes => unreachable!("a table"),
        }
    }
}

/// Replaces a value, keeping its comment.
fn set_value(t: &mut Table, key: &str, v: Value) {
    if let Some(old) = t.get_mut(key).and_then(Item::as_value_mut) {
        let decor = old.decor().clone();
        *old = v;
        *old.decor_mut() = decor;
    } else {
        t.insert(key, Item::Value(v));
    }
}

pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => home().join(".config"),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn app_dir() -> PathBuf {
    config_dir().join("framewall-vr")
}

pub fn default_path() -> PathBuf {
    app_dir().join("settings.toml")
}

fn old_path() -> PathBuf {
    config_dir().join("framewall-vr.conf")
}

/// The file's modification time, to notice edits.
pub fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Reads the settings, creating the file (from the old one if there is one)
/// if it's missing.
pub fn load(path: &Path) -> Settings {
    if !path.exists() {
        create(path, &old_path());
    }
    read(path)
}

/// Reads the settings file as it is (defaults for what's missing).
pub fn read(path: &Path) -> Settings {
    let mut s = Settings::default();
    match std::fs::read_to_string(path).map(|t| t.parse::<DocumentMut>()) {
        Ok(Ok(doc)) => s.apply_doc(&doc),
        Ok(Err(e)) => fwlog!("settings: {}: {e}; using the defaults", path.display()),
        Err(e) => fwlog!(
            "settings: can't read {}: {e}; using the defaults",
            path.display()
        ),
    }
    s
}

fn create(path: &Path, old: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let imported = std::fs::read_to_string(old).ok().map(|t| import_old(&t));
    if let Err(e) = write_atomic(path, TEMPLATE) {
        fwlog!("settings: can't create {}: {e}", path.display());
        return;
    }
    match imported {
        Some(s) => {
            if let Err(e) = save(path, &s, &ALL_KEYS) {
                fwlog!("settings: can't save the imported settings: {e}");
            }
            fwlog!(
                "settings: created {} from {}",
                path.display(),
                old.display()
            );
        }
        None => fwlog!("settings: created {}", path.display()),
    }
}

/// Settings from the old KEY=VALUE file.
pub fn import_old(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
        let f = v.parse::<f32>().ok();
        let on = v == "1";
        match (k, f) {
            ("SIZE", Some(f)) if f > 0.05 => s.set_size(f),
            ("DISTANCE", Some(f)) if f >= 0.3 => s.place.radius = f,
            ("HEIGHT", Some(f)) => s.place.height = f,
            ("GAP", Some(f)) if f >= 0.0 => s.place.gap = f,
            ("FACE_HEAD", _) => s.place.face_head = on,
            ("SCREENS_SIZE", Some(f)) if f > 0.05 => {
                s.panel_size.insert("Screens".into(), f);
            }
            ("BITRATE_KBPS", Some(f)) if f > 0.0 => s.bitrate_kbps = f as u32,
            ("AUDIO", _) => s.audio = v != "0",
            ("QUIT_ON_EXIT", _) => s.quit_on_exit = v != "0",
            ("PASSTHROUGH", _) => s.passthrough = on,
            ("FOVEATED", _) => s.foveated = on,
            ("FOVEATED_SCALE", Some(f)) if (0.3..=1.0).contains(&f) => s.foveated_scale = f,
            ("FOVEA", Some(f)) if (0.2..=0.8).contains(&f) => s.fovea = f,
            ("HOST", _) => s.host = v.to_string(),
            ("APP", _) => s.preset = preset_from_app(v),
            _ => {
                // VIRTUALn_SIZE
                if let (Some(n), Some(f)) = (
                    k.strip_prefix("VIRTUAL")
                        .and_then(|r| r.strip_suffix("_SIZE")),
                    f,
                ) {
                    if n.parse::<u32>().is_ok() && f > 0.05 {
                        s.panel_size.insert(format!("Virtual {n}"), f);
                    }
                }
            }
        }
    }
    s
}

/// "Wall 2x1920x1080@144 row +2560x1440 (6400x1440)" (an old app name) ->
/// the preset "2 1920x1080 144".
fn preset_from_app(app: &str) -> Option<Preset> {
    let first = app.strip_prefix("Wall ")?.split_whitespace().next()?;
    let (size, hz) = first.split_once('@')?;
    let (count, wh) = size.split_once('x')?;
    format!("{count} {wh} {hz}").parse().ok()
}

/// Writes these settings into the file, keeping everything else (comments,
/// other settings).
pub fn save(path: &Path, s: &Settings, keys: &[Key]) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| TEMPLATE.to_string());
    let mut doc = text
        .parse::<DocumentMut>()
        .unwrap_or_else(|_| TEMPLATE.parse().unwrap());
    for &k in keys {
        if k == Key::PanelSizes {
            if !doc.contains_table("panel_size") {
                doc.insert("panel_size", Item::Table(Table::new()));
            }
            let t = doc["panel_size"]
                .as_table_mut()
                .expect("panel_size is a table");
            for (name, &v) in &s.panel_size {
                set_value(t, name, num(v).into());
            }
            continue;
        }
        let (name, v) = s.value(k);
        set_value(doc.as_table_mut(), name, v);
    }
    write_atomic(path, &doc.to_string())
}

/// Writes a new file and renames it over the old one, so a reader never
/// sees half a file.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("toml.new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("framewall-vr-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn template_is_the_defaults() {
        let doc: DocumentMut = TEMPLATE.parse().unwrap();
        let mut s = Settings::default();
        s.apply_doc(&doc);
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn created_then_saved_keeping_comments() {
        let d = tmpdir("save");
        let path = d.join("settings.toml");
        let mut s = load(&path);
        assert!(path.exists());
        s.set_size(1.25);
        s.place.gap = 0.05;
        s.panel_size.insert("Virtual 2".into(), 1.4);
        s.panel_size.insert("Screens".into(), 0.8);
        save(&path, &s, &PANEL_KEYS).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("size = 1.25          # every panel at once"),
            "{text}"
        );
        assert!(text.contains("\"Virtual 2\" = 1.4"));
        let back = read(&path);
        assert_eq!(back, s);
        assert!((back.place.meters_1920 - 1.5625).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_values_are_ignored() {
        let mut s = Settings::default();
        let doc: DocumentMut = "distance = 0.1\ngap = 0.1\nfovea = 2\nface_head = 1\npreset = \"2 1920x1080 144\"\nwhat = 3\n"
            .parse()
            .unwrap();
        s.apply_doc(&doc);
        assert_eq!(s.place.radius, 1.5);
        assert_eq!(s.place.gap, 0.1);
        assert_eq!(s.fovea, 0.5);
        assert!(s.place.face_head);
        assert_eq!(s.preset.unwrap().hz, 144);
    }

    #[test]
    fn old_conf_is_imported() {
        let old = "SIZE=1.2            # every panel\nSCREENS_SIZE=0.9\nVIRTUAL2_SIZE=1.3\nDISTANCE=2\nFACE_HEAD=1\n\
                   APP=\"Wall 2x1920x1080@144 row +2560x1440 (6400x1440)\"\nBITRATE_KBPS=\"\"\nAUDIO=0\nHOST=\"desk wall\"\n\
                   PASSTHROUGH=1\nFOVEATED=1\nFOVEA=0.6\n";
        let d = tmpdir("import");
        let old_path = d.join("framewall-vr.conf");
        std::fs::write(&old_path, old).unwrap();
        let path = d.join("framewall-vr").join("settings.toml");
        create(&path, &old_path);
        let s = read(&path);
        assert!((s.size - 1.2).abs() < 1e-6);
        assert_eq!(s.panel_scale("Screens"), 0.9);
        assert_eq!(s.panel_scale("Virtual 2"), 1.3);
        assert_eq!(s.panel_scale("Virtual 1"), 1.0);
        assert_eq!(s.place.radius, 2.0);
        assert!(s.place.face_head && s.passthrough && s.foveated && !s.audio);
        assert_eq!(s.preset, Some("2 1920x1080 144".parse().unwrap()));
        assert_eq!(s.bitrate_kbps, 0);
        assert_eq!(s.host, "desk wall");
        assert!((s.fovea - 0.6).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&d);
    }
}
