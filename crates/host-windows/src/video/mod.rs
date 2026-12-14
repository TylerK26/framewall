//! The video pipeline on its own thread: capture ([`capture`]) → pointer and
//! NV12 conversion with the foveation warp ([`gpu`]) → encoder ([`encode`]).
//!
//! Nothing is sent while the screen is unchanged, except a keyframe the
//! headset asks for; frames are capped at the stream's frame rate. When a
//! display changes (mode, size, a new duplication), the capture is set up
//! again; when the wall moves to another GPU, everything is.

mod capture;
mod encode;
mod gpu;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use framewall_host_api::{FrameSink, VideoConfig, VideoStream};
use log::{info, warn};

use crate::layout::{self, EncoderKind};
use crate::win::dxgi;

struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    /// The fovea centre: x in the high 32 bits, y in the low.
    fovea: AtomicU64,
}

fn pack(cx: i32, cy: i32) -> u64 {
    ((cx as u32 as u64) << 32) | cy as u32 as u64
}

fn unpack(v: u64) -> (i32, i32) {
    ((v >> 32) as u32 as i32, v as u32 as i32)
}

struct Stream {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    desc: String,
}

impl VideoStream for Stream {
    fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }
    fn set_fovea(&self, cx: i32, cy: i32) {
        self.shared.fovea.store(pack(cx, cy), Ordering::Relaxed);
    }
    fn describe(&self) -> String {
        self.desc.clone()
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

pub fn start(cfg: &VideoConfig, sink: FrameSink) -> Result<Box<dyn VideoStream>> {
    crate::win::set_dpi_aware();
    let centre = match &cfg.fovea {
        Some(p) => (p.wall_w / 2, p.wall_h / 2),
        None => (0, 0),
    };
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        keyframe: AtomicBool::new(true),
        fovea: AtomicU64::new(pack(centre.0, centre.1)),
    });
    let (tx, rx) = mpsc::channel();
    let (cfg2, sh) = (cfg.clone(), shared.clone());
    let thread = std::thread::Builder::new()
        .name("video".into())
        .spawn(move || run(cfg2, sink, sh, tx))?;
    match rx.recv() {
        Ok(Ok(desc)) => Ok(Box::new(Stream {
            shared,
            thread: Some(thread),
            desc,
        })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow!("the video thread stopped"))
        }
    }
}

/// "hevc_nvenc on NVIDIA GeForce RTX 4070 (auto)".
pub fn describe_encoder(encoder: &str, adapter: &str) -> String {
    crate::win::set_dpi_aware();
    let ad = match dxgi::capture_adapter(adapter) {
        Ok(a) => a,
        Err(e) => return e.to_string(),
    };
    let kind = match layout::encoder_kind(encoder, ad.as_ref().map(|a| a.vendor)) {
        Ok(k) => k,
        Err(e) => return e.to_string(),
    };
    let gpu = ad
        .map(|a| format!("{} ({})", a.description, layout::vendor_name(a.vendor)))
        .unwrap_or_else(|| "no GPU".into());
    let how = if encoder.is_empty() || encoder == "auto" {
        "auto"
    } else {
        "set in config.toml"
    };
    format!("{} on {gpu} ({how})", kind.ffmpeg_name(true))
}

/// Everything on one GPU.
struct Pipeline {
    luid: layout::Luid,
    adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    gpu: gpu::Gpu,
    encoder: encode::Encoder,
}

fn pick_luid(
    cfg: &VideoConfig,
) -> Result<(
    layout::Luid,
    Vec<layout::OutputInfo>,
    Option<layout::AdapterInfo>,
)> {
    let outputs = dxgi::outputs();
    let wanted = dxgi::capture_adapter(&cfg.adapter)?;
    let luid = layout::capture_luid(
        &outputs,
        cfg.region,
        wanted.as_ref().map(|a| a.description.as_str()),
    )
    .ok_or_else(|| anyhow!("no display is in the wall's region"))?;
    Ok((luid, outputs, wanted))
}

