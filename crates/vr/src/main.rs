//! framewall-vr: the framewall monitor wall in VR, each monitor its own
//! curved panel around you.
//!
//! A native OpenXR app for the Steam Frame. It asks which computer to
//! stream from (the hosts answering on the network; or the HOST setting
//! skips the question), pairs with it once (a PIN shown
//! in the headset, typed on the PC as `framewall pair PIN`), decodes the one
//! wall stream on the headset's hardware decoder and shows each panel of the
//! wall as an OpenXR cylinder layer, over a dark void (or the room). The
//! PC's own mouse and keyboard work as usual; the controllers add a laser
//! pointer, an on-screen keyboard and a gamepad (pointer.rs).
//!
//!   framewall-vr                     stream (the preset from the settings, or
//!                                    the one at the headset's refresh rate)
//!   framewall-vr --preset "2 1920x1080 144"
//!   framewall-vr --list              the host's presets
//!   framewall-vr --pair              pair with the host now (prints the PIN)
//!   framewall-vr --forget            forget the paired host(s)
//!   framewall-vr --quit              close the wall on the host
//!
//!   options: --host ADDR[:PORT]  --seconds N  --no-audio  --passthrough
//!
//! Testing over ssh: FRAMEWALL_VR_STEPS="3 pick=desk wall; 20 switch; 30 quit"
//! does those menu actions at those times (seconds from start).
//!
//! Settings: ~/.config/framewall-vr/settings.toml (settings.rs), created on
//! the first run. Panel placement applies as soon as the file is saved, or
//! live from the in-headset editor (menu: Edit panels), which saves it.

mod audio;
mod canvas;
mod controls;
mod edit;
mod hosts;
mod keyboard;
mod layout;
mod log;
mod math;
mod menu;
mod net;
mod pointer;
mod settings;
mod v4l2;
mod video;
mod wall;
mod xr;

use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use framewall_proto::fovea::{FoveaParams, FoveaPlan};
use framewall_proto::input::InputEvent;
use framewall_proto::media::MediaKeys;
use framewall_proto::msg::{ClientMsg, ClientStats, HostMsg, StartRequest, Started};
use framewall_proto::wall::{Panel, PanelKind, Preset, Rect};
use framewall_proto::Identity;
use openxr as oxr;

use crate::audio::Audio;
use crate::canvas::{grey, rgb8, rgba, Canvas};
use crate::controls::{Actions, Controls};
use crate::edit::{
    handle_pose, Change, Editor, CORNERS, HANDLE_HOT_M, HANDLE_M, MAX_DISTANCE, MIN_DISTANCE,
};
use crate::hosts::Hosts;
use crate::keyboard::Keyboard;
use crate::layout::{place_panels, split_screens, PanelPose};
use crate::math::{cylinder_poses, Pose, Quad, Quat, V3};
use crate::menu::{Action, HostRow, Menu, MenuState, Page, MAX_HOSTS};
use crate::net::{Browser, Conn, Media, NetState, Progress, Seen, Status};
use crate::pointer::{Frame, Pointer};
use crate::settings::{Key, Settings};
use crate::video::Decoder;
use crate::wall::Wall;
use crate::xr::{Layers, Swapchain, Xr};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Relaxed);
}

const DOT_SIZE: f32 = 0.012; // m
const RAY_WIDTH: f32 = 0.004; // m
const MAX_DATAGRAM: u16 = 1400;
const DECODER: &str = "/dev/video-dec0";

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

// ---- command line ---------------------------------------------------------------

#[derive(Default)]
struct Args {
    host: Option<String>,
    preset: Option<Preset>,
    list: bool,
    pair: bool,
    forget: bool,
    quit: bool,
    seconds: u64,
    no_audio: bool,
    passthrough: bool,
}

const USAGE: &str =
    "usage: framewall-vr [--host ADDR[:PORT]] [--preset \"2 1920x1080 144\"] [--list] [--pair]
                    [--forget] [--quit] [--seconds N] [--no-audio] [--passthrough]";

fn parse_args() -> Result<Args> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--host" => a.host = Some(value("--host")?),
            "--preset" => {
                let v = value("--preset")?;
                a.preset = Some(v.parse().map_err(|e| anyhow!("--preset \"{v}\": {e}"))?);
            }
            "--list" => a.list = true,
            "--pair" => a.pair = true,
            "--forget" => a.forget = true,
            "--quit" => a.quit = true,
            "--seconds" => a.seconds = value("--seconds")?.parse().context("--seconds")?,
            "--no-audio" => a.no_audio = true,
            "--passthrough" => a.passthrough = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => bail!("unknown option {arg}\n{USAGE}"),
        }
    }
    Ok(a)
}

fn hosts_path() -> PathBuf {
    settings::app_dir().join("hosts.toml")
}

fn identity() -> Result<Identity> {
    let path = settings::app_dir().join("identity.key");
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    Identity::load_or_create(&path).with_context(|| format!("identity key {}", path.display()))
}

// ---- the commands that need no headset ---------------------------------------------

fn connect_cli(s: &Settings, id: &Identity) -> Result<Conn> {
    let hosts = Hosts::load(&hosts_path());
    let addr = net::find_host(&s.host, &hosts)?;
    net::connect(addr, id, &hosts, None)
}

