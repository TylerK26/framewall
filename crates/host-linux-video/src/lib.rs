//! framewall's video on Linux: capture (wlr-screencopy, KWin's or Mutter's
//! screencasts over PipeWire), composition on the compositor's GPU with
//! Vulkan (outputs placed in the wall, foveation warp, RGB -> NV12 BT.709
//! limited range) and hardware encoding with FFmpeg (VA-API, NVENC) or
//! software (x265/x264).
//!
//! One thread per stream does all of it: wait for a new picture (or a
//! keyframe request, or a fovea move), compose it, encode it, hand it to the
//! sink; at most `fps` times a second and only when something changed.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

mod compose;
mod cuda;
mod drm;
mod encode;
mod gpu;
mod kwin;
mod mutter;
mod pw;
mod wl;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use framewall_host_api::{CaptureSpec, EncodedFrame, FrameSink, VideoConfig, VideoStream};

use compose::{Composer, Source, Warp};
use encode::{Backend, Coder, Encoder, Picture, Settings};
use gpu::Gpu;

/// Starts capturing and encoding; frames go to `sink` on the stream's
/// thread until the returned stream is dropped.
pub fn start(spec: &CaptureSpec, cfg: &VideoConfig, sink: FrameSink) -> Result<Box<dyn VideoStream>> {
    if *spec == CaptureSpec::DesktopDuplication {
        bail!("Desktop Duplication is Windows-only");
    }
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        keyframe: AtomicBool::new(true),
        fovea: AtomicU64::new(pack(cfg.region.w / 2, cfg.region.h / 2)),
        error: std::sync::Mutex::new(None),
    });
    let (tx, rx) = mpsc::channel();
    let (spec, cfg, sh) = (spec.clone(), cfg.clone(), shared.clone());
    let thread = std::thread::Builder::new().name("framewall-video".into()).spawn(move || {
        let mut p = match Pipeline::new(&spec, &cfg) {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        let _ = tx.send(Ok(p.describe()));
        if let Err(e) = p.run(&sh, sink) {
            log::error!("video stream stopped: {e:#}");
            *sh.error.lock().unwrap() = Some(format!("{e:#}"));
        }
    })?;
    let describe = match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            let _ = thread.join();
            return Err(e);
        }
        Err(_) => {
            shared.stop.store(true, Ordering::Relaxed);
            bail!("the video stream didn't start within 20 s");
        }
    };
    log::info!("video: {describe}");
    Ok(Box::new(Stream { shared, thread: Some(thread), describe }))
}

/// One line for `framewall status`: the GPU the desktop draws on and the
/// encoder `auto` picks there.
pub fn describe_encoder(encoder: &str, adapter: &str) -> String {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .and_then(|d| d.split(':').next().map(str::to_string))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "the desktop".into());
    let (node, how) = match pick_node(adapter) {
        Ok(n) => n,
        Err(e) => return format!("no GPU found: {e:#}"),
    };
    let vendor = drm::vendor(&node);
    let enc = if encoder.is_empty() || encoder == "auto" { vendor.encoder().to_string() } else { encoder.to_string() };
    let lead = match how {
        NodeFrom::Adapter => format!("using {} ({}, set by adapter)", node.display(), vendor.name()),
        NodeFrom::Compositor => format!("{desktop} draws on {} ({})", node.display(), vendor.name()),
        NodeFrom::BootVga => format!("{desktop} probably draws on {} ({}, the boot GPU)", node.display(), vendor.name()),
    };
    format!("{lead}: encoder {enc}")
}

enum NodeFrom {
    Adapter,
    Compositor,
    BootVga,
}

fn pick_node(adapter: &str) -> Result<(PathBuf, NodeFrom)> {
    if !adapter.is_empty() {
        let p = PathBuf::from(adapter);
        if drm::rdev(&p).is_none() {
            bail!("adapter {adapter} isn't a device (expected a render node like /dev/dri/renderD128)");
        }
        return Ok((p, NodeFrom::Adapter));
    }
    if let Some(n) = wl::compositor_gpu() {
        return Ok((n, NodeFrom::Compositor));
    }
    drm::boot_vga_render_node().map(|n| (n, NodeFrom::BootVga)).ok_or_else(|| anyhow!("no GPU render node in /dev/dri"))
}

