//! GNOME (Mutter, Wayland).
//!
//! - Screens are read and moved with org.gnome.Mutter.DisplayConfig, the
//!   interface GNOME Settings uses (temporary configurations only: nothing
//!   is saved to monitors.xml, and there's no "keep these settings?" prompt).
//! - Virtual monitors: Mutter's own, one per "virtual" screencast stream
//!   (ScreenCast RecordVirtual), sized and timed by the format its PipeWire
//!   consumer asks for. This process consumes each stream until the format
//!   is settled, then pauses it: the monitor stays (until the session or
//!   this D-Bus connection goes) and Mutter stops copying its frames.
//! - Capture: one ScreenCast RecordArea of the wall.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use framewall_host_api::{user_error, CaptureSpec, Desktop, Preset, Result, Screen};
use pipewire as pw;
use pw::{properties::properties, spa};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::pw::{pod_bytes, PwThread};
use crate::util;

const DC: &str = "org.gnome.Mutter.DisplayConfig";
const DC_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const SC: &str = "org.gnome.Mutter.ScreenCast";
const SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
/// What Mutter calls RecordVirtual's monitors.
pub const VIRTUAL_PRODUCT: &str = "Virtual remote monitor";

// ---- DisplayConfig state, as plain data ------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub connector: String,
    pub product: String,
    pub label: String,
    /// The current mode: (id, width, height).
    pub mode: Option<(String, i32, i32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Logical {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    /// Connectors of the monitors in it (mirrored: more than one).
    pub members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub serial: u32,
    pub monitors: Vec<Monitor>,
    pub logical: Vec<Logical>,
    /// 1: logical pixels, 2: physical.
    pub layout_mode: u32,
    pub supports_changing_layout_mode: bool,
}

type Props = HashMap<String, OwnedValue>;
type Spec = (String, String, String, String);
type RawMode = (String, i32, i32, f64, f64, Vec<f64>, Props);
type RawMonitor = (Spec, Vec<RawMode>, Props);
type RawLogical = (i32, i32, f64, u32, bool, Vec<Spec>, Props);
type RawState = (u32, Vec<RawMonitor>, Vec<RawLogical>, Props);

fn prop_bool(p: &Props, k: &str) -> Option<bool> {
    p.get(k).and_then(|v| bool::try_from(v).ok())
}
fn prop_u32(p: &Props, k: &str) -> Option<u32> {
    p.get(k).and_then(|v| u32::try_from(v).ok())
}
fn prop_str(p: &Props, k: &str) -> Option<String> {
    p.get(k).and_then(|v| <&str>::try_from(v).ok().map(String::from))
}

impl State {
    fn from_raw(raw: RawState) -> State {
        let (serial, monitors, logical, props) = raw;
        State {
            serial,
            monitors: monitors
                .into_iter()
                .map(|((connector, _vendor, product, _serial), modes, props)| Monitor {
                    connector,
                    product,
                    label: prop_str(&props, "display-name").unwrap_or_default(),
                    mode: modes
                        .into_iter()
                        .find(|m| prop_bool(&m.6, "is-current").unwrap_or(false))
                        .map(|m| (m.0, m.1, m.2)),
                })
                .collect(),
            logical: logical
                .into_iter()
                .map(|(x, y, scale, transform, primary, members, _)| Logical {
                    x,
                    y,
                    scale,
                    transform,
                    primary,
                    members: members.into_iter().map(|m| m.0).collect(),
                })
                .collect(),
            layout_mode: prop_u32(&props, "layout-mode").unwrap_or(1),
            supports_changing_layout_mode: prop_bool(&props, "supports-changing-layout-mode").unwrap_or(false),
        }
    }

    fn monitor(&self, connector: &str) -> Option<&Monitor> {
        self.monitors.iter().find(|m| m.connector == connector)
    }

    /// Our virtual monitors' connectors, as Mutter lists them now.
    pub fn virtual_connectors(&self) -> Vec<String> {
        self.monitors.iter().filter(|m| m.product == VIRTUAL_PRODUCT).map(|m| m.connector.clone()).collect()
    }
}

/// 90, 270, flipped-90, flipped-270
fn swapped(t: u32) -> bool {
    matches!(t, 1 | 3 | 5 | 7)
}

pub fn parse_screens(state: &State, ours: &[String]) -> Vec<Screen> {
    let logical_layout = state.layout_mode == 1;
    let mut out = Vec::new();
    for l in &state.logical {
        let Some(name) = l.members.first() else { continue };
        let Some(mon) = state.monitor(name) else { continue };
        let Some((_, mut w, mut h)) = mon.mode.clone() else { continue };
        if swapped(l.transform) {
            std::mem::swap(&mut w, &mut h);
        }
        if logical_layout && l.scale > 0.0 {
            w = (w as f64 / l.scale).round() as i32;
            h = (h as f64 / l.scale).round() as i32;
        }
        let is_ours = ours.contains(name);
        out.push(Screen {
            name: name.clone(),
            x: l.x,
            y: l.y,
            width: w,
            height: h,
            scale: l.scale,
            physical: mon.product != VIRTUAL_PRODUCT && !is_ours,
            primary: l.primary,
            label: mon.label.clone(),
            ours: is_ours,
        });
    }
    out
}

/// One ApplyMonitorsConfig logical monitor: x, y, scale, transform,
/// primary, [(connector, mode id)].
pub type LogicalOut = (i32, i32, f64, u32, bool, Vec<(String, String)>);

/// ApplyMonitorsConfig's logical monitors and layout mode: every logical
/// monitor Mutter has now (it wants them all), with the given ones moved,
/// shifted so the layout starts at 0,0 (Mutter refuses others). Monitors
/// Mutter no longer has are left out: naming one crashes some Mutter
/// versions.
pub fn layout(state: &State, positions: &[(String, i32, i32)]) -> (Vec<LogicalOut>, Option<u32>) {
    let mut placed: Vec<LogicalOut> = Vec::new();
    for l in &state.logical {
        let name = l.members.first().cloned().unwrap_or_default();
        let (x, y) = positions.iter().find(|(n, _, _)| *n == name).map(|(_, x, y)| (*x, *y)).unwrap_or((l.x, l.y));
        let members: Vec<(String, String)> = l
            .members
            .iter()
            .filter_map(|c| state.monitor(c).and_then(|m| m.mode.as_ref()).map(|(id, _, _)| (c.clone(), id.clone())))
            .collect();
        placed.push((x, y, l.scale, l.transform, l.primary, members));
    }
    placed.retain(|p| !p.5.is_empty());
    if placed.is_empty() {
        return (Vec::new(), None);
    }
    let dx = placed.iter().map(|p| p.0).min().unwrap();
    let dy = placed.iter().map(|p| p.1).min().unwrap();
    for p in &mut placed {
        p.0 -= dx;
        p.1 -= dy;
    }
    (placed, state.supports_changing_layout_mode.then_some(state.layout_mode))
}

// ---- the virtual monitors --------------------------------------------------------

/// A ScreenCast session with one virtual stream per monitor, consumed on a
/// PipeWire thread. Dropping it ends the monitors.
struct VirtualSession {
    session: Proxy<'static>,
    pw: Option<PwThread>,
}

impl VirtualSession {
    fn start(conn: &Connection, preset: &Preset) -> Result<VirtualSession> {
        let sc = Proxy::new(conn, SC, SC_PATH, SC).map_err(dbus_err)?;
        let path: OwnedObjectPath =
            sc.call("CreateSession", &(HashMap::<&str, Value>::new(),)).map_err(|e| mutter_err("CreateSession", e))?;
        let session = Proxy::new_owned(conn.clone(), SC.to_string(), path, format!("{SC}.Session")).map_err(dbus_err)?;
        let mut vs = VirtualSession { session, pw: None };
        let mut waiting = Vec::new();
        for _ in 0..preset.count {
            let mut opts: HashMap<&str, Value> = HashMap::new();
            opts.insert("cursor-mode", Value::U32(1)); // embedded
            opts.insert("is-platform", Value::Bool(true));
            let stream_path: OwnedObjectPath =
                vs.session.call("RecordVirtual", &(opts,)).map_err(|e| mutter_err("RecordVirtual", e))?;
            let stream = Proxy::new_owned(conn.clone(), SC.to_string(), stream_path, format!("{SC}.Stream"))
                .map_err(dbus_err)?;
            let signals = stream.receive_signal("PipeWireStreamAdded").map_err(dbus_err)?;
            // The signal comes after Start; wait for it on a thread (the
            // iterator blocks).
            let (tx, rx) = mpsc::channel::<u32>();
            std::thread::spawn(move || {
                for msg in signals {
                    if let Ok((node,)) = msg.body().deserialize::<(u32,)>() {
                        let _ = tx.send(node);
                        break;
                    }
                }
            });
            waiting.push((stream, rx));
        }
        vs.session.call_method("Start", &()).map_err(|e| mutter_err("Start", e))?;
        let pw = PwThread::spawn("framewall-gnome-monitors")?;
        let mut done = Vec::new();
        for (_stream, rx) in &waiting {
            let node = rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| user_error("Mutter didn't start the virtual monitors' streams"))?;
            let (tx, rx) = mpsc::channel();
            let (w, h, hz) = (preset.width, preset.height, preset.hz);
            pw.run(move |ctx| consume(ctx, node, w, h, hz, tx))?;
            done.push(rx);
        }
        vs.pw = Some(pw);
        for rx in done {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(user_error(format!("a virtual monitor's stream failed: {e}"))),
                Err(_) => return Err(user_error("Mutter's virtual monitors never sent a frame")),
            }
        }
        Ok(vs)
    }
}

