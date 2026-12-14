//! KDE Plasma 6 (Wayland).
//!
//! - Screens are read and moved with kscreen-doctor (one call for all moves).
//! - Virtual monitors: KWin's own, asked for over zkde_screencast_unstable_v1
//!   (`stream_virtual_output`): each lives as long as its stream object, so
//!   the service keeps the Wayland connection open while the wall is up.
//!   KWin only offers that interface to programs a .desktop file allows
//!   (`X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1`, written by
//!   `framewall install`). Without it: krfb-virtualmonitor, in an empty
//!   network namespace (its VNC server then can't be reached).
//! - Capture: zkde_screencast `stream_region` of the wall's rectangle.

use std::time::Duration;

use framewall_host_api::{user_error, CaptureSpec, Desktop, Preset, Result, Screen};
use serde::Deserialize;
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use crate::util;

/// zkde_screencast_unstable_v1, from plasma-wayland-protocols.
#[allow(dead_code, non_camel_case_types, non_upper_case_globals, clippy::all)]
pub mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/zkde-screencast-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/zkde-screencast-unstable-v1.xml");
}

use protocol::zkde_screencast_stream_unstable_v1::{self as zstream, ZkdeScreencastStreamUnstableV1};
use protocol::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

const T: Duration = Duration::from_secs(30);
/// What KWin calls the virtual outputs framewall asks for ("Virtual-" + name).
const PREFIX: &str = "Virtual-wall";

// ---- kscreen-doctor ----------------------------------------------------------

#[derive(Deserialize)]
struct Doc {
    #[serde(default)]
    outputs: Vec<KOutput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KOutput {
    name: String,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default = "yes")]
    connected: bool,
    #[serde(default)]
    pos: KPos,
    #[serde(default)]
    scale: Option<f64>,
    #[serde(default)]
    rotation: Option<i64>,
    #[serde(default)]
    current_mode_id: Option<serde_json::Value>,
    #[serde(default)]
    modes: Vec<KMode>,
    #[serde(default)]
    priority: Option<i64>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, Default)]
struct KPos {
    x: i32,
    y: i32,
}

#[derive(Deserialize)]
struct KMode {
    id: serde_json::Value,
    size: KSize,
}

#[derive(Deserialize)]
struct KSize {
    width: i32,
    height: i32,
}

