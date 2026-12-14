//! The platform: the real one (Linux or Windows crates) or a fake one for
//! testing the protocol and transport anywhere (FRAMEWALL_FAKE=1, or a
//! build without the `platform` feature).

use anyhow::Result;
use framewall_host_api::{AudioSink, CaptureSpec, Config, Desktop, FrameSink, InputSink, Running, VideoConfig, VideoStream};

pub fn fake() -> bool {
    !cfg!(feature = "platform") || std::env::var("FRAMEWALL_FAKE").is_ok_and(|v| !v.is_empty() && v != "0")
}

pub fn detect(cfg: &Config) -> Result<Box<dyn Desktop>> {
    if fake() {
        return Ok(Box::new(fake::FakeDesktop::new()));
    }
    real::detect(cfg)
}

pub fn start_video(spec: &CaptureSpec, cfg: &VideoConfig, sink: FrameSink) -> Result<Box<dyn VideoStream>> {
    if fake() {
        return fake::start_video(cfg, sink);
    }
    real::start_video(spec, cfg, sink)
}

pub fn describe_encoder(cfg: &Config) -> String {
    if fake() {
        return "fake encoder (FRAMEWALL_FAKE)".into();
    }
    real::describe_encoder(&cfg.encoder, &cfg.adapter)
}

/// FRAMEWALL_NO_INPUT=1: the headset's input only goes to the log (tests
/// on a desktop someone is using).
pub fn input() -> Result<Box<dyn InputSink>> {
    if fake() || std::env::var("FRAMEWALL_NO_INPUT").is_ok_and(|v| !v.is_empty() && v != "0") {
        return Ok(Box::new(fake::FakeInput::default()));
    }
    real::input()
}

pub fn start_audio(sink: AudioSink) -> Result<Box<dyn Running>> {
    if fake() {
        return fake::start_audio(sink);
    }
    real::start_audio(sink)
}

/// The login service (systemd user unit / Windows Run key).
pub mod service {
    use super::*;
    use std::path::Path;

    pub fn install(exe: &Path) -> Result<()> {
        real::service::install(exe)
    }
    pub fn uninstall() -> Result<()> {
        real::service::uninstall()
    }
    pub fn restart() -> Result<()> {
        real::service::restart()
    }
    pub fn status() -> String {
        real::service::status()
    }
}

#[cfg(all(feature = "platform", target_os = "linux"))]
mod real {
    pub use framewall_linux::{detect, input, service, start_audio};
    pub use framewall_linux_video::{describe_encoder, start as start_video};
}

#[cfg(all(feature = "platform", windows))]
mod real {
    use super::*;
    pub use framewall_windows::{describe_encoder, detect, input, service, start_audio};
    pub fn start_video(_spec: &CaptureSpec, cfg: &VideoConfig, sink: FrameSink) -> Result<Box<dyn VideoStream>> {
        framewall_windows::start_video(cfg, sink)
    }
}

#[cfg(not(all(feature = "platform", any(target_os = "linux", windows))))]
mod real {
    use super::*;
    use anyhow::bail;
    pub fn detect(_: &Config) -> Result<Box<dyn Desktop>> {
        bail!("this build has no desktop support (built without the `platform` feature); set FRAMEWALL_FAKE=1")
    }
    pub fn start_video(_: &CaptureSpec, _: &VideoConfig, _: FrameSink) -> Result<Box<dyn VideoStream>> {
        bail!("no video support in this build")
    }
    pub fn describe_encoder(_: &str, _: &str) -> String {
        "no encoder in this build".into()
    }
    pub fn input() -> Result<Box<dyn InputSink>> {
        bail!("no input support in this build")
    }
    pub fn start_audio(_: AudioSink) -> Result<Box<dyn Running>> {
        bail!("no audio support in this build")
    }
    pub mod service {
        use super::*;
        pub fn install(_: &std::path::Path) -> Result<()> {
            bail!("no service support in this build: run `framewall serve`")
        }
        pub fn uninstall() -> Result<()> {
            Ok(())
        }
        pub fn restart() -> Result<()> {
            bail!("no service support in this build")
        }
        pub fn status() -> String {
            "service: not supported in this build".into()
        }
    }
}

