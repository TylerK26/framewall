//! Sending a session's media: video frames cut into shards (with FEC),
//! paced so a big keyframe doesn't overrun the Wi-Fi link's queues, and
//! audio packets, over the server's UDP socket.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use framewall_host_api::{AudioSink, EncodedFrame, FrameSink};
use framewall_proto::media::{audio_payload, Direction, FrameMeta, Kind, Sealer, VideoPacketizer};

/// Where a session's media goes and how it's sealed (shared by the video
/// and audio threads).
pub struct MediaOut {
    sock: UdpSocket,
    sealer: Sealer,
    pub dest: SocketAddr,
    buf: Vec<u8>,
    pub errors: u64,
}

impl MediaOut {
    pub fn new(sock: UdpSocket, key: &[u8; 32], dest: SocketAddr) -> MediaOut {
        MediaOut { sock, sealer: Sealer::new(key, Direction::HostToClient), dest, buf: Vec::new(), errors: 0 }
    }

    fn send(&mut self, kind: Kind, payload: &[u8]) {
        self.sealer.seal_into(kind, payload, &mut self.buf);
        if let Err(e) = self.sock.send_to(&self.buf, self.dest) {
            // ENOBUFS and friends: the packet is lost, FEC/IDR deal with it.
            self.errors += 1;
            if self.errors == 1 || self.errors % 1000 == 0 {
                log::warn!("sending to {}: {e} ({} errors)", self.dest, self.errors);
            }
        }
    }
}

/// Counters for the session's log line.
#[derive(Default)]
pub struct Counters {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub keyframes: AtomicU64,
    pub dropped: AtomicU64,
}

/// The video path from the encoder to the network.
pub struct VideoSender {
    /// Set once the headset knows the stream (Started was sent): frames
    /// before that are dropped.
    pub ready: Arc<AtomicBool>,
    /// The sender wants a keyframe (it had to drop frames, or just got
    /// ready): the session asks the encoder.
    pub need_idr: Arc<AtomicBool>,
    pub counters: Arc<Counters>,
    thread: Option<std::thread::JoinHandle<()>>,
    tx: Option<SyncSender<EncodedFrame>>,
}

impl VideoSender {
    /// `fps`: the stream's frame rate (pacing spreads a frame over at most
    /// half a frame interval).
    pub fn start(
        out: Arc<Mutex<MediaOut>>,
        max_datagram: usize,
        fec_percent: u32,
        fps: u32,
        epoch: Instant,
    ) -> VideoSender {
        let (tx, rx) = sync_channel::<EncodedFrame>(4);
        let counters = Arc::new(Counters::default());
        let c2 = counters.clone();
        let thread = std::thread::Builder::new()
            .name("video-send".into())
            .spawn(move || send_loop(rx, out, max_datagram, fec_percent, fps, epoch, c2))
            .expect("spawning the video sender");
        VideoSender {
            ready: Arc::new(AtomicBool::new(false)),
            need_idr: Arc::new(AtomicBool::new(false)),
            counters,
            thread: Some(thread),
            tx: Some(tx),
        }
    }

    /// The encoder's sink: hands frames to the sender thread. When the
    /// sender falls behind, frames are dropped up to the next keyframe
    /// (and one is requested).
    pub fn sink(&self) -> FrameSink {
        let tx = self.tx.clone().expect("sender running");
        let ready = self.ready.clone();
        let need_idr = self.need_idr.clone();
        let counters = self.counters.clone();
        let mut skipping = true; // until the first keyframe after `ready`
        Box::new(move |f: EncodedFrame| {
            if !ready.load(Ordering::Acquire) {
                skipping = true;
                return;
            }
            if skipping && !f.keyframe {
                counters.dropped.fetch_add(1, Ordering::Relaxed);
                need_idr.store(true, Ordering::Release);
                return;
            }
            skipping = false;
            match tx.try_send(f) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                    skipping = true;
                    need_idr.store(true, Ordering::Release);
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        })
    }
}

impl Drop for VideoSender {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn send_loop(
    rx: Receiver<EncodedFrame>,
    out: Arc<Mutex<MediaOut>>,
    max_datagram: usize,
    fec_percent: u32,
    fps: u32,
    epoch: Instant,
    counters: Arc<Counters>,
) {
    let mut pk = VideoPacketizer::new(max_datagram, fec_percent);
    let budget = Duration::from_secs_f64(0.5 / fps.max(1) as f64);
    let mut shards: Vec<Vec<u8>> = Vec::new();
    // The encoder thread holds the other end; it closes when the session's
    // VideoSender drops it and the encoder stops.
    while let Ok(f) = rx.recv() {
        let meta = FrameMeta {
            keyframe: f.keyframe,
            fovea: f.fovea,
            capture_us: f.captured.saturating_duration_since(epoch).as_micros() as u64,
        };
        shards.clear();
        pk.packetize(&meta, &f.data, |s| shards.push(s.to_vec()));
        counters.frames.fetch_add(1, Ordering::Relaxed);
        counters.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
        if f.keyframe {
            counters.keyframes.fetch_add(1, Ordering::Relaxed);
        }
        // Pace: bursts of BURST shards, spread over `budget` (the frame
        // leaves within half a frame interval). Small frames go at once.
        const BURST: usize = 24;
        let start = Instant::now();
        let n = shards.len();
        for (i, chunk) in shards.chunks(BURST).enumerate() {
            if i > 0 {
                let due = start + budget.mul_f64((i * BURST) as f64 / n as f64);
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
            }
            let mut o = out.lock().unwrap();
            for s in chunk {
                o.send(Kind::Video, s);
            }
        }
    }
}

/// The audio sink: cuts the PC's sound into 5 ms packets.
pub const AUDIO_FRAME_SAMPLES: u16 = 240;

pub fn audio_sink(out: Arc<Mutex<MediaOut>>, ready: Arc<AtomicBool>) -> AudioSink {
    let per_packet = AUDIO_FRAME_SAMPLES as usize * 2;
    let mut pending: Vec<i16> = Vec::with_capacity(per_packet * 4);
    let mut seq = 0u32;
    let mut payload = Vec::new();
    Box::new(move |pcm: &[i16]| {
        if !ready.load(Ordering::Acquire) {
            pending.clear();
            return;
        }
        pending.extend_from_slice(pcm);
        let mut off = 0;
        while pending.len() - off >= per_packet {
            audio_payload(seq, &pending[off..off + per_packet], &mut payload);
            seq = seq.wrapping_add(1);
            out.lock().unwrap().send(Kind::Audio, &payload);
            off += per_packet;
        }
        pending.drain(..off);
        // Don't let a stalled network turn into seconds of delay.
        if pending.len() > per_packet * 20 {
            pending.clear();
        }
    })
}