fn id_str(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `kscreen-doctor -j` as [`Screen`]s. `extra`: outputs to treat as
/// physical (a test hook: FRAMEWALL_EXTRA_PHYSICAL).
pub fn parse_screens(json: &str, extra: &[String]) -> Result<Vec<Screen>> {
    let doc: Doc = serde_json::from_str(json).map_err(|e| user_error(format!("kscreen-doctor -j: {e}")))?;
    let mut out = Vec::new();
    let mut priority = Vec::new();
    for o in doc.outputs {
        // KWin leaves "enabled" out for virtual outputs: missing = true.
        if !(o.enabled && o.connected) {
            continue;
        }
        let Some(cur) = o.current_mode_id.as_ref().map(id_str) else { continue };
        let Some(mode) = o.modes.iter().find(|m| id_str(&m.id) == cur) else { continue };
        let (mut w, mut h) = (mode.size.width, mode.size.height);
        if matches!(o.rotation, Some(2 | 8)) {
            // rotated left / right
            std::mem::swap(&mut w, &mut h);
        }
        let scale = o.scale.filter(|s| *s > 0.0).unwrap_or(1.0);
        out.push(Screen {
            x: o.pos.x,
            y: o.pos.y,
            width: (w as f64 / scale).round() as i32,
            height: (h as f64 / scale).round() as i32,
            scale,
            physical: !o.name.starts_with("Virtual-") || extra.contains(&o.name),
            primary: false,
            label: String::new(),
            ours: o.name.starts_with(PREFIX),
            name: o.name,
        });
        priority.push(o.priority.filter(|p| *p > 0).unwrap_or(99));
    }
    // The primary screen: KWin's priority 1.
    if let Some(i) = (0..out.len()).filter(|&i| out[i].physical).min_by_key(|&i| priority[i]) {
        out[i].primary = true;
    }
    Ok(out)
}

/// kscreen-doctor's arguments for one configuration.
pub fn position_args(positions: &[(String, i32, i32)], preset: Option<&Preset>, virtual_names: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    for (name, x, y) in positions {
        args.push(format!("output.{name}.position.{x},{y}"));
        if let Some(p) = preset {
            if virtual_names.contains(name) && p.hz != 60 {
                args.push(format!("output.{name}.mode.{}x{}@{}", p.width, p.height, p.hz));
            }
        }
    }
    args
}

fn kscreen_json() -> Result<String> {
    let o = util::run("kscreen-doctor", &["-j"], T)?;
    if !o.status.success() {
        return Err(user_error(format!("kscreen-doctor failed: {}", util::complaint(&o))));
    }
    Ok(util::stdout(&o))
}

// ---- KWin's virtual outputs ----------------------------------------------------

#[derive(Default)]
struct ZState {
    screencast: Option<(u32, u32)>, // global name, version
    created: Vec<(u32, u32)>,       // (stream index, node)
    failed: Vec<(u32, String)>,
    closed: Vec<u32>,
}

/// framewall's virtual outputs, as KWin stream objects.
struct KwinVirtuals {
    _conn: Connection,
    queue: EventQueue<ZState>,
    state: ZState,
    screencast: ZkdeScreencastUnstableV1,
    streams: Vec<ZkdeScreencastStreamUnstableV1>,
}

impl KwinVirtuals {
    /// None: KWin doesn't offer zkde_screencast to this program (or isn't
    /// new enough for virtual outputs).
    fn connect() -> Result<Option<KwinVirtuals>> {
        let conn = crate::wayland::connect()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut state = ZState::default();
        queue.roundtrip(&mut state).map_err(|e| user_error(format!("Wayland: {e}")))?;
        let Some((name, version)) = state.screencast else { return Ok(None) };
        if version < 2 {
            return Ok(None);
        }
        let screencast: ZkdeScreencastUnstableV1 = registry.bind(name, version.min(4), &qh, ());
        Ok(Some(KwinVirtuals { _conn: conn, queue, state, screencast, streams: Vec::new() }))
    }

    fn add(&mut self, preset: &Preset) -> Result<()> {
        let qh = self.queue.handle();
        let first = self.streams.len() as u32;
        for i in 0..preset.count {
            let idx = first + i;
            let name = format!("wall{}", idx + 1);
            // hidden pointer: nothing reads these streams (the wall is
            // captured with stream_region).
            let stream = if self.screencast.version() >= 4 {
                self.screencast.stream_virtual_output_with_description(
                    name,
                    format!("framewall {}", idx + 1),
                    preset.width as i32,
                    preset.height as i32,
                    1.0,
                    1,
                    &qh,
                    idx,
                )
            } else {
                self.screencast.stream_virtual_output(name, preset.width as i32, preset.height as i32, 1.0, 1, &qh, idx)
            };
            self.streams.push(stream);
        }
        for _ in 0..50 {
            self.queue.roundtrip(&mut self.state).map_err(|e| user_error(format!("Wayland: {e}")))?;
            if let Some((_, e)) = self.state.failed.first() {
                return Err(user_error(format!("KWin refused a virtual monitor: {e}")));
            }
            if self.state.created.len() >= self.streams.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn remove(&mut self) {
        for s in self.streams.drain(..) {
            s.close();
        }
        let _ = self.queue.roundtrip(&mut self.state);
        self.state.created.clear();
        self.state.failed.clear();
        self.state.closed.clear();
    }
}

impl Drop for KwinVirtuals {
    fn drop(&mut self) {
        self.remove();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ZState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            if interface == ZkdeScreencastUnstableV1::interface().name {
                state.screencast = Some((name, version));
            }
        }
    }
}

impl Dispatch<ZkdeScreencastUnstableV1, ()> for ZState {
    fn event(
        _: &mut Self,
        _: &ZkdeScreencastUnstableV1,
        _: <ZkdeScreencastUnstableV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, u32> for ZState {
    fn event(
        state: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: zstream::Event,
        idx: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zstream::Event::Created { node } => state.created.push((*idx, node)),
            zstream::Event::Failed { error } => state.failed.push((*idx, error)),
            zstream::Event::Closed => state.closed.push(*idx),
            _ => {}
        }
    }
}

// ---- the desktop -------------------------------------------------------------

enum Source {
    /// Not decided yet (decided on first use).
    Unknown,
    Kwin(KwinVirtuals),
    Krfb,
}

pub struct KWinDesktop {
    source: Source,
}

impl Default for KWinDesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl KWinDesktop {
    pub fn new() -> KWinDesktop {
        KWinDesktop { source: Source::Unknown }
    }

    fn source(&mut self) -> Result<&mut Source> {
        if matches!(self.source, Source::Unknown) {
            self.source = match KwinVirtuals::connect()? {
                Some(v) => Source::Kwin(v),
                None => Source::Krfb,
            };
        }
        Ok(&mut self.source)
    }

    fn source_label(&mut self) -> &'static str {
        match self.source() {
            Ok(Source::Kwin(_)) => "KWin virtual outputs",
            Ok(_) => "krfb-virtualmonitor",
            Err(_) => "unknown (no Wayland connection)",
        }
    }

    /// krfb-virtualmonitor also serves each virtual monitor over VNC, on
    /// every network interface, guarded by a password VNC cuts to 8
    /// characters. framewall only needs the monitor, so krfb runs in its
    /// own empty network namespace: nothing (not even this PC) can reach
    /// its VNC port. KWin, PipeWire and D-Bus are reached through socket
    /// files, which a network namespace doesn't affect.
    fn sandbox() -> Vec<&'static str> {
        let cmd = ["unshare", "--user", "--map-current-user", "--net"];
        let ok = util::run("unshare", &["--user", "--map-current-user", "--net", "true"], Duration::from_secs(5))
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            cmd.to_vec()
        } else {
            Vec::new()
        }
    }

    fn wait_for(names: &[String]) -> Result<bool> {
        Ok(util::wait_for(Duration::from_secs(15), Duration::from_millis(200), || {
            let screens = parse_screens(&kscreen_json()?, &[])?;
            Ok(names.iter().all(|n| screens.iter().any(|s| s.name == *n)).then_some(()))
        })?
        .is_some())
    }

    fn add_krfb(preset: &Preset) -> Result<Vec<String>> {
        let sandbox = Self::sandbox();
        let mut names = Vec::new();
        for i in 1..=preset.count {
            let mut pw = [0u8; 12];
            getrandom(&mut pw);
            let password: String = pw.iter().map(|b| format!("{b:02x}")).collect();
            let unit = format!("--unit=framewall-vmon{i}");
            let res = format!("{}x{}", preset.width, preset.height);
            let port = (5910 + i).to_string();
            let name = format!("wall{i}");
            let mut args: Vec<&str> = vec!["--user", "--quiet", "--collect", &unit];
            args.extend(sandbox.iter().copied());
            args.extend([
                "krfb-virtualmonitor",
                "--name",
                &name,
                "--resolution",
                &res,
                "--scale",
                "1",
                "--password",
                &password,
                "--port",
                &port,
            ]);
            let o = util::run("systemd-run", &args, T)?;
            if !o.status.success() {
                return Err(user_error(format!("couldn't start krfb-virtualmonitor: {}", util::complaint(&o))));
            }
            names.push(format!("{PREFIX}{i}"));
        }
        Ok(names)
    }
}

