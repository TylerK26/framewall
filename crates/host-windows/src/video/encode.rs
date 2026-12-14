//! Encoding with FFmpeg on the capture GPU: D3D11 frames (NV12, rendered by
//! [`super::gpu::Gpu::convert`]) into NVENC, AMF or Quick Sync (mapped to
//! QSV surfaces), or downloaded for x265/x264. Low latency: no B-frames, an
//! endless GOP with IDR on request, CBR with about one frame of VBV.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::ptr;
use std::time::Instant;

use anyhow::{anyhow, bail, Result};
use ffmpeg_sys_next as ff;
use framewall_host_api::{Codec, EncodedFrame, VideoConfig};
use log::{debug, info};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_RENDER_TARGET};

use super::gpu::Gpu;
use crate::annexb::ParamSets;
use crate::layout::EncoderKind;

const EAGAIN: i32 = 11;

/// The start of FFmpeg's AVD3D11VADeviceContext (libavutil/hwcontext_d3d11va.h).
#[repr(C)]
struct D3D11DeviceCtx {
    device: *mut std::ffi::c_void,
    device_context: *mut std::ffi::c_void,
}

/// The start of AVD3D11VAFramesContext.
#[repr(C)]
struct D3D11FramesCtx {
    texture: *mut std::ffi::c_void,
    bind_flags: u32,
    misc_flags: u32,
}

fn err(what: &str, code: i32) -> anyhow::Error {
    let mut buf = [0 as std::ffi::c_char; 256];
    unsafe { ff::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    let s = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    anyhow!("{what}: {s}")
}

fn check(what: &str, code: i32) -> Result<i32> {
    if code < 0 {
        Err(err(what, code))
    } else {
        Ok(code)
    }
}

/// An AVFrame that's freed when dropped.
pub struct Frame(*mut ff::AVFrame);

impl Frame {
    fn alloc() -> Result<Frame> {
        let f = unsafe { ff::av_frame_alloc() };
        if f.is_null() {
            bail!("av_frame_alloc failed");
        }
        Ok(Frame(f))
    }

    /// The D3D11 texture and array slice to render into.
    pub fn texture(&self) -> (ID3D11Texture2D, u32) {
        unsafe {
            let raw = (*self.0).data[0] as *mut std::ffi::c_void;
            let t = ID3D11Texture2D::from_raw_borrowed(&raw)
                .expect("a D3D11 frame")
                .clone();
            (t, (*self.0).data[1] as usize as u32)
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

struct Buf(*mut ff::AVBufferRef);

impl Drop for Buf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ff::av_buffer_unref(&mut self.0) };
        }
    }
}

/// An NV12 frame as planar YUV 4:2:0 (for x265).
fn to_yuv420p(nv12: &Frame) -> Result<Frame> {
    let out = Frame::alloc()?;
    unsafe {
        let (s, d) = (&*nv12.0, &mut *out.0);
        d.format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
        d.width = s.width;
        d.height = s.height;
        check("av_frame_get_buffer", ff::av_frame_get_buffer(d, 0))?;
        let (w, h) = (s.width as usize, s.height as usize);
        for r in 0..h {
            ptr::copy_nonoverlapping(
                s.data[0].offset(r as isize * s.linesize[0] as isize),
                d.data[0].offset(r as isize * d.linesize[0] as isize),
                w,
            );
        }
        for r in 0..h / 2 {
            let src = std::slice::from_raw_parts(
                s.data[1].offset(r as isize * s.linesize[1] as isize),
                w / 2 * 2,
            );
            let u = std::slice::from_raw_parts_mut(
                d.data[1].offset(r as isize * d.linesize[1] as isize),
                w / 2,
            );
            let v = std::slice::from_raw_parts_mut(
                d.data[2].offset(r as isize * d.linesize[2] as isize),
                w / 2,
            );
            #[allow(clippy::chunks_exact_to_as_chunks)] // as_chunks: Rust 1.88
            for (i, p) in src.chunks_exact(2).enumerate() {
                u[i] = p[0];
                v[i] = p[1];
            }
        }
    }
    Ok(out)
}

