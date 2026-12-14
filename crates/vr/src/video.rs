//! Wall video: access units from the stream -> the Steam Frame's hardware
//! decoder (qcom iris, V4L2 stateful mem2mem, /dev/video-dec0) -> decoded
//! NV12 frames handed to the renderer (wall.rs), which samples them straight
//! from the decoder's buffers (dma-bufs).
//!
//! Threads: the media thread calls submit(); our video thread drives the
//! decoder; the render thread takes the newest decoded frame with
//! wait_take() and gives it back with give_back() once the GPU is done.
//!
//! Each access unit's metadata (the fovea it was warped with) rides through
//! the decoder in the V4L2 buffer timestamp.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use framewall_proto::msg::Codec;

use crate::fwlog;
use crate::v4l2::{self as v, ioctl, zeroed};

const OUTPUT_BUFFERS: u32 = 8;
const OUTPUT_SIZE: u32 = 8 << 20; // largest access unit (an IDR at a high bitrate is a few MB)
const MAX_QUEUED: usize = 6; // decoder backlog before we drop and ask for a keyframe

/// One access unit on its way to the decoder.
#[derive(Clone, Debug)]
pub struct Au {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The fovea centre it was warped with, if foveated.
    pub fovea: Option<(i32, i32)>,
    pub received: Instant,
}

/// The queue in front of the decoder, and when to drop frames: frames
/// reference earlier ones, so after a loss (or when the decoder falls
/// behind) everything up to the next keyframe is useless.
#[derive(Debug)]
pub struct AuQueue {
    q: VecDeque<Au>,
    waiting_for_key: bool,
    max: usize,
    pub dropped: u64,
}

impl AuQueue {
    /// It waits for a keyframe to start with.
    pub fn new(max: usize) -> AuQueue {
        AuQueue {
            q: VecDeque::new(),
            waiting_for_key: true,
            max,
            dropped: 0,
        }
    }

    /// Queues an access unit; false if it was dropped.
    pub fn push(&mut self, au: Au) -> bool {
        if au.keyframe {
            // Decoding restarts here: anything older is pointless.
            self.dropped += self.q.len() as u64;
            self.q.clear();
            self.waiting_for_key = false;
        } else if self.waiting_for_key {
            self.dropped += 1;
            return false;
        } else if self.q.len() >= self.max {
            // The decoder fell behind: skipping frames breaks the references,
            // so start over from a fresh keyframe.
            self.dropped += self.q.len() as u64 + 1;
            self.q.clear();
            self.waiting_for_key = true;
            return false;
        }
        self.q.push_back(au);
        true
    }

    /// A frame was lost on the way: wait for the next keyframe (what's
    /// queued still decodes fine).
    pub fn lost(&mut self) {
        self.waiting_for_key = true;
    }