/// A desktop with one 1920x1080 screen whose virtual monitors are only
/// names, a video "encoder" producing frames whose bytes can be checked
/// (see [`fake::check_frame`]), input that only logs, and a tone.
pub mod fake {
    use super::*;
    use framewall_host_api::{EncodedFrame, GamepadState, MouseButton, Plan, Preset, Screen};
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    pub struct FakeDesktop {
        screens: Vec<Screen>,
    }

    impl Default for FakeDesktop {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeDesktop {
        pub fn new() -> FakeDesktop {
            let s = Screen { primary: true, ..Screen::new("FAKE-1", 0, 0, 1920, 1080) };
            FakeDesktop { screens: vec![s] }
        }
    }

    impl Desktop for FakeDesktop {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn label(&self) -> String {
            "fake desktop".into()
        }
        fn check(&mut self) -> Result<()> {
            Ok(())
        }
        fn screens(&mut self) -> Result<Vec<Screen>> {
            Ok(self.screens.clone())
        }
        fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>> {
            self.remove_virtuals()?;
            let x0 = self.screens.iter().map(|s| s.right()).max().unwrap_or(0);
            let mut names = Vec::new();
            for i in 0..preset.count as i32 {
                let name = format!("FAKE-V{}", i + 1);
                let s = Screen {
                    physical: false,
                    ours: true,
                    ..Screen::new(&name, x0 + i * preset.width as i32, 0, preset.width as i32, preset.height as i32)
                };
                self.screens.push(s);
                names.push(name);
            }
            Ok(names)
        }
        fn remove_virtuals(&mut self) -> Result<()> {
            self.screens.retain(|s| !s.ours);
            Ok(())
        }
        fn place(&mut self, plan: Plan, _: &Preset) -> Result<Plan> {
            Ok(plan)
        }
        fn apply_positions(&mut self, positions: &[(String, i32, i32)], _: Option<&Preset>, _: &[String]) -> Result<()> {
            for (n, x, y) in positions {
                if let Some(s) = self.screens.iter_mut().find(|s| &s.name == n) {
                    s.x = *x;
                    s.y = *y;
                }
            }
            Ok(())
        }
        fn capture_spec(&self) -> CaptureSpec {
            CaptureSpec::WlrScreencopy
        }
        fn status(&mut self) -> String {
            "fake desktop: one 1920x1080 screen".into()
        }
    }

    /// The fake encoder's frames: `number (u64 LE) | keyframe (u8) | bytes
    /// from a generator seeded with the number`.
    pub fn fake_frame(number: u64, keyframe: bool, len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(len.max(9));
        v.extend_from_slice(&number.to_le_bytes());
        v.push(keyframe as u8);
        let mut x = number.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        while v.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.push(x as u8);
        }
        v
    }

    /// Whether `data` is an intact fake frame; returns its number.
    pub fn check_frame(data: &[u8]) -> Option<u64> {
        if data.len() < 9 {
            return None;
        }
        let n = u64::from_le_bytes(data[..8].try_into().unwrap());
        (fake_frame(n, data[8] != 0, data.len()) == data).then_some(n)
    }

    struct FakeVideo {
        stop: Arc<AtomicBool>,
        idr: Arc<AtomicBool>,
        fovea: Arc<AtomicI64>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl VideoStream for FakeVideo {
        fn request_keyframe(&self) {
            self.idr.store(true, Ordering::Relaxed);
        }
        fn set_fovea(&self, cx: i32, cy: i32) {
            self.fovea.store(((cx as i64) << 32) | (cy as u32 as i64), Ordering::Relaxed);
        }
        fn describe(&self) -> String {
            "fake encoder".into()
        }
    }

