//! Wayland: which GPU the compositor draws on (linux-dmabuf feedback), and
//! wlr-screencopy capture of the outputs that make up the wall.
//!
//! Every output gets a screencopy manager of its own: niri queues requests
//! per manager and serves only the first, when its output redraws, so with
//! one shared manager an idle output held back the others' frames. Each
//! output keeps a copy_with_damage request out, so it delivers at its own
//! rate, only when something changed. Display scaling is undone (outputs
//! are drawn at their logical size); rotated outputs stay black.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1};

use framewall_host_api::Rect;

use crate::compose::{Source, MAX_SOURCES};
use crate::drm;
use crate::gpu::{Gpu, Image};

/// What the compositor's default linux-dmabuf feedback says.
#[derive(Default, Debug)]
pub struct Feedback {
    /// The device the compositor draws with.
    pub main_device: Option<(u32, u32)>,
    /// Formats and modifiers it takes.
    pub formats: HashMap<u32, Vec<u64>>,
    table: Vec<(u32, u64)>,
    done: bool,
}

#[derive(Default)]
struct Output {
    wl: Option<wl_output::WlOutput>,
    name: String,
    /// Logical position and size (xdg-output).
    logical: Option<Rect>,
    transform_normal: bool,
}

struct Buf {
    img: Image,
    wl: wl_buffer::WlBuffer,
    fourcc: u32,
    w: u32,
    h: u32,
}

impl Drop for Buf {
    fn drop(&mut self) {
        self.wl.destroy();
    }
}

/// One screencopy request.
struct Req {
    id: u64,
    frame: zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    offer: Option<(u32, u32, u32)>,
    y_invert: bool,
    /// The buffer it copies into.
    buf: Option<usize>,
}

struct Part {
    output: usize,
    /// Where the output goes in the wall.
    rect: Rect,
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    /// Requests out, oldest first.
    reqs: Vec<Req>,
    next_id: u64,
    bufs: Vec<Buf>,
    latest: Option<usize>,
    y_invert: bool,
    /// New since the last take_new: when it was captured.
    new: Option<Instant>,
    failures: u32,
    linear_only: bool,
    retry_at: Option<Instant>,
    dead: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        for r in self.reqs.drain(..) {
            r.frame.destroy();
        }
        self.bufs.clear();
        self.manager.destroy();
    }
}

pub struct State {
    gpu: Option<std::sync::Arc<Gpu>>,
    /// Requests each output keeps out. niri serves one per redraw, so with
    /// one out, the next is asked for only after a frame arrives, and often
    /// misses the next redraw (about one frame in four at 144 Hz). Other
    /// compositors serve every waiting request at once.
    depth: usize,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    pub feedback: Feedback,
    outputs: Vec<Output>,
    parts: Vec<Part>,
    fatal: Option<String>,
}

fn connect() -> Result<(Connection, GlobalList, EventQueue<State>)> {
    let conn = Connection::connect_to_env().context("connecting to the Wayland compositor")?;
    let (globals, queue) = registry_queue_init::<State>(&conn).context("reading the compositor's globals")?;
    Ok((conn, globals, queue))
}

fn new_state() -> State {
    State { gpu: None, depth: 1, dmabuf: None, feedback: Feedback::default(), outputs: Vec::new(), parts: Vec::new(), fatal: None }
}

/// Binds linux-dmabuf and reads its default feedback.
fn read_feedback(globals: &GlobalList, queue: &mut EventQueue<State>, state: &mut State) -> Result<()> {
    let qh = queue.handle();
    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 =
        globals.bind(&qh, 3..=4, ()).context("the compositor has no linux-dmabuf")?;
    if dmabuf.version() >= 4 {
        let fb = dmabuf.get_default_feedback(&qh, ());
        for _ in 0..4 {
            queue.roundtrip(state)?;
            if state.feedback.done {
                break;
            }
        }
        fb.destroy();
    } else {
        queue.roundtrip(state)?;
    }
    state.dmabuf = Some(dmabuf);
    Ok(())
}

/// The render node of the GPU the compositor draws on, if it says.
pub fn compositor_gpu() -> Option<std::path::PathBuf> {
    let (_conn, globals, mut queue) = connect().ok()?;
    let mut state = new_state();
    read_feedback(&globals, &mut queue, &mut state).ok()?;
    let (major, minor) = state.feedback.main_device?;
    drm::render_node_for_dev(major, minor)
}