fn getrandom(buf: &mut [u8]) {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = std::io::Read::read_exact(&mut f, buf);
    }
}

impl Desktop for KWinDesktop {
    fn name(&self) -> &'static str {
        "kwin"
    }

    fn label(&self) -> String {
        "KWin".into()
    }

    fn check(&mut self) -> Result<()> {
        if util::which("kscreen-doctor").is_none() {
            return Err(user_error("kscreen-doctor not found (install kscreen)"));
        }
        if matches!(self.source()?, Source::Krfb) && util::which("krfb-virtualmonitor").is_none() {
            return Err(user_error(
                "KWin doesn't let framewall make virtual monitors (run `framewall install` again: it writes \
                 ~/.local/share/applications/framewall-kwin.desktop, then log out and in), and krfb-virtualmonitor \
                 isn't installed either (install krfb)",
            ));
        }
        Ok(())
    }

    fn screens(&mut self) -> Result<Vec<Screen>> {
        let extra: Vec<String> =
            util::env("FRAMEWALL_EXTRA_PHYSICAL").unwrap_or_default().split_whitespace().map(String::from).collect();
        parse_screens(&kscreen_json()?, &extra)
    }

    fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>> {
        let names: Vec<String> = (1..=preset.count).map(|i| format!("{PREFIX}{i}")).collect();
        let added = match self.source()? {
            Source::Kwin(v) => v.add(preset).map(|_| names.clone()),
            _ => Self::add_krfb(preset),
        };
        let names = match added {
            Ok(n) => n,
            Err(e) => {
                let _ = self.remove_virtuals();
                return Err(e);
            }
        };
        if !Self::wait_for(&names)? {
            let _ = self.remove_virtuals();
            return Err(user_error(format!(
                "KWin's virtual monitors ({}) never appeared{}",
                names.join(" "),
                if matches!(self.source, Source::Krfb) { " (journalctl --user -u 'framewall-vmon*')" } else { "" }
            )));
        }
        if preset.hz != 60 {
            // Virtual outputs start at 60 Hz; other rates are a KWin custom mode.
            for n in &names {
                let arg = format!("output.{n}.addCustomMode.{}.{}.{}.full", preset.width, preset.height, preset.hz * 1000);
                let _ = util::run("kscreen-doctor", &[&arg], T);
            }
        }
        Ok(names)
    }

    fn remove_virtuals(&mut self) -> Result<()> {
        if let Source::Kwin(v) = &mut self.source {
            v.remove();
        }
        // krfb from this or an earlier run of the service
        let _ = util::run("systemctl", &["--user", "stop", "framewall-vmon*.service"], T);
        Ok(())
    }

    fn apply_positions(
        &mut self,
        positions: &[(String, i32, i32)],
        preset: Option<&Preset>,
        virtual_names: &[String],
    ) -> Result<()> {
        // One call: KWin reshuffles screens moved one at a time.
        let args = position_args(positions, preset, virtual_names);
        if !args.is_empty() {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let o = util::run("kscreen-doctor", &refs, T)?;
            if !o.status.success() {
                return Err(user_error(format!("kscreen-doctor couldn't arrange the screens: {}", util::complaint(&o))));
            }
        }
        if preset.is_some() {
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn warnings(&mut self) -> Vec<String> {
        let mut w = self.screens().map(|s| util::scaling_warning(&s)).unwrap_or_default();
        if matches!(self.source(), Ok(Source::Krfb)) && Self::sandbox().is_empty() {
            w.push(
                "can't isolate krfb's VNC servers (user namespaces are off): TCP ports 5911 and up show the \
                 virtual monitors; keep them closed in your firewall"
                    .into(),
            );
        }
        w
    }

    fn capture_spec(&self) -> CaptureSpec {
        CaptureSpec::KWinRegion
    }

    fn status(&mut self) -> String {
        let mut lines = vec!["desktop: KWin (kscreen-doctor)".to_string()];
        match self.screens() {
            Ok(s) => lines.extend(util::describe_screens(&s)),
            Err(e) => lines.push(format!("screens: {e}")),
        }
        lines.push(format!("virtual monitors: {}", self.source_label()));
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCTOR: &str = r#"{"outputs":[
      {"id":1,"name":"eDP-1","enabled":true,"connected":true,"priority":1,"pos":{"x":0,"y":0},"scale":1.5,
       "rotation":1,"currentModeId":"2","modes":[{"id":"1","name":"1920x1200@60","size":{"width":1920,"height":1200}},
       {"id":"2","name":"2880x1800@120","size":{"width":2880,"height":1800}}]},
      {"id":2,"name":"DP-2","enabled":true,"connected":true,"priority":2,"pos":{"x":1920,"y":0},"scale":1,
       "rotation":2,"currentModeId":"5","modes":[{"id":"5","size":{"width":2560,"height":1440}}]},
      {"id":3,"name":"HDMI-A-1","enabled":false,"connected":true,"pos":{"x":0,"y":0},"currentModeId":"","modes":[]},
      {"id":4,"name":"Virtual-wall1","pos":{"x":3360,"y":0},"currentModeId":"0","modes":[{"id":"0","size":{"width":1920,"height":1080}}]},
      {"id":5,"name":"Virtual-other","pos":{"x":5280,"y":0},"currentModeId":7,"modes":[{"id":7,"size":{"width":800,"height":600}}]}
    ]}"#;

    #[test]
    fn kscreen_doctor_json() {
        let s = parse_screens(DOCTOR, &[]).unwrap();
        let names: Vec<&str> = s.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["eDP-1", "DP-2", "Virtual-wall1", "Virtual-other"]);
        assert_eq!((s[0].width, s[0].height, s[0].primary, s[0].scale), (1920, 1200, true, 1.5));
        assert_eq!((s[1].width, s[1].height, s[1].physical), (1440, 2560, true));
        assert!(s[2].ours && !s[2].physical);
        assert!(!s[3].ours && !s[3].physical);
        let s = parse_screens(DOCTOR, &["Virtual-other".into()]).unwrap();
        assert!(s[3].physical);
        assert!(parse_screens("{}", &[]).unwrap().is_empty());
    }

    #[test]
    fn one_kscreen_call() {
        let p: Preset = "2 1920x1080 144".parse().unwrap();
        let v = vec!["Virtual-wall1".to_string()];
        let a = position_args(&[("eDP-1".into(), 1920, 0), ("Virtual-wall1".into(), 0, 60)], Some(&p), &v);
        assert_eq!(a, ["output.eDP-1.position.1920,0", "output.Virtual-wall1.position.0,60", "output.Virtual-wall1.mode.1920x1080@144"]);
        assert_eq!(position_args(&[("eDP-1".into(), 0, 0)], None, &v), ["output.eDP-1.position.0,0"]);
    }
}