    pub fn pop(&mut self) -> Option<Au> {
        self.q.pop_front()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.q.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn waiting_for_keyframe(&self) -> bool {
        self.waiting_for_key
    }
}

#[derive(Default)]
pub struct VideoStats {
    pub received: AtomicU64,
    pub decoded: AtomicU64,
    pub shown: AtomicU64,
    pub errors: AtomicU64,
    pub dropped: AtomicU64,
}

/// The decoder's output buffers. They change only when the decoder (re)starts
/// (stream start, size change): `generation` tells the renderer to re-import.
#[derive(Debug, Default)]
pub struct DecodedBuffers {
    pub generation: u64, // 0 = none
    pub width: i32,      // visible picture
    pub height: i32,
    pub alloc_height: i32, // rows allocated per plane (>= height)
    pub stride: i32,       // bytes per row, both planes
    pub uv_offset: i32,    // chroma plane offset in the buffer
    pub fds: Vec<OwnedFd>, // one dma-buf per buffer
}

/// A decoded frame, handed to the renderer.
#[derive(Clone, Copy, Debug)]
pub struct Decoded {
    pub index: u32,
    pub generation: u64,
    pub decoded_at: Instant,
    pub received: Instant,
    pub fovea: Option<(i32, i32)>,
}

struct Shared {
    queue: AuQueue,
    bufs: DecodedBuffers,
    ready: Option<Decoded>, // newest decoded, not yet taken
    returned: Vec<u32>,     // given back by the renderer, to requeue
}

pub struct Decoder {
    fd: OwnedFd,
    wake: OwnedFd,
    shared: Mutex<Shared>,
    ready_cv: Condvar,
    running: AtomicBool,
    /// The decoder itself wants a keyframe (errors, an oversized frame).
    want_key: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    pub stats: VideoStats,
}

struct OutBuf {
    ptr: *mut u8,
    len: usize,
}

/// What the video thread owns.
struct Worker {
    dec: Arc<Decoder>,
    obufs: Vec<OutBuf>,
    ofree: VecDeque<u32>,
    capturing: bool,
    next_generation: u64,
    next_id: u64,
    meta: HashMap<u64, (Option<(i32, i32)>, Instant)>,
}

// SAFETY: the mapped output buffers are only touched by the video thread.
unsafe impl Send for Worker {}

impl Decoder {
    /// Opens the decoder for a `width` x `height` stream and starts the video thread.
    pub fn start(device: &str, codec: Codec, width: u32, height: u32) -> io::Result<Arc<Decoder>> {
        let path = std::ffi::CString::new(device).unwrap();
        // SAFETY: plain open(2).
        let raw = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(
                e.kind(),
                format!("can't open the video decoder {device}: {e}"),
            ));
        }
        // SAFETY: we own the new fds.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let wake = unsafe {
            OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC))
        };
        let f = fd.as_raw_fd();
        let mut cap: v::capability = zeroed();
        if ioctl(f, v::VIDIOC_QUERYCAP, &mut cap).is_ok() {
            fwlog!(
                "video: decoder {} ({})",
                v::cstr(&cap.card),
                v::cstr(&cap.driver)
            );
        }

        let mut ofmt: v::format = zeroed();
        ofmt.type_ = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        let mut pm = ofmt.pix_mp();
        pm.pixelformat = match codec {
            Codec::Hevc => v::PIX_FMT_HEVC,
            Codec::H264 => v::PIX_FMT_H264,
        };
        pm.width = width;
        pm.height = height;
        pm.num_planes = 1;
        pm.plane_fmt[0].sizeimage = OUTPUT_SIZE;
        ofmt.set_pix_mp(&pm);
        ioctl(f, v::VIDIOC_S_FMT, &mut ofmt).map_err(|e| {
            io::Error::other(format!(
                "the decoder rejects {codec:?} {width}x{height}: {e}"
            ))
        })?;

        let mut oreq: v::requestbuffers = zeroed();
        oreq.type_ = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        oreq.memory = v::MEMORY_MMAP;
        oreq.count = OUTPUT_BUFFERS;
        ioctl(f, v::VIDIOC_REQBUFS, &mut oreq)
            .map_err(|e| io::Error::other(format!("decoder input buffers: {e}")))?;
        let mut obufs = Vec::new();
        let mut ofree = VecDeque::new();
        for i in 0..oreq.count {
            let mut pl: v::plane = zeroed();
            let mut b: v::buffer = zeroed();
            b.type_ = oreq.type_;
            b.memory = v::MEMORY_MMAP;
            b.index = i;
            b.length = 1;
            b.planes = &mut pl;
            ioctl(f, v::VIDIOC_QUERYBUF, &mut b)?;
            // SAFETY: mapping the buffer the driver just described.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    pl.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f,
                    pl.m as u32 as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::other(format!(
                    "decoder mmap: {}",
                    io::Error::last_os_error()
                )));
            }
            obufs.push(OutBuf {
                ptr: ptr as *mut u8,
                len: pl.length as usize,
            });
            ofree.push_back(i);
        }

        let mut sub: v::event_subscription = zeroed();
        sub.type_ = v::EVENT_SOURCE_CHANGE;
        let _ = ioctl(f, v::VIDIOC_SUBSCRIBE_EVENT, &mut sub);
        let mut otype = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        ioctl(f, v::VIDIOC_STREAMON, &mut otype)
            .map_err(|e| io::Error::other(format!("decoder STREAMON: {e}")))?;

        let dec = Arc::new(Decoder {
            fd,
            wake,
            shared: Mutex::new(Shared {
                queue: AuQueue::new(MAX_QUEUED),
                bufs: DecodedBuffers::default(),
                ready: None,
                returned: Vec::new(),
            }),
            ready_cv: Condvar::new(),
            running: AtomicBool::new(true),
            want_key: AtomicBool::new(false),
            thread: Mutex::new(None),
            stats: VideoStats::default(),
        });
        let mut worker = Worker {
            dec: dec.clone(),
            obufs,
            ofree,
            capturing: false,
            next_generation: 1,
            next_id: 1,
            meta: HashMap::new(),
        };
        let t = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || worker.run())?;
        *dec.thread.lock().unwrap() = Some(t);
        Ok(dec)
    }

    fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: writing 8 bytes to our eventfd.
        unsafe {
            libc::write(
                self.wake.as_raw_fd(),
                &one as *const u64 as *const libc::c_void,
                8,
            )
        };
    }

    /// From the media thread: a reassembled access unit.
    pub fn submit(&self, au: Au) {
        self.stats.received.fetch_add(1, Relaxed);
        let accepted;
        {
            let mut s = self.shared.lock().unwrap();
            let before = s.queue.dropped;
            accepted = s.queue.push(au);
            self.stats
                .dropped
                .fetch_add(s.queue.dropped - before, Relaxed);
        }
        if accepted {
            self.want_key.store(false, Relaxed);
            self.wake();
        }
    }

    /// From the media thread: a frame couldn't be rebuilt.
    pub fn lost(&self) {
        self.shared.lock().unwrap().queue.lost();
    }

    /// Whether a keyframe is needed (after a loss, while falling behind, after
    /// decode errors, at the start).
    pub fn needs_keyframe(&self) -> bool {
        self.want_key.load(Relaxed) || self.shared.lock().unwrap().queue.waiting_for_keyframe()
    }

    pub fn stop(&self) {
        if !self.running.swap(false, Relaxed) {
            return;
        }
        self.wake();
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
        self.ready_cv.notify_all();
    }

    /// Render thread: the buffer set, with duplicated dma-buf fds (the caller
    /// owns the copies); None if it hasn't changed since `generation`.
    pub fn buffers_if_changed(&self, generation: u64) -> Option<DecodedBuffers> {
        let s = self.shared.lock().unwrap();
        if s.bufs.generation == generation {
            return None;
        }
        let b = &s.bufs;
        Some(DecodedBuffers {
            generation: b.generation,
            width: b.width,
            height: b.height,
            alloc_height: b.alloc_height,
            stride: b.stride,
            uv_offset: b.uv_offset,
            fds: b.fds.iter().filter_map(|fd| fd.try_clone().ok()).collect(),
        })
    }

    /// The newest decoded frame not yet taken, waiting up to `timeout`.
    /// Older untaken frames went straight back to the decoder.
    pub fn wait_take(&self, timeout: Duration) -> Option<Decoded> {
        let s = self.shared.lock().unwrap();
        let (mut s, _) = self
            .ready_cv
            .wait_timeout_while(s, timeout, |s| s.ready.is_none())
            .unwrap();
        s.ready.take()
    }

    /// Hands a taken buffer back to the decoder.
    pub fn give_back(&self, d: &Decoded) {
        {
            let mut s = self.shared.lock().unwrap();
            if d.generation != s.bufs.generation {
                return; // that buffer set is gone
            }
            s.returned.push(d.index);
        }
        self.wake();
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.running.store(false, Relaxed);
    }
}

