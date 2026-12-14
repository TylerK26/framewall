//! A PipeWire video stream (KWin's and Mutter's screencasts) as a capture
//! source: DMA-BUF frames imported into Vulkan, shared-memory frames copied
//! into a linear image. Runs on the pipeline's thread (the loop is
//! iterated, not run).

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::BorrowedFd;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use pipewire as pw;
use pw::spa;
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::compose::Source;
use crate::drm;
use crate::gpu::{Gpu, Image};

// spa/buffer/meta.h, buffer.h, param/video/raw.h
const SPA_DATA_MEMPTR: u32 = 1;
const SPA_DATA_MEMFD: u32 = 2;
const SPA_DATA_DMABUF: u32 = 3;
const SPA_META_HEADER: u32 = 1;
const SPA_META_VIDEOCROP: u32 = 2;
const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1;
const SPA_VIDEO_FLAG_MODIFIER: u32 = 4;
const SPA_PARAM_BUFFERS_DATATYPE: u32 = 6;
const SPA_PARAM_META_TYPE: u32 = 1;
const SPA_PARAM_META_SIZE: u32 = 2;

#[repr(C)]
struct SpaMeta {
    ty: u32,
    size: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct SpaRegion {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    ty: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut libc::c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
}

/// The formats framewall reads, as (SPA, DRM).
fn formats() -> [(spa::param::video::VideoFormat, u32); 4] {
    use spa::param::video::VideoFormat as F;
    [(F::BGRx, drm::XRGB8888), (F::BGRA, drm::ARGB8888), (F::RGBx, drm::XBGR8888), (F::RGBA, drm::ABGR8888)]
}

#[derive(Clone, Copy, Debug)]
struct Format {
    fourcc: u32,
    width: u32,
    height: u32,
    modifier: Option<u64>,
}

struct Shared {
    gpu: Arc<Gpu>,
    format: Option<Format>,
    /// DMA-BUF imports, by fd.
    images: HashMap<i64, Image>,
    /// Shared-memory frames are copied here.
    shm: Option<Image>,
    /// The buffer held for composing (DMA-BUF), and its image's fd.
    held: *mut PwBuffer,
    held_fd: Option<i64>,
    /// Which part of the picture is the stream (crop metadata), u0 v0 u1 v1.
    uv: [f32; 4],
    have: bool,
    new: Option<Instant>,
    error: Option<String>,
    stream: *mut pw::sys::pw_stream,
}

impl Shared {
    fn release_held(&mut self) {
        if !self.held.is_null() {
            unsafe { pw::sys::pw_stream_queue_buffer(self.stream, self.held as *mut pw::sys::pw_buffer) };
            self.held = std::ptr::null_mut();
        }
    }

