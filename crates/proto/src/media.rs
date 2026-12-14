//! UDP media: video frames split into shards with Reed-Solomon parity,
//! audio packets, and the headset's hello/keepalive, all encrypted and
//! authenticated with ChaCha20-Poly1305.
//!
//! Datagram: `0xF7, kind, 0, 0, seq (u64 LE)` (12 bytes, authenticated
//! as associated data), then the encrypted payload and its 16-byte tag. The
//! nonce is the direction and the sequence number; each direction has its
//! own key, derived from the control channel's handshake hash
//! ([`MediaKeys`]), so media is bound to the paired, live control session.
//!
//! A video frame on the wire is `data_len (u32) | FrameMeta (16 bytes) |
//! access unit | zero padding`, cut into `data_shards` shards of
//! `shard_size` bytes, plus `parity_shards` Reed-Solomon recovery shards.
//! Each shard travels in one datagram after a 12-byte shard header. Any
//! `data_shards` of the shards rebuild the frame.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};

use crate::blake2s_mac;

pub const MAGIC: u8 = 0xF7;
pub const HEADER: usize = 12;
pub const TAG_LEN: usize = 16;
/// Datagram overhead around a payload.
pub const OVERHEAD: usize = HEADER + TAG_LEN;
pub const SHARD_HEADER: usize = 12;
pub const FRAME_PREFIX: usize = 4 + FrameMeta::LEN;
/// A safe UDP payload over Wi-Fi with a 1500-byte MTU.
pub const DEFAULT_MAX_DATAGRAM: usize = 1400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Host to headset: one video shard.
    Video = 1,
    /// Host to headset: one audio packet.
    Audio = 2,
    /// Headset to host: "I'm here" (on start and every second), so the host
    /// knows where to send media and that the headset still listens.
    Hello = 3,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Kind> {
        match v {
            1 => Some(Kind::Video),
            2 => Some(Kind::Audio),
            3 => Some(Kind::Hello),
            _ => None,
        }
    }
}

/// The two media keys of a session.
#[derive(Clone)]
pub struct MediaKeys {
    pub host_to_client: [u8; 32],
    pub client_to_host: [u8; 32],
}

impl MediaKeys {
    pub fn derive(handshake_hash: &[u8; 32]) -> MediaKeys {
        MediaKeys {
            host_to_client: blake2s_mac(handshake_hash, &[b"framewall media host->client"]),
            client_to_host: blake2s_mac(handshake_hash, &[b"framewall media client->host"]),
        }
    }
}

/// Direction byte in the nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    HostToClient = 1,
    ClientToHost = 2,
}

fn nonce(dir: Direction, seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[0] = dir as u8;
    n[4..].copy_from_slice(&seq.to_le_bytes());
    Nonce::from(n)
}

/// Encrypts outgoing datagrams of one direction.
pub struct Sealer {
    cipher: ChaCha20Poly1305,
    dir: Direction,
    seq: u64,
}

impl Sealer {
    pub fn new(key: &[u8; 32], dir: Direction) -> Sealer {
        Sealer { cipher: ChaCha20Poly1305::new(Key::from_slice(key)), dir, seq: 0 }
    }

    /// Writes the datagram for `payload` into `out` (cleared first).
    pub fn seal_into(&mut self, kind: Kind, payload: &[u8], out: &mut Vec<u8>) {
        let seq = self.seq;
        self.seq += 1;
        out.clear();
        out.reserve(OVERHEAD + payload.len());
        out.extend_from_slice(&[MAGIC, kind as u8, 0, 0]);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(payload);
        let (head, body) = out.split_at_mut(HEADER);
        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce(self.dir, seq), head, body)
            .expect("ChaCha20-Poly1305 encryption");
        out.extend_from_slice(&tag);
    }

    pub fn seal(&mut self, kind: Kind, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.seal_into(kind, payload, &mut out);
        out
    }
}

/// Decrypts and checks incoming datagrams of one direction, dropping
/// replays and very late packets.
pub struct Opener {
    cipher: ChaCha20Poly1305,
    dir: Direction,
    highest: Option<u64>,
    window: u128, // bit i: highest - i seen
}

impl Opener {
    pub fn new(key: &[u8; 32], dir: Direction) -> Opener {
        Opener { cipher: ChaCha20Poly1305::new(Key::from_slice(key)), dir, highest: None, window: 0 }
    }