impl Drop for VirtualSession {
    fn drop(&mut self) {
        self.pw.take();
        let _ = self.session.call_method("Stop", &());
    }
}

/// Consumes one virtual monitor's stream (PipeWire node `node`) until its
/// format is settled and a frame came, then pauses it.
fn consume(ctx: &crate::pw::Ctx, node: u32, w: u32, h: u32, hz: u32, done: mpsc::Sender<std::result::Result<(), String>>) {
    let r = (|| -> std::result::Result<(), pw::Error> {
        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        };
        let stream = pw::stream::StreamRc::new(ctx.core.clone(), "framewall-virtual-monitor", props)?;
        struct Data {
            done: Option<mpsc::Sender<std::result::Result<(), String>>>,
        }
        let listener = stream
            .add_local_listener_with_user_data(Data { done: Some(done.clone()) })
            .process(|stream, data| {
                let _ = stream.dequeue_buffer();
                if let Some(done) = data.done.take() {
                    // Keep the monitor, stop the frames.
                    if std::env::var_os("FRAMEWALL_GNOME_KEEP_PLAYING").is_none() {
                        let _ = stream.set_active(false);
                    }
                    let _ = done.send(Ok(()));
                }
            })
            .state_changed(|_, data, _, new| {
                if let pw::stream::StreamState::Error(e) = new {
                    if let Some(done) = data.done.take() {
                        let _ = done.send(Err(e));
                    }
                }
            })
            .register()?;
        // framerate 0/1 + max-framerate: Mutter offers variable-rate streams only.
        let obj = pw::spa::pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            pw::spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
            pw::spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
            pw::spa::pod::property!(spa::param::format::FormatProperties::VideoFormat, Id, spa::param::video::VideoFormat::BGRx),
            pw::spa::pod::property!(
                spa::param::format::FormatProperties::VideoSize,
                Rectangle,
                spa::utils::Rectangle { width: w, height: h }
            ),
            pw::spa::pod::property!(
                spa::param::format::FormatProperties::VideoFramerate,
                Fraction,
                spa::utils::Fraction { num: 0, denom: 1 }
            ),
            pw::spa::pod::property!(
                spa::param::format::FormatProperties::VideoMaxFramerate,
                Fraction,
                spa::utils::Fraction { num: hz, denom: 1 }
            ),
        );
        let bytes = pod_bytes(obj);
        let mut params = [spa::pod::Pod::from_bytes(&bytes).unwrap()];
        stream.connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;
        ctx.keep.borrow_mut().push(Box::new((stream, listener)));
        Ok(())
    })();
    if let Err(e) = r {
        let _ = done.send(Err(e.to_string()));
    }
}