pub struct ScreenCopy {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl ScreenCopy {
    /// Starts capturing every output that overlaps `region`.
    pub fn new(gpu: &std::sync::Arc<Gpu>, region: Rect) -> Result<ScreenCopy> {
        let (conn, globals, mut queue) = connect()?;
        let qh = queue.handle();
        let mut state = new_state();
        state.gpu = Some(gpu.clone());
        if std::env::var_os("NIRI_SOCKET").is_some() {
            state.depth = 2;
        }
        read_feedback(&globals, &mut queue, &mut state)?;
        // The screencopy global, bound once per output below.
        let sc_global = globals
            .contents()
            .with_list(|l| l.iter().find(|g| g.interface == "zwlr_screencopy_manager_v1").map(|g| (g.name, g.version)))
            .ok_or_else(|| anyhow!("the compositor has no wlr-screencopy (zwlr_screencopy_manager_v1)"))?;
        if sc_global.1 < 3 {
            bail!("the compositor's wlr-screencopy is version {}; framewall needs 3", sc_global.1);
        }
        let xdg: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1> = globals.bind(&qh, 2..=3, ()).ok();
        let outputs: Vec<(u32, u32)> = globals
            .contents()
            .with_list(|l| l.iter().filter(|g| g.interface == "wl_output").map(|g| (g.name, g.version)).collect());
        for (i, (name, version)) in outputs.iter().enumerate() {
            let o: wl_output::WlOutput = globals.registry().bind(*name, (*version).min(4), &qh, i);
            if let Some(x) = &xdg {
                x.get_xdg_output(&o, &qh, i);
            }
            state.outputs.push(Output { wl: Some(o), transform_normal: true, ..Default::default() });
        }
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        if xdg.is_none() {
            bail!("the compositor has no xdg-output (needed for where its outputs are)");
        }

        for (i, o) in state.outputs.iter().enumerate() {
            let Some(l) = o.logical else { continue };
            if l.intersect(&region).is_none() {
                continue;
            }
            if state.parts.len() == MAX_SOURCES {
                log::warn!("capturing only the first {MAX_SOURCES} outputs of the wall");
                break;
            }
            if !o.transform_normal {
                log::warn!("{} is rotated: it stays black in the stream", o.name);
            }
            let manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 =
                globals.registry().bind(sc_global.0, 3, &qh, ());
            state.parts.push(Part {
                output: i,
                rect: Rect::new(l.x - region.x, l.y - region.y, l.w, l.h),
                manager,
                reqs: Vec::new(),
                next_id: 0,
                bufs: Vec::new(),
                latest: None,
                y_invert: false,
                new: None,
                failures: 0,
                linear_only: false,
                retry_at: None,
                dead: false,
            });
        }
        if state.parts.is_empty() {
            bail!(
                "no output overlaps the wall ({}x{}+{}+{}); outputs: {}",
                region.w,
                region.h,
                region.x,
                region.y,
                state
                    .outputs
                    .iter()
                    .map(|o| match o.logical {
                        Some(l) => format!("{} {}x{}+{}+{}", o.name, l.w, l.h, l.x, l.y),
                        None => o.name.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        log::info!(
            "wlr-screencopy: {}",
            state.parts.iter().map(|p| state.outputs[p.output].name.clone()).collect::<Vec<_>>().join(", ")
        );
        for i in 0..state.parts.len() {
            state.request(i, &qh);
        }
        conn.flush()?;
        Ok(ScreenCopy { conn, queue, state })
    }

    /// Handles the compositor's events for up to `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            let mut p = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = timeout.as_millis().min(1000) as i32;
            if unsafe { libc::poll(&mut p, 1, ms) } > 0 {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e).context("reading from the compositor"),
                }
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        let qh = self.queue.handle();
        let now = Instant::now();
        for i in 0..self.state.parts.len() {
            let p = &self.state.parts[i];
            if p.reqs.is_empty() && !p.dead && p.retry_at.is_some_and(|t| t <= now) {
                self.state.request(i, &qh);
            }
        }
        self.conn.flush()?;
        if let Some(e) = self.state.fatal.take() {
            bail!(e);
        }
        if self.state.parts.iter().all(|p| p.dead) {
            bail!("the compositor won't copy any output of the wall");
        }
        Ok(())
    }

    /// Something changed since the last call: when the oldest change was
    /// captured.
    pub fn take_new(&mut self) -> Option<Instant> {
        let mut t: Option<Instant> = None;
        for p in &mut self.state.parts {
            if let Some(c) = p.new.take() {
                t = Some(t.map_or(c, |t| t.min(c)));
            }
        }
        t
    }

    /// The latest pictures, once the compositor finished drawing them.
    pub fn sources(&self) -> Vec<Source<'_>> {
        let mut v = Vec::new();
        for p in &self.state.parts {
            let Some(i) = p.latest else { continue };
            let b = &p.bufs[i];
            if let Some(fd) = b.img.dmabuf() {
                drm::wait_writes(fd, Duration::from_millis(100));
            }
            v.push(Source {
                image: &b.img,
                rect: [p.rect.x as f32, p.rect.y as f32, p.rect.w as f32, p.rect.h as f32],
                uv: [0.0, 0.0, 1.0, 1.0],
                shown: self.state.outputs[p.output].transform_normal,
                flip: p.y_invert,
            });
        }
        v
    }
}

impl State {
    /// Keeps `depth` requests out for part `i`.
    fn request(&mut self, i: usize, qh: &QueueHandle<State>) {
        let p = &mut self.parts[i];
        let Some(output) = self.outputs[p.output].wl.as_ref() else {
            p.dead = true;
            return;
        };
        p.retry_at = None;
        while p.reqs.len() < self.depth {
            let id = p.next_id;
            p.next_id += 1;
            let frame = p.manager.capture_output(1, output, qh, (i, id));
            p.reqs.push(Req { id, frame, offer: None, y_invert: false, buf: None });
        }
    }