impl Worker {
    fn fd(&self) -> RawFd {
        self.dec.fd.as_raw_fd()
    }

    fn feed(&mut self, au: Au) {
        if au.data.len() > OUTPUT_SIZE as usize {
            fwlog!(
                "video: a frame of {} bytes is larger than the decoder buffer; skipping",
                au.data.len()
            );
            self.dec.shared.lock().unwrap().queue.lost();
            self.dec.want_key.store(true, Relaxed);
            return;
        }
        let Some(idx) = self.ofree.pop_front() else {
            return;
        };
        let ob = &self.obufs[idx as usize];
        let n = au.data.len().min(ob.len);
        // SAFETY: the mapping is ob.len bytes long and only we write it.
        unsafe { std::ptr::copy_nonoverlapping(au.data.as_ptr(), ob.ptr, n) };
        let id = self.next_id;
        self.next_id += 1;
        self.meta.insert(id, (au.fovea, au.received));
        if self.meta.len() > 64 {
            let oldest = id.saturating_sub(64);
            self.meta.retain(|k, _| *k > oldest);
        }
        let mut pl: v::plane = zeroed();
        pl.bytesused = n as u32;
        let mut b: v::buffer = zeroed();
        b.type_ = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        b.memory = v::MEMORY_MMAP;
        b.index = idx;
        b.length = 1;
        b.planes = &mut pl;
        b.timestamp = v::timeval {
            sec: (id / 1_000_000) as i64,
            usec: (id % 1_000_000) as i64,
        };
        if let Err(e) = ioctl(self.fd(), v::VIDIOC_QBUF, &mut b) {
            fwlog!("video: queueing a frame failed: {e}");
            self.ofree.push_back(idx);
        }
    }