fn pack(x: i32, y: i32) -> u64 {
    ((x as u32 as u64) << 32) | y as u32 as u64
}

fn unpack(v: u64) -> (i32, i32) {
    ((v >> 32) as u32 as i32, v as u32 as i32)
}

struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    fovea: AtomicU64,
    /// Why `run` ended, if it failed.
    error: std::sync::Mutex<Option<String>>,
}

struct Stream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    describe: String,
}

impl VideoStream for Stream {
    fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    fn set_fovea(&self, cx: i32, cy: i32) {
        self.shared.fovea.store(pack(cx, cy), Ordering::Relaxed);
    }

    fn describe(&self) -> String {
        self.describe.clone()
    }

    fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Capture {
    Wlr(wl::ScreenCopy),
    Pw { pw: pw::PwCapture, _session: Session },
}

/// Held for as long as the capture runs.
#[allow(dead_code)]
enum Session {
    KWin(kwin::KWinStream),
    Mutter(mutter::MutterSession),
}

impl Capture {
    fn wait(&mut self, timeout: Duration) -> Result<()> {
        match self {
            Capture::Wlr(c) => c.wait(timeout),
            Capture::Pw { pw, _session } => {
                if let Session::KWin(k) = _session {
                    k.poll()?;
                }
                pw.wait(timeout)
            }
        }
    }

    fn take_new(&mut self) -> Option<Instant> {
        match self {
            Capture::Wlr(c) => c.take_new(),
            Capture::Pw { pw, .. } => pw.take_new(),
        }
    }

    fn with_sources<R>(&self, f: impl FnOnce(&[Source]) -> R) -> R {
        match self {
            Capture::Wlr(c) => f(&c.sources()),
            Capture::Pw { pw, .. } => pw.with_sources(f),
        }
    }
}

struct Info {
    captured: Instant,
    fovea: Option<(i32, i32)>,
}

struct Pipeline {
    gpu: Arc<Gpu>,
    // Drop order: the capture and encoder go before the composer and GPU.
    capture: Capture,
    encoder: Encoder,
    /// Taken by `run`'s encoding thread.
    coder: Option<Coder<Info>>,
    composer: Composer,
    cfg: VideoConfig,
}

impl Pipeline {
    fn new(spec: &CaptureSpec, cfg: &VideoConfig) -> Result<Pipeline> {
        let (node, _) = pick_node(&cfg.adapter)?;
        let gpu = Gpu::new(&node).with_context(|| format!("Vulkan on {}", node.display()))?;
        let backend = if cfg.encoder.is_empty() || cfg.encoder == "auto" {
            Backend::parse(gpu.vendor.encoder())?
        } else {
            Backend::parse(&cfg.encoder)?
        };
        let (w, h) = ((cfg.width + 1) & !1, (cfg.height + 1) & !1);
        if let Some(f) = &cfg.fovea {
            if (f.w as u32, f.h as u32) != (cfg.width, cfg.height) || (f.wall_w, f.wall_h) != (cfg.region.w, cfg.region.h) {
                bail!("the fovea plan doesn't match the stream's size");
            }
        }
        let settings = Settings {
            backend,
            codec: cfg.codec,
            width: w,
            height: h,
            fps: cfg.fps.max(1),
            bitrate_kbps: cfg.bitrate_kbps,
            vaapi_quality: cfg.vaapi_quality.clone(),
        };
        let (mut encoder, coder) = Encoder::new(&gpu, &settings)?;
        let composer = Composer::new(&gpu, w, h, encoder.buffer_kind())?;
        encoder.bind(&composer)?;
        let capture = match spec {
            CaptureSpec::WlrScreencopy => Capture::Wlr(wl::ScreenCopy::new(&gpu, cfg.region)?),
            CaptureSpec::KWinRegion => {
                let (k, target) = kwin::KWinStream::start(cfg.region)?;
                let pw = pw::PwCapture::new(&gpu, target, (cfg.region.w as u32, cfg.region.h as u32), cfg.fps)?;
                Capture::Pw { pw, _session: Session::KWin(k) }
            }
            CaptureSpec::MutterArea => {
                let (m, target) = mutter::MutterSession::start(cfg.region)?;
                let pw = pw::PwCapture::new(&gpu, target, (cfg.region.w as u32, cfg.region.h as u32), cfg.fps)?;
                Capture::Pw { pw, _session: Session::Mutter(m) }
            }
            CaptureSpec::DesktopDuplication => unreachable!(),
        };
        Ok(Pipeline { gpu, capture, encoder, coder: Some(coder), composer, cfg: cfg.clone() })
    }