type Pending = (i64, Instant, Option<(i32, i32)>);

pub struct Encoder {
    ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    // Dropped after the codec context (fields drop in order; ctx is freed in Drop).
    frames: Buf,
    qsv_frames: Option<Buf>,
    _qsv_device: Option<Buf>,
    _device: Buf,
    software: bool,
    hevc: bool,
    width: u32,
    height: u32,
    fps: u32,
    start: Instant,
    last_pts: i64,
    /// pts, capture time and fovea of the frames sent to the encoder.
    pending: VecDeque<Pending>,
    params: ParamSets,
    pub name: String,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_packet_free(&mut self.pkt);
        }
    }
}

fn dict_set(d: &mut *mut ff::AVDictionary, k: &str, v: &str) {
    let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap());
    unsafe { ff::av_dict_set(d, k.as_ptr(), v.as_ptr(), 0) };
}

/// The encoder's private options for low latency.
fn options(kind: EncoderKind, hevc: bool) -> Vec<(&'static str, &'static str)> {
    match kind {
        EncoderKind::Nvenc => vec![
            ("preset", "p1"),
            ("tune", "ull"),
            ("zerolatency", "1"),
            ("delay", "0"),
            ("rc", "cbr"),
            ("rc-lookahead", "0"),
            ("forced-idr", "1"),
        ],
        EncoderKind::Amf => vec![
            ("usage", "ultralowlatency"),
            ("quality", "speed"),
            ("rc", "cbr"),
            ("latency", "1"),
            ("forced_idr", "1"),
            ("header_insertion_mode", "idr"),
            ("filler_data", "0"),
        ],
        EncoderKind::Qsv => vec![
            ("preset", "veryfast"),
            ("low_power", "1"),
            ("async_depth", "1"),
            ("look_ahead", "0"),
            ("forced_idr", "1"),
        ],
        EncoderKind::Software => {
            if hevc {
                vec![
                    ("preset", "ultrafast"),
                    ("tune", "zerolatency"),
                    ("forced-idr", "1"),
                    ("x265-params", "repeat-headers=1:log-level=error"),
                ]
            } else {
                vec![
                    ("preset", "ultrafast"),
                    ("tune", "zerolatency"),
                    ("forced-idr", "1"),
                ]
            }
        }
    }
}

impl Encoder {
    pub fn new(gpu: &Gpu, cfg: &VideoConfig, kind: EncoderKind, gpu_name: &str) -> Result<Encoder> {
        let hevc = cfg.codec == Codec::Hevc;
        let name = kind.ffmpeg_name(hevc);
        let cname = CString::new(name).unwrap();
        let codec = unsafe { ff::avcodec_find_encoder_by_name(cname.as_ptr()) };
        if codec.is_null() {
            bail!("FFmpeg has no {name} encoder");
        }
        let software = kind == EncoderKind::Software;
        unsafe {
            // The D3D11 device FFmpeg shares with us.
            let device = Buf(ff::av_hwdevice_ctx_alloc(
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            ));
            if device.0.is_null() {
                bail!("av_hwdevice_ctx_alloc(d3d11va) failed");
            }
            let dctx = (*device.0).data as *mut ff::AVHWDeviceContext;
            let hw = (*dctx).hwctx as *mut D3D11DeviceCtx;
            // FFmpeg releases these references when the device goes.
            (*hw).device = gpu.device.clone().into_raw();
            (*hw).device_context = gpu.ctx.clone().into_raw();
            check("av_hwdevice_ctx_init", ff::av_hwdevice_ctx_init(device.0))?;

            let frames = Buf(ff::av_hwframe_ctx_alloc(device.0));
            if frames.0.is_null() {
                bail!("av_hwframe_ctx_alloc failed");
            }
            let fctx = (*frames.0).data as *mut ff::AVHWFramesContext;
            (*fctx).format = ff::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*fctx).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*fctx).width = cfg.width as i32;
            (*fctx).height = cfg.height as i32;
            // 0: textures as needed, single (not arrays), so they can be
            // render targets.
            (*fctx).initial_pool_size = 0;
            (*((*fctx).hwctx as *mut D3D11FramesCtx)).bind_flags =
                D3D11_BIND_RENDER_TARGET.0 as u32;
            check("av_hwframe_ctx_init", ff::av_hwframe_ctx_init(frames.0))?;