    /// Decrypts `datagram` in place; returns its kind and the payload (a
    /// slice of `datagram`), or None if it isn't genuine, is a replay or is
    /// too old (more than 128 packets behind).
    pub fn open<'a>(&mut self, datagram: &'a mut [u8]) -> Option<(Kind, &'a [u8])> {
        if datagram.len() < OVERHEAD || datagram[0] != MAGIC {
            return None;
        }
        let kind = Kind::from_u8(datagram[1])?;
        let seq = u64::from_le_bytes(datagram[4..12].try_into().unwrap());
        if !self.fresh(seq) {
            return None;
        }
        let len = datagram.len();
        let (head, rest) = datagram.split_at_mut(HEADER);
        let (body, tag) = rest.split_at_mut(len - HEADER - TAG_LEN);
        let tag = Tag::clone_from_slice(tag);
        self.cipher.decrypt_in_place_detached(&nonce(self.dir, seq), head, body, &tag).ok()?;
        self.mark(seq);
        Some((kind, &datagram[HEADER..len - TAG_LEN]))
    }

    fn fresh(&self, seq: u64) -> bool {
        match self.highest {
            None => true,
            Some(h) if seq > h => true,
            Some(h) => {
                let back = h - seq;
                back < 128 && self.window & (1u128 << back) == 0
            }
        }
    }

    fn mark(&mut self, seq: u64) {
        match self.highest {
            Some(h) if seq <= h => self.window |= 1u128 << (h - seq),
            Some(h) => {
                let shift = seq - h;
                self.window = if shift >= 128 { 0 } else { self.window << shift };
                self.window |= 1;
                self.highest = Some(seq);
            }
            None => {
                self.highest = Some(seq);
                self.window = 1;
            }
        }
    }
}

/// Per-frame data that travels with the access unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMeta {
    /// An IDR frame: decoding can (re)start here.
    pub keyframe: bool,
    /// Foveated: the fovea centre this frame was warped with (wall pixels).
    pub fovea: Option<(i32, i32)>,
    /// When the host captured the frame (its clock, microseconds).
    pub capture_us: u64,
}

impl FrameMeta {
    pub const LEN: usize = 16;

    fn write(&self, out: &mut [u8]) {
        let mut flags = 0u8;
        if self.keyframe {
            flags |= 1;
        }
        if self.fovea.is_some() {
            flags |= 2;
        }
        let (cx, cy) = self.fovea.unwrap_or((0, 0));
        out[0] = flags;
        out[1] = 0;
        out[2..4].copy_from_slice(&(cx.clamp(0, 65535) as u16).to_le_bytes());
        out[4..6].copy_from_slice(&(cy.clamp(0, 65535) as u16).to_le_bytes());
        out[6..8].copy_from_slice(&[0, 0]);
        out[8..16].copy_from_slice(&self.capture_us.to_le_bytes());
    }

    fn read(b: &[u8]) -> FrameMeta {
        let flags = b[0];
        let cx = u16::from_le_bytes([b[2], b[3]]) as i32;
        let cy = u16::from_le_bytes([b[4], b[5]]) as i32;
        FrameMeta {
            keyframe: flags & 1 != 0,
            fovea: (flags & 2 != 0).then_some((cx, cy)),
            capture_us: u64::from_le_bytes(b[8..16].try_into().unwrap()),
        }
    }
}

/// The shard size for a datagram limit (even, as Reed-Solomon wants).
pub fn shard_size_for(max_datagram: usize) -> usize {
    (max_datagram.saturating_sub(OVERHEAD + SHARD_HEADER) & !1).max(64)
}

/// Cuts video frames into shards with parity.
pub struct VideoPacketizer {
    shard_size: usize,
    fec_percent: u32,
    next_frame: u32,
    data: Vec<u8>,
    packet: Vec<u8>,
}

impl VideoPacketizer {
    /// `fec_percent`: parity shards per 100 data shards (at least one parity
    /// shard per frame when above 0).
    pub fn new(max_datagram: usize, fec_percent: u32) -> VideoPacketizer {
        VideoPacketizer {
            shard_size: shard_size_for(max_datagram),
            fec_percent: fec_percent.min(200),
            next_frame: 0,
            data: Vec::new(),
            packet: Vec::new(),
        }
    }

    pub fn shard_size(&self) -> usize {
        self.shard_size
    }

    pub fn set_fec_percent(&mut self, p: u32) {
        self.fec_percent = p.min(200);
    }