fn cmd_list(s: &Settings, id: &Identity) -> Result<()> {
    let conn = connect_cli(s, id)?;
    let w = &conn.welcome;
    println!(
        "{}{}",
        w.host_name,
        if conn.trusted && w.paired {
            ""
        } else {
            " (not paired: run framewall-vr --pair)"
        }
    );
    for p in &w.presets {
        println!(
            "  {p}{}",
            if w.running == Some(*p) {
                "   (running)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

fn cmd_pair(s: &Settings, id: &Identity) -> Result<()> {
    let mut conn = connect_cli(s, id)?;
    net::pair(&mut conn, &hosts_path(), &Progress::default())
}

fn cmd_quit(s: &Settings, id: &Identity) -> Result<()> {
    let mut conn = connect_cli(s, id)?;
    if !conn.trusted || !conn.welcome.paired {
        bail!(
            "not paired with \"{}\": run framewall-vr --pair first",
            conn.welcome.host_name
        );
    }
    if conn.welcome.running.is_none() {
        fwlog!("host: no wall is running");
        return Ok(());
    }
    conn.ch.send(&ClientMsg::Stop { keep_wall: false })?;
    conn.ch
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))?;
    loop {
        match conn.ch.recv::<HostMsg>() {
            Ok(HostMsg::Stopped { reason }) => {
                fwlog!("host: wall closed ({reason})");
                return Ok(());
            }
            Ok(_) => {}
            Err(_) => {
                fwlog!("host: wall closed");
                return Ok(());
            }
        }
    }
}

fn cmd_forget(s: &Settings) -> Result<()> {
    let path = hosts_path();
    let mut hosts = Hosts::load(&path);
    let which = (!s.host.is_empty()).then_some(s.host.as_str());
    let n = hosts.forget(which);
    hosts
        .save(&path)
        .with_context(|| format!("saving {}", path.display()))?;
    println!("forgot {n} host{}", if n == 1 { "" } else { "s" });
    Ok(())
}

// ---- connecting (on its own thread, while the headset shows progress) ----------------

struct Connected {
    conn: Conn,
    started: Started,
    sock: UdpSocket,
}

/// The host to connect to.
#[derive(Clone, Debug)]
enum Target {
    /// The settings' `host` (or --host): an address or a name.
    Named(String),
    /// Picked in the headset: its address and name.
    Picked(SocketAddr, String),
}

impl Target {
    fn name(&self) -> &str {
        match self {
            Target::Named(n) | Target::Picked(_, n) => n,
        }
    }
}

fn connect_and_start(
    target: Target,
    id: Identity,
    mut req: StartRequest,
    progress: Arc<Progress>,
) -> Result<Connected> {
    let hosts_path = hosts_path();
    let hosts = Hosts::load(&hosts_path);
    let addr = match &target {
        Target::Named(want) => {
            progress.set(Status::Searching);
            let a = net::find_host(want, &hosts)?;
            progress.set(Status::Connecting(a.to_string()));
            a
        }
        Target::Picked(a, name) => {
            progress.set(Status::Connecting(name.clone()));
            *a
        }
    };
    let mut conn = net::connect(addr, &id, &hosts, Some(&progress))?;
    if progress.abort.load(Relaxed) {
        bail!("cancelled");
    }
    if !conn.trusted || !conn.welcome.paired {
        net::pair(&mut conn, &hosts_path, &progress)?;
    }
    net::touch_host(&conn, &hosts_path);
    progress.set(Status::Starting(conn.welcome.host_name.clone()));
    let sock = net::media_socket().context("media socket")?;
    req.media_port = sock.local_addr()?.port();
    let started = net::start(&mut conn, req)?;
    Ok(Connected {
        conn,
        started,
        sock,
    })
}

// ---- images ------------------------------------------------------------------------

/// A canvas and the swapchain it's shown through.
struct Sprite {
    sc: Swapchain,
    canvas: Canvas,
}

impl Sprite {
    fn new(xr: &Xr, w: i32, h: i32) -> Result<Sprite> {
        let sc = xr.make_swapchain(
            w,
            h,
            oxr::SwapchainUsageFlags::TRANSFER_DST | oxr::SwapchainUsageFlags::SAMPLED,
            false,
        )?;
        Ok(Sprite {
            sc,
            canvas: Canvas::new(w, h),
        })
    }

    fn upload(&mut self, xr: &Xr) {
        if let Err(e) = xr.upload_image(&mut self.sc, &self.canvas.px) {
            fwlog!("xr: {e:#}");
        }
    }
}

fn static_image(xr: &Xr, w: i32, h: i32, px: impl Fn(i32, i32) -> u32) -> Result<Swapchain> {
    let mut sc = xr.make_swapchain(
        w,
        h,
        oxr::SwapchainUsageFlags::TRANSFER_DST | oxr::SwapchainUsageFlags::SAMPLED,
        true,
    )?;
    let data: Vec<u32> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| px(x, y))
        .collect();
    xr.upload_image(&mut sc, &data)?;
    Ok(sc)
}

struct Images {
    dot: Swapchain,
    ray: Swapchain,
    handle: Swapchain,
    handle_hot: Swapchain,
}

impl Images {
    fn new(xr: &Xr) -> Result<Images> {
        // The dot: white with a dark rim, so it shows on light and dark content.
        const DOT: i32 = 64;
        let dot = static_image(xr, DOT, DOT, |x, y| {
            let (dx, dy) = (
                (x as f32 + 0.5) / DOT as f32 * 2.0 - 1.0,
                (y as f32 + 0.5) / DOT as f32 * 2.0 - 1.0,
            );
            let r = (dx * dx + dy * dy).sqrt();
            let edge = 2.0 / DOT as f32;
            let a = ((1.0 - r) / edge).clamp(0.0, 1.0);
            let g = 0.12 + 0.88 * ((0.65 - r) / edge).clamp(0.0, 1.0);
            rgba(g, g, g, a)
        })?;
        // The ray: bright core, soft sides, a little see-through.
        let ray = static_image(xr, 16, 4, |x, _| {
            let d = ((x as f32 + 0.5) / 16.0 * 2.0 - 1.0).abs();
            rgba(0.85, 0.92, 1.0, 0.7 * (1.4 * (1.0 - d)).clamp(0.0, 1.0))
        })?;
        // Corner handles: a ring, filled when pointed at.
        const HS: i32 = 48;
        let handle_px = |hot: bool| {
            move |x: i32, y: i32| {
                let (dx, dy) = (
                    (x as f32 + 0.5) / HS as f32 * 2.0 - 1.0,
                    (y as f32 + 0.5) / HS as f32 * 2.0 - 1.0,
                );
                let r = (dx * dx + dy * dy).sqrt();
                let edge = 2.0 / HS as f32;
                let outer = ((1.0 - r) / edge).clamp(0.0, 1.0);
                let inner = ((r - 0.62) / edge).clamp(0.0, 1.0);
                if hot {
                    rgba(0.45, 0.7, 1.0, 0.95 * outer)
                } else {
                    rgba(0.92, 0.95, 1.0, 0.9 * outer * inner)
                }
            }
        };
        let handle = static_image(xr, HS, HS, handle_px(false))?;
        let handle_hot = static_image(xr, HS, HS, handle_px(true))?;
        Ok(Images {
            dot,
            ray,
            handle,
            handle_hot,
        })
    }
}

/// A quad layer to add: image, its rectangle, pose, size (m).
type QuadItem<'a> = (&'a Swapchain, (i32, i32, i32, i32), Pose, (f32, f32));

/// A thin quad from `a` to `b`, its face turned to the head.
fn ray_quad(a: V3, b: V3, head: V3) -> Option<(Pose, f32)> {
    let along = b - a;
    let len = along.len();
    if len < 0.01 {
        return None;
    }
    let y = along * (1.0 / len);
    let mid = a + along * 0.5;
    let mut z = head - mid;
    z = z - y * z.dot(y);
    if z.len() < 1e-4 {
        return None;
    }
    let z = z.normalize();
    let x = y.cross(z);
    Some((
        Pose {
            orientation: Quat::from_axes(x, y, z),
            position: mid,
        },
        len,
    ))
}

// ---- scripted menu actions (testing over ssh) -------------------------------------------

/// FRAMEWALL_VR_STEPS: menu actions at set times, for testing without
/// the controllers, e.g. "3 pick=desk wall; 20 switch; 25 pick=laptop wall;
/// 40 quit" (seconds since start).
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Pick(String),
    Do(Action),
}

#[derive(Default)]
struct Steps(std::collections::VecDeque<(u64, Step)>);

impl Steps {
    fn from_env() -> Steps {
        let text = std::env::var("FRAMEWALL_VR_STEPS").unwrap_or_default();
        let steps = Steps::parse(&text);
        if !steps.0.is_empty() {
            fwlog!("steps: {} scripted menu actions", steps.0.len());
        }
        steps
    }