    fn requeue_capture(&self, idx: u32) {
        let mut pl: v::plane = zeroed();
        let mut b: v::buffer = zeroed();
        b.type_ = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        b.memory = v::MEMORY_MMAP;
        b.index = idx;
        b.length = 1;
        b.planes = &mut pl;
        if let Err(e) = ioctl(self.fd(), v::VIDIOC_QBUF, &mut b) {
            fwlog!("video: requeue {idx} failed: {e}");
        }
    }

    fn setup_capture(&mut self) -> bool {
        if self.capturing {
            self.teardown_capture();
        }
        let f = self.fd();
        let mut cfmt: v::format = zeroed();
        cfmt.type_ = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        let _ = ioctl(f, v::VIDIOC_G_FMT, &mut cfmt);
        let mut pm = cfmt.pix_mp();
        pm.pixelformat = v::PIX_FMT_NV12;
        cfmt.set_pix_mp(&pm);
        if let Err(e) =
            ioctl(f, v::VIDIOC_S_FMT, &mut cfmt).and_then(|_| ioctl(f, v::VIDIOC_G_FMT, &mut cfmt))
        {
            fwlog!("video: the decoder won't output NV12: {e}");
            return false;
        }
        let pm = cfmt.pix_mp();
        let (pw, ph, bpl, nplanes, size) = (
            pm.width,
            pm.height,
            pm.plane_fmt[0].bytesperline,
            pm.num_planes,
            pm.plane_fmt[0].sizeimage,
        );
        let mut nb = DecodedBuffers {
            stride: bpl as i32,
            alloc_height: ph as i32,
            uv_offset: (bpl * ph) as i32,
            width: pw as i32,
            height: ph as i32,
            ..Default::default()
        };
        let mut sel: v::selection = zeroed();
        sel.type_ = v::BUF_TYPE_VIDEO_CAPTURE;
        sel.target = v::SEL_TGT_COMPOSE;
        if ioctl(f, v::VIDIOC_G_SELECTION, &mut sel).is_ok() && sel.r.width > 0 && sel.r.height > 0
        {
            nb.width = sel.r.width as i32;
            nb.height = sel.r.height as i32;
        }
        fwlog!(
            "video: decoder output NV12 {pw}x{ph} (visible {}x{}), stride {}, {nplanes} plane(s), {size} bytes",
            nb.width,
            nb.height,
            nb.stride
        );
        if nplanes != 1 {
            fwlog!("video: multi-plane NV12 isn't supported");
            return false;
        }
        let mut ctl = v::control {
            id: v::CID_MIN_BUFFERS_FOR_CAPTURE,
            value: 0,
        };
        let minbufs = if ioctl(f, v::VIDIOC_G_CTRL, &mut ctl).is_ok() {
            ctl.value.max(1) as u32
        } else {
            4
        };
        let mut creq: v::requestbuffers = zeroed();
        creq.type_ = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        creq.memory = v::MEMORY_MMAP;
        creq.count = minbufs + 3; // the decoder's own, the frame ready, the frame on the GPU, spare
        if let Err(e) = ioctl(f, v::VIDIOC_REQBUFS, &mut creq) {
            fwlog!("video: decoder output buffers: {e}");
            return false;
        }
        for i in 0..creq.count {
            let mut exp: v::exportbuffer = zeroed();
            exp.type_ = creq.type_;
            exp.index = i;
            exp.flags = (libc::O_RDONLY | libc::O_CLOEXEC) as u32;
            if let Err(e) = ioctl(f, v::VIDIOC_EXPBUF, &mut exp) {
                fwlog!("video: EXPBUF: {e}");
                return false;
            }
            // SAFETY: EXPBUF gave us this fd.
            nb.fds.push(unsafe { OwnedFd::from_raw_fd(exp.fd) });
            self.requeue_capture(i);
        }
        let mut ctype = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        if let Err(e) = ioctl(f, v::VIDIOC_STREAMON, &mut ctype) {
            fwlog!("video: capture STREAMON: {e}");
            return false;
        }
        fwlog!(
            "video: {} decoder output buffers (driver minimum {minbufs})",
            creq.count
        );
        {
            let mut s = self.dec.shared.lock().unwrap();
            nb.generation = self.next_generation;
            self.next_generation += 1;
            s.bufs = nb;
            s.ready = None;
            s.returned.clear();
        }
        self.capturing = true;
        true
    }