    fn describe(&self) -> String {
        format!("{} on {} ({})", self.encoder.name, self.gpu.node.display(), self.gpu.name)
    }

    /// Captures and composes on this thread and encodes on another, so a
    /// picture is drawn (3D/compute engine) while the one before it encodes
    /// (video engine): one after the other, the two don't fit in a 144 Hz
    /// frame. At most one picture waits for the encoder.
    fn run(&mut self, sh: &Shared, mut sink: FrameSink) -> Result<()> {
        let mut coder = self.coder.take().ok_or_else(|| anyhow!("the stream already ran"))?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Picture, bool, Info)>(0);
        let encoding = std::thread::Builder::new().name("framewall-encode".into()).spawn(move || -> Result<()> {
            let mut packets = Vec::new();
            for (pic, keyframe, info) in rx {
                let t = Instant::now();
                coder.encode(pic, keyframe, info, &mut packets)?;
                log::trace!("encode {:?}", t.elapsed());
                for p in packets.drain(..) {
                    sink(EncodedFrame { data: p.data, keyframe: p.keyframe, fovea: p.info.fovea, captured: p.info.captured });
                }
            }
            Ok(())
        })?;
        let r = self.capture_loop(sh, tx);
        let e = encoding.join().map_err(|_| anyhow!("the encoding thread panicked"))?;
        // The encoder's error, if it stopped first, explains the loop's.
        e.and(r)
    }

    fn capture_loop(&mut self, sh: &Shared, tx: std::sync::mpsc::SyncSender<(Picture, bool, Info)>) -> Result<()> {
        let interval = Duration::from_secs_f64(1.0 / self.cfg.fps.max(1) as f64);
        // A frame that comes late may be followed a little early (so a
        // stream at the display's own rate doesn't lose frames to jitter),
        // but on average there are at most `fps` a second.
        let early = interval.mul_f64(0.8);
        let mut next = Instant::now();
        let mut pending: Option<Instant> = None;
        let mut fovea_used: Option<(i32, i32)> = None;
        let mut have_picture = false;
        while !sh.stop.load(Ordering::Relaxed) {
            if let Some(t) = self.capture.take_new() {
                pending = Some(pending.map_or(t, |p| p.min(t)));
                have_picture = true;
            }
            let fovea = self.cfg.fovea.map(|_| unpack(sh.fovea.load(Ordering::Relaxed)));
            let moved = fovea.is_some() && fovea != fovea_used && have_picture;
            let key = sh.keyframe.load(Ordering::Relaxed) && have_picture;
            let now = Instant::now();
            if (pending.is_some() || moved || key) && now >= next {
                let keyframe = sh.keyframe.swap(false, Ordering::Relaxed);
                let warp = match (&self.cfg.fovea, fovea) {
                    (Some(plan), Some(c)) => Warp::fovea(plan, c),
                    _ => Warp::plain(self.cfg.region.w, self.cfg.region.h),
                };
                let t0 = Instant::now();
                let targets = self.encoder.targets()?;
                let comp = &mut self.composer;
                self.capture.with_sources(|s| comp.compose(s, &warp, targets))?;
                let pic = self.encoder.picture(&self.composer)?;
                let t1 = Instant::now();
                let captured = pending.take().unwrap_or(t0);
                if tx.send((pic, keyframe, Info { captured, fovea })).is_err() {
                    // The encoder stopped; `run` reports why.
                    return Ok(());
                }
                log::trace!("compose {:?}, waited for the encoder {:?}", t1 - t0, t1.elapsed());
                fovea_used = fovea;
                next = (next + interval).max(t0 + early);
                continue;
            }
            let wait = if pending.is_some() || moved || key {
                next.saturating_duration_since(now)
            } else {
                Duration::from_millis(20)
            };
            self.capture.wait(wait.max(Duration::from_micros(200)))?;
        }
        Ok(())
    }
}
