//! FFmpeg (libavcodec) encoders: VA-API, NVENC and software (x265/x264),
//! tuned for latency: no B-frames, no periodic keyframes, one frame of VBV.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::fd::BorrowedFd;
use std::ptr;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use ffmpeg_sys_next as ff;

use framewall_host_api::Codec;

use crate::compose::{Composer, PlaneTargets};
use crate::cuda;
use crate::gpu::{BufferKind, Gpu, Image};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Vaapi,
    Nvenc,
    Software,
}

impl Backend {
    pub fn parse(s: &str) -> Result<Backend> {
        Ok(match s {
            "vaapi" => Backend::Vaapi,
            "nvenc" => Backend::Nvenc,
            "software" => Backend::Software,
            "vulkan" => bail!("encoder = \"vulkan\" isn't supported yet: use vaapi, nvenc or software"),
            other => bail!("unknown encoder {other:?} (vaapi, nvenc, software or auto)"),
        })
    }
}

pub struct Settings {
    pub backend: Backend,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub vaapi_quality: String,
}

/// One encoded access unit and what was passed with its picture.
pub struct Packet<T> {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub info: T,
}

fn err(r: i32) -> String {
    let mut buf = [0 as libc::c_char; 256];
    unsafe { ff::av_strerror(r, buf.as_mut_ptr(), buf.len()) };
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

fn check(r: i32, what: &str) -> Result<i32> {
    if r < 0 {
        bail!("{what}: {}", err(r));
    }
    Ok(r)
}

struct Dict(*mut ff::AVDictionary);

impl Dict {
    fn set(&mut self, k: &str, v: &str) {
        let k = CString::new(k).unwrap();
        let v = CString::new(v).unwrap();
        unsafe { ff::av_dict_set(&mut self.0, k.as_ptr(), v.as_ptr(), 0) };
    }
}

impl Drop for Dict {
    fn drop(&mut self) {
        unsafe { ff::av_dict_free(&mut self.0) };
    }
}

/// A VA surface's planes, imported into Vulkan.
struct VaPlanes {
    y: Image,
    uv: Image,
}

/// Prepares pictures for the codec: owns the surfaces the composer's
/// picture goes into. The codec itself ([`Coder`]) can run on another thread,
/// so one picture is encoded while the next is drawn.
pub struct Encoder {
    pub backend: Backend,
    /// "hevc_vaapi", ...
    pub name: String,
    gpu: Arc<Gpu>,
    width: i32,
    height: i32,
    device: *mut ff::AVBufferRef,
    frames: *mut ff::AVBufferRef,
    /// Software: the frame the encoder reads.
    sw: *mut ff::AVFrame,
    /// VA-API / NVENC: this frame's surface.
    hw: *mut ff::AVFrame,
    yuv420p: bool,
    /// VA-API: Vulkan writes straight into the surfaces (else the picture
    /// goes through the CPU).
    va_direct: bool,
    va: HashMap<usize, VaPlanes>,
    cuda: Option<cuda::Imported>,
}

unsafe impl Send for Encoder {}

/// The codec: takes [`Picture`]s, gives back access units.
pub struct Coder<T> {
    ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    pts: i64,
    infos: VecDeque<(i64, T)>,
}

unsafe impl<T: Send> Send for Coder<T> {}

/// A picture ready for the codec (it no longer needs the composer).
pub struct Picture(*mut ff::AVFrame);

unsafe impl Send for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

impl Encoder {
    pub fn new<T>(gpu: &Arc<Gpu>, s: &Settings) -> Result<(Encoder, Coder<T>)> {
        unsafe { ff::av_log_set_level(ff::AV_LOG_ERROR) };
        let hevc = s.codec == Codec::Hevc;
        let name = match (s.backend, hevc) {
            (Backend::Vaapi, true) => "hevc_vaapi",
            (Backend::Vaapi, false) => "h264_vaapi",
            (Backend::Nvenc, true) => "hevc_nvenc",
            (Backend::Nvenc, false) => "h264_nvenc",
            (Backend::Software, true) => "libx265",
            (Backend::Software, false) => "libx264",
        };
        let cname = CString::new(name).unwrap();
        let codec = unsafe { ff::avcodec_find_encoder_by_name(cname.as_ptr()) };
        if codec.is_null() {
            bail!("this FFmpeg has no {name} encoder");
        }
        let mut e = Encoder {
            backend: s.backend,
            name: name.to_string(),
            gpu: gpu.clone(),
            width: s.width as i32,
            height: s.height as i32,
            device: ptr::null_mut(),
            frames: ptr::null_mut(),
            sw: ptr::null_mut(),
            hw: ptr::null_mut(),
            yuv420p: false,
            va_direct: false,
            va: HashMap::new(),
            cuda: None,
        };
        let coder = Coder {
            ctx: unsafe { ff::avcodec_alloc_context3(codec) },
            pkt: unsafe { ff::av_packet_alloc() },
            pts: 0,
            infos: VecDeque::new(),
        };
        if coder.ctx.is_null() || coder.pkt.is_null() {
            bail!("out of memory opening {name}");
        }
        unsafe { e.open(coder.ctx, codec, s) }.with_context(|| format!("opening {name}"))?;
        Ok((e, coder))
    }

    unsafe fn open(&mut self, ctx: *mut ff::AVCodecContext, codec: *const ff::AVCodec, s: &Settings) -> Result<()> {
        let c = &mut *ctx;
        c.width = s.width as i32;
        c.height = s.height as i32;
        c.time_base = ff::AVRational { num: 1, den: s.fps as i32 };
        c.framerate = ff::AVRational { num: s.fps as i32, den: 1 };
        c.gop_size = i16::MAX as i32;
        c.max_b_frames = 0;
        c.bit_rate = s.bitrate_kbps as i64 * 1000;
        c.rc_max_rate = c.bit_rate;
        c.rc_buffer_size = (c.bit_rate / s.fps.max(1) as i64) as i32;
        c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
        c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
        c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
        c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
        c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        c.chroma_sample_location = ff::AVChromaLocation::AVCHROMA_LOC_LEFT;
        let mut o = Dict(ptr::null_mut());
        match s.backend {
            Backend::Vaapi => {
                let node = CString::new(self.gpu.node.to_string_lossy().as_bytes())?;
                check(
                    ff::av_hwdevice_ctx_create(&mut self.device, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, node.as_ptr(), ptr::null_mut(), 0),
                    "opening VA-API",
                )?;
                self.hw_frames(ff::AVPixelFormat::AV_PIX_FMT_VAAPI, s, 8)?;
                c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
                c.hw_frames_ctx = ff::av_buffer_ref(self.frames);
                // VBR capped at the bitrate, one frame of VBV: CBR pads every frame
                // (on Intel ~37 kB even for an unchanged desktop, 5x VBR's), which
                // costs Wi-Fi airtime and latency for nothing.
                o.set("rc_mode", "VBR");
                o.set("async_depth", "1");
                c.compression_level = match s.vaapi_quality.as_str() {
                    "speed" | "" => 7,
                    "balanced" => 4,
                    "quality" => 1,
                    _ => -1,
                };
            }
            Backend::Nvenc => {
                let idx = cuda::device_index(&self.gpu.uuid)?;
                let dev = CString::new(idx.to_string())?;
                check(
                    ff::av_hwdevice_ctx_create(&mut self.device, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, dev.as_ptr(), ptr::null_mut(), 0),
                    "opening CUDA",
                )?;
                self.hw_frames(ff::AVPixelFormat::AV_PIX_FMT_CUDA, s, 0)?;
                c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
                c.hw_frames_ctx = ff::av_buffer_ref(self.frames);
                for (k, v) in [
                    ("preset", "p1"),
                    ("tune", "ull"),
                    ("zerolatency", "1"),
                    ("delay", "0"),
                    ("rc", "cbr"),
                    ("forced-idr", "1"),
                    ("no-scenecut", "1"),
                ] {
                    o.set(k, v);
                }
            }
            Backend::Software => {
                self.yuv420p = s.codec == Codec::Hevc;
                c.pix_fmt = if self.yuv420p { ff::AVPixelFormat::AV_PIX_FMT_YUV420P } else { ff::AVPixelFormat::AV_PIX_FMT_NV12 };
                c.thread_count = 0;
                o.set("preset", "ultrafast");
                o.set("tune", "zerolatency");
                o.set("forced-idr", "1");
                if self.yuv420p {
                    o.set("x265-params", "repeat-headers=1:bframes=0:keyint=-1:log-level=error");
                }
                self.sw = ff::av_frame_alloc();
                (*self.sw).format = c.pix_fmt as i32;
                (*self.sw).width = c.width;
                (*self.sw).height = c.height;
                check(ff::av_frame_get_buffer(self.sw, 64), "allocating a frame")?;
            }
        }
        check(ff::avcodec_open2(ctx, codec, &mut o.0), "avcodec_open2")?;
        if s.backend == Backend::Vaapi {
            match self.va_targets() {
                Ok(_) => self.va_direct = true,
                Err(e) => log::warn!("VA-API surfaces can't be written by Vulkan ({e:#}); the picture goes through the CPU"),
            }
            ff::av_frame_free(&mut self.hw);
        }
        Ok(())
    }

    unsafe fn hw_frames(&mut self, format: ff::AVPixelFormat, s: &Settings, pool: i32) -> Result<()> {
        self.frames = ff::av_hwframe_ctx_alloc(self.device);
        if self.frames.is_null() {
            bail!("av_hwframe_ctx_alloc failed");
        }
        let f = &mut *((*self.frames).data as *mut ff::AVHWFramesContext);
        f.format = format;
        f.sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
        f.width = s.width as i32;
        f.height = s.height as i32;
        f.initial_pool_size = pool;
        check(ff::av_hwframe_ctx_init(self.frames), "creating the encoder's surfaces")?;
        Ok(())
    }

    /// Where the composer's picture must go.
    pub fn buffer_kind(&self) -> BufferKind {
        match self.backend {
            Backend::Vaapi if self.va_direct => BufferKind::Device,
            Backend::Nvenc => BufferKind::Export,
            _ => BufferKind::Host,
        }
    }

    /// Connects the composer's output (NVENC: imports it into CUDA).
    pub fn bind(&mut self, comp: &Composer) -> Result<()> {
        if self.backend == Backend::Nvenc {
            let fd = comp.out.fd.as_ref().ok_or_else(|| anyhow!("the composer's buffer isn't exported"))?;
            let cu = unsafe { &*((*((*self.device).data as *mut ff::AVHWDeviceContext)).hwctx as *const ff::AVCUDADeviceContext) };
            let fd: BorrowedFd = std::os::fd::AsFd::as_fd(fd);
            self.cuda = Some(cuda::Imported::new(cu.cuda_ctx as cuda::CUcontext, fd, comp.out.alloc_size)?);
        }
        Ok(())
    }

    /// VA-API (direct): takes a surface for the next picture and returns its
    /// planes for the composer to copy into.
    pub fn targets(&mut self) -> Result<Option<PlaneTargets>> {
        if self.backend != Backend::Vaapi || !self.va_direct {
            return Ok(None);
        }
        unsafe { self.va_targets().map(Some) }
    }

    unsafe fn va_targets(&mut self) -> Result<PlaneTargets> {
        if self.hw.is_null() {
            self.hw = ff::av_frame_alloc();
            check(ff::av_hwframe_get_buffer(self.frames, self.hw, 0), "getting a VA surface")?;
        }
        let id = (*self.hw).data[3] as usize;
        if !self.va.contains_key(&id) {
            let planes = self.import_surface()?;
            self.va.insert(id, planes);
        }
        let p = &self.va[&id];
        Ok(PlaneTargets { y: p.y.image, uv: p.uv.image })
    }

    unsafe fn import_surface(&mut self) -> Result<VaPlanes> {
        let mut drm = ff::av_frame_alloc();
        (*drm).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
        let r = ff::av_hwframe_map(drm, self.hw, (ff::AV_HWFRAME_MAP_WRITE as i32) | (ff::AV_HWFRAME_MAP_OVERWRITE as i32));
        if r < 0 {
            ff::av_frame_free(&mut drm);
            bail!("mapping a VA surface to DRM: {}", err(r));
        }
        let result = (|| {
            let desc = &*((*drm).data[0] as *const ff::AVDRMFrameDescriptor);
            let mut planes = Vec::new();
            for l in &desc.layers[..desc.nb_layers as usize] {
                for p in &l.planes[..l.nb_planes as usize] {
                    let obj = &desc.objects[p.object_index as usize];
                    planes.push((obj.fd, obj.format_modifier, p.offset as u32, p.pitch as u32));
                }
            }
            if planes.len() != 2 {
                bail!("the surface has {} planes (compressed?), not NV12's 2", planes.len());
            }
            let (w, h) = (self.width as u32, self.height as u32);
            let usage = vk::ImageUsageFlags::TRANSFER_DST;
            let import = |format: vk::Format, w: u32, h: u32, (fd, modifier, offset, pitch): (i32, u64, u32, u32)| {
                if !self.gpu.modifiers(format, usage, false).contains(&modifier) {
                    bail!("Vulkan can't write {format:?} with modifier {modifier:#x}");
                }
                self.gpu.import_image(format, w, h, BorrowedFd::borrow_raw(fd), offset, pitch, modifier, usage)
            };
            Ok(VaPlanes { y: import(vk::Format::R8_UNORM, w, h, planes[0])?, uv: import(vk::Format::R8G8_UNORM, w / 2, h / 2, planes[1])? })
        })();
        ff::av_frame_free(&mut drm);
        result
    }

    /// Takes the composer's picture (VA-API direct: the surface
    /// [`targets`](Self::targets) gave), for the codec.
    pub fn picture(&mut self, comp: &Composer) -> Result<Picture> {
        unsafe {
            let frame = match self.backend {
                Backend::Vaapi => {
                    if !self.va_direct {
                        self.hw = ff::av_frame_alloc();
                        check(ff::av_hwframe_get_buffer(self.frames, self.hw, 0), "getting a VA surface")?;
                        let px = comp.pixels().ok_or_else(|| anyhow!("no picture"))?;
                        let mut sw = ff::av_frame_alloc();
                        (*sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
                        (*sw).width = self.width;
                        (*sw).height = self.height;
                        (*sw).data[0] = px.as_ptr() as *mut u8;
                        (*sw).data[1] = px.as_ptr().add(comp.uv_offset as usize) as *mut u8;
                        (*sw).linesize[0] = comp.pitch as i32;
                        (*sw).linesize[1] = comp.pitch as i32;
                        let r = ff::av_hwframe_transfer_data(self.hw, sw, 0);
                        ff::av_frame_free(&mut sw);
                        check(r, "uploading the picture")?;
                    }
                    std::mem::replace(&mut self.hw, ptr::null_mut())
                }
                Backend::Nvenc => {
                    let mut f = ff::av_frame_alloc();
                    let r = ff::av_hwframe_get_buffer(self.frames, f, 0);
                    if r < 0 {
                        ff::av_frame_free(&mut f);
                        check(r, "getting a CUDA frame")?;
                    }
                    let cu = self.cuda.as_ref().ok_or_else(|| anyhow!("CUDA isn't bound"))?;
                    let (w, h) = (comp.width as usize, comp.height as usize);
                    let copy = cu
                        .copy_2d(0, comp.pitch as usize, (*f).data[0] as u64, (*f).linesize[0] as usize, w, h)
                        .and_then(|_| {
                            cu.copy_2d(comp.uv_offset as u64, comp.pitch as usize, (*f).data[1] as u64, (*f).linesize[1] as usize, w, h / 2)
                        });
                    if let Err(e) = copy {
                        ff::av_frame_free(&mut f);
                        return Err(e);
                    }
                    f
                }
                Backend::Software => {
                    let t_copy = std::time::Instant::now();
                    check(ff::av_frame_make_writable(self.sw), "av_frame_make_writable")?;
                    let px = comp.pixels().ok_or_else(|| anyhow!("no picture"))?;
                    let f = &*self.sw;
                    let (w, h, pitch) = (f.width as usize, f.height as usize, comp.pitch as usize);
                    for y in 0..h {
                        ptr::copy_nonoverlapping(px.as_ptr().add(y * pitch), f.data[0].add(y * f.linesize[0] as usize), w);
                    }
                    let uv = &px[comp.uv_offset as usize..];
                    for y in 0..h / 2 {
                        let row = &uv[y * pitch..y * pitch + w];
                        if self.yuv420p {
                            let u = std::slice::from_raw_parts_mut(f.data[1].add(y * f.linesize[1] as usize), w / 2);
                            let v = std::slice::from_raw_parts_mut(f.data[2].add(y * f.linesize[2] as usize), w / 2);
                            for (i, pair) in row.chunks_exact(2).enumerate() {
                                u[i] = pair[0];
                                v[i] = pair[1];
                            }
                        } else {
                            ptr::copy_nonoverlapping(row.as_ptr(), f.data[1].add(y * f.linesize[1] as usize), w);
                        }
                    }
                    log::trace!("software: picture copied in {:?}", t_copy.elapsed());
                    ff::av_frame_clone(self.sw)
                }
            };
            if frame.is_null() {
                bail!("no frame to encode");
            }
            Ok(Picture(frame))
        }
    }
}

impl<T> Coder<T> {
    /// Encodes a picture; finished access units go to `out`.
    pub fn encode(&mut self, pic: Picture, keyframe: bool, info: T, out: &mut Vec<Packet<T>>) -> Result<()> {
        unsafe {
            let frame = pic.0;
            (*frame).pts = self.pts;
            if keyframe {
                (*frame).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                (*frame).flags |= ff::AV_FRAME_FLAG_KEY;
            } else {
                (*frame).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_NONE;
                (*frame).flags &= !ff::AV_FRAME_FLAG_KEY;
            }
            self.infos.push_back((self.pts, info));
            self.pts += 1;
            let r = ff::avcodec_send_frame(self.ctx, frame);
            drop(pic);
            check(r, "encoding")?;
            loop {
                let r = ff::avcodec_receive_packet(self.ctx, self.pkt);
                if r == ff::AVERROR(libc::EAGAIN) || r == ff::AVERROR_EOF {
                    break;
                }
                check(r, "encoding")?;
                let p = &*self.pkt;
                let data = std::slice::from_raw_parts(p.data, p.size as usize).to_vec();
                let key = p.flags & ff::AV_PKT_FLAG_KEY != 0;
                while self.infos.len() > 1 && self.infos.front().is_some_and(|(pts, _)| *pts < p.pts) {
                    self.infos.pop_front();
                }
                if let Some((_, info)) = self.infos.pop_front() {
                    out.push(Packet { data, keyframe: key, info });
                }
                ff::av_packet_unref(self.pkt);
            }
        }
        Ok(())
    }
}

impl<T> Drop for Coder<T> {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            self.va.clear();
            self.cuda = None;
            ff::av_frame_free(&mut self.hw);
            ff::av_frame_free(&mut self.sw);
            ff::av_buffer_unref(&mut self.frames);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}