    fn teardown_capture(&mut self) {
        let f = self.fd();
        let mut ctype = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        let _ = ioctl(f, v::VIDIOC_STREAMOFF, &mut ctype);
        {
            // The renderer holds its own (duplicated) fds, so the memory stays
            // valid for it until it lets go.
            let mut s = self.dec.shared.lock().unwrap();
            s.bufs = DecodedBuffers::default();
            s.ready = None;
            s.returned.clear();
        }
        let mut creq: v::requestbuffers = zeroed();
        creq.type_ = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        creq.memory = v::MEMORY_MMAP;
        let _ = ioctl(f, v::VIDIOC_REQBUFS, &mut creq);
        self.capturing = false;
    }

    fn run(&mut self) {
        let f = self.fd();
        let wake = self.dec.wake.as_raw_fd();
        let mut consecutive_errors = 0;
        while self.dec.running.load(Relaxed) {
            let mut p = [
                libc::pollfd {
                    fd: f,
                    events: libc::POLLIN | libc::POLLOUT | libc::POLLPRI,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two valid pollfds.
            unsafe { libc::poll(p.as_mut_ptr(), 2, 100) };
            if p[1].revents & libc::POLLIN != 0 {
                let mut v = 0u64;
                // SAFETY: reading 8 bytes from our eventfd.
                unsafe { libc::read(wake, &mut v as *mut u64 as *mut libc::c_void, 8) };
            }
            if !self.dec.running.load(Relaxed) {
                break;
            }
            if p[0].revents & libc::POLLPRI != 0 {
                let mut ev: v::event = zeroed();
                while ioctl(f, v::VIDIOC_DQEVENT, &mut ev).is_ok() {
                    if ev.type_ == v::EVENT_SOURCE_CHANGE && !self.setup_capture() {
                        fwlog!("video: can't set up the decoder output; stopping video");
                        self.dec.running.store(false, Relaxed);
                    }
                }
                if !self.dec.running.load(Relaxed) {
                    break;
                }
            }
            // Buffers the renderer is done with.
            let back = std::mem::take(&mut self.dec.shared.lock().unwrap().returned);
            if self.capturing {
                for i in back {
                    self.requeue_capture(i);
                }
            }
            // Reclaim decoder input buffers.
            loop {
                let mut pl: v::plane = zeroed();
                let mut b: v::buffer = zeroed();
                b.type_ = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
                b.memory = v::MEMORY_MMAP;
                b.length = 1;
                b.planes = &mut pl;
                if ioctl(f, v::VIDIOC_DQBUF, &mut b).is_err() {
                    break;
                }
                self.ofree.push_back(b.index);
            }
            // Feed queued access units.
            while !self.ofree.is_empty() {
                let Some(au) = self.dec.shared.lock().unwrap().queue.pop() else {
                    break;
                };
                self.feed(au);
            }
            // Decoded frames: offer the newest to the renderer, recycle the rest.
            if !self.capturing {
                continue;
            }
            loop {
                let mut pl: v::plane = zeroed();
                let mut b: v::buffer = zeroed();
                b.type_ = v::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
                b.memory = v::MEMORY_MMAP;
                b.length = 1;
                b.planes = &mut pl;
                if ioctl(f, v::VIDIOC_DQBUF, &mut b).is_err() {
                    break;
                }
                if pl.bytesused == 0 || b.flags & v::BUF_FLAG_ERROR != 0 {
                    if b.flags & v::BUF_FLAG_ERROR != 0 {
                        self.dec.stats.errors.fetch_add(1, Relaxed);
                        consecutive_errors += 1;
                        if consecutive_errors == 3 {
                            self.dec.want_key.store(true, Relaxed);
                        }
                    }
                    self.requeue_capture(b.index);
                    continue;
                }
                consecutive_errors = 0;
                self.dec.stats.decoded.fetch_add(1, Relaxed);
                let id = b.timestamp.sec as u64 * 1_000_000 + b.timestamp.usec as u64;
                let (fovea, received) = self
                    .meta
                    .get(&id)
                    .copied()
                    .unwrap_or((None, Instant::now()));
                let replaced = {
                    let mut s = self.dec.shared.lock().unwrap();
                    let generation = s.bufs.generation;
                    s.ready.replace(Decoded {
                        index: b.index,
                        generation,
                        decoded_at: Instant::now(),
                        received,
                        fovea,
                    })
                };
                self.dec.ready_cv.notify_one();
                if let Some(r) = replaced {
                    self.requeue_capture(r.index); // never shown
                }
            }
        }
        if self.capturing {
            self.teardown_capture();
        }
        let mut t = v::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        let _ = ioctl(f, v::VIDIOC_STREAMOFF, &mut t);
        for o in &self.obufs {
            // SAFETY: unmapping what we mapped.
            unsafe { libc::munmap(o.ptr as *mut libc::c_void, o.len) };
        }
        self.obufs.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(keyframe: bool) -> Au {
        Au {
            data: vec![0; 4],
            keyframe,
            fovea: None,
            received: Instant::now(),
        }
    }

    #[test]
    fn waits_for_a_keyframe_to_start() {
        let mut q = AuQueue::new(6);
        assert!(q.waiting_for_keyframe());
        assert!(!q.push(au(false)));
        assert!(q.push(au(true)));
        assert!(q.push(au(false)));
        assert_eq!((q.len(), q.dropped), (2, 1));
        assert!(!q.waiting_for_keyframe());
    }

    #[test]
    fn a_loss_drops_until_the_next_keyframe() {
        let mut q = AuQueue::new(6);
        q.push(au(true));
        q.push(au(false));
        q.lost();
        assert!(!q.push(au(false)));
        assert_eq!(q.len(), 2); // what came before the loss still decodes
        assert!(q.push(au(true)));
        assert_eq!(q.len(), 1); // the keyframe makes older frames pointless
    }

    #[test]
    fn a_backlog_starts_over() {
        let mut q = AuQueue::new(3);
        q.push(au(true));
        q.push(au(false));
        q.push(au(false));
        assert!(!q.push(au(false)));
        assert!(q.is_empty() && q.waiting_for_keyframe());
        assert_eq!(q.dropped, 4);
        // A keyframe is always taken, however full.
        let mut q = AuQueue::new(1);
        q.push(au(true));
        assert!(q.push(au(true)));
        assert!(q.pop().unwrap().keyframe && q.pop().is_none());
    }
}
