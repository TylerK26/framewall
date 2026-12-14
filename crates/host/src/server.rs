//! `framewall serve`: the service the headset connects to.
//!
//! - TCP (config `port`): the encrypted control connection, one thread per
//!   headset; pairing, then a session (wall + stream).
//! - UDP (same port): discovery probes, and the headsets' media hellos
//!   (which tell the host where to send the stream).
//! - A local socket for the CLI ([`crate::ipc`]): status, pair, up, down.
//!
//! One stream at a time: a new session takes over from the previous one
//! (the same headset reconnecting, usually).

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use framewall_host_api::{Config, InputSink, Preset, Running, VideoConfig, VideoStream, AUDIO_CHANNELS, AUDIO_RATE};
use framewall_proto::channel::{Channel, Writer};
use framewall_proto::discovery::{is_probe, Announce};
use framewall_proto::fovea::FoveaPlan;
use framewall_proto::identity::fingerprint;
use framewall_proto::input::InputEvent;
use framewall_proto::media::{Direction, Kind, MediaKeys, Opener, MAGIC};
use framewall_proto::msg::{AudioDesc, ClientMsg, Codec, HostMsg, StartRequest, Started, VideoDesc, Welcome};
use framewall_proto::wall::pick_preset;
use framewall_proto::{pair, Identity, PROTOCOL_VERSION};

use crate::media::{audio_sink, MediaOut, VideoSender, AUDIO_FRAME_SAMPLES};
use crate::paired::Paired;
use crate::platform;
use crate::wall::{WallManager, WallUp};

/// How long a wall stays up after its headset disconnected without saying
/// goodbye (it may come back: Wi-Fi hiccup, headset restarting the app).
const GRACE: Duration = Duration::from_secs(120);
/// A streaming headset pings every second.
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(20);
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a headset may wait for `framewall pair PIN`.
const PAIR_WAIT: Duration = Duration::from_secs(300);

pub struct Host {
    pub cfg: Config,
    pub identity: Identity,
    pub paired: Paired,
    pub wall: Mutex<WallManager>,
    udp: UdpSocket,
    active: Mutex<Option<Active>>,
    pairing: Mutex<Vec<PendingPair>>,
    next_id: AtomicU64,
    pub started: Instant,
}

/// The session that streams.
struct Active {
    id: u64,
    headset: String,
    control: TcpStream,
    /// The control channel's sending half (shared with the session).
    writer: Arc<Mutex<Writer<TcpStream>>>,
    opener: Opener,
    out: Arc<Mutex<MediaOut>>,
    last_hello: Option<Instant>,
    preset: Preset,
    region: framewall_host_api::Rect,
    /// Field order is drop order: the encoder stops before its sender.
    video: Box<dyn VideoStream>,
    sender: VideoSender,
    /// Held: dropping it stops the sound capture.
    #[allow(dead_code)]
    audio: Option<Box<dyn Running>>,
    input: Option<Box<dyn InputSink>>,
    last_idr: Instant,
    since: Instant,
    describe: String,
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(i) = &mut self.input {
            i.release_all();
        }
    }
}

struct PendingPair {
    id: u64,
    name: String,
    fingerprint: String,
    since: Instant,
    tx: mpsc::Sender<PinAttempt>,
}

struct PinAttempt {
    pin: String,
    reply: mpsc::Sender<std::result::Result<String, String>>,
}

impl Host {
    pub fn new(cfg: Config) -> Result<Arc<Host>> {
        let identity = Identity::load_or_create(&cfg.identity_path())
            .with_context(|| format!("reading or creating {}", cfg.identity_path().display()))?;
        let desktop = platform::detect(&cfg)?;
        let paired = Paired::new(&cfg.paired_path());
        let udp = bind_udp(cfg.port)?;
        Ok(Arc::new(Host {
            wall: Mutex::new(WallManager::new(desktop, &cfg)),
            cfg,
            identity,
            paired,
            udp,
            active: Mutex::new(None),
            pairing: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            started: Instant::now(),
        }))
    }