    /// Calls `emit` with each shard's payload (shard header + shard), data
    /// shards first. Returns the frame's number.
    pub fn packetize(&mut self, meta: &FrameMeta, au: &[u8], mut emit: impl FnMut(&[u8])) -> u32 {
        let frame = self.next_frame;
        self.next_frame = self.next_frame.wrapping_add(1);
        let ss = self.shard_size;
        let total = FRAME_PREFIX + au.len();
        let data_shards = total.div_ceil(ss).clamp(1, 32768);
        self.data.clear();
        self.data.resize(data_shards * ss, 0);
        self.data[0..4].copy_from_slice(&(au.len() as u32).to_le_bytes());
        meta.write(&mut self.data[4..FRAME_PREFIX]);
        let au_len = au.len().min(data_shards * ss - FRAME_PREFIX);
        self.data[FRAME_PREFIX..FRAME_PREFIX + au_len].copy_from_slice(&au[..au_len]);
        let parity = if self.fec_percent == 0 {
            0
        } else {
            ((data_shards * self.fec_percent as usize).div_ceil(100)).clamp(1, 32768)
        };
        let hdr = |packet: &mut Vec<u8>, idx: usize| {
            packet.clear();
            packet.extend_from_slice(&frame.to_le_bytes());
            packet.extend_from_slice(&(idx as u16).to_le_bytes());
            packet.extend_from_slice(&(data_shards as u16).to_le_bytes());
            packet.extend_from_slice(&(parity as u16).to_le_bytes());
            packet.extend_from_slice(&(ss as u16).to_le_bytes());
        };
        // Data shards go out first: without loss the headset can decode
        // before the parity arrives.
        for i in 0..data_shards {
            hdr(&mut self.packet, i);
            self.packet.extend_from_slice(&self.data[i * ss..(i + 1) * ss]);
            emit(&self.packet);
        }
        if parity > 0 {
            let recovery = reed_solomon_simd::encode(data_shards, parity, self.data.chunks(ss))
                .expect("Reed-Solomon encoding (shard counts are within limits)");
            for (j, r) in recovery.iter().enumerate() {
                hdr(&mut self.packet, data_shards + j);
                self.packet.extend_from_slice(r);
                emit(&self.packet);
            }
        }
        frame
    }
}

/// What the reassembler hands out, in frame order.
#[derive(Debug, PartialEq, Eq)]
pub enum Reassembled {
    Frame {
        number: u32,
        meta: FrameMeta,
        /// The access unit.
        data: Vec<u8>,
        /// Parity was needed to rebuild it.
        recovered: bool,
    },
    /// The frame can't be rebuilt (too many shards lost, or it timed out).
    Lost { number: u32 },
}

struct Partial {
    data_shards: usize,
    parity: usize,
    shard_size: usize,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    first: Instant,
}

/// Rebuilds frames from shards; reports frames that can't be rebuilt.
pub struct VideoReassembler {
    frames: BTreeMap<u32, Partial>,
    /// The next frame not yet handed out (delivered or reported lost).
    next: Option<u32>,
    timeout: Duration,
    pub recovered_total: u64,
}

impl VideoReassembler {
    /// `timeout`: how long an incomplete frame may wait for its shards.
    pub fn new(timeout: Duration) -> VideoReassembler {
        VideoReassembler { frames: BTreeMap::new(), next: None, timeout, recovered_total: 0 }
    }

    /// Feeds one shard payload; finished and lost frames go to `out`.
    pub fn push(&mut self, payload: &[u8], now: Instant, out: &mut Vec<Reassembled>) {
        if payload.len() < SHARD_HEADER {
            return;
        }
        let frame = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let idx = u16::from_le_bytes([payload[4], payload[5]]) as usize;
        let data_shards = u16::from_le_bytes([payload[6], payload[7]]) as usize;
        let parity = u16::from_le_bytes([payload[8], payload[9]]) as usize;
        let ss = u16::from_le_bytes([payload[10], payload[11]]) as usize;
        let shard = &payload[SHARD_HEADER..];
        if data_shards == 0 || shard.len() != ss || idx >= data_shards + parity {
            return;
        }
        let next = *self.next.get_or_insert(frame);
        if frame.wrapping_sub(next) > u32::MAX / 2 {
            return; // already handed out
        }
        let p = self.frames.entry(frame).or_insert_with(|| Partial {
            data_shards,
            parity,
            shard_size: ss,
            shards: vec![None; data_shards + parity],
            received: 0,
            first: now,
        });
        if p.data_shards != data_shards || p.parity != parity || p.shard_size != ss || p.shards[idx].is_some() {
            return;
        }
        p.shards[idx] = Some(shard.to_vec());
        p.received += 1;
        if p.received == p.data_shards {
            // Complete (or recoverable): everything before it that is still
            // missing is lost.
            self.flush_before(frame, out);
            let p = self.frames.remove(&frame).unwrap();
            match rebuild(p) {
                Some((meta, data, recovered)) => {
                    if recovered {
                        self.recovered_total += 1;
                    }
                    out.push(Reassembled::Frame { number: frame, meta, data, recovered });
                }
                None => out.push(Reassembled::Lost { number: frame }),
            }
            self.next = Some(frame.wrapping_add(1));
        }
        self.expire(now, out);
    }

