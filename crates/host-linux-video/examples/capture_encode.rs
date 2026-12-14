//! Captures the desktop for a few seconds and writes the stream to a file.
//!
//!   cargo run -p framewall-linux-video --example capture_encode -- \
//!       [--encoder vaapi|nvenc|software|auto] [--seconds 5] [--fps 60]
//!       [--fovea] [--h264] [--capture wlr|mutter|kwin] [--out wall.hevc]
//!
//! The wall is the bounding box of the outputs (`wlr-randr --json`). Run
//! with RUST_LOG=framewall_linux_video=trace for per-frame compose/encode
//! times. Only reads the screen.

use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use framewall_host_api::proto::fovea::{FoveaParams, FoveaPlan};
use framewall_host_api::{CaptureSpec, Codec, EncodedFrame, Rect, VideoConfig};

fn outputs() -> Vec<Rect> {
    let out = std::process::Command::new("wlr-randr").arg("--json").output().expect("wlr-randr");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("wlr-randr --json");
    let mut rects = Vec::new();
    for o in v.as_array().unwrap() {
        if !o["enabled"].as_bool().unwrap_or(false) {
            continue;
        }
        let scale = o["scale"].as_f64().unwrap_or(1.0);
        let mode = o["modes"].as_array().unwrap().iter().find(|m| m["current"].as_bool() == Some(true)).unwrap();
        let (mut w, mut h) = (mode["width"].as_f64().unwrap(), mode["height"].as_f64().unwrap());
        if matches!(o["transform"].as_str(), Some("90" | "270" | "flipped-90" | "flipped-270")) {
            std::mem::swap(&mut w, &mut h);
        }
        rects.push(Rect::new(
            o["position"]["x"].as_i64().unwrap() as i32,
            o["position"]["y"].as_i64().unwrap() as i32,
            (w / scale).round() as i32,
            (h / scale).round() as i32,
        ));
    }
    rects
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let encoder = opt("--encoder").unwrap_or_else(|| "auto".into());
    let seconds: f64 = opt("--seconds").map(|s| s.parse().unwrap()).unwrap_or(5.0);
    let fps: u32 = opt("--fps").map(|s| s.parse().unwrap()).unwrap_or(60);
    let codec = if flag("--h264") { Codec::H264 } else { Codec::Hevc };
    let out = opt("--out").unwrap_or_else(|| format!("wall.{}", if codec == Codec::Hevc { "hevc" } else { "h264" }));
    let spec = match opt("--capture").as_deref() {
        None | Some("wlr") => CaptureSpec::WlrScreencopy,
        Some("mutter") => CaptureSpec::MutterArea,
        Some("kwin") => CaptureSpec::KWinRegion,
        Some(o) => anyhow::bail!("unknown capture {o}"),
    };

    let rects = outputs();
    let region = Rect::bbox(&rects).expect("no outputs");
    println!("wall {}x{}+{}+{} from {} output(s)", region.w, region.h, region.x, region.y, rects.len());
    println!("{}", framewall_linux_video::describe_encoder(&encoder, ""));
    let fovea = if flag("--fovea") { FoveaPlan::make(region.w, region.h, FoveaParams::default()) } else { None };
    let (width, height) = fovea.map(|f| (f.w as u32, f.h as u32)).unwrap_or((region.w as u32, region.h as u32));
    // The old default: 80 Mbit/s for 4K60, by pixel rate.
    let bitrate = ((80000.0 * (width as f64 * height as f64 * fps as f64) / (3840.0 * 2160.0 * 60.0)) as u32).clamp(20000, 150000);
    let cfg = VideoConfig {
        region,
        screens: Vec::new(),
        width,
        height,
        fovea,
        fps,
        bitrate_kbps: bitrate,
        codec,
        encoder,
        adapter: String::new(),
        vaapi_quality: "speed".into(),
    };
    println!("stream {width}x{height} @ {fps} fps, {bitrate} kbit/s{}", if fovea.is_some() { ", foveated" } else { "" });

    struct Stats {
        file: File,
        frames: u32,
        keyframes: u32,
        bytes: usize,
        latency: Vec<Duration>,
        sizes: Vec<usize>,
    }
    let stats = Arc::new(Mutex::new(Stats {
        file: File::create(&out)?,
        frames: 0,
        keyframes: 0,
        bytes: 0,
        latency: Vec::new(),
        sizes: Vec::new(),
    }));
    let s = stats.clone();
    let sink = Box::new(move |f: EncodedFrame| {
        let mut s = s.lock().unwrap();
        s.file.write_all(&f.data).unwrap();
        s.frames += 1;
        s.keyframes += f.keyframe as u32;
        s.bytes += f.data.len();
        s.latency.push(f.captured.elapsed());
        s.sizes.push(f.data.len());
        if f.keyframe || s.frames <= 3 {
            println!("frame {}: {} bytes{}{}", s.frames, f.data.len(), if f.keyframe { ", keyframe" } else { "" },
                f.fovea.map(|(x, y)| format!(", fovea {x},{y}")).unwrap_or_default());
        }
    });
    let t0 = Instant::now();
    let stream = framewall_linux_video::start(&spec, &cfg, sink)?;
    println!("started in {:?}: {}", t0.elapsed(), stream.describe());
    let start = Instant::now();
    let mut asked = false;
    while start.elapsed().as_secs_f64() < seconds {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(f) = &fovea {
            // Sweep the gaze across the wall.
            let t = start.elapsed().as_secs_f64();
            let cx = ((t * 0.7).sin() * 0.45 + 0.5) * f.wall_w as f64;
            let cy = ((t * 1.1).cos() * 0.4 + 0.5) * f.wall_h as f64;
            stream.set_fovea(cx as i32 / 16 * 16, cy as i32 / 16 * 16);
        }
        if !asked && start.elapsed().as_secs_f64() > seconds / 2.0 {
            stream.request_keyframe();
            asked = true;
        }
    }
    let t1 = Instant::now();
    drop(stream);
    println!("stopped in {:?}", t1.elapsed());
    let mut s = stats.lock().unwrap();
    let secs = start.elapsed().as_secs_f64();
    s.latency.sort();
    let pct = |v: &[Duration], p: f64| v.get(((v.len() as f64 - 1.0) * p) as usize).copied().unwrap_or_default();
    println!(
        "{} frames ({:.1} fps), {} keyframes, {:.1} Mbit/s, capture->encoded p50 {:?} p95 {:?} max {:?}",
        s.frames,
        s.frames as f64 / secs,
        s.keyframes,
        s.bytes as f64 * 8.0 / secs / 1e6,
        pct(&s.latency, 0.5),
        pct(&s.latency, 0.95),
        s.latency.last().copied().unwrap_or_default()
    );
    s.sizes.sort();
    println!("frame sizes: median {} bytes, max {} bytes", pct_usize(&s.sizes, 0.5), s.sizes.last().copied().unwrap_or(0));
    println!("wrote {out}");
    Ok(())
}

fn pct_usize(v: &[usize], p: f64) -> usize {
    v.get(((v.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0)
}