fn dbus_err(e: zbus::Error) -> anyhow::Error {
    user_error(format!("D-Bus: {e}"))
}

fn mutter_err(method: &str, e: zbus::Error) -> anyhow::Error {
    user_error(format!("Mutter: {method} failed: {e}"))
}

// ---- the desktop ---------------------------------------------------------------

pub struct GnomeDesktop {
    conn: Option<Connection>,
    session: Option<VirtualSession>,
    ours: Vec<String>,
}

impl Default for GnomeDesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl GnomeDesktop {
    pub fn new() -> GnomeDesktop {
        GnomeDesktop { conn: None, session: None, ours: Vec::new() }
    }

    fn conn(&mut self) -> Result<Connection> {
        if self.conn.is_none() {
            self.conn = Some(
                Connection::session().map_err(|e| user_error(format!("can't reach the session bus: {e}")))?,
            );
        }
        Ok(self.conn.clone().unwrap())
    }

    fn display_config(&mut self) -> Result<Proxy<'static>> {
        let conn = self.conn()?;
        Proxy::new_owned(conn, DC.to_string(), DC_PATH.to_string(), DC.to_string()).map_err(dbus_err)
    }

    pub fn current_state(&mut self) -> Result<State> {
        let msg = self.display_config()?.call_method("GetCurrentState", &()).map_err(|e| mutter_err("GetCurrentState", e))?;
        let raw: RawState =
            msg.body().deserialize().map_err(|e| user_error(format!("Mutter: unexpected GetCurrentState reply: {e}")))?;
        Ok(State::from_raw(raw))
    }

    fn apply(&mut self, state: &State, logical: Vec<LogicalOut>, layout_mode: Option<u32>) -> Result<()> {
        type Out = (i32, i32, f64, u32, bool, Vec<(String, String, HashMap<String, Value<'static>>)>);
        let logical: Vec<Out> = logical
            .into_iter()
            .map(|(x, y, s, t, p, m)| (x, y, s, t, p, m.into_iter().map(|(c, id)| (c, id, HashMap::new())).collect()))
            .collect();
        let mut props: HashMap<String, Value> = HashMap::new();
        if let Some(m) = layout_mode {
            props.insert("layout-mode".into(), Value::U32(m));
        }
        // 1: temporary
        self.display_config()?
            .call_method("ApplyMonitorsConfig", &(state.serial, 1u32, logical, props))
            .map_err(|e| mutter_err("ApplyMonitorsConfig", e))?;
        Ok(())
    }
}

impl Desktop for GnomeDesktop {
    fn name(&self) -> &'static str {
        "gnome"
    }

    fn label(&self) -> String {
        "Mutter".into()
    }

    fn check(&mut self) -> Result<()> {
        self.current_state().map(|_| ())
    }

    fn screens(&mut self) -> Result<Vec<Screen>> {
        let st = self.current_state()?;
        Ok(parse_screens(&st, &self.ours))
    }

    fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>> {
        self.remove_virtuals()?;
        let before = self.current_state()?.virtual_connectors();
        let conn = self.conn()?;
        self.session = Some(VirtualSession::start(&conn, preset)?);
        let count = preset.count as usize;
        let got = util::wait_for(Duration::from_secs(15), Duration::from_millis(200), || {
            let st = self.current_state()?;
            let mut new: Vec<String> = st.virtual_connectors().into_iter().filter(|c| !before.contains(c)).collect();
            util::sort_natural(&mut new);
            if new.len() < count {
                return Ok(None);
            }
            new.truncate(count);
            // Mutter lays new monitors out itself: wait until they're placed.
            let placed = parse_screens(&st, &new);
            Ok(new.iter().all(|n| placed.iter().any(|s| s.name == *n)).then_some(new))
        });
        match got {
            Ok(Some(names)) => {
                self.ours = names.clone();
                Ok(names)
            }
            Ok(None) => {
                let _ = self.remove_virtuals();
                Err(user_error("Mutter's virtual monitors didn't appear within 15 s"))
            }
            Err(e) => {
                let _ = self.remove_virtuals();
                Err(e)
            }
        }
    }

    fn remove_virtuals(&mut self) -> Result<()> {
        if self.session.take().is_none() {
            return Ok(());
        }
        let ours = std::mem::take(&mut self.ours);
        // Wait until Mutter has dropped them: the screens move next.
        let _ = util::wait_for(Duration::from_secs(5), Duration::from_millis(100), || {
            let st = self.current_state()?;
            Ok((!st.virtual_connectors().iter().any(|c| ours.contains(c))).then_some(()))
        });
        Ok(())
    }

    fn apply_positions(
        &mut self,
        positions: &[(String, i32, i32)],
        preset: Option<&Preset>,
        _virtual_names: &[String],
    ) -> Result<()> {
        // One configuration for all screens. The virtual monitors already
        // have the preset's mode (their streams asked for it).
        let state = self.current_state()?;
        let (logical, mode) = layout(&state, positions);
        if !logical.is_empty() {
            self.apply(&state, logical, mode)?;
        }
        if preset.is_some() {
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn warnings(&mut self) -> Vec<String> {
        self.screens().map(|s| util::scaling_warning(&s)).unwrap_or_default()
    }

    fn capture_spec(&self) -> CaptureSpec {
        CaptureSpec::MutterArea
    }

    fn status(&mut self) -> String {
        let mut lines = vec!["desktop: GNOME (Mutter DisplayConfig)".to_string()];
        match self.screens() {
            Ok(s) => lines.extend(util::describe_screens(&s)),
            Err(e) => lines.push(format!("screens: {e}")),
        }
        lines.push("virtual monitors: Mutter (ScreenCast RecordVirtual)".into());
        lines.join("\n")
    }
}

impl Drop for GnomeDesktop {
    fn drop(&mut self) {
        self.session.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(c: &str, product: &str, mode: Option<(&str, i32, i32)>) -> Monitor {
        Monitor {
            connector: c.into(),
            product: product.into(),
            label: format!("{c} label"),
            mode: mode.map(|(i, w, h)| (i.into(), w, h)),
        }
    }

    fn logical(x: i32, y: i32, scale: f64, t: u32, primary: bool, m: &[&str]) -> Logical {
        Logical { x, y, scale, transform: t, primary, members: m.iter().map(|s| s.to_string()).collect() }
    }

    fn state(layout_mode: u32) -> State {
        State {
            serial: 7,
            monitors: vec![
                mon("eDP-1", "0x0bca", Some(("2880x1800@120", 2880, 1800))),
                mon("DP-3", "DELL U2720Q", Some(("3840x2160@60", 3840, 2160))),
                mon("Meta-0", VIRTUAL_PRODUCT, Some(("1920x1080@144", 1920, 1080))),
                mon("HDMI-1", "TV", None),
            ],
            logical: vec![
                logical(1000, 500, 2.0, 0, true, &["eDP-1"]),
                logical(2440, 0, 1.0, 1, false, &["DP-3"]),
                logical(0, 0, 1.0, 0, false, &["Meta-0"]),
                logical(9000, 0, 1.0, 0, false, &["HDMI-1"]),
            ],
            layout_mode,
            supports_changing_layout_mode: layout_mode == 2,
        }
    }

    #[test]
    fn screens_logical_layout() {
        let s = parse_screens(&state(1), &["Meta-0".into()]);
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].width, s[0].height, s[0].primary, s[0].label.as_str()), (1440, 900, true, "eDP-1 label"));
        assert_eq!((s[1].width, s[1].height), (2160, 3840));
        assert!(s[2].ours && !s[2].physical);
    }

    #[test]
    fn screens_physical_layout() {
        let s = parse_screens(&state(2), &[]);
        assert_eq!((s[0].width, s[0].height), (2880, 1800));
        // Mutter's virtual monitor, not ours: other virtual
        assert!(!s[2].ours && !s[2].physical);
    }

    #[test]
    fn layout_shifts_to_origin() {
        let st = state(2);
        let (l, mode) = layout(&st, &[("Meta-0".into(), -1920, 200), ("eDP-1".into(), 0, 0)]);
        assert_eq!(mode, Some(2));
        assert_eq!(l.len(), 3); // HDMI-1 has no mode: left out
        assert_eq!(l[0], (1920, 0, 2.0, 0, true, vec![("eDP-1".into(), "2880x1800@120".into())]));
        assert_eq!((l[1].0, l[1].1), (2440 + 1920, 0));
        assert_eq!((l[2].0, l[2].1), (0, 200));
        let (_, mode) = layout(&state(1), &[]);
        assert_eq!(mode, None);
    }

    #[test]
    fn raw_state() {
        let mut cur: Props = HashMap::new();
        cur.insert("is-current".into(), OwnedValue::from(true));
        let mut mprops: Props = HashMap::new();
        mprops.insert("display-name".into(), OwnedValue::try_from(Value::from("Built-in display")).unwrap());
        let mut gprops: Props = HashMap::new();
        gprops.insert("layout-mode".into(), OwnedValue::from(2u32));
        let raw: RawState = (
            3,
            vec![(
                ("eDP-1".into(), "BOE".into(), "0x0bca".into(), "0".into()),
                vec![
                    ("a".into(), 1920, 1200, 60.0, 1.0, vec![1.0], HashMap::new()),
                    ("b".into(), 2880, 1800, 120.0, 2.0, vec![1.0, 2.0], cur),
                ],
                mprops,
            )],
            vec![(0, 0, 2.0, 0, true, vec![("eDP-1".into(), "BOE".into(), "0x0bca".into(), "0".into())], HashMap::new())],
            gprops,
        );
        let st = State::from_raw(raw);
        assert_eq!(st.monitors[0].mode, Some(("b".into(), 2880, 1800)));
        assert_eq!(st.monitors[0].label, "Built-in display");
        assert_eq!(st.layout_mode, 2);
        assert!(!st.supports_changing_layout_mode);
    }
}