    fn parse(text: &str) -> Steps {
        let mut v = std::collections::VecDeque::new();
        for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let Some((secs, what)) = part.split_once(' ') else {
                continue;
            };
            let Ok(secs) = secs.parse::<f64>() else {
                continue;
            };
            let what = what.trim();
            let step = if let Some(name) = what.strip_prefix("pick=") {
                Step::Pick(name.trim().to_string())
            } else {
                match what {
                    "switch" => Step::Do(Action::SwitchHost),
                    "quit" => Step::Do(Action::Quit),
                    _ => {
                        fwlog!("steps: don't know {what:?}");
                        continue;
                    }
                }
            };
            v.push_back(((secs * 1000.0) as u64, step));
        }
        Steps(v)
    }

    /// The next step, once its time (ms since start) has come.
    fn due(&mut self, ms: u64) -> Option<Step> {
        if self.0.front().is_some_and(|(at, _)| *at <= ms) {
            return self.0.pop_front().map(|(_, s)| s);
        }
        None
    }
}

// ---- the computer picker -----------------------------------------------------------------

/// The picker's rows for the hosts found (in the order found).
fn host_rows(found: &[Seen]) -> Vec<HostRow> {
    let latest = found
        .iter()
        .filter(|h| h.paired)
        .map(|h| h.last_used)
        .max()
        .unwrap_or(0);
    found
        .iter()
        .take(MAX_HOSTS)
        .map(|h| {
            let what = if !h.compatible() {
                "needs updating"
            } else if h.paired && h.last_used > 0 && h.last_used == latest {
                "paired, last used"
            } else if h.paired {
                "paired"
            } else {
                "new: pairs with a PIN"
            };
            HostRow {
                name: h.name.clone(),
                detail: format!("{}, {what}", h.addr.ip()),
                enabled: h.compatible(),
            }
        })
        .collect()
}

/// The line above the picker's rows.
fn picker_note(found: &[Seen], searching: Duration, error: Option<&str>) -> String {
    if let Some(e) = error {
        return e.to_string();
    }
    match found.len() {
        0 if searching < Duration::from_secs(4) => {
            "Looking for computers running framewall...".into()
        }
        0 => "No computer found yet. Is framewall running on the PC, on the same network as the \
              headset? (Or set host in the headset's settings.)"
            .into(),
        n if n > MAX_HOSTS => {
            format!("{n} computers answer; the first {MAX_HOSTS} are shown. Point at one and pull the trigger.")
        }
        _ => "Point at a computer and pull the trigger.".into(),
    }
}

// ---- the notice (connecting, pairing, errors) ------------------------------------------

const NOTICE_W: i32 = 1000;
const NOTICE_H: i32 = 320;

/// Margin around the notice's text.
const NOTICE_PAD: i32 = 32;

/// Draws the notice: `lines` are paragraphs, each at its own scale,
/// wrapped to the notice's width; if they don't all fit, the last line
/// shown ends in "...".
fn draw_notice(c: &mut Canvas, title: &str, lines: &[(String, i32)]) {
    c.clear(0);
    c.fill(0, 0, NOTICE_W, NOTICE_H, rgb8(22, 24, 30));
    c.fill(0, 0, NOTICE_W, 4, rgb8(90, 140, 220));
    let inner = NOTICE_W - 2 * NOTICE_PAD;
    let title_scale = if canvas::text_width(title, 4) <= inner {
        4
    } else {
        3
    };
    let title = canvas::wrap(title, title_scale, inner).remove(0);
    c.text(&title, NOTICE_PAD, 28, title_scale, grey(235));
    // (text, scale, y)
    let mut placed: Vec<(String, i32, i32)> = Vec::new();
    let mut y = 92;
    let mut cut = false;
    'paragraphs: for (text, scale) in lines {
        for line in canvas::wrap(text, *scale, inner) {
            if y + 8 * scale > NOTICE_H - 12 {
                cut = true;
                break 'paragraphs;
            }
            placed.push((line, *scale, y));
            y += 8 * scale + 8;
        }
        y += 10;
    }
    if cut {
        if let Some((line, scale, _)) = placed.last_mut() {
            let max = (inner / (8 * *scale)) as usize;
            let mut short: String = line.chars().take(max.saturating_sub(3)).collect();
            short.push_str("...");
            *line = short;
        }
    }
    for (line, scale, y) in &placed {
        c.text_centred(
            line,
            0,
            NOTICE_W,
            *y,
            *scale,
            grey(if *scale > 3 { 250 } else { 200 }),
        );
    }
}

fn notice_lines(st: &Status) -> (String, Vec<(String, i32)>) {
    match st {
        Status::Searching => (
            "framewall".into(),
            vec![("Looking for the framewall host...".into(), 3)],
        ),
        Status::Connecting(a) => (
            "framewall".into(),
            vec![(format!("Connecting to {a}..."), 3)],
        ),
        Status::Starting(h) => (
            "framewall".into(),
            vec![(format!("Starting the wall on {h}..."), 3)],
        ),
        Status::Pairing { host, pin, note } => {
            let mut v = vec![
                (format!("Pairing with {host}: on the PC, run"), 3),
                (format!("framewall pair {pin}"), 6),
            ];
            if let Some(n) = note {
                v.push((format!("({n}: a new PIN)"), 2));
            }
            ("Pair this headset".into(), v)
        }
    }
}

// ---- frame pacing stats ------------------------------------------------------------------

#[derive(Default)]
struct FrameStats {
    frames: u64,
    missed: u64,
    last_display: i64,
    since: Option<Instant>,
    /// The last interval, for the menu.
    fps: f64,
    shown: f64,
    latency: f64,
    last_missed: u64,
    poor: bool,
}

impl FrameStats {
    fn frame(&mut self, fs: &oxr::FrameState) {
        self.since.get_or_insert_with(Instant::now);
        self.frames += 1;
        let t = fs.predicted_display_time.as_nanos();
        let p = fs.predicted_display_period.as_nanos().max(1);
        if self.last_display != 0 && t - self.last_display > p * 3 / 2 {
            self.missed += ((t - self.last_display + p / 2) / p - 1) as u64;
        }
        self.last_display = t;
    }
}

// ---- streaming ---------------------------------------------------------------------------

struct Stream {
    started: Started,
    panels: Vec<Panel>,
    regions: Vec<Rect>,
    plan: Option<FoveaPlan>,
    wall: Wall,
    decoder: Arc<Decoder>,
    tx: Sender<ClientMsg>,
    state: Arc<NetState>,
    tcp: TcpStream,
    threads: Vec<JoinHandle<()>>,
    fovea: (i32, i32),
    fovea_sent_ms: u64,
    pad_sent: Option<(framewall_proto::input::GamepadState, u64)>,
    stats_sent_ms: u64,
    lost_seen: u64,
}