    /// Runs the service: never returns unless it can't start.
    pub fn run(self: &Arc<Host>, ipc: interprocess::local_socket::Listener) -> Result<()> {
        let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, self.cfg.port))
            .with_context(|| format!("listening on TCP port {} (is another framewall running?)", self.cfg.port))?;
        {
            let mut wm = self.wall.lock().unwrap();
            if let Err(e) = wm.desktop.check() {
                log::error!("{e:#}");
            }
            if wm.leftover() {
                log::info!("a wall was left up (crash or reboot): putting the screens back");
            }
            if let Err(e) = wm.down() {
                log::warn!("cleaning up: {e:#}");
            }
        }
        for w in &self.cfg.ignored {
            log::warn!("config: `{w}` is from the Sunshine-based framewall and is ignored now");
        }
        log::info!(
            "\"{}\" listening on port {} (TCP and UDP); key {}; {}",
            self.cfg.name,
            self.cfg.port,
            self.identity.fingerprint(),
            self.wall.lock().unwrap().desktop.label()
        );

        let h = self.clone();
        std::thread::Builder::new().name("udp".into()).spawn(move || h.udp_loop())?;
        let h = self.clone();
        std::thread::Builder::new().name("janitor".into()).spawn(move || h.janitor())?;
        let h = self.clone();
        std::thread::Builder::new().name("ipc".into()).spawn(move || {
            let h2 = h.clone();
            crate::ipc::serve(ipc, move |line| h2.ipc(line));
        })?;
        let h = self.clone();
        ctrlc::set_handler(move || {
            log::info!("stopping");
            h.shutdown();
            std::process::exit(0);
        })
        .context("installing the signal handler")?;

        for conn in tcp.incoming() {
            let conn = match conn {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("accepting a connection: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let h = self.clone();
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let _ = std::thread::Builder::new().name(format!("conn-{id}")).spawn(move || {
                let peer = conn.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                match h.connection(id, conn) {
                    Ok(()) => log::info!("[{id}] {peer}: closed"),
                    Err(e) => log::info!("[{id}] {peer}: {e:#}"),
                }
            });
        }
        Ok(())
    }

    /// Stops streaming and takes the wall down (service stopping).
    pub fn shutdown(&self) {
        let old = self.active.lock().unwrap().take();
        if let Some(a) = old {
            a.end("framewall stopped on the PC");
        }
        if let Err(e) = self.wall.lock().unwrap().down() {
            log::warn!("taking the wall down: {e:#}");
        }
    }

    // ---- UDP: discovery and media hellos ----

    fn udp_loop(&self) {
        let mut buf = vec![0u8; 2048];
        let announce = Announce {
            name: self.cfg.name.clone(),
            port: self.cfg.port,
            public_key: self.identity.public,
            version: PROTOCOL_VERSION,
        }
        .encode();
        loop {
            let (n, from) = match self.udp.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
                // Windows reports ICMP port unreachable from earlier sends
                // as an error on the next receive.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                Err(e) => {
                    log::warn!("UDP: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let d = &mut buf[..n];
            if is_probe(d) {
                let _ = self.udp.send_to(&announce, from);
                continue;
            }
            if d.first() != Some(&MAGIC) {
                continue;
            }
            let mut active = self.active.lock().unwrap();
            if let Some(a) = active.as_mut() {
                if let Some((Kind::Hello, _)) = a.opener.open(d) {
                    let mut out = a.out.lock().unwrap();
                    if out.dest != from {
                        log::info!("[{}] media to {from}", a.id);
                        out.dest = from;
                    }
                    a.last_hello = Some(Instant::now());
                }
            }
        }
    }

    fn janitor(&self) {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let streaming = self.active.lock().unwrap().is_some();
            let mut wm = self.wall.lock().unwrap();
            if let Some(t) = wm.down_at {
                if streaming {
                    wm.down_at = None;
                } else if Instant::now() >= t {
                    log::info!("the headset didn't come back: taking the wall down");
                    if let Err(e) = wm.down() {
                        log::warn!("taking the wall down: {e:#}");
                    }
                }
            }
            drop(wm);
            self.pairing.lock().unwrap().retain(|p| p.since.elapsed() < PAIR_WAIT + Duration::from_secs(5));
        }
    }

    // ---- a headset's connection ----

    fn connection(self: &Arc<Host>, id: u64, stream: TcpStream) -> Result<()> {
        let peer = stream.peer_addr()?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut ch = Channel::accept(stream, &self.identity).context("handshake")?;
        let key = *ch.peer_static();
        let ClientMsg::Hello(hello) = ch.recv()? else { bail!("expected Hello") };
        let fp = fingerprint(&key);
        let name = clean_name(&hello.name);
        log::info!("[{id}] {peer}: \"{name}\" ({fp}) connected");
        if hello.version != PROTOCOL_VERSION {
            ch.send(&HostMsg::Stopped {
                reason: format!(
                    "this PC runs framewall protocol {PROTOCOL_VERSION}, the headset {}: update {}",
                    hello.version,
                    if hello.version < PROTOCOL_VERSION { "framewall-vr" } else { "framewall on the PC" }
                ),
            })?;
            bail!("protocol version {} (ours: {PROTOCOL_VERSION})", hello.version);
        }
        let mut paired = self.paired.find(&key).is_some();
        let running = self.wall.lock().unwrap().up.as_ref().map(|u| u.preset);
        ch.send(&HostMsg::Welcome(Welcome {
            version: PROTOCOL_VERSION,
            host_name: self.cfg.name.clone(),
            paired,
            presets: self.cfg.presets.clone(),
            running,
        }))?;
        ch.get_ref().set_read_timeout(Some(IDLE_READ_TIMEOUT))?;
        loop {
            match ch.recv::<ClientMsg>()? {
                ClientMsg::PairStart { spake } => {
                    paired = self.pair(id, &mut ch, &name, &key, &spake)? || paired;
                }
                ClientMsg::Ping { t_us } => ch.send(&HostMsg::Pong { t_us })?,
                ClientMsg::Stop { keep_wall } => {
                    if !keep_wall && self.active.lock().unwrap().is_none() {
                        self.wall.lock().unwrap().down()?;
                    }
                    return Ok(());
                }
                ClientMsg::Start(req) => {
                    if !paired {
                        ch.send(&HostMsg::Stopped {
                            reason: "not paired: pair the headset first (it shows a PIN; run `framewall pair PIN` on the PC)".into(),
                        })?;
                        bail!("Start without pairing");
                    }
                    let hash = *ch.handshake_hash();
                    return self.session(id, ch, peer, &name, &hash, req);
                }
                other => log::debug!("[{id}] ignoring {other:?} before Start"),
            }
        }
    }

    /// Pairing (see framewall_proto::pair). Ok(true) when paired.
    fn pair(&self, id: u64, ch: &mut Channel<TcpStream>, name: &str, key: &[u8; 32], spake: &[u8]) -> Result<bool> {
        let (tx, rx) = mpsc::channel::<PinAttempt>();
        let fp = fingerprint(key);
        self.pairing.lock().unwrap().push(PendingPair {
            id,
            name: name.to_string(),
            fingerprint: fp.clone(),
            since: Instant::now(),
            tx,
        });
        let remove = || self.pairing.lock().unwrap().retain(|p| p.id != id);
        log::info!("[{id}] \"{name}\" ({fp}) wants to pair: run `framewall pair PIN` with the PIN it shows");
        ch.send(&HostMsg::PairWaiting)?;
        let deadline = Instant::now() + PAIR_WAIT;
        let attempt = loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(a) => break a,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() > deadline {
                        remove();
                        ch.send(&HostMsg::PairResult(Err("nobody entered the PIN on the PC in time".into())))?;
                        return Ok(false);
                    }
                    if closed(ch.get_ref()) {
                        remove();
                        bail!("the headset left while waiting for the PIN");
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("pairing cancelled"),
            }
        };
        remove();
        let hash = *ch.handshake_hash();
        let (state, msg) = pair::start(&attempt.pin, &hash);
        let result = (|| -> Result<bool> {
            let k = state.finish(spake)?;
            ch.send(&HostMsg::PairSpake { spake: msg })?;
            ch.get_ref().set_read_timeout(Some(Duration::from_secs(30)))?;
            let mac = loop {
                match ch.recv::<ClientMsg>()? {
                    ClientMsg::PairConfirm { mac } => break mac,
                    ClientMsg::Ping { t_us } => ch.send(&HostMsg::Pong { t_us })?,
                    other => bail!("expected PairConfirm, got {other:?}"),
                }
            };
            ch.get_ref().set_read_timeout(Some(IDLE_READ_TIMEOUT))?;
            if k.check_client(&mac) {
                self.paired.add(name, key)?;
                ch.send(&HostMsg::PairResult(Ok(k.host_mac())))?;
                Ok(true)
            } else {
                ch.send(&HostMsg::PairResult(Err("wrong PIN".into())))?;
                Ok(false)
            }
        })();
        match &result {
            Ok(true) => {
                log::info!("[{id}] paired with \"{name}\" ({fp})");
                let _ = attempt.reply.send(Ok(format!("paired with \"{name}\" ({fp})")));
            }
            Ok(false) => {
                log::warn!("[{id}] pairing with \"{name}\": wrong PIN");
                let _ = attempt.reply.send(Err(format!(
                    "wrong PIN for \"{name}\": the headset shows a new PIN; try again with that one"
                )));
            }
            Err(e) => {
                let _ = attempt.reply.send(Err(format!("pairing with \"{name}\" failed: {e:#}")));
            }
        }
        result
    }

    fn session(
        self: &Arc<Host>,
        id: u64,
        ch: Channel<TcpStream>,
        peer: SocketAddr,
        name: &str,
        hash: &[u8; 32],
        req: StartRequest,
    ) -> Result<()> {
        let control = ch.get_ref().try_clone()?;
        let (mut reader, writer) = ch.split(|s| s.try_clone())?;
        let writer = Arc::new(Mutex::new(writer));
        let started = match self.start_stream(id, name, peer, hash, &req, control, writer.clone()) {
            Ok(s) => s,
            Err(e) => {
                log::error!("[{id}] starting the stream: {e:#}");
                writer.lock().unwrap().send(&HostMsg::Stopped { reason: format!("{e:#}") })?;
                // Leave any wall up for a moment: the headset may retry.
                self.schedule_down(Some(GRACE));
                return Ok(());
            }
        };
        writer.lock().unwrap().send(&HostMsg::Started(started))?;
        self.with_active(id, |a| {
            a.sender.ready.store(true, Ordering::Release);
            a.sender.need_idr.store(true, Ordering::Release);
        });

        let h = self.clone();
        let w2 = writer.clone();
        let ticker = std::thread::Builder::new().name(format!("tick-{id}")).spawn(move || h.ticker(id, w2))?;

        reader.get_ref().set_read_timeout(Some(STREAM_READ_TIMEOUT))?;
        let mut keep_wall = None;
        let end = loop {
            let msg = match reader.recv::<ClientMsg>() {
                Ok(m) => m,
                Err(e) => break Err(e),
            };
            match msg {
                ClientMsg::Input(ev) => {
                    if self.with_active(id, |a| a.input_event(ev)).is_none() {
                        break Ok(());
                    }
                }
                ClientMsg::Fovea { cx, cy } => {
                    self.with_active(id, |a| a.video.set_fovea(cx, cy));
                }
                ClientMsg::RequestIdr => {
                    self.with_active(id, |a| {
                        if a.last_idr.elapsed() > Duration::from_millis(100) {
                            a.last_idr = Instant::now();
                            a.video.request_keyframe();
                        }
                    });
                }
                ClientMsg::Ping { t_us } => {
                    if writer.lock().unwrap().send(&HostMsg::Pong { t_us }).is_err() {
                        break Ok(());
                    }
                }
                ClientMsg::Stats(s) => {
                    log::info!(
                        "[{id}] headset: {} frames received, {} lost, {} rebuilt with FEC, {} decoded, {} shown",
                        s.frames_received,
                        s.frames_lost,
                        s.fec_recovered,
                        s.frames_decoded,
                        s.frames_shown
                    );
                }
                ClientMsg::Stop { keep_wall: k } => {
                    keep_wall = Some(k);
                    break Ok(());
                }
                ClientMsg::Start(_) => log::warn!("[{id}] Start while streaming: ignored"),
                other => log::debug!("[{id}] ignoring {other:?}"),
            }
        };
        let grace = match keep_wall {
            Some(true) => None,
            Some(false) => Some(Duration::ZERO),
            None => Some(GRACE),
        };
        let ours = self.end_session(id, grace);
        let _ = ticker.join();
        if ours {
            match (&end, keep_wall) {
                (_, Some(true)) => log::info!("[{id}] stream stopped; the wall stays up"),
                (_, Some(false)) => log::info!("[{id}] stream stopped"),
                (Err(e), None) => {
                    log::info!("[{id}] lost the headset ({e}); the wall stays up for {} s", GRACE.as_secs())
                }
                (Ok(()), None) => {}
            }
        }
        Ok(())
    }

    /// Runs `f` on the active session if it is still `id`'s.
    fn with_active<R>(&self, id: u64, f: impl FnOnce(&mut Active) -> R) -> Option<R> {
        let mut g = self.active.lock().unwrap();
        match g.as_mut() {
            Some(a) if a.id == id => Some(f(a)),
            _ => None,
        }
    }

    /// Ends session `id` if it is the active one (false: it was replaced,
    /// and the wall belongs to the new session).
    fn end_session(&self, id: u64, grace: Option<Duration>) -> bool {
        let a = {
            let mut g = self.active.lock().unwrap();
            if g.as_ref().is_some_and(|a| a.id == id) {
                g.take()
            } else {
                None
            }
        };
        let had = a.is_some();
        drop(a);
        if had {
            self.schedule_down(grace);
        }
        had
    }

    /// No session streams: take the wall down after `grace` (now for zero,
    /// never for None).
    fn schedule_down(&self, grace: Option<Duration>) {
        let mut wm = self.wall.lock().unwrap();
        if self.active.lock().unwrap().is_some() || wm.up.is_none() {
            return;
        }
        match grace {
            Some(d) if d.is_zero() => {
                if let Err(e) = wm.down() {
                    log::warn!("taking the wall down: {e:#}");
                }
            }
            Some(d) => wm.down_at = Some(Instant::now() + d),
            None => wm.down_at = None,
        }
    }

    /// Rumble to the headset, keyframes the sender asks for, and a log line
    /// every 10 s.
    fn ticker(&self, id: u64, writer: Arc<Mutex<Writer<TcpStream>>>) {
        let mut last_log = Instant::now();
        let mut last = (0u64, 0u64, 0u64);
        loop {
            std::thread::sleep(Duration::from_millis(16));
            let r = self.with_active(id, |a| {
                if let Some(e) = a.video.error() {
                    return Err(e);
                }
                if a.sender.need_idr.swap(false, Ordering::AcqRel) {
                    a.last_idr = Instant::now();
                    a.video.request_keyframe();
                }
                let rumble = a.input.as_mut().and_then(|i| i.take_rumble());
                let stats = if last_log.elapsed() >= Duration::from_secs(10) {
                    let c = &a.sender.counters;
                    let now = (
                        c.frames.load(Ordering::Relaxed),
                        c.bytes.load(Ordering::Relaxed),
                        c.dropped.load(Ordering::Relaxed),
                    );
                    let secs = last_log.elapsed().as_secs_f64();
                    let line = format!(
                        "[{id}] {:.0} fps, {:.1} Mbit/s, {} frames dropped (sender behind), {} send errors",
                        (now.0 - last.0) as f64 / secs,
                        (now.1 - last.1) as f64 * 8.0 / secs / 1e6,
                        now.2 - last.2,
                        a.out.lock().unwrap().errors
                    );
                    last = now;
                    last_log = Instant::now();
                    if a.last_hello.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) && a.since.elapsed() > Duration::from_secs(5) {
                        log::warn!("[{id}] no media hello from the headset for a while (firewall blocking UDP?)");
                    }
                    Some(line)
                } else {
                    None
                };
                Ok((rumble, stats))
            });
            let (rumble, stats) = match r {
                None => return,
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    log::error!("[{id}] the video stream stopped: {e}");
                    let _ = writer.lock().unwrap().send(&HostMsg::Stopped { reason: format!("the PC's video stream stopped: {e}") });
                    // Closing the connection ends the session (the wall
                    // stays up for the headset's reconnect).
                    let _ = self.with_active(id, |a| a.control.shutdown(Shutdown::Both));
                    return;
                }
            };
            if let Some((low, high)) = rumble {
                if writer.lock().unwrap().send(&HostMsg::Rumble { low, high }).is_err() {
                    return;
                }
            }
            if let Some(s) = stats {
                log::info!("{s}");
            }
        }
    }

    fn start_stream(
        &self,
        id: u64,
        name: &str,
        peer: SocketAddr,
        hash: &[u8; 32],
        req: &StartRequest,
        control: TcpStream,
        writer: Arc<Mutex<Writer<TcpStream>>>,
    ) -> Result<Started> {
        // One stream at a time: stop the one running.
        let old = self.active.lock().unwrap().take();
        if let Some(o) = old {
            log::info!("[{}] \"{}\" replaced by [{id}] \"{name}\"", o.id, o.headset);
            o.end(&format!("\"{name}\" started streaming from this PC"));
        }
        let preset = pick_preset(&self.cfg.presets, req.preset.as_ref(), req.display_hz)
            .context("no wall presets in the config")?;
        if req.preset.is_some_and(|p| p != preset) {
            log::warn!("[{id}] the headset asked for preset {} which isn't in the config: using {preset}", req.preset.unwrap());
        }
        let wall: WallUp = self.wall.lock().unwrap().up(&preset)?;
        let region = wall.region;
        let fovea = req.foveation.and_then(|p| FoveaPlan::make(region.w, region.h, p));
        let (w, h) = match &fovea {
            Some(f) => (f.w as u32, f.h as u32),
            None => (region.w as u32, region.h as u32),
        };
        let auto = auto_bitrate(w, h, preset.hz);
        let bitrate = req.bitrate_kbps.unwrap_or(auto).clamp(1000, self.cfg.max_bitrate_kbps);
        let vcfg = VideoConfig {
            region,
            screens: wall.screens.clone(),
            width: w,
            height: h,
            fovea,
            fps: preset.hz,
            bitrate_kbps: bitrate,
            codec: Codec::Hevc,
            encoder: self.cfg.encoder.clone(),
            adapter: self.cfg.adapter.clone(),
            vaapi_quality: self.cfg.vaapi_quality.clone(),
        };
        let keys = MediaKeys::derive(hash);
        let dest = SocketAddr::new(peer.ip(), req.media_port);
        let out = Arc::new(Mutex::new(MediaOut::new(self.udp.try_clone()?, &keys.host_to_client, dest)));
        let max_datagram = (req.max_datagram as usize).clamp(576, 1472);
        let epoch = self.started;
        let sender = VideoSender::start(out.clone(), max_datagram, self.cfg.fec_percent, preset.hz, epoch);
        let spec = self.wall.lock().unwrap().desktop.capture_spec();
        let video = platform::start_video(&spec, &vcfg, sender.sink())?;
        let describe = video.describe();
        let audio = if req.audio && self.cfg.audio {
            match platform::start_audio(audio_sink(out.clone(), sender.ready.clone())) {
                Ok(a) => Some(a),
                Err(e) => {
                    log::warn!("[{id}] no sound: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let input = match platform::input() {
            Ok(mut i) => {
                i.set_screens(&wall.screens);
                Some(i)
            }
            Err(e) => {
                log::warn!("[{id}] no input from the headset: {e:#}");
                None
            }
        };
        log::info!(
            "[{id}] streaming {}x{}{} @ {} Hz, {} Mbit/s, {describe}{}",
            w,
            h,
            if fovea.is_some() { format!(" (foveated, wall {}x{})", region.w, region.h) } else { String::new() },
            preset.hz,
            bitrate / 1000,
            if audio.is_some() { ", with sound" } else { "" }
        );
        let started = Started {
            preset,
            wall: wall.desc.clone(),
            video: VideoDesc { codec: Codec::Hevc, width: w, height: h, fps: preset.hz, bitrate_kbps: bitrate, fovea, encoder: describe.clone() },
            audio: audio.as_ref().map(|_| AudioDesc { rate: AUDIO_RATE, channels: AUDIO_CHANNELS, frame_samples: AUDIO_FRAME_SAMPLES }),
            media_port: self.cfg.port,
        };
        *self.active.lock().unwrap() = Some(Active {
            id,
            headset: name.to_string(),
            control,
            writer,
            opener: Opener::new(&keys.client_to_host, Direction::ClientToHost),
            out,
            last_hello: None,
            preset,
            region,
            video,
            sender,
            audio,
            input,
            last_idr: Instant::now(),
            since: Instant::now(),
            describe,
        });
        Ok(started)
    }

    // ---- the CLI's requests ----

    fn ipc(self: &Arc<Host>, line: &str) -> Result<String> {
        let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        match cmd {
            "ping" => Ok("pong\n".into()),
            "status" => Ok(self.status()),
            "pair" => self.ipc_pair(rest),
            "up" => {
                let preset: Preset = rest.parse().map_err(anyhow::Error::msg)?;
                let mut wm = self.wall.lock().unwrap();
                let u = wm.up(&preset)?;
                Ok(format!("{}\n", describe_wall(&u)))
            }
            "down" => {
                let old = self.active.lock().unwrap().take();
                if let Some(a) = old {
                    a.end("the wall was closed on the PC (framewall down)");
                }
                self.wall.lock().unwrap().down()?;
                Ok("wall down, screens back where they were\n".into())
            }
            "quit" => {
                let h = self.clone();
                std::thread::spawn(move || {
                    // Reply first, then stop.
                    std::thread::sleep(Duration::from_millis(200));
                    h.shutdown();
                    std::process::exit(0);
                });
                Ok("stopping\n".into())
            }
            _ => bail!("unknown request: {line}"),
        }
    }

    fn ipc_pair(&self, rest: &str) -> Result<String> {
        let mut pending = self.pairing.lock().unwrap();
        if rest.is_empty() {
            if pending.is_empty() {
                return Ok("no headset is waiting to pair (choose Pair in the headset's menu, or start framewall-vr: it shows a PIN)\n".into());
            }
            return Ok(pending
                .iter()
                .map(|p| format!("\"{}\" ({}) waiting for {} s\n", p.name, p.fingerprint, p.since.elapsed().as_secs()))
                .collect());
        }
        let mut words = rest.splitn(2, ' ');
        let pin = pair::normalize_pin(words.next().unwrap_or("")).context("the PIN is 4 digits, as the headset shows it")?;
        let which = words.next().map(str::trim).unwrap_or("");
        let idx = if which.is_empty() {
            if pending.is_empty() {
                bail!("no headset is waiting to pair: start framewall-vr (or choose Pair in its menu) first");
            }
            pending.len() - 1
        } else {
            pending
                .iter()
                .rposition(|p| p.name.eq_ignore_ascii_case(which) || p.fingerprint == which)
                .with_context(|| format!("no headset named {which} is waiting to pair"))?
        };
        let p = pending.remove(idx);
        drop(pending);
        let (tx, rx) = mpsc::channel();
        p.tx.send(PinAttempt { pin, reply: tx }).ok().context("the headset stopped waiting")?;
        match rx.recv_timeout(Duration::from_secs(40)) {
            Ok(Ok(msg)) => Ok(format!("{msg}\n")),
            Ok(Err(msg)) => bail!("{msg}"),
            Err(_) => bail!("the headset didn't finish pairing"),
        }
    }

    pub fn status(&self) -> String {
        let mut s = String::new();
        s += &format!(
            "framewall {} \"{}\": port {} (TCP and UDP), key {}, up {}\n",
            env!("CARGO_PKG_VERSION"),
            self.cfg.name,
            self.cfg.port,
            self.identity.fingerprint(),
            human_duration(self.started.elapsed())
        );
        {
            let mut wm = self.wall.lock().unwrap();
            s += &wm.desktop.status();
            if !s.ends_with('\n') {
                s.push('\n');
            }
            for w in wm.desktop.warnings() {
                s += &format!("warning: {w}\n");
            }
            match &wm.up {
                Some(u) => {
                    s += &format!("wall: {}", describe_wall(u));
                    if let Some(t) = wm.down_at {
                        s += &format!(" (comes down in {} s unless the headset returns)", t.saturating_duration_since(Instant::now()).as_secs());
                    }
                    s.push('\n');
                }
                None => s += "wall: down\n",
            }
        }
        match self.active.lock().unwrap().as_ref() {
            Some(a) => {
                s += &format!(
                    "streaming to \"{}\" ({}) for {}: {} at {},{} {}x{}; {}\n",
                    a.headset,
                    a.out.lock().unwrap().dest,
                    human_duration(a.since.elapsed()),
                    a.preset,
                    a.region.x,
                    a.region.y,
                    a.region.w,
                    a.region.h,
                    a.describe
                );
            }
            None => s += "not streaming\n",
        }
        for p in self.pairing.lock().unwrap().iter() {
            s += &format!("\"{}\" ({}) is waiting to pair: framewall pair PIN\n", p.name, p.fingerprint);
        }
        let paired = self.paired.list();
        s += &format!(
            "paired headsets: {}\n",
            if paired.is_empty() { "none".to_string() } else { paired.iter().map(|h| format!("\"{}\"", h.name)).collect::<Vec<_>>().join(", ") }
        );
        s
    }
}

impl Active {
    /// Ends the session: tells the headset why, then closes the connection.
    fn end(self, reason: &str) {
        log::info!("[{}] ending: {reason}", self.id);
        if let Ok(mut w) = self.writer.try_lock() {
            let _ = w.send(&HostMsg::Stopped { reason: reason.to_string() });
        } else {
            // Busy (a send stuck on a full socket): don't wait for it.
            log::warn!("[{}] couldn't tell the headset why", self.id);
        }
        let _ = self.control.shutdown(Shutdown::Both);
    }

    fn input_event(&mut self, ev: InputEvent) {
        let Some(i) = self.input.as_mut() else { return };
        match ev {
            InputEvent::MouseMove { x, y } => {
                let r = self.region;
                i.mouse_move(r.x + x.clamp(0, r.w - 1), r.y + y.clamp(0, r.h - 1));
            }
            InputEvent::MouseButton { button, down } => i.mouse_button(button, down),
            InputEvent::Scroll { vertical, horizontal } => i.scroll(vertical, horizontal),
            InputEvent::Key { code, down } => i.key(code, down),
            InputEvent::Gamepad(s) => i.gamepad(s),
        }
    }
}

/// The video bitrate for a stream size (as framewall-vr chose it before):
/// 80 Mbit/s for 4K at 60 Hz, scaled by pixel rate, 20..150 Mbit/s.
pub fn auto_bitrate(w: u32, h: u32, fps: u32) -> u32 {
    let rate = w as f64 * h as f64 * fps as f64;
    (80_000.0 * rate / (3840.0 * 2160.0 * 60.0)).clamp(20_000.0, 150_000.0) as u32
}

pub fn describe_wall(u: &WallUp) -> String {
    let panels: Vec<String> = u.desc.panels.iter().map(|p| p.name.clone()).collect();
    format!(
        "{} -> {}x{} at {},{} ({}), up {}",
        u.preset,
        u.region.w,
        u.region.h,
        u.region.x,
        u.region.y,
        panels.join(" | "),
        human_duration(u.since.elapsed())
    )
}

fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else {
        format!("{} h {} min", s / 3600, s / 60 % 60)
    }
}

/// A headset name from the network, made safe to log and show.
fn clean_name(s: &str) -> String {
    let n: String = s.chars().filter(|c| !c.is_control()).take(64).collect();
    if n.trim().is_empty() { "headset".into() } else { n.trim().to_string() }
}

/// Whether the peer closed the connection (checked without reading).
fn closed(s: &TcpStream) -> bool {
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    let r = s.peek(&mut b);
    let _ = s.set_nonblocking(false);
    matches!(r, Ok(0)) || matches!(r, Err(e) if e.kind() != ErrorKind::WouldBlock)
}

fn bind_udp(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Room for a few big keyframes while the network catches up.
    let _ = s.set_send_buffer_size(4 << 20);
    let _ = s.set_recv_buffer_size(1 << 20);
    s.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port).into())
        .with_context(|| format!("listening on UDP port {port} (is another framewall running?)"))?;
    Ok(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrates() {
        assert_eq!(auto_bitrate(3840, 2160, 60), 80_000);
        assert_eq!(auto_bitrate(1280, 720, 30), 20_000);
        assert_eq!(auto_bitrate(7680, 1440, 144), 150_000);
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("Steam\nFrame"), "SteamFrame");
        assert_eq!(clean_name("  "), "headset");
    }
}