            let (mut qsv_device, mut qsv_frames) = (None, None);
            if kind == EncoderKind::Qsv {
                let mut qd: *mut ff::AVBufferRef = ptr::null_mut();
                check(
                    "deriving a QSV device",
                    ff::av_hwdevice_ctx_create_derived(
                        &mut qd,
                        ff::AVHWDeviceType::AV_HWDEVICE_TYPE_QSV,
                        device.0,
                        0,
                    ),
                )?;
                let qd = Buf(qd);
                let mut qf: *mut ff::AVBufferRef = ptr::null_mut();
                check(
                    "deriving QSV frames",
                    ff::av_hwframe_ctx_create_derived(
                        &mut qf,
                        ff::AVPixelFormat::AV_PIX_FMT_QSV,
                        qd.0,
                        frames.0,
                        0,
                    ),
                )?;
                qsv_device = Some(qd);
                qsv_frames = Some(Buf(qf));
            }

            let ctx = ff::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                bail!("avcodec_alloc_context3 failed");
            }
            let pkt = ff::av_packet_alloc();
            let mut enc = Encoder {
                ctx,
                pkt,
                frames,
                qsv_frames,
                _qsv_device: qsv_device,
                _device: device,
                software,
                hevc,
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps.max(1),
                start: Instant::now(),
                last_pts: -1,
                pending: VecDeque::new(),
                params: ParamSets::default(),
                name: format!("{name} on {gpu_name}"),
            };
            let c = &mut *ctx;
            c.width = cfg.width as i32;
            c.height = cfg.height as i32;
            c.time_base = ff::AVRational {
                num: 1,
                den: enc.fps as i32,
            };
            c.framerate = ff::AVRational {
                num: enc.fps as i32,
                den: 1,
            };
            c.gop_size = i16::MAX as i32;
            c.keyint_min = i16::MAX as i32;
            c.max_b_frames = 0;
            let bitrate = cfg.bitrate_kbps.max(1000) as i64 * 1000;
            c.bit_rate = bitrate;
            c.rc_max_rate = bitrate;
            c.rc_buffer_size = (bitrate / enc.fps as i64).clamp(1, i32::MAX as i64) as i32;
            c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            if software {
                // x264 takes NV12; x265 only planar 4:2:0.
                c.pix_fmt = if hevc {
                    ff::AVPixelFormat::AV_PIX_FMT_YUV420P
                } else {
                    ff::AVPixelFormat::AV_PIX_FMT_NV12
                };
                c.thread_count = 0;
            } else if let Some(qf) = &enc.qsv_frames {
                c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_QSV;
                c.hw_frames_ctx = ff::av_buffer_ref(qf.0);
            } else {
                c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_D3D11;
                c.hw_frames_ctx = ff::av_buffer_ref(enc.frames.0);
                c.hw_device_ctx = ff::av_buffer_ref(enc._device.0);
            }
            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            for (k, v) in options(kind, hevc) {
                dict_set(&mut opts, k, v);
            }
            let r = ff::avcodec_open2(ctx, codec, &mut opts);
            // Options the encoder didn't know are left in the dictionary.
            let mut e: *const ff::AVDictionaryEntry = ptr::null();
            loop {
                e = ff::av_dict_iterate(opts, e);
                if e.is_null() {
                    break;
                }
                debug!(
                    "{name}: option {} not used",
                    CStr::from_ptr((*e).key).to_string_lossy()
                );
            }
            ff::av_dict_free(&mut opts);
            check(&format!("opening {name}"), r)?;
            if !c.extradata.is_null() && c.extradata_size > 0 {
                enc.params.seed(
                    std::slice::from_raw_parts(c.extradata, c.extradata_size as usize),
                    hevc,
                );
            }
            info!(
                "encoding {}x{} at {} fps, {} kbit/s with {}",
                cfg.width, cfg.height, enc.fps, cfg.bitrate_kbps, enc.name
            );
            Ok(enc)
        }
    }

    /// A frame to render the next picture into.
    pub fn frame(&mut self) -> Result<Frame> {
        let f = Frame::alloc()?;
        check("av_hwframe_get_buffer", unsafe {
            ff::av_hwframe_get_buffer(self.frames.0, f.0, 0)
        })?;
        Ok(f)
    }

    /// Encodes a rendered frame; every packet out goes to `out`.
    pub fn encode(
        &mut self,
        frame: Frame,
        keyframe: bool,
        captured: Instant,
        fovea: Option<(i32, i32)>,
        out: &mut dyn FnMut(EncodedFrame),
    ) -> Result<()> {
        let pts = ((self.start.elapsed().as_secs_f64() * self.fps as f64).round() as i64)
            .max(self.last_pts + 1);
        self.last_pts = pts;
        let input = if self.software {
            let sw = Frame::alloc()?;
            check("downloading the frame", unsafe {
                ff::av_hwframe_transfer_data(sw.0, frame.0, 0)
            })?;
            if self.hevc {
                to_yuv420p(&sw)?
            } else {
                sw
            }
        } else if let Some(qf) = &self.qsv_frames {
            let q = Frame::alloc()?;
            unsafe {
                (*q.0).format = ff::AVPixelFormat::AV_PIX_FMT_QSV as i32;
                (*q.0).hw_frames_ctx = ff::av_buffer_ref(qf.0);
                check(
                    "mapping the frame to QSV",
                    ff::av_hwframe_map(q.0, frame.0, ff::AV_HWFRAME_MAP_READ as i32),
                )?;
            }
            q
        } else {
            frame
        };
        unsafe {
            let f = &mut *input.0;
            f.width = self.width as i32;
            f.height = self.height as i32;
            f.pts = pts;
            f.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            f.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            f.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            f.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            if keyframe {
                f.pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                f.flags |= ff::AV_FRAME_FLAG_KEY;
            } else {
                f.pict_type = ff::AVPictureType::AV_PICTURE_TYPE_NONE;
                f.flags &= !ff::AV_FRAME_FLAG_KEY;
            }
        }
        self.pending.push_back((pts, captured, fovea));
        if self.pending.len() > 16 {
            self.pending.pop_front();
        }
        check("sending a frame to the encoder", unsafe {
            ff::avcodec_send_frame(self.ctx, input.0)
        })?;
        drop(input);
        loop {
            let r = unsafe { ff::avcodec_receive_packet(self.ctx, self.pkt) };
            if r == ff::AVERROR(EAGAIN) || r == ff::AVERROR_EOF {
                return Ok(());
            }
            check("receiving a packet", r)?;
            let (data, key, ppts) = unsafe {
                let p = &*self.pkt;
                let d = std::slice::from_raw_parts(p.data, p.size as usize).to_vec();
                (d, p.flags & ff::AV_PKT_FLAG_KEY != 0, p.pts)
            };
            unsafe { ff::av_packet_unref(self.pkt) };
            // The frame it came from (zero-latency encoders: the one just sent).
            while self.pending.front().is_some_and(|(p, _, _)| *p < ppts) {
                self.pending.pop_front();
            }
            let (captured, fovea) = match self.pending.front() {
                Some((p, c, f)) if *p == ppts => {
                    let v = (*c, *f);
                    self.pending.pop_front();
                    v
                }
                _ => (captured, fovea),
            };
            let data = self.params.fix(data, key, self.hevc);
            out(EncodedFrame {
                data,
                keyframe: key,
                fovea,
                captured,
            });
        }
    }
}