    impl Drop for FakeVideo {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    pub fn start_video(cfg: &VideoConfig, mut sink: FrameSink) -> Result<Box<dyn VideoStream>> {
        let stop = Arc::new(AtomicBool::new(false));
        let idr = Arc::new(AtomicBool::new(true));
        let fovea = Arc::new(AtomicI64::new(-1));
        let (fps, kbps, foveated) = (cfg.fps.max(1), cfg.bitrate_kbps, cfg.fovea.is_some());
        let (s2, i2, f2) = (stop.clone(), idr.clone(), fovea.clone());
        let thread = std::thread::Builder::new().name("fake-video".into()).spawn(move || {
            let interval = Duration::from_secs_f64(1.0 / fps as f64);
            let frame_bytes = (kbps as usize * 1000 / 8 / fps as usize).max(64);
            let mut n = 0u64;
            let mut next = Instant::now();
            while !s2.load(Ordering::Relaxed) {
                let key = i2.swap(false, Ordering::Relaxed);
                let len = if key { frame_bytes * 4 } else { frame_bytes / 2 + (n as usize * 7919) % frame_bytes };
                let f = f2.load(Ordering::Relaxed);
                sink(EncodedFrame {
                    data: fake_frame(n, key, len),
                    keyframe: key,
                    fovea: (foveated && f >= 0).then_some(((f >> 32) as i32, f as i32)),
                    captured: Instant::now(),
                });
                n += 1;
                next += interval;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        })?;
        Ok(Box::new(FakeVideo { stop, idr, fovea, thread: Some(thread) }))
    }

    #[derive(Default)]
    pub struct FakeInput {
        rumble: Option<(u16, u16)>,
    }

    impl InputSink for FakeInput {
        fn set_screens(&mut self, s: &[Screen]) {
            log::debug!("fake input: {} screens", s.len());
        }
        fn mouse_move(&mut self, x: i32, y: i32) {
            log::debug!("fake input: mouse to {x},{y}");
        }
        fn mouse_button(&mut self, b: MouseButton, down: bool) {
            log::debug!("fake input: {b:?} {}", if down { "down" } else { "up" });
        }
        fn scroll(&mut self, v: i16, h: i16) {
            log::debug!("fake input: scroll {v} {h}");
        }
        fn key(&mut self, code: u16, down: bool) {
            log::debug!("fake input: key {code} {}", if down { "down" } else { "up" });
        }
        fn gamepad(&mut self, state: Option<GamepadState>) {
            // Echo the triggers back as rumble, so a test can see it.
            if let Some(s) = state {
                self.rumble = Some((s.lt as u16 * 257, s.rt as u16 * 257));
            }
        }
        fn take_rumble(&mut self) -> Option<(u16, u16)> {
            self.rumble.take()
        }
        fn release_all(&mut self) {}
    }

    struct FakeAudio(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for FakeAudio {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            if let Some(t) = self.1.take() {
                let _ = t.join();
            }
        }
    }

    /// A 440 Hz tone in 10 ms chunks.
    pub fn start_audio(mut sink: AudioSink) -> Result<Box<dyn Running>> {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut phase = 0f32;
            let mut buf = vec![0i16; 960];
            let mut next = Instant::now();
            while !s2.load(Ordering::Relaxed) {
                for f in buf.chunks_mut(2) {
                    let v = (phase.sin() * 3000.0) as i16;
                    f[0] = v;
                    f[1] = v;
                    phase = (phase + 440.0 * std::f32::consts::TAU / 48000.0) % std::f32::consts::TAU;
                }
                sink(&buf);
                next += Duration::from_millis(10);
                if let Some(d) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
        });
        Ok(Box::new(FakeAudio(stop, Some(t))))
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn frames_check() {
            let f = super::fake_frame(42, true, 1000);
            assert_eq!(super::check_frame(&f), Some(42));
            let mut g = f.clone();
            g[500] ^= 1;
            assert_eq!(super::check_frame(&g), None);
        }
    }
}