    /// Stops part `i`'s requests.
    fn cancel(&mut self, i: usize) {
        for r in self.parts[i].reqs.drain(..) {
            r.frame.destroy();
        }
    }

    /// The compositor described the buffer it wants: copy into one.
    fn copy(&mut self, i: usize, id: u64, qh: &QueueHandle<State>) -> Result<()> {
        let gpu = self.gpu.clone().unwrap();
        let p = &mut self.parts[i];
        let r = p.reqs.iter().position(|r| r.id == id).ok_or_else(|| anyhow!("unknown screencopy request"))?;
        let (fourcc, w, h) = p.reqs[r].offer.ok_or_else(|| anyhow!("the compositor offers no DMA-BUF screencopy"))?;
        // Neither the latest picture nor one being copied into.
        let free = |p: &Part, k: usize| Some(k) != p.latest && !p.reqs.iter().any(|r| r.buf == Some(k));
        let reuse = (0..p.bufs.len()).find(|&k| free(p, k) && (p.bufs[k].fourcc, p.bufs[k].w, p.bufs[k].h) == (fourcc, w, h));
        let idx = match reuse {
            Some(k) => k,
            None => {
                let format = drm::vk_format(fourcc)
                    .ok_or_else(|| anyhow!("the compositor copies {} pixels, which framewall can't read", drm::fourcc_name(fourcc)))?;
                let usable = gpu.modifiers(format, ash::vk::ImageUsageFlags::SAMPLED, true);
                let mut mods: Vec<u64> = if p.linear_only {
                    Vec::new()
                } else {
                    self.feedback.formats.get(&fourcc).map(|m| m.iter().copied().filter(|m| usable.contains(m)).collect()).unwrap_or_default()
                };
                if mods.is_empty() {
                    if !usable.contains(&drm::MOD_LINEAR) {
                        bail!("Vulkan can't share {} pixels with the compositor", drm::fourcc_name(fourcc));
                    }
                    mods.push(drm::MOD_LINEAR);
                }
                let img = gpu.export_image(fourcc, w, h, &mods)?;
                let dmabuf = self.dmabuf.as_ref().unwrap();
                let params = dmabuf.create_params(qh, ());
                let fd = img.fd.as_ref().unwrap();
                params.add(fd.as_fd(), 0, img.offset, img.pitch, (img.modifier >> 32) as u32, img.modifier as u32);
                let wl = params.create_immed(w as i32, h as i32, fourcc, zwp_linux_buffer_params_v1::Flags::empty(), qh, ());
                params.destroy();
                log::debug!(
                    "{}: {}x{} {} buffer, modifier {:#x}",
                    self.outputs[p.output].name,
                    w,
                    h,
                    drm::fourcc_name(fourcc),
                    img.modifier
                );
                let buf = Buf { img, wl, fourcc, w, h };
                // Replace a free buffer (of another size) once there are
                // enough.
                let spare = (0..p.bufs.len()).find(|&k| free(p, k));
                match spare {
                    Some(k) if p.bufs.len() > self.depth => {
                        p.bufs[k] = buf;
                        k
                    }
                    _ => {
                        p.bufs.push(buf);
                        p.bufs.len() - 1
                    }
                }
            }
        };
        let req = &mut p.reqs[r];
        if p.latest.is_some() {
            req.frame.copy_with_damage(&p.bufs[idx].wl);
        } else {
            req.frame.copy(&p.bufs[idx].wl);
        }
        req.buf = Some(idx);
        Ok(())
    }
}

fn monotonic_now() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, (usize, u64)> for State {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        &(i, id): &(usize, u64),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let Some(p) = state.parts.get_mut(i) else { return };
        let Some(r) = p.reqs.iter().position(|r| r.id == id) else {
            // Cancelled.
            return;
        };
        match event {
            Event::LinuxDmabuf { format, width, height } => p.reqs[r].offer = Some((format, width, height)),
            Event::Flags { flags } => {
                p.reqs[r].y_invert = matches!(flags, WEnum::Value(f) if f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            Event::BufferDone => {
                if let Err(e) = state.copy(i, id, qh) {
                    log::error!("{}: {e:#}", state.outputs[state.parts[i].output].name);
                    state.cancel(i);
                    state.parts[i].dead = true;
                }
            }
            Event::Ready { tv_sec_hi, tv_sec_lo, tv_nsec } => {
                let ts = Duration::new(((tv_sec_hi as u64) << 32) | tv_sec_lo as u64, tv_nsec);
                let age = monotonic_now().checked_sub(ts).filter(|a| *a < Duration::from_secs(1)).unwrap_or_default();
                let now = Instant::now();
                // Requests are served in order: an older one still out
                // would bring an older picture, so it goes.
                for old in p.reqs.drain(..r) {
                    old.frame.destroy();
                }
                let req = p.reqs.remove(0);
                p.latest = req.buf;
                p.y_invert = req.y_invert;
                p.new = Some(now.checked_sub(age).unwrap_or(now));
                p.failures = 0;
                frame.destroy();
                state.request(i, qh);
            }
            Event::Failed => {
                state.cancel(i);
                let p = &mut state.parts[i];
                p.failures += 1;
                let name = &state.outputs[p.output].name;
                if p.failures == 2 && !p.linear_only {
                    log::warn!("{name}: screencopy failed; trying linear buffers");
                    p.linear_only = true;
                    let latest = p.latest;
                    let keep: Vec<Buf> = p.bufs.drain(..).enumerate().filter(|(k, _)| Some(*k) == latest).map(|(_, b)| b).collect();
                    p.latest = if keep.is_empty() { None } else { Some(0) };
                    p.bufs = keep;
                }
                if p.failures >= 6 {
                    log::warn!("{name}: screencopy keeps failing; it stays black");
                    p.dead = true;
                } else {
                    p.retry_at = Some(Instant::now() + Duration::from_millis(100));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(state: &mut Self, _: &wl_output::WlOutput, event: wl_output::Event, &i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = state.outputs.get_mut(i) else { return };
        match event {
            wl_output::Event::Geometry { transform, .. } => {
                o.transform_normal = matches!(transform, WEnum::Value(wl_output::Transform::Normal) | WEnum::Value(wl_output::Transform::Flipped));
                // Flipped (mirrored) isn't rotated; it's rare enough to treat as normal.
            }
            wl_output::Event::Name { name } if o.name.is_empty() => o.name = name,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for State {
    fn event(state: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, event: zxdg_output_v1::Event, &i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = state.outputs.get_mut(i) else { return };
        let l = o.logical.get_or_insert(Rect::new(0, 0, 0, 0));
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                l.x = x;
                l.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                l.w = width;
                l.h = height;
            }
            zxdg_output_v1::Event::Name { name } => o.name = name,
            _ => {}
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
    fn event(state: &mut Self, _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, event: zwp_linux_dmabuf_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_linux_dmabuf_v1::Event::Modifier { format, modifier_hi, modifier_lo } = event {
            let m = ((modifier_hi as u64) << 32) | modifier_lo as u64;
            state.feedback.formats.entry(format).or_default().push(m);
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        let f = &mut state.feedback;
        match event {
            Event::FormatTable { fd, size } => {
                let size = size as usize;
                let p = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_PRIVATE, fd.as_raw_fd(), 0) };
                if p != libc::MAP_FAILED {
                    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, size) };
                    f.table = bytes
                        .chunks_exact(16)
                        .map(|c| {
                            (u32::from_ne_bytes(c[0..4].try_into().unwrap()), u64::from_ne_bytes(c[8..16].try_into().unwrap()))
                        })
                        .collect();
                    unsafe { libc::munmap(p, size) };
                }
            }
            Event::MainDevice { device } => {
                if device.len() >= 8 {
                    let d = u64::from_ne_bytes(device[..8].try_into().unwrap());
                    f.main_device = Some((libc::major(d), libc::minor(d)));
                }
            }
            Event::TrancheFormats { indices } => {
                for c in indices.chunks_exact(2) {
                    let i = u16::from_ne_bytes([c[0], c[1]]) as usize;
                    if let Some(&(format, m)) = f.table.get(i) {
                        let v = f.formats.entry(format).or_default();
                        if m != drm::MOD_INVALID && !v.contains(&m) {
                            v.push(m);
                        }
                    }
                }
            }
            Event::Done => f.done = true,
            _ => {}
        }
    }
}

macro_rules! ignore {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore!(
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    wl_buffer::WlBuffer,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1
);