    /// Reports frames that waited longer than the timeout. Call it now and
    /// then even when nothing arrives.
    pub fn expire(&mut self, now: Instant, out: &mut Vec<Reassembled>) {
        let stale: Option<u32> = self
            .frames
            .iter()
            .filter(|(_, p)| now.duration_since(p.first) > self.timeout)
            .map(|(f, _)| *f)
            .max();
        if let Some(f) = stale {
            self.flush_before(f.wrapping_add(1), out);
            self.next = Some(f.wrapping_add(1));
        }
    }

    /// Everything before `frame` not yet handed out is lost.
    fn flush_before(&mut self, frame: u32, out: &mut Vec<Reassembled>) {
        let Some(mut n) = self.next else { return };
        // Don't report thousands of frames after a long gap: one is enough.
        let gap = frame.wrapping_sub(n);
        if gap > 64 {
            out.push(Reassembled::Lost { number: frame.wrapping_sub(1) });
            self.frames.retain(|f, _| f.wrapping_sub(frame) <= u32::MAX / 2);
            return;
        }
        while n != frame {
            self.frames.remove(&n);
            out.push(Reassembled::Lost { number: n });
            n = n.wrapping_add(1);
        }
    }
}

fn rebuild(p: Partial) -> Option<(FrameMeta, Vec<u8>, bool)> {
    let ss = p.shard_size;
    let missing_data = p.shards[..p.data_shards].iter().any(|s| s.is_none());
    let mut data = vec![0u8; p.data_shards * ss];
    if missing_data {
        let originals = p.shards[..p.data_shards]
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s.as_slice())));
        let recovery = p.shards[p.data_shards..]
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s.as_slice())));
        let restored = reed_solomon_simd::decode(p.data_shards, p.parity, originals, recovery).ok()?;
        for (i, s) in p.shards[..p.data_shards].iter().enumerate() {
            let src = match s {
                Some(s) => s.as_slice(),
                None => restored.get(&i)?.as_slice(),
            };
            data[i * ss..(i + 1) * ss].copy_from_slice(src);
        }
    } else {
        for (i, s) in p.shards[..p.data_shards].iter().enumerate() {
            data[i * ss..(i + 1) * ss].copy_from_slice(s.as_ref().unwrap());
        }
    }
    if data.len() < FRAME_PREFIX {
        return None;
    }
    let len = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    if FRAME_PREFIX + len > data.len() {
        return None;
    }
    let meta = FrameMeta::read(&data[4..FRAME_PREFIX]);
    data.drain(..FRAME_PREFIX);
    data.truncate(len);
    Some((meta, data, missing_data))
}