    /// A new buffer from the producer.
    fn take(&mut self, b: *mut PwBuffer) {
        let Some(fmt) = self.format else {
            unsafe { pw::sys::pw_stream_queue_buffer(self.stream, b as *mut pw::sys::pw_buffer) };
            return;
        };
        let sb = unsafe { &*(*b).buffer };
        let mut keep = false;
        let mut crop: Option<[f32; 4]> = None;
        let mut corrupted = false;
        for m in unsafe { std::slice::from_raw_parts(sb.metas, sb.n_metas as usize) } {
            if m.ty == SPA_META_HEADER && m.size >= 8 && !m.data.is_null() {
                let flags = unsafe { *(m.data as *const u32) };
                corrupted |= flags & 2 != 0;
            }
            if m.ty == SPA_META_VIDEOCROP && m.size as usize >= std::mem::size_of::<SpaRegion>() && !m.data.is_null() {
                let r = unsafe { &*(m.data as *const SpaRegion) };
                if r.w > 0 && r.h > 0 {
                    let (w, h) = (fmt.width as f32, fmt.height as f32);
                    crop = Some([r.x as f32 / w, r.y as f32 / h, (r.x as f32 + r.w as f32) / w, (r.y as f32 + r.h as f32) / h]);
                }
            }
        }
        if sb.n_datas >= 1 && !corrupted {
            let d = unsafe { &*sb.datas };
            let chunk = unsafe { &*d.chunk };
            let valid = chunk.flags & SPA_CHUNK_FLAG_CORRUPTED == 0 && (d.ty == SPA_DATA_DMABUF || chunk.size > 0);
            if valid {
                let r = match d.ty {
                    SPA_DATA_DMABUF => self.import(d, chunk, fmt).map(|_| {
                        keep = true;
                    }),
                    SPA_DATA_MEMPTR | SPA_DATA_MEMFD => self.copy(d, chunk, fmt),
                    t => Err(anyhow!("unexpected PipeWire buffer type {t}")),
                };
                match r {
                    Ok(()) => {
                        self.uv = crop.unwrap_or([0.0, 0.0, 1.0, 1.0]);
                        self.have = true;
                        self.new = Some(Instant::now());
                        if keep {
                            self.release_held();
                            self.held = b;
                            self.held_fd = Some(d.fd);
                        } else {
                            self.release_held();
                            self.held_fd = None;
                        }
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
        if !keep {
            unsafe { pw::sys::pw_stream_queue_buffer(self.stream, b as *mut pw::sys::pw_buffer) };
        }
    }

    fn import(&mut self, d: &SpaData, chunk: &SpaChunk, fmt: Format) -> Result<()> {
        if self.images.contains_key(&d.fd) {
            return Ok(());
        }
        let format = drm::vk_format(fmt.fourcc).unwrap();
        let fd = unsafe { BorrowedFd::borrow_raw(d.fd as i32) };
        let img = self.gpu.import_image(
            format,
            fmt.width,
            fmt.height,
            fd,
            chunk.offset,
            chunk.stride as u32,
            fmt.modifier.unwrap_or(drm::MOD_LINEAR),
            vk::ImageUsageFlags::SAMPLED,
        )?;
        self.images.insert(d.fd, img);
        Ok(())
    }

    fn copy(&mut self, d: &SpaData, chunk: &SpaChunk, fmt: Format) -> Result<()> {
        if d.data.is_null() {
            bail!("a shared-memory frame that isn't mapped");
        }
        let format = drm::vk_format(fmt.fourcc).unwrap();
        if self.shm.as_ref().is_none_or(|i| (i.width, i.height, i.format) != (fmt.width, fmt.height, format)) {
            self.shm = Some(self.gpu.host_image(format, fmt.width, fmt.height)?);
        }
        let img = self.shm.as_ref().unwrap();
        let stride = if chunk.stride > 0 { chunk.stride as usize } else { fmt.width as usize * 4 };
        let row = (fmt.width as usize * 4).min(stride).min(img.pitch as usize);
        let off = (chunk.offset % d.maxsize.max(1)) as usize;
        let size = (chunk.size as usize).min(d.maxsize as usize - off);
        let rows = (size / stride).min(fmt.height as usize);
        for y in 0..rows {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (d.data as *const u8).add(off + y * stride),
                    img.mapped.add(img.offset as usize + y * img.pitch as usize),
                    row,
                );
            }
        }
        Ok(())
    }
}

pub struct PwCapture {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    _core: pw::core::CoreRc,
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    shared: Rc<RefCell<Shared>>,
    size: (u32, u32),
}

fn pod(value: Value) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value).unwrap().0.into_inner()
}

fn prop(key: u32, value: Value) -> Property {
    Property { key, flags: PropertyFlags::empty(), value }
}

/// The formats to offer: DMA-BUF with modifiers Vulkan imports, then
/// shared memory.
fn enum_formats(gpu: &Gpu, size: (u32, u32), fps: u32) -> Vec<Vec<u8>> {
    use spa::param::format::{FormatProperties as P, MediaSubtype, MediaType};
    let common = |format: spa::param::video::VideoFormat| {
        vec![
            prop(P::MediaType.as_raw(), Value::Id(Id(MediaType::Video.as_raw()))),
            prop(P::MediaSubtype.as_raw(), Value::Id(Id(MediaSubtype::Raw.as_raw()))),
            prop(P::VideoFormat.as_raw(), Value::Id(Id(format.as_raw()))),
            prop(
                P::VideoSize.as_raw(),
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle { width: size.0, height: size.1 },
                        min: Rectangle { width: 1, height: 1 },
                        max: Rectangle { width: 16384, height: 16384 },
                    },
                ))),
            ),
            prop(P::VideoFramerate.as_raw(), Value::Fraction(Fraction { num: 0, denom: 1 })),
            prop(
                P::VideoMaxFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: fps, denom: 1 },
                        min: Fraction { num: 0, denom: 1 },
                        max: Fraction { num: 1000, denom: 1 },
                    },
                ))),
            ),
        ]
    };
    let object = |props: Vec<Property>| {
        pod(Value::Object(Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: props,
        }))
    };
    let mut v = Vec::new();
    for (sf, fourcc) in formats() {
        let mods = gpu.modifiers(drm::vk_format(fourcc).unwrap(), vk::ImageUsageFlags::SAMPLED, false);
        if mods.is_empty() {
            continue;
        }
        let mut props = common(sf);
        props.push(Property {
            key: P::VideoModifier.as_raw(),
            // MANDATORY | DONT_FIXATE (spa/pod/pod.h)
            flags: PropertyFlags::from_bits_retain((1 << 3) | (1 << 4)),
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum { default: mods[0] as i64, alternatives: mods.iter().map(|&m| m as i64).collect() },
            ))),
        });
        v.push(object(props));
    }
    for (sf, _) in formats() {
        v.push(object(common(sf)));
    }
    v
}