impl Stream {
    fn new(xr: &Xr, c: Connected, audio_on: bool) -> Result<Stream> {
        let Connected {
            conn,
            started,
            sock,
        } = c;
        let v = &started.video;
        fwlog!(
            "wall: {} ({}x{} @ {} Hz, {} panels); video {:?} {}x{} @ {} fps, {} kbps by {}{}",
            started.preset,
            started.wall.width,
            started.wall.height,
            started.wall.hz,
            started.wall.panels.len(),
            v.codec,
            v.width,
            v.height,
            v.fps,
            v.bitrate_kbps,
            v.encoder,
            if v.fovea.is_some() { ", foveated" } else { "" }
        );
        let panels = split_screens(&started.wall);
        for (i, p) in panels.iter().enumerate() {
            fwlog!(
                "panel {i} \"{}\": {}x{}+{}+{}",
                p.name,
                p.rect.w,
                p.rect.h,
                p.rect.x,
                p.rect.y
            );
        }
        let regions = panels.iter().map(|p| p.rect).collect();
        let decoder = Decoder::start(
            &std::env::var("FRAMEWALL_VR_DECODER").unwrap_or_else(|_| DECODER.into()),
            v.codec,
            v.width,
            v.height,
        )
        .context("video decoder")?;
        let mut wall = Wall::new(
            xr,
            started.wall.width as i32,
            started.wall.height as i32,
            (v.width as i32, v.height as i32),
            v.fovea,
        )?;
        wall.start(decoder.clone());
        let audio = match (&started.audio, audio_on) {
            (Some(a), true) => {
                let o = Audio::open(a.rate, a.channels);
                if o.is_none() {
                    fwlog!("audio: no sound output; continuing without sound");
                }
                o
            }
            _ => None,
        };
        let keys = MediaKeys::derive(conn.ch.handshake_hash());
        let host_media = SocketAddr::new(conn.addr.ip(), started.media_port);
        let tcp = conn.ch.get_ref().try_clone()?;
        let (reader, writer) = conn
            .ch
            .split(|t| t.try_clone())
            .context("splitting the connection")?;
        let state = Arc::new(NetState::default());
        let (tx, rx): (Sender<ClientMsg>, Receiver<ClientMsg>) = mpsc::channel();
        let mut threads = Vec::new();
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(f)
                .expect("spawning a thread")
        };
        {
            let st = state.clone();
            threads.push(spawn(
                "net-write",
                Box::new(move || net::writer_thread(writer, rx, st)),
            ));
            let st = state.clone();
            threads.push(spawn(
                "net-read",
                Box::new(move || net::reader_thread(reader, st)),
            ));
            let m = Media {
                sock,
                host: host_media,
                keys,
                decoder: Some(decoder.clone()),
                audio,
                tx: tx.clone(),
                state: state.clone(),
                started: Instant::now(),
            };
            threads.push(spawn("media", Box::new(move || net::media_thread(m))));
        }
        let fovea = (
            started.wall.width as i32 / 2,
            started.wall.height as i32 / 2,
        );
        let plan = v.fovea;
        Ok(Stream {
            started,
            panels,
            regions,
            plan,
            wall,
            decoder,
            tx,
            state,
            tcp,
            threads,
            fovea,
            fovea_sent_ms: 0,
            pad_sent: None,
            stats_sent_ms: now_ms(),
            lost_seen: 0,
        })
    }

    fn send(&self, m: ClientMsg) {
        let _ = self.tx.send(m);
    }

    fn input(&self, e: InputEvent) {
        self.send(ClientMsg::Input(e));
    }

    fn stats(&self) -> ClientStats {
        let st = &self.state;
        let vs = &self.decoder.stats;
        ClientStats {
            frames_received: st.frames_received.load(Relaxed),
            frames_lost: st.frames_lost.load(Relaxed),
            frames_decoded: vs.decoded.load(Relaxed),
            frames_shown: vs.shown.load(Relaxed),
            fec_recovered: st.fec_recovered.load(Relaxed),
        }
    }

    /// Ends the session: Stop to the host (keeping the wall unless
    /// `quit_on_exit`), then everything down.
    fn stop(mut self, keep_wall: bool) {
        self.state.stopping.store(true, Relaxed);
        self.send(ClientMsg::Stop { keep_wall });
        drop(self.tx);
        // The writer sends Stop and closes its side; give it a moment.
        if let Some(w) = self.threads.first() {
            let t0 = Instant::now();
            while !w.is_finished() && t0.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.tcp.shutdown(Shutdown::Both);
        self.wall.stop();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.decoder.stop();
    }
}

fn place(s: &Settings, stream: Option<&Stream>) -> (Vec<PanelPose>, Vec<f32>) {
    let Some(st) = stream else {
        return (Vec::new(), Vec::new());
    };
    // A physical screen without a size of its own takes "Screens" (the
    // size the screens had as one panel).
    let scales: Vec<f32> = st
        .panels
        .iter()
        .map(|p| {
            if p.kind == PanelKind::Screens && !s.panel_size.contains_key(&p.name) {
                s.panel_scale("Screens")
            } else {
                s.panel_scale(&p.name)
            }
        })
        .collect();
    (
        place_panels(
            st.started.wall.width as i32,
            st.started.wall.height as i32,
            &st.panels,
            &s.place,
            &scales,
        ),
        scales,
    )
}