/// An audio packet: sequence number and interleaved 16-bit PCM.
pub fn audio_payload(seq: u32, pcm: &[i16], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&seq.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

/// Splits an audio payload back into its sequence number and samples.
pub fn parse_audio(payload: &[u8], pcm: &mut Vec<i16>) -> Option<u32> {
    if payload.len() < 4 || (payload.len() - 4) % 2 != 0 {
        return None;
    }
    let seq = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    pcm.clear();
    pcm.extend(payload[4..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])));
    Some(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> MediaKeys {
        MediaKeys::derive(&[3u8; 32])
    }

    #[test]
    fn seal_open() {
        let k = keys();
        let mut s = Sealer::new(&k.host_to_client, Direction::HostToClient);
        let mut o = Opener::new(&k.host_to_client, Direction::HostToClient);
        let mut d = s.seal(Kind::Audio, b"hello");
        let mut replay = d.clone();
        let (kind, p) = o.open(&mut d).unwrap();
        assert_eq!((kind, p), (Kind::Audio, &b"hello"[..]));
        assert!(o.open(&mut replay).is_none(), "replay");
        let mut bad = s.seal(Kind::Video, b"x");
        bad[13] ^= 1;
        assert!(o.open(&mut bad).is_none(), "tampered");
        // wrong direction key
        let mut o2 = Opener::new(&k.client_to_host, Direction::HostToClient);
        let mut d2 = s.seal(Kind::Audio, b"y");
        assert!(o2.open(&mut d2).is_none());
    }

    #[test]
    fn out_of_order_within_window() {
        let k = keys();
        let mut s = Sealer::new(&k.client_to_host, Direction::ClientToHost);
        let mut o = Opener::new(&k.client_to_host, Direction::ClientToHost);
        let mut a = s.seal(Kind::Hello, b"a");
        let mut b = s.seal(Kind::Hello, b"b");
        assert!(o.open(&mut b).is_some());
        assert!(o.open(&mut a).is_some());
    }

    fn frames_through(loss: impl Fn(u32, usize) -> bool, sizes: &[usize], fec: u32) -> Vec<Reassembled> {
        let mut pk = VideoPacketizer::new(1400, fec);
        let mut ra = VideoReassembler::new(Duration::from_millis(100));
        let mut out = Vec::new();
        let now = Instant::now();
        for (n, &size) in sizes.iter().enumerate() {
            let au: Vec<u8> = (0..size).map(|i| (i * 7 + n) as u8).collect();
            let meta = FrameMeta { keyframe: n == 0, fovea: Some((10, n as i32)), capture_us: n as u64 };
            let mut shards = Vec::new();
            pk.packetize(&meta, &au, |p| shards.push(p.to_vec()));
            for (i, s) in shards.iter().enumerate() {
                if !loss(n as u32, i) {
                    ra.push(s, now, &mut out);
                }
            }
        }
        out
    }

    #[test]
    fn frames_without_loss() {
        let out = frames_through(|_, _| false, &[100, 5000, 70000, 0], 20);
        assert_eq!(out.len(), 4);
        for (n, r) in out.iter().enumerate() {
            match r {
                Reassembled::Frame { number, meta, data, recovered } => {
                    assert_eq!(*number as usize, n);
                    assert!(!recovered);
                    assert_eq!(meta.fovea, Some((10, n as i32)));
                    assert_eq!(data.len(), [100, 5000, 70000, 0][n]);
                    assert!(data.iter().enumerate().all(|(i, b)| *b == (i * 7 + n) as u8));
                }
                _ => panic!("{r:?}"),
            }
        }
    }

    #[test]
    fn fec_recovers_loss() {
        // Drop every 7th shard of frame 1 (70000 bytes: ~52 shards, 11 parity).
        let out = frames_through(|f, i| f == 1 && i % 7 == 3, &[100, 70000, 200], 20);
        assert!(matches!(out[1], Reassembled::Frame { recovered: true, .. }), "{:?}", out[1]);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn heavy_loss_reports_lost() {
        let out = frames_through(|f, i| f == 1 && i < 20, &[100, 70000, 200], 20);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1], Reassembled::Lost { number: 1 });
        assert!(matches!(out[2], Reassembled::Frame { number: 2, .. }));
    }

    #[test]
    fn timeout_reports_lost() {
        let mut pk = VideoPacketizer::new(1400, 0);
        let mut ra = VideoReassembler::new(Duration::from_millis(50));
        let mut shards = Vec::new();
        pk.packetize(&FrameMeta::default(), &vec![1u8; 5000], |p| shards.push(p.to_vec()));
        let t0 = Instant::now();
        let mut out = Vec::new();
        ra.push(&shards[0], t0, &mut out);
        assert!(out.is_empty());
        ra.expire(t0 + Duration::from_millis(60), &mut out);
        assert_eq!(out, vec![Reassembled::Lost { number: 0 }]);
    }

    #[test]
    fn audio() {
        let mut buf = Vec::new();
        audio_payload(9, &[1, -2, 3], &mut buf);
        let mut pcm = Vec::new();
        assert_eq!(parse_audio(&buf, &mut pcm), Some(9));
        assert_eq!(pcm, vec![1, -2, 3]);
    }
}