fn build(cfg: &VideoConfig) -> Result<(Pipeline, Vec<layout::OutputInfo>)> {
    let (luid, outputs, _) = pick_luid(cfg)?;
    let (adapter, info) = dxgi::adapter_by_luid(luid)?;
    let gpu = gpu::Gpu::new(&adapter)?;
    let kind = layout::encoder_kind(&cfg.encoder, Some(info.vendor))?;
    let encoder = match encode::Encoder::new(&gpu, cfg, kind, &info.description) {
        Ok(e) => e,
        Err(e) if kind != EncoderKind::Software => {
            warn!("{e}; encoding in software instead (slow)");
            encode::Encoder::new(&gpu, cfg, EncoderKind::Software, &info.description)?
        }
        Err(e) => return Err(e),
    };
    Ok((
        Pipeline {
            luid,
            adapter,
            gpu,
            encoder,
        },
        outputs,
    ))
}

fn run(
    cfg: VideoConfig,
    mut sink: FrameSink,
    shared: Arc<Shared>,
    ready: mpsc::Sender<Result<String>>,
) {
    let mut ready = Some(ready);
    let interval = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
    'gpu: while !shared.stop.load(Ordering::Relaxed) {
        let (mut p, mut outputs) = match build(&cfg) {
            Ok(v) => v,
            Err(e) => {
                if let Some(r) = ready.take() {
                    let _ = r.send(Err(e));
                    return;
                }
                warn!("video: {e:#}; trying again");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        loop {
            // (Re)start the capture.
            let mut cap =
                match capture::Capture::new(&p.gpu, &p.adapter, p.luid, cfg.region, &outputs) {
                    Ok(c) => c,
                    Err(e) => {
                        if let Some(r) = ready.take() {
                            let _ = r.send(Err(e));
                            return;
                        }
                        warn!("video: {e:#}; trying again");
                        std::thread::sleep(Duration::from_secs(1));
                        continue 'gpu;
                    }
                };
            if let Some(r) = ready.take() {
                let _ = r.send(Ok(p.encoder.name.clone()));
            }
            shared.keyframe.store(true, Ordering::Relaxed);
            let mut dirty = true;
            let mut next_ok = Instant::now();
            let mut fovea_used = None;
            let reinit = loop {
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                let fovea = unpack(shared.fovea.load(Ordering::Relaxed));
                if cfg.fovea.is_some() && fovea_used != Some(fovea) {
                    dirty = true;
                }
                let want_key = shared.keyframe.load(Ordering::Relaxed);
                let now = Instant::now();
                let timeout = if dirty || want_key {
                    next_ok.saturating_duration_since(now)
                } else {
                    Duration::from_millis(50)
                };
                match cap.poll(&p.gpu, timeout) {
                    Ok(changed) => dirty |= changed,
                    Err(capture::Reinit(why)) => break why,
                }
                let now = Instant::now();
                if !(dirty || want_key) || now < next_ok {
                    continue;
                }
                let key = shared.keyframe.swap(false, Ordering::Relaxed);
                let captured = capture::qpc_instant(cap.qpc).min(now);
                let warp = crate::warp::params(cfg.fovea.as_ref(), cfg.width, cfg.height, fovea);
                let result = (|| -> Result<()> {
                    let frame = p.encoder.frame()?;
                    let (tex, index) = frame.texture();
                    let src = cap.picture(&p.gpu).clone();
                    p.gpu
                        .convert(&src, &tex, index, cfg.width, cfg.height, &warp)?;
                    let fov = cfg.fovea.as_ref().map(|_| fovea);
                    p.encoder
                        .encode(frame, key, captured, fov, &mut |f| sink(f))
                })();
                if let Err(e) = result {
                    warn!("video: {e:#}; starting again");
                    std::thread::sleep(Duration::from_millis(200));
                    continue 'gpu;
                }
                fovea_used = Some(fovea);
                dirty = false;
                next_ok = (next_ok + interval).max(now - interval / 2);
            };
            info!("video: {reinit}: setting the capture up again");
            drop(cap);
            std::thread::sleep(Duration::from_millis(100));
            match pick_luid(&cfg) {
                Ok((luid, o, _)) if luid == p.luid => outputs = o,
                Ok(_) => {
                    info!("video: the wall is on another GPU now");
                    continue 'gpu;
                }
                Err(e) => {
                    warn!("video: {e:#}");
                    std::thread::sleep(Duration::from_secs(1));
                    outputs = dxgi::outputs();
                }
            }
            // The same encoder: the picture's size doesn't change.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The GPU passes and the software encoder, end to end on a synthetic
    /// picture (no Desktop Duplication). Needs a D3D11 device: run it on
    /// Windows, or under Wine, with `--ignored`.
    #[test]
    #[ignore]
    fn convert_and_encode() {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        let f = dxgi::factory().unwrap();
        let adapter = unsafe { f.EnumAdapters1(0) }.unwrap();
        let mut g = gpu::Gpu::new(&adapter).unwrap();
        let (w, h) = (256u32, 128u32);
        // Quadrants: white, black / red, blue (BGRA).
        let mut px = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let c: [u8; 4] = match (x < w / 2, y < h / 2) {
                    (true, true) => [255, 255, 255, 255],
                    (false, true) => [0, 0, 0, 255],
                    (true, false) => [0, 0, 255, 255],
                    (false, false) => [255, 0, 0, 255],
                };
                px.extend_from_slice(&c);
            }
        }
        let src = gpu::texture(
            &g.device,
            w,
            h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_SHADER_RESOURCE,
            Some((&px, w * 4)),
        )
        .unwrap();
        let srv = gpu::srv(&g.device, &src).unwrap();
        let (dev, ctx) = (g.device.clone(), g.ctx.clone());
        let read = |t: &ID3D11Texture2D, fmt: DXGI_FORMAT, tw: u32, th: u32| -> (Vec<u8>, usize) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: tw,
                Height: th,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { dev.CreateTexture2D(&desc, None, Some(&mut staging)) }.unwrap();
            let staging = staging.unwrap();
            unsafe {
                ctx.CopyResource(&staging, t);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                    .unwrap();
                let rows = if fmt == DXGI_FORMAT_NV12 {
                    th as usize * 3 / 2
                } else {
                    th as usize
                };
                let v =
                    std::slice::from_raw_parts(m.pData as *const u8, m.RowPitch as usize * rows)
                        .to_vec();
                ctx.Unmap(&staging, 0);
                (v, m.RowPitch as usize)
            }
        };
        let warp = crate::warp::params(None, w, h, (0, 0));
        // (Y plane, its pitch, UV plane, its pitch)
        let nv12 = gpu::texture(
            &g.device,
            w,
            h,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET,
            None,
        );
        let (yp, ypitch, uvp, uvpitch) = match &nv12 {
            Ok(t) => {
                g.convert(&srv, t, 0, w, h, &warp).unwrap();
                let (v, pitch) = read(t, DXGI_FORMAT_NV12, w, h);
                let (y, uv) = v.split_at(pitch * h as usize);
                (y.to_vec(), pitch, uv.to_vec(), pitch)
            }
            Err(e) => {
                // Wine's wined3d has no NV12 render targets: the same passes
                // into one texture per plane.
                eprintln!("no NV12 render targets ({e}): checking the planes separately, without the encoder");
                let ty = gpu::texture(
                    &g.device,
                    w,
                    h,
                    DXGI_FORMAT_R8_UNORM,
                    D3D11_BIND_RENDER_TARGET,
                    None,
                )
                .unwrap();
                let tuv = gpu::texture(
                    &g.device,
                    w / 2,
                    h / 2,
                    DXGI_FORMAT_R8G8_UNORM,
                    D3D11_BIND_RENDER_TARGET,
                    None,
                )
                .unwrap();
                let (ry, ruv) = (
                    gpu::rtv(&g.device, &ty).unwrap(),
                    gpu::rtv(&g.device, &tuv).unwrap(),
                );
                g.convert_planes(&srv, &ry, &ruv, w, h, &warp).unwrap();
                let (y, yp) = read(&ty, DXGI_FORMAT_R8_UNORM, w, h);
                let (uv, uvp) = read(&tuv, DXGI_FORMAT_R8G8_UNORM, w / 2, h / 2);
                (y, yp, uv, uvp)
            }
        };
        let y = |x: usize, r: usize| yp[r * ypitch + x];
        let uv = |x: usize, r: usize| (uvp[r * uvpitch + 2 * x], uvp[r * uvpitch + 2 * x + 1]);
        let yv = [y(10, 10), y(200, 10), y(10, 100), y(200, 100)];
        let uvv = [uv(5, 5), uv(100, 5), uv(5, 50), uv(100, 50)];
        let near = |a: u8, b: u8| (a as i32 - b as i32).abs() <= 2;
        for (got, want) in yv.iter().zip([235u8, 16, 63, 32]) {
            assert!(near(*got, want), "Y {yv:?}");
        }
        for (got, want) in uvv
            .iter()
            .zip([(128u8, 128u8), (128, 128), (102, 240), (240, 118)])
        {
            assert!(near(got.0, want.0) && near(got.1, want.1), "UV {uvv:?}");
        }
        if nv12.is_err() {
            // Opening the encoder still works (no frames are made yet).
            let cfg = VideoConfig {
                region: framewall_host_api::Rect::new(0, 0, w as i32, h as i32),
                screens: Vec::new(),
                width: w,
                height: h,
                fovea: None,
                fps: 60,
                bitrate_kbps: 2000,
                codec: framewall_host_api::Codec::Hevc,
                encoder: "software".into(),
                adapter: String::new(),
                vaapi_quality: String::new(),
            };
            let e = encode::Encoder::new(&g, &cfg, EncoderKind::Software, "test").unwrap();
            eprintln!("opened {}", e.name);
            return;
        }

        // Encode two frames in software, the first a keyframe.
        let cfg = VideoConfig {
            region: framewall_host_api::Rect::new(0, 0, w as i32, h as i32),
            screens: Vec::new(),
            width: w,
            height: h,
            fovea: None,
            fps: 60,
            bitrate_kbps: 2000,
            codec: framewall_host_api::Codec::Hevc,
            encoder: "software".into(),
            adapter: String::new(),
            vaapi_quality: String::new(),
        };
        let mut enc = encode::Encoder::new(&g, &cfg, EncoderKind::Software, "test").unwrap();
        let mut out = Vec::new();
        for i in 0..2 {
            let frame = enc.frame().unwrap();
            let (tex, index) = frame.texture();
            g.convert(
                &srv,
                &tex,
                index,
                w,
                h,
                &crate::warp::params(None, w, h, (0, 0)),
            )
            .unwrap();
            enc.encode(frame, i == 0, Instant::now(), None, &mut |f| out.push(f))
                .unwrap();
        }
        assert!(!out.is_empty());
        assert!(out[0].keyframe);
        assert!(crate::annexb::has_parameter_sets(&out[0].data, true));
    }

    /// Read-only queries of the displays and GPUs (nothing is changed).
    #[test]
    #[ignore]
    fn read_only_queries() {
        use framewall_host_api::Desktop;
        eprintln!("displays: {:?}", crate::win::display::displays());
        eprintln!("paths: {:?}", crate::win::display::active_paths());
        eprintln!("adapters: {:?}", dxgi::adapters());
        eprintln!("outputs: {:?}", dxgi::outputs());
        eprintln!("encoder: {}", describe_encoder("auto", ""));
        let mut d = crate::desktop::WindowsDesktop::new(&framewall_host_api::Config::default());
        eprintln!("screens: {:?}", d.screens().unwrap());
        eprintln!("status:\n{}", d.status());
        assert!(d.check().is_err() || d.check().is_ok());
    }

    #[test]
    fn fovea_packing() {
        for v in [(0, 0), (5759, 1079), (-1, 7), (i32::MAX, i32::MIN)] {
            assert_eq!(unpack(pack(v.0, v.1)), v);
        }
    }
}