// ---- main ---------------------------------------------------------------------------------

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            fwlog!("{e:#}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<i32> {
    let args = parse_args()?;
    let settings_path = settings::default_path();
    let mut s = settings::load(&settings_path);
    if let Some(h) = &args.host {
        s.host = h.clone();
    }
    if args.preset.is_some() {
        s.preset = args.preset;
    }
    if args.forget {
        cmd_forget(&s)?;
        return Ok(0);
    }
    let id = identity()?;
    if args.list {
        cmd_list(&s, &id)?;
        return Ok(0);
    }
    if args.pair {
        cmd_pair(&s, &id)?;
        return Ok(0);
    }
    if args.quit {
        cmd_quit(&s, &id)?;
        return Ok(0);
    }
    // SAFETY: installing a handler that only stores an atomic.
    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(
                sig,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
    let audio_on = s.audio && !args.no_audio;
    let mut passthrough = args.passthrough || s.passthrough;

    let mut xr = Xr::new()?;
    if passthrough && !xr.passthrough_supported() {
        fwlog!("xr: this headset offers no passthrough");
        passthrough = false;
    }
    let actions = Actions::new(&xr);
    let mut actions = match actions {
        Ok(a) => {
            fwlog!(
                "gaze: {}",
                if a.has_eye_gaze() {
                    "eye tracking available"
                } else {
                    "no eye tracking: the head's direction"
                }
            );
            Some(a)
        }
        Err(e) => {
            fwlog!("pointer: {e:#}; no controllers");
            None
        }
    };
    // The rate the display actually runs at: the Frame reports its default
    // until frames start, then switches to SteamVR's setting.
    let reported = xr.refresh_rate();
    let mut hmd_hz = xr.measure_refresh_rate(Duration::from_millis(1500));
    fwlog!(
        "xr: display at {hmd_hz:.1} Hz (reported {reported:.0} Hz; offers {})",
        xr.refresh_rates()
    );
    if hmd_hz.is_nan() || hmd_hz <= 1.0 {
        hmd_hz = reported;
    }
    if hmd_hz.is_nan() || hmd_hz <= 1.0 {
        hmd_hz = 90.0;
    }

    // Connect on a thread; the headset shows how it goes.
    let req = StartRequest {
        preset: s.preset,
        display_hz: hmd_hz,
        foveation: s.foveated.then_some(FoveaParams {
            scale: s.foveated_scale,
            fovea: s.fovea,
        }),
        bitrate_kbps: (s.bitrate_kbps > 0).then_some(s.bitrate_kbps),
        audio: audio_on,
        max_datagram: MAX_DATAGRAM,
        media_port: 0,
    };
    // Connecting runs on a thread of its own, one per attempt.
    let start_connect = |target: Target| -> (Receiver<Result<Connected>>, Arc<Progress>) {
        let progress = Arc::new(Progress::default());
        let (ctx, crx) = mpsc::channel();
        let (id, req, p) = (id.clone(), req.clone(), progress.clone());
        fwlog!("host: connecting to {}", target.name());
        std::thread::Builder::new()
            .name("connect".into())
            .spawn(move || {
                let _ = ctx.send(connect_and_start(target, id, req, p));
            })
            .expect("spawning the connect thread");
        (crx, progress)
    };
    // With no host in the settings, the headset asks which computer: the
    // picker (the menu's hosts page) lists the hosts answering.
    let mut ask = s.host.is_empty();
    let mut progress = Arc::new(Progress::default());
    let mut connecting: Option<Receiver<Result<Connected>>> = None;
    let mut target: Option<Target> = None;
    let mut browser: Option<Browser> = None;
    // The picker's rows as last shown, and the line above them.
    let mut picker_hosts: Vec<Seen> = Vec::new();
    let mut picker_error: Option<String> = None;
    if ask {
        browser = Some(Browser::start(hosts_path()));
    } else {
        let t = Target::Named(s.host.clone());
        let (rx, p) = start_connect(t.clone());
        (connecting, progress, target) = (Some(rx), p, Some(t));
    }
    let mut stream: Option<Stream> = None;
    let mut failure: Option<(&str, String, Instant)> = None; // title, why, since
    let mut exit_code = 0;

    let images = Images::new(&xr)?;
    let mut menu = Menu::new();
    let mut menu_sprite = Sprite::new(&xr, menu::W, menu::H)?;
    let mut keyboard = Keyboard::new();
    let mut kb_sprite = Sprite::new(&xr, keyboard::W, keyboard::H)?;
    let mut notice = Sprite::new(&xr, NOTICE_W, NOTICE_H)?;
    let mut notice_quad: Option<Quad> = None;
    let mut notice_shown: Option<(String, Vec<(String, i32)>)> = None;
    let mut pointer = Pointer::new();
    let mut editor = Editor::default();

    let (mut poses, mut scales) = place(&s, None);
    let mut head = Pose::default();
    let mut conf_mtime: Option<SystemTime> = settings::mtime(&settings_path);
    let mut last_conf_check = 0u64;
    let mut unsaved: Vec<Key> = Vec::new();
    let mut last_edit = 0u64;
    let mut last_info = 0u64;
    let mut last_t: i64 = 0;
    let mut stats = FrameStats::default();
    let mut exit_requested = false;
    let t0 = now_ms();
    let mut steps = Steps::from_env();

    let save = |s: &Settings, keys: &[Key], mtime: &mut Option<SystemTime>| {
        match settings::save(&settings_path, s, keys) {
            Ok(()) => fwlog!("settings: saved"),
            Err(e) => fwlog!("settings: can't save {}: {e}", settings_path.display()),
        }
        *mtime = settings::mtime(&settings_path); // our own write: no reload
    };

    while xr.poll() {
        let now = now_ms();
        if STOP.load(Relaxed) && !exit_requested {
            exit_requested = true;
            progress.cancel();
            xr.request_exit();
        }
        if args.seconds > 0 && now - t0 > args.seconds * 1000 {
            STOP.store(true, Relaxed);
        }

        // Connected (or not).
        if let Some(rx) = &connecting {
            match rx.try_recv() {
                Ok(Ok(c)) => {
                    connecting = None;
                    exit_code = 0;
                    // Connected: quitting now ends the stream with Stop
                    // (Stream::stop), not by cutting the connection.
                    progress.conn.lock().unwrap().take();
                    match Stream::new(&xr, c, audio_on) {
                        Ok(st) => {
                            let hz = st.started.wall.hz as f32;
                            if (hz - hmd_hz).abs() > 1.0 {
                                xr.request_refresh_rate(hz);
                            }
                            stream = Some(st);
                            (poses, scales) = place(&s, stream.as_ref());
                            notice_quad = None;
                        }
                        Err(e) => {
                            fwlog!("{e:#}");
                            exit_code = 1;
                            failure = Some(("Can't stream", format!("{e:#}"), Instant::now()));
                        }
                    }
                }
                Ok(Err(e)) => {
                    connecting = None;
                    if !exit_requested {
                        fwlog!("{e:#}");
                        exit_code = 1;
                        failure = Some(("Can't stream", format!("{e:#}"), Instant::now()));
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => connecting = None,
            }
        }
        if let Some((_, _, at)) = &failure {
            // Show it for a while, then quit.
            if at.elapsed() > Duration::from_secs(8) {
                STOP.store(true, Relaxed);
            }
        }
        if let Some(st) = &stream {
            if st.state.ended.load(Relaxed) && failure.is_none() {
                let reason = st.state.reason.lock().unwrap().clone().unwrap_or_default();
                if !exit_requested {
                    exit_code = if reason.contains("lost the connection") {
                        1
                    } else {
                        0
                    };
                    failure = Some(("Stream ended", reason, Instant::now()));
                }
            }
        }
        // Asking: a failure goes back to the picker, which says what
        // happened (with a host from the settings, it's shown, then the
        // app quits).
        if ask && !exit_requested {
            if let Some((title, why, _)) = failure.take() {
                let name = target.as_ref().map_or("", |t| t.name());
                picker_error = Some(format!("{title} ({name}): {why}"));
                if let Some(st) = stream.take() {
                    st.stop(!s.quit_on_exit);
                }
                (poses, scales) = place(&s, None);
                notice_quad = None;
                browser = Some(Browser::start(hosts_path()));
            }
        }

        // The settings file saved by hand: move the panels to match.
        if unsaved.is_empty() && now - last_conf_check > 500 {
            last_conf_check = now;
            let m = settings::mtime(&settings_path);
            if m.is_some() && m != conf_mtime {
                conf_mtime = m;
                let fresh = settings::read(&settings_path);
                if fresh.size != s.size
                    || fresh.place != s.place
                    || fresh.panel_size != s.panel_size
                {
                    s.size = fresh.size;
                    s.place = fresh.place;
                    s.panel_size = fresh.panel_size;
                    (poses, scales) = place(&s, stream.as_ref());
                    fwlog!("settings: panels updated");
                }
            }
        }
        if !unsaved.is_empty() && now - last_edit > 1000 {
            save(&s, &unsaved, &mut conf_mtime);
            unsaved.clear();
        }

        if !xr.running() {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let Ok(fs) = xr.wait_frame() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        stats.frame(&fs);
        let t = fs.predicted_display_time;
        let dt = if last_t != 0 {
            ((t.as_nanos() - last_t) as f32 * 1e-9).clamp(0.0, 0.05)
        } else {
            0.0
        };
        last_t = t.as_nanos();
        let controls = match &actions {
            Some(a) => a.read(&xr, t),
            None => Controls {
                focused: xr.focused(),
                head: xr.head(t),
                ..Default::default()
            },
        };
        if let Some(h) = controls.head {
            head = h;
        }
        let cylinders = cylinder_poses(
            &poses,
            s.place.radius,
            s.place.face_head.then_some(head.position),
        );
        let regions: &[Rect] = stream.as_ref().map_or(&[], |st| &st.regions);

        // The controllers.
        let out = pointer.update(
            &Frame {
                controls: &controls,
                now_ms: now,
                dt,
                poses: &poses,
                cylinders: &cylinders,
                regions,
                radius: s.place.radius,
                height: s.place.height,
                scales: &scales,
            },
            &mut menu,
            &mut keyboard,
            &mut editor,
        );
        if out.chord {
            if menu.is_open() {
                menu.close();
                editor.active = false;
                editor.drag = None;
            } else {
                menu.open(Page::Main, &head);
                last_info = 0;
            }
        }
        // While asking, the picker stays open (the grips bring it back in
        // front of you).
        if browser.is_some() && (!menu.is_open() || menu.page() != Page::Hosts) {
            menu.open(Page::Hosts, &head);
            editor.active = false;
            editor.drag = None;
            last_info = 0;
        }
        if let Some(a) = &actions {
            for h in &out.haptics {
                a.haptic(&xr, *h);
            }
        }
        if let Some(st) = &stream {
            for e in out.events {
                st.input(e);
            }
            for (code, down) in keyboard.take_events() {
                st.input(InputEvent::Key { code, down });
            }
        } else {
            keyboard.take_events();
        }

        // The editor's changes, live; saved once they settle.
        let changes = editor.take_changes();
        if !changes.is_empty() {
            for c in changes {
                match c {
                    Change::PanelScale { panel, scale } => {
                        if let Some(p) = stream.as_ref().and_then(|st| st.panels.get(panel)) {
                            s.panel_size
                                .insert(p.name.clone(), (scale * 100.0).round() / 100.0);
                            push_key(&mut unsaved, Key::PanelSizes);
                        }
                    }
                    Change::Height(h) => {
                        s.place.height = (h * 1000.0).round() / 1000.0;
                        push_key(&mut unsaved, Key::Height);
                    }
                    Change::Distance(d) => {
                        s.place.radius = d.clamp(MIN_DISTANCE, MAX_DISTANCE);
                        push_key(&mut unsaved, Key::Distance);
                    }
                }
            }
            last_edit = now;
            (poses, scales) = place(&s, stream.as_ref());
        }

        // The menu's actions.
        menu.tick(now);
        let scripted = steps.due(now - t0).and_then(|step| match step {
            Step::Pick(name) => {
                let i = picker_hosts
                    .iter()
                    .position(|h| h.name.eq_ignore_ascii_case(&name));
                fwlog!(
                    "steps: pick {name:?}{}",
                    if i.is_some() { "" } else { ": not in the list" }
                );
                i.map(Action::Pick)
            }
            Step::Do(a) => {
                fwlog!("steps: {a:?}");
                Some(a)
            }
        });
        if let Some(act) = menu.take_action().or(scripted) {
            let mut replace = false;
            match act {
                Action::TogglePassthrough => {
                    if xr.passthrough_supported() {
                        passthrough = !passthrough;
                        s.passthrough = passthrough;
                        save(&s, &[Key::Passthrough], &mut conf_mtime);
                        fwlog!(
                            "menu: passthrough {}",
                            if passthrough { "on" } else { "off" }
                        );
                    }
                }
                Action::Recenter => {
                    xr.recenter(t);
                    menu.close();
                    notice_quad = None;
                }
                Action::ToggleFaceHead => {
                    s.place.face_head = !s.place.face_head;
                    push_key(&mut unsaved, Key::FaceHead);
                    last_edit = now;
                }
                Action::ToggleKeyboard => {
                    keyboard.toggle(Some(&head));
                    menu.close();
                }
                Action::Smaller | Action::Bigger => {
                    let k = if act == Action::Bigger {
                        1.1
                    } else {
                        1.0 / 1.1
                    };
                    s.set_size(((s.size * k).clamp(0.3, 3.0) * 100.0).round() / 100.0);
                    push_key(&mut unsaved, Key::Size);
                    replace = true;
                }
                Action::EditPanels => {
                    editor.active = true;
                    menu.open(Page::Edit, &head);
                    fwlog!("menu: editing the panels");
                }
                Action::ToggleFoveated => {
                    s.foveated = !s.foveated;
                    save(&s, &[Key::Foveated], &mut conf_mtime);
                    fwlog!(
                        "menu: foveated streaming {} from the next start",
                        if s.foveated { "on" } else { "off" }
                    );
                }
                Action::Quit => {
                    fwlog!("menu: quit");
                    menu.close();
                    STOP.store(true, Relaxed);
                }
                Action::Close => menu.close(),
                Action::GapLess | Action::GapMore => {
                    let d = if act == Action::GapMore { 0.01 } else { -0.01 };
                    s.place.gap = ((s.place.gap + d).clamp(0.0, 0.5) * 100.0).round() / 100.0;
                    push_key(&mut unsaved, Key::Gap);
                    replace = true;
                }
                Action::ResetSizes => {
                    s.panel_size.clear();
                    push_key(&mut unsaved, Key::PanelSizes);
                    replace = true;
                }
                Action::Done => {
                    editor.active = false;
                    editor.drag = None;
                    menu.close();
                }
                Action::Pick(i) => {
                    if let Some(h) = picker_hosts.get(i).cloned() {
                        browser = None;
                        picker_error = None;
                        menu.close();
                        let t = Target::Picked(h.addr, h.name.clone());
                        let (rx, p) = start_connect(t.clone());
                        (connecting, progress, target) = (Some(rx), p, Some(t));
                    }
                }
                Action::SwitchHost => {
                    fwlog!("menu: switch computer");
                    menu.close();
                    editor.active = false;
                    editor.drag = None;
                    progress.cancel();
                    connecting = None;
                    failure = None;
                    if let Some(st) = stream.take() {
                        for e in pointer.release_all(&mut keyboard).events {
                            st.input(e);
                        }
                        for (code, down) in keyboard.take_events() {
                            st.input(InputEvent::Key { code, down });
                        }
                        st.stop(!s.quit_on_exit);
                    }
                    notice_quad = None;
                    replace = true;
                    ask = true;
                    picker_error = None;
                    browser = Some(Browser::start(hosts_path()));
                }
            }
            if !unsaved.is_empty() {
                last_edit = now;
            }
            if replace {
                (poses, scales) = place(&s, stream.as_ref());
            }
            last_info = 0;
        }
        if !menu.is_open() && editor.active {
            editor.active = false;
            editor.drag = None;
        }

        // To the host: the fovea, the gamepad, stats; the rumble back.
        if let Some(st) = &mut stream {
            if let Some(plan) = &st.plan {
                let f = pointer
                    .gaze()
                    .map_or(st.fovea, |g| plan.follow(st.fovea, g));
                if f != st.fovea || now - st.fovea_sent_ms >= 100 {
                    st.fovea = f;
                    st.fovea_sent_ms = now;
                    st.send(ClientMsg::Fovea { cx: f.0, cy: f.1 });
                }
            }
            let pad = pointer.pad();
            if st
                .pad_sent
                .is_none_or(|(p, at)| p != pad || now - at >= 100)
            {
                st.pad_sent = Some((pad, now));
                st.input(InputEvent::Gamepad(Some(pad)));
            }
            if let Some(a) = &mut actions {
                let r = st.state.rumble.load(Relaxed);
                a.rumble(
                    &xr,
                    (r >> 16) as f32 / 65535.0,
                    (r & 0xffff) as f32 / 65535.0,
                );
            }
            if now - st.stats_sent_ms >= 5000 {
                st.stats_sent_ms = now;
                st.send(ClientMsg::Stats(st.stats()));
            }
        }

        // Every 5 s: the log line (and the menu's numbers).
        if stats
            .since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
        {
            let secs = stats.since.unwrap().elapsed().as_secs_f64();
            if let Some(st) = &mut stream {
                let rs = st.wall.take_stats();
                let n = rs.frames.max(1) as f64;
                let vs = &st.decoder.stats;
                let lost = st.state.frames_lost.load(Relaxed);
                stats.poor = lost > st.lost_seen;
                st.lost_seen = lost;
                fwlog!(
                    "xr: {:.0} fps, {} missed | video: {:.0} fps shown, decoded->on wall {:.1} ms, received->on wall {:.1} ms, convert gpu {:.2} avg / {:.2} max (received {}, decoded {}, errors {}, dropped {}, lost {}, fec {}, idr {}, rtt {:.1} ms)",
                    stats.frames as f64 / secs,
                    stats.missed,
                    rs.frames as f64 / secs,
                    rs.latency_sum / n,
                    rs.network_sum / n,
                    rs.gpu_sum / n,
                    rs.gpu_max,
                    vs.received.load(Relaxed),
                    vs.decoded.load(Relaxed),
                    vs.errors.load(Relaxed),
                    vs.dropped.load(Relaxed),
                    lost,
                    st.state.fec_recovered.load(Relaxed),
                    st.state.idr_requests.load(Relaxed),
                    st.state.rtt_us.load(Relaxed) as f64 / 1000.0,
                );
                stats.shown = rs.frames as f64 / secs;
                stats.latency = rs.latency_sum / n;
            }
            stats.fps = stats.frames as f64 / secs;
            stats.last_missed = stats.missed;
            stats.frames = 0;
            stats.missed = 0;
            stats.since = Some(Instant::now());
        }

        if menu.is_open() && now - last_info > 500 {
            last_info = now;
            let mut info = Vec::new();
            if let Some(st) = &stream {
                let w = &st.started.wall;
                info.push(format!("Wall {}x{} @ {} Hz", w.width, w.height, w.hz));
                info.push(format!(
                    "Video {:.0} fps, headset {:.0} fps",
                    stats.shown, stats.fps
                ));
                info.push(format!(
                    "Decoded->wall {:.1} ms, missed {}",
                    stats.latency, stats.last_missed
                ));
                info.push(format!(
                    "Network {}, {} Mbps, {:.0} ms",
                    if stats.poor { "POOR (loss)" } else { "ok" },
                    st.started.video.bitrate_kbps / 1000,
                    st.state.rtt_us.load(Relaxed) as f64 / 1000.0
                ));
                info.push(match &st.plan {
                    Some(p) => format!(
                        "Foveated {}x{}: {}, {}",
                        p.w,
                        p.h,
                        if st.wall.foveated() { "on" } else { "waiting" },
                        if pointer.gaze_from_eyes() {
                            "eyes"
                        } else {
                            "head"
                        }
                    ),
                    None => "Not foveated".into(),
                });
            } else {
                info.push("Not connected yet".into());
            }
            let (hosts, hosts_note) = match &browser {
                Some(b) => {
                    picker_hosts = b.hosts();
                    (
                        host_rows(&picker_hosts),
                        picker_note(&picker_hosts, b.searching_for(), picker_error.as_deref()),
                    )
                }
                None => (Vec::new(), String::new()),
            };
            menu.set_state(MenuState {
                hosts,
                hosts_note,
                hosts_error: picker_error.is_some(),
                passthrough,
                face_head: s.place.face_head,
                keyboard: keyboard.is_open(),
                size: s.size,
                gap: s.place.gap,
                foveated: s.foveated,
                foveated_now: stream.as_ref().is_some_and(|st| st.plan.is_some()),
                info,
            });
        }

        // The notice: progress while connecting, or why it stopped.
        let wanted: Option<(String, Vec<(String, i32)>)> = if let Some((title, msg, _)) = &failure {
            // draw_notice wraps it.
            Some((title.to_string(), vec![(msg.to_string(), 2)]))
        } else if stream.is_none() {
            progress.status.lock().unwrap().as_ref().map(notice_lines)
        } else {
            None
        };
        if wanted != notice_shown {
            if let Some((title, lines)) = &wanted {
                draw_notice(&mut notice.canvas, title, lines);
                notice.upload(&xr);
                if notice_quad.is_none() || notice_shown.is_none() {
                    notice_quad = Some(Quad::in_front(
                        &head,
                        1.2,
                        0.0,
                        0.9,
                        0.9 * NOTICE_H as f32 / NOTICE_W as f32,
                    ));
                }
            }
            notice_shown = wanted;
        }
        if menu.is_open() && menu.dirty {
            menu.draw(&mut menu_sprite.canvas, now);
            menu_sprite.upload(&xr);
            menu.dirty = false;
        }
        if keyboard.is_open() && keyboard.dirty {
            keyboard.draw(&mut kb_sprite.canvas);
            kb_sprite.upload(&xr);
            keyboard.dirty = false;
        }

        // This frame's layers, within the runtime's limit: background,
        // panels, handles, keyboard, menu, notice, rays, dots.
        let mut layers = Layers::default();
        if fs.should_render {
            let space = xr.space();
            if let Some(st) = &stream {
                if let Some(views) = xr.views(t) {
                    st.wall.background(&mut layers, space, &views, passthrough);
                }
                st.wall.panels(
                    &mut layers,
                    space,
                    &poses,
                    &cylinders,
                    &st.regions,
                    s.place.radius,
                );
            }
            // Not streaming yet: nothing behind the notice (the runtime's
            // black, or the room with passthrough).
            let max = xr.max_layers as usize;
            let mut extra: Vec<QuadItem> = Vec::new();
            if keyboard.is_open() {
                let q = keyboard.quad;
                extra.push((
                    &kb_sprite.sc,
                    (0, 0, keyboard::W, keyboard::H),
                    q.pose,
                    (q.width, q.height),
                ));
            }
            if menu.is_open() {
                let q = menu.quad;
                extra.push((
                    &menu_sprite.sc,
                    (0, 0, menu::W, menu.page_height()),
                    q.pose,
                    (q.width, q.height),
                ));
            }
            if let (Some(q), Some(_)) = (&notice_quad, &notice_shown) {
                extra.push((
                    &notice.sc,
                    (0, 0, NOTICE_W, NOTICE_H),
                    q.pose,
                    (q.width, q.height),
                ));
            }
            for v in &pointer.visual {
                if let Some((a, b)) = v.ray {
                    if let Some((pose, len)) = ray_quad(a, b, head.position) {
                        extra.push((&images.ray, (0, 0, 16, 4), pose, (RAY_WIDTH, len)));
                    }
                }
            }
            for v in &pointer.visual {
                if let Some((p, q)) = v.dot {
                    extra.push((
                        &images.dot,
                        (0, 0, 64, 64),
                        Pose {
                            orientation: q,
                            position: p,
                        },
                        (DOT_SIZE, DOT_SIZE),
                    ));
                }
            }
            // Corner handles, as room allows.
            let mut handles = Vec::new();
            if editor.active {
                for p in editor.handle_panels() {
                    let (Some(pose), Some(cyl)) = (poses.get(p), cylinders.get(p)) else {
                        continue;
                    };
                    for (sx, sy) in CORNERS {
                        let hot = editor.is_hot(crate::edit::Corner { panel: p, sx, sy });
                        let size = if hot { HANDLE_HOT_M } else { HANDLE_M };
                        let hp = handle_pose(pose, cyl, s.place.radius, sx, sy, size);
                        handles.push((
                            if hot {
                                &images.handle_hot
                            } else {
                                &images.handle
                            },
                            (0, 0, 48, 48),
                            hp,
                            (size, size),
                        ));
                    }
                }
            }
            let room = max.saturating_sub(layers.len() + extra.len());
            handles.truncate(room);
            for (sc, rect, pose, size) in handles.into_iter().chain(extra) {
                if layers.len() >= max {
                    break;
                }
                layers.quad(space, sc.raw(), rect, &pose, size, true);
            }
        }
        if let Err(e) = xr.submit(t, passthrough, &mut layers) {
            fwlog!("xr: {e:#}");
        }
    }

    fwlog!("stopping");
    progress.cancel();
    if let Some(st) = stream.take() {
        for e in pointer.release_all(&mut keyboard).events {
            st.input(e);
        }
        for (code, down) in keyboard.take_events() {
            st.input(InputEvent::Key { code, down });
        }
        st.send(ClientMsg::Stats(st.stats()));
        st.stop(!s.quit_on_exit);
        fwlog!(
            "{}",
            if s.quit_on_exit {
                "host: asked to close the wall"
            } else {
                "host: the wall stays up (quit_on_exit = false)"
            }
        );
    }
    if !unsaved.is_empty() {
        save(&s, &unsaved, &mut conf_mtime);
    }
    Ok(exit_code)
}

fn push_key(keys: &mut Vec<Key>, k: Key) {
    if !keys.contains(&k) {
        keys.push(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::v3;

    #[test]
    fn ray_quad_faces_the_head() {
        let (pose, len) =
            ray_quad(v3(0.0, 0.0, 0.0), v3(0.0, 0.0, -2.0), v3(0.0, 0.5, 0.5)).unwrap();
        assert!((len - 2.0).abs() < 1e-5);
        // Its long axis (y) along the ray, its face (z) towards the head.
        let y = pose.orientation.rotate(v3(0.0, 1.0, 0.0));
        let z = pose.orientation.rotate(v3(0.0, 0.0, 1.0));
        assert!((y - v3(0.0, 0.0, -1.0)).len() < 1e-4);
        assert!(z.y > 0.9);
        assert!(ray_quad(V3::default(), v3(0.0, 0.0, 0.001), V3::default()).is_none());
    }

    fn seen(name: &str, paired: bool, last_used: u64, version: u32) -> Seen {
        let mut list = Vec::new();
        let mut hosts = Hosts::default();
        let key = [name.len() as u8; 32];
        if paired {
            hosts.pin(crate::hosts::PinnedHost {
                name: name.into(),
                address: "10.0.0.7".into(),
                port: 48389,
                public_key: key,
                last_used,
            });
        }
        net::merge_for_test(
            &mut list,
            name,
            "10.0.0.7:48389".parse().unwrap(),
            key,
            version,
            &hosts,
        );
        list.remove(0)
    }

    #[test]
    fn steps_parse_and_come_due() {
        let mut st = Steps::parse("3 pick=Desk Wall; 20.5 switch;bad; 9x quit; 40 quit");
        assert_eq!(st.due(2999), None);
        assert_eq!(st.due(3000), Some(Step::Pick("Desk Wall".into())));
        assert_eq!(st.due(20_000), None);
        assert_eq!(st.due(20_500), Some(Step::Do(Action::SwitchHost)));
        assert_eq!(st.due(99_000), Some(Step::Do(Action::Quit)));
        assert_eq!(st.due(99_000), None);
    }

    #[test]
    fn picker_rows_and_note() {
        let v = framewall_proto::PROTOCOL_VERSION;
        let found = vec![
            seen("desk wall", true, 200, v),
            seen("laptop", true, 100, v),
            seen("new pc wall", false, 0, v),
            seen("older", false, 0, v + 1),
        ];
        let rows = host_rows(&found);
        assert_eq!(rows[0].detail, "10.0.0.7, paired, last used");
        assert_eq!(rows[1].detail, "10.0.0.7, paired");
        assert_eq!(rows[2].detail, "10.0.0.7, new: pairs with a PIN");
        assert!(rows[..3].iter().all(|r| r.enabled) && !rows[3].enabled);
        assert!(picker_note(&[], Duration::from_secs(1), None).starts_with("Looking"));
        assert!(picker_note(&[], Duration::from_secs(9), None).starts_with("No computer found"));
        assert!(picker_note(&found, Duration::from_secs(1), None).starts_with("Point at"));
        assert_eq!(
            picker_note(&found, Duration::from_secs(1), Some("Can't stream (x): no")),
            "Can't stream (x): no"
        );
        let many: Vec<Seen> = (0..MAX_HOSTS + 2).map(|_| found[2].clone()).collect();
        assert_eq!(host_rows(&many).len(), MAX_HOSTS);
        assert!(picker_note(&many, Duration::from_secs(1), None).starts_with("8 computers answer"));
    }

    #[test]
    fn notice_text_stays_in_the_box() {
        let bg = rgb8(22, 24, 30);
        let (title, lines) = notice_lines(&Status::Starting(
            "TylerCachyLaptop wall with a long name".into(),
        ));
        let check = |title: &str, lines: &[(String, i32)]| {
            let mut c = Canvas::new(NOTICE_W, NOTICE_H);
            draw_notice(&mut c, title, lines);
            for y in 4..NOTICE_H {
                for x in (0..NOTICE_PAD / 2).chain(NOTICE_W - NOTICE_PAD / 2..NOTICE_W) {
                    assert_eq!(c.px[(y * NOTICE_W + x) as usize], bg, "text at {x},{y}");
                }
            }
            for x in 0..NOTICE_W {
                assert_eq!(
                    c.px[((NOTICE_H - 1) * NOTICE_W + x) as usize],
                    bg,
                    "text at the bottom"
                );
            }
        };
        check(&title, &lines);
        let (title, lines) = notice_lines(&Status::Pairing {
            host: "TylerCachyLaptop wall".into(),
            pin: "1234".into(),
            note: Some("the last one expired".into()),
        });
        check(&title, &lines);
        let long = "the connection to the host was lost because something went wrong ".repeat(8);
        check(
            "A very long title that cannot possibly fit on one line",
            &[(long, 2)],
        );
    }

    #[test]
    fn notice_lines_show_the_pin_big() {
        let (_, lines) = notice_lines(&Status::Pairing {
            host: "pc wall".into(),
            pin: "1234".into(),
            note: None,
        });
        assert_eq!(lines[0].0, "Pairing with pc wall: on the PC, run");
        assert_eq!(lines[1], ("framewall pair 1234".into(), 6));
        // It fits the notice.
        assert!(canvas::text_width(&lines[1].0, 6) <= NOTICE_W);
        assert!(canvas::text_width(&lines[0].0, 3) <= NOTICE_W);
    }
}