impl PwCapture {
    /// Connects to a node of the user's PipeWire, by object serial
    /// (`target.object`) or node id.
    pub fn new(gpu: &Arc<Gpu>, target: Target, size: (u32, u32), fps: u32) -> Result<PwCapture> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).context("PipeWire main loop")?;
        let context = pw::context::ContextRc::new(&mainloop, None).context("PipeWire context")?;
        let core = context.connect_rc(None).context("connecting to PipeWire")?;
        let mut props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        };
        let node = match target {
            Target::Serial(s) => {
                props.insert("target.object", s.to_string());
                None
            }
            Target::Node(n) => Some(n),
        };
        let stream = pw::stream::StreamRc::new(core.clone(), "framewall", props).context("PipeWire stream")?;
        let shared = Rc::new(RefCell::new(Shared {
            gpu: gpu.clone(),
            format: None,
            images: HashMap::new(),
            shm: None,
            held: std::ptr::null_mut(),
            held_fd: None,
            uv: [0.0, 0.0, 1.0, 1.0],
            have: false,
            new: None,
            error: None,
            stream: stream.as_raw_ptr(),
        }));
        let s1 = shared.clone();
        let s2 = shared.clone();
        let s3 = shared.clone();
        let s4 = shared.clone();
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |_, _, old, new| {
                log::debug!("PipeWire stream: {old:?} -> {new:?}");
                if let pw::stream::StreamState::Error(e) = new {
                    s4.borrow_mut().error = Some(format!("PipeWire stream error: {e}"));
                }
            })
            .param_changed(move |stream, _, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let mut info = spa::param::video::VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let raw = info.as_raw();
                let Some(&(_, fourcc)) = formats().iter().find(|(f, _)| f.as_raw() == raw.format) else {
                    s1.borrow_mut().error = Some(format!("PipeWire chose an unexpected format {}", raw.format));
                    return;
                };
                let dmabuf = raw.flags & SPA_VIDEO_FLAG_MODIFIER != 0;
                let f = Format { fourcc, width: raw.size.width, height: raw.size.height, modifier: dmabuf.then_some(raw.modifier) };
                log::info!(
                    "PipeWire: {}x{} {}{}",
                    f.width,
                    f.height,
                    drm::fourcc_name(fourcc),
                    f.modifier.map(|m| format!(", DMA-BUF modifier {m:#x}")).unwrap_or_else(|| ", shared memory".into())
                );
                {
                    let mut s = s1.borrow_mut();
                    s.release_held();
                    s.images.clear();
                    s.format = Some(f);
                }
                let types: i32 = if dmabuf { 1 << SPA_DATA_DMABUF } else { (1 << SPA_DATA_MEMPTR) | (1 << SPA_DATA_MEMFD) };
                let buffers = pod(Value::Object(Object {
                    type_: SpaTypes::ObjectParamBuffers.as_raw(),
                    id: spa::param::ParamType::Buffers.as_raw(),
                    properties: vec![prop(SPA_PARAM_BUFFERS_DATATYPE, Value::Int(types))],
                }));
                let meta = |ty: u32, size: usize| {
                    pod(Value::Object(Object {
                        type_: SpaTypes::ObjectParamMeta.as_raw(),
                        id: spa::param::ParamType::Meta.as_raw(),
                        properties: vec![prop(SPA_PARAM_META_TYPE, Value::Id(Id(ty))), prop(SPA_PARAM_META_SIZE, Value::Int(size as i32))],
                    }))
                };
                let header = meta(SPA_META_HEADER, 32);
                let crop = meta(SPA_META_VIDEOCROP, std::mem::size_of::<SpaRegion>());
                let mut params = [
                    Pod::from_bytes(&buffers).unwrap(),
                    Pod::from_bytes(&header).unwrap(),
                    Pod::from_bytes(&crop).unwrap(),
                ];
                if let Err(e) = stream.update_params(&mut params) {
                    s1.borrow_mut().error = Some(format!("PipeWire: update_params: {e}"));
                }
            })
            .remove_buffer(move |_, _, b| {
                let mut s = s2.borrow_mut();
                let sb = unsafe { &*(*(b as *mut PwBuffer)).buffer };
                if sb.n_datas >= 1 {
                    let fd = unsafe { (*sb.datas).fd };
                    if b as *mut PwBuffer == s.held {
                        s.held = std::ptr::null_mut();
                        s.held_fd = None;
                        s.have = false;
                    }
                    s.images.remove(&fd);
                }
            })
            .process(move |stream, _| {
                // Take the newest buffer; give the older ones back.
                let mut newest: *mut PwBuffer = std::ptr::null_mut();
                loop {
                    let b = unsafe { stream.dequeue_raw_buffer() } as *mut PwBuffer;
                    if b.is_null() {
                        break;
                    }
                    if !newest.is_null() {
                        unsafe { stream.queue_raw_buffer(newest as *mut pw::sys::pw_buffer) };
                    }
                    newest = b;
                }
                if !newest.is_null() {
                    s3.borrow_mut().take(newest);
                }
            })
            .register()
            .context("PipeWire stream listener")?;
        let offers = enum_formats(gpu, size, fps);
        let mut params: Vec<&Pod> = offers.iter().map(|p| Pod::from_bytes(p).unwrap()).collect();
        stream
            .connect(
                spa::utils::Direction::Input,
                node,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .context("connecting the PipeWire stream")?;
        Ok(PwCapture { mainloop, _context: context, _core: core, stream, _listener: listener, shared, size })
    }

    /// Runs PipeWire's loop for up to `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> Result<()> {
        let ms = timeout.as_millis().min(1000) as u64;
        self.mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(ms)));
        if let Some(e) = self.shared.borrow_mut().error.take() {
            bail!(e);
        }
        Ok(())
    }

    pub fn take_new(&mut self) -> Option<Instant> {
        self.shared.borrow_mut().new.take()
    }

    /// The latest picture, filling the wall.
    pub fn with_sources<R>(&self, f: impl FnOnce(&[Source]) -> R) -> R {
        let s = self.shared.borrow();
        let img = if !s.have {
            None
        } else if let Some(fd) = s.held_fd {
            s.images.get(&fd)
        } else {
            s.shm.as_ref()
        };
        match img {
            Some(img) => {
                if let Some(fd) = img.dmabuf() {
                    drm::wait_writes(fd, Duration::from_millis(100));
                }
                let src = Source {
                    image: img,
                    rect: [0.0, 0.0, self.size.0 as f32, self.size.1 as f32],
                    uv: s.uv,
                    shown: true,
                    flip: false,
                };
                f(std::slice::from_ref(&src))
            }
            None => f(&[]),
        }
    }
}

impl Drop for PwCapture {
    fn drop(&mut self) {
        self.shared.borrow_mut().release_held();
        let _ = self.stream.disconnect();
        self.shared.borrow_mut().images.clear();
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Serial(u64),
    Node(u32),
}
