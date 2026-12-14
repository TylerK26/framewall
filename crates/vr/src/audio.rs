//! Sound from the PC: 16-bit PCM packets (5 ms each) played through
//! PulseAudio's simple API (PipeWire on SteamOS), loaded at run time.
//!
//! Latency stays low: the server buffer is kept short and packets are
//! dropped while more than ~60 ms are waiting.

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::{Arc, Condvar, Mutex};

use crate::fwlog;

#[repr(C)]
struct SampleSpec {
    format: c_int, // PA_SAMPLE_S16LE = 3
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type NewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const SampleSpec,
    map: *const c_void,
    attr: *const BufferAttr,
    error: *mut c_int,
) -> *mut c_void;
type WriteFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *const c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;
type FreeFn = unsafe extern "C" fn(s: *mut c_void);

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_SAMPLE_S16LE: c_int = 3;

struct Queue {
    packets: VecDeque<Vec<i16>>,
    samples: usize, // per channel, queued
    stop: bool,
}

pub struct Audio {
    q: Arc<(Mutex<Queue>, Condvar)>,
    max_samples: usize,
    channels: usize,
    dropped: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Stream(*mut c_void);
// SAFETY: the pa_simple handle is only used from the audio thread.
unsafe impl Send for Stream {}

impl Audio {
    /// Opens the default output; None (logged) if there's no PulseAudio.
    pub fn open(rate: u32, channels: u16) -> Option<Audio> {
        // SAFETY: loading the system's PulseAudio client library.
        let lib = match unsafe { libloading::Library::new("libpulse-simple.so.0") } {
            Ok(l) => l,
            Err(e) => {
                fwlog!("audio: no PulseAudio ({e}); continuing without sound");
                return None;
            }
        };
        // SAFETY: the pa_simple functions with their C signatures.
        let (new, write, free) = unsafe {
            let new: NewFn = match lib.get::<NewFn>(b"pa_simple_new\0") {
                Ok(f) => *f,
                Err(e) => {
                    fwlog!("audio: {e}");
                    return None;
                }
            };
            let write: WriteFn = *lib.get::<WriteFn>(b"pa_simple_write\0").ok()?;
            let free: FreeFn = *lib.get::<FreeFn>(b"pa_simple_free\0").ok()?;
            (new, write, free)
        };
        let frame_bytes = 2 * channels as u32;
        let ss = SampleSpec {
            format: PA_SAMPLE_S16LE,
            rate,
            channels: channels as u8,
        };
        // ~30 ms in the server, ~30 ms more in our queue at most.
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: rate * 30 / 1000 * frame_bytes,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };
        let name = CString::new("framewall").unwrap();
        let stream_name = CString::new("PC audio").unwrap();
        let mut err = 0;
        // SAFETY: valid pointers for the call's duration.
        let s = unsafe {
            new(
                std::ptr::null(),
                name.as_ptr(),
                PA_STREAM_PLAYBACK,
                std::ptr::null(),
                stream_name.as_ptr(),
                &ss,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
        if s.is_null() {
            fwlog!("audio: no output device (PulseAudio error {err}); continuing without sound");
            return None;
        }
        let stream = Stream(s);
        let q = Arc::new((
            Mutex::new(Queue {
                packets: VecDeque::new(),
                samples: 0,
                stop: false,
            }),
            Condvar::new(),
        ));
        let q2 = q.clone();
        let ch = channels as usize;
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let _lib = lib; // keeps the library loaded
                let stream = stream;
                loop {
                    let pkt = {
                        let (m, cv) = &*q2;
                        let mut g = cv
                            .wait_while(m.lock().unwrap(), |g| g.packets.is_empty() && !g.stop)
                            .unwrap();
                        if g.stop {
                            break;
                        }
                        let p = g.packets.pop_front().unwrap();
                        g.samples -= p.len() / ch;
                        p
                    };
                    let mut err = 0;
                    // SAFETY: writing our samples to the open stream (blocks while the server buffer is full).
                    if unsafe {
                        write(
                            stream.0,
                            pkt.as_ptr() as *const c_void,
                            pkt.len() * 2,
                            &mut err,
                        )
                    } < 0
                    {
                        fwlog!("audio: write failed (PulseAudio error {err}); sound stops");
                        break;
                    }
                }
                // SAFETY: closing the stream we opened.
                unsafe { free(stream.0) };
            })
            .ok()?;
        fwlog!("audio: {channels} ch, {rate} Hz");
        Some(Audio {
            q,
            max_samples: rate as usize * 30 / 1000,
            channels: ch,
            dropped: 0,
            thread: Some(thread),
        })
    }

    /// One packet of interleaved samples.
    pub fn play(&mut self, pcm: &[i16]) {
        let (m, cv) = &*self.q;
        let mut g = m.lock().unwrap();
        if g.samples > self.max_samples {
            self.dropped += 1;
            return;
        }
        g.samples += pcm.len() / self.channels;
        g.packets.push_back(pcm.to_vec());
        cv.notify_one();
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.q.0.lock().unwrap().stop = true;
        self.q.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if self.dropped > 0 {
            fwlog!(
                "audio: dropped {} packets to keep latency down",
                self.dropped
            );
        }
    }
}
