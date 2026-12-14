//! Talking to the framewall host: finding it, the encrypted control
//! connection (pairing, starting the wall, input, pings) and the UDP media
//! stream (video shards with FEC, audio).

use std::io;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use framewall_proto::channel::{Channel, Reader, Writer};
use framewall_proto::discovery::{discover, Found};
use framewall_proto::identity::fingerprint;
use framewall_proto::media::{
    self, Direction, Kind, MediaKeys, Opener, Reassembled, Sealer, VideoReassembler,
};
use framewall_proto::msg::{ClientMsg, Hello, HostMsg, StartRequest, Started, Welcome};
use framewall_proto::{pair, Identity, DEFAULT_PORT, PROTOCOL_VERSION};

use crate::audio::Audio;
use crate::fwlog;
use crate::hosts::{unix_now, Hosts, PinnedHost};
use crate::video::{Au, Decoder};

/// What the headset shows while it connects.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Searching,
    Connecting(String),
    Pairing {
        host: String,
        pin: String,
        note: Option<String>,
    },
    Starting(String),
}

/// Shared between the connecting thread and the frame loop.
#[derive(Default)]
pub struct Progress {
    pub status: Mutex<Option<Status>>,
    /// A clone of the connection, to cut it short when the app quits.
    pub conn: Mutex<Option<TcpStream>>,
    pub abort: AtomicBool,
}

impl Progress {
    pub fn set(&self, s: Status) {
        *self.status.lock().unwrap() = Some(s);
    }
    pub fn cancel(&self) {
        self.abort.store(true, Relaxed);
        if let Some(c) = self.conn.lock().unwrap().as_ref() {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

/// The name the PC shows for this headset.
pub fn device_name() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if host.is_empty() {
        "framewall-vr".into()
    } else {
        format!("{host} (framewall-vr)")
    }
}

fn resolve(s: &str) -> Option<SocketAddr> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a);
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let with_port = if s
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        s.to_string()
    } else {
        format!("{s}:{DEFAULT_PORT}")
    };
    with_port
        .to_socket_addrs()
        .ok()?
        .find(|a| a.is_ipv4())
        .or_else(|| with_port.to_socket_addrs().ok()?.next())
}

fn pinned_addr(h: &PinnedHost) -> Option<SocketAddr> {
    resolve(&format!("{}:{}", h.address, h.port))
}

// ---- the host picker's search ---------------------------------------------------------

/// A host answering on the network, as the picker lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub name: String,
    pub addr: SocketAddr,
    pub key: [u8; 32],
    /// Its protocol version (another one can't stream with this app).
    pub version: u32,
    /// Paired before: connects without a PIN.
    pub paired: bool,
    /// When it was last streamed from (Unix time; 0: never).
    pub last_used: u64,
    last_seen: Instant,
}

impl Seen {
    pub fn compatible(&self) -> bool {
        self.version == PROTOCOL_VERSION
    }
}

/// How long a host stays listed after its last answer.
const FORGET_AFTER: Duration = Duration::from_secs(6);

/// Folds a search's answers into the list: new hosts added, known ones
/// refreshed, silent ones dropped after a while. Paired hosts come first,
/// the latest used at the top, then the others by name.
fn merge(list: &mut Vec<Seen>, found: &[Found], hosts: &Hosts, now: Instant) {
    for f in found {
        let pinned = hosts.find_key(&f.announce.public_key);
        let seen = Seen {
            name: f.announce.name.clone(),
            addr: f.addr,
            key: f.announce.public_key,
            version: f.announce.version,
            paired: pinned.is_some(),
            last_used: pinned.map_or(0, |h| h.last_used),
            last_seen: now,
        };
        match list.iter_mut().find(|s| s.key == seen.key) {
            Some(s) => *s = seen,
            None => list.push(seen),
        }
    }
    list.retain(|s| now.saturating_duration_since(s.last_seen) < FORGET_AFTER);
    list.sort_by(|a, b| {
        b.paired
            .cmp(&a.paired)
            .then(b.last_used.cmp(&a.last_used))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then(a.addr.cmp(&b.addr))
    });
}

/// For other modules' tests: a Seen as the search would make it.
#[cfg(test)]
pub fn merge_for_test(
    list: &mut Vec<Seen>,
    name: &str,
    addr: SocketAddr,
    key: [u8; 32],
    version: u32,
    hosts: &Hosts,
) {
    let announce = framewall_proto::discovery::Announce {
        name: name.into(),
        port: addr.port(),
        public_key: key,
        version,
    };
    merge(list, &[Found { addr, announce }], hosts, Instant::now());
}

/// Looks for hosts on the network, over and over, on its own thread, until
/// dropped: the picker shows what it finds.
pub struct Browser {
    list: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    started: Instant,
}

impl Browser {
    /// `hosts_path`: the paired hosts (read each round: pairing changes it).
    pub fn start(hosts_path: std::path::PathBuf) -> Browser {
        let list = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (l, st) = (list.clone(), stop.clone());
        let spawned = std::thread::Builder::new()
            .name("browse".into())
            .spawn(move || {
                let mut logged: Vec<[u8; 32]> = Vec::new();
                while !st.load(Relaxed) {
                    let hosts = Hosts::load(&hosts_path);
                    // The paired hosts' last addresses too: they may be on
                    // another subnet, out of the broadcast's reach.
                    let extra: Vec<SocketAddr> = hosts
                        .by_recent()
                        .into_iter()
                        .filter_map(pinned_addr)
                        .collect();
                    let found = match discover(DEFAULT_PORT, Duration::from_millis(900), &extra) {
                        Ok(f) => f,
                        Err(e) => {
                            fwlog!("discovery: {e}");
                            std::thread::sleep(Duration::from_secs(1));
                            Vec::new()
                        }
                    };
                    for f in &found {
                        if !logged.contains(&f.announce.public_key) {
                            logged.push(f.announce.public_key);
                            fwlog!(
                                "discovery: \"{}\" at {} (key {}){}",
                                f.announce.name,
                                f.addr,
                                fingerprint(&f.announce.public_key),
                                if hosts.find_key(&f.announce.public_key).is_some() {
                                    ", paired"
                                } else {
                                    ""
                                }
                            );
                        }
                    }
                    merge(&mut l.lock().unwrap(), &found, &hosts, Instant::now());
                }
            });
        if let Err(e) = spawned {
            fwlog!("discovery: can't start: {e}");
        }
        Browser {
            list,
            stop,
            started: Instant::now(),
        }
    }

    /// The hosts answering now, in the picker's order.
    pub fn hosts(&self) -> Vec<Seen> {
        self.list.lock().unwrap().clone()
    }

    /// How long it has been looking.
    pub fn searching_for(&self) -> Duration {
        self.started.elapsed()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // The thread ends after its current round (under a second).
        self.stop.store(true, Relaxed);
    }
}

/// Where the host is. `want`: an address, a host name, or the name a host
/// announces ("mypc wall"); empty: find one on the network, preferring the
/// ones paired before.
pub fn find_host(want: &str, hosts: &Hosts) -> Result<SocketAddr> {
    let want = want.trim();
    if !want.is_empty() {
        if let Some(h) = hosts
            .hosts
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(want))
        {
            if let Some(a) = pinned_addr(h) {
                return Ok(a);
            }
        }
        if let Some(a) = resolve(want) {
            return Ok(a);
        }
    }
    let extra: Vec<SocketAddr> = hosts
        .by_recent()
        .into_iter()
        .filter_map(pinned_addr)
        .collect();
    let found = discover(DEFAULT_PORT, Duration::from_millis(1500), &extra).unwrap_or_else(|e| {
        fwlog!("discovery: {e}");
        Vec::new()
    });
    for f in &found {
        fwlog!(
            "discovery: \"{}\" at {} (key {}){}",
            f.announce.name,
            f.addr,
            fingerprint(&f.announce.public_key),
            if hosts.find_key(&f.announce.public_key).is_some() {
                ", paired"
            } else {
                ""
            }
        );
    }
    if !want.is_empty() {
        return found
            .iter()
            .find(|f| f.announce.name.eq_ignore_ascii_case(want))
            .map(|f| f.addr)
            .ok_or_else(|| anyhow!("host \"{want}\" isn't an address and no framewall host of that name answers on the network"));
    }
    let paired: Option<&Found> = hosts
        .by_recent()
        .into_iter()
        .find_map(|h| found.iter().find(|f| f.announce.public_key == h.public_key));
    if let Some(f) = paired.or(found.first()) {
        if paired.is_none() && found.len() > 1 {
            fwlog!(
                "discovery: several hosts answer; using \"{}\" (set host in the settings to pick)",
                f.announce.name
            );
        }
        return Ok(f.addr);
    }
    if let Some(a) = hosts.by_recent().into_iter().find_map(pinned_addr) {
        fwlog!("discovery: no answer; trying the last host at {a}");
        return Ok(a);
    }
    bail!("no framewall host found on the network (is `framewall` running on the PC? set host in the settings to its address)")
}

/// An open control connection after Hello/Welcome.
pub struct Conn {
    pub ch: Channel<TcpStream>,
    pub welcome: Welcome,
    pub addr: SocketAddr,
    /// We have this host's key pinned.
    pub trusted: bool,
}

pub fn connect(
    addr: SocketAddr,
    id: &Identity,
    hosts: &Hosts,
    progress: Option<&Progress>,
) -> Result<Conn> {
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("can't reach {addr}"))?;
    tcp.set_nodelay(true)?;
    if let Some(p) = progress {
        *p.conn.lock().unwrap() = tcp.try_clone().ok();
        if p.abort.load(Relaxed) {
            bail!("cancelled");
        }
    }
    // The handshake and Welcome come quickly; pairing may take minutes.
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut ch = Channel::connect(tcp, id).context("handshake with the host")?;
    let trusted = hosts.find_key(ch.peer_static()).is_some();
    ch.send(&ClientMsg::Hello(Hello {
        version: PROTOCOL_VERSION,
        name: device_name(),
        trusts_host: trusted,
    }))?;
    let welcome = match ch.recv::<HostMsg>()? {
        HostMsg::Welcome(w) => w,
        HostMsg::Stopped { reason } => bail!("the host refused: {reason}"),
        m => bail!("unexpected first message from the host: {m:?}"),
    };
    if welcome.version != PROTOCOL_VERSION {
        bail!(
            "the host speaks protocol {}, this headset {}: update framewall on both",
            welcome.version,
            PROTOCOL_VERSION
        );
    }
    ch.get_ref().set_read_timeout(None)?;
    fwlog!(
        "host: \"{}\" at {addr}, key {}{}{}",
        welcome.host_name,
        fingerprint(ch.peer_static()),
        if trusted {
            ", trusted"
        } else {
            ", not paired yet"
        },
        if welcome.paired {
            ""
        } else {
            " (it doesn't know this headset)"
        }
    );
    Ok(Conn {
        ch,
        welcome,
        addr,
        trusted,
    })
}

/// Pairs with the host: shows a PIN (through `progress`) for `framewall pair
/// PIN` on the PC, and pins the host's key. A wrong PIN gets a new one.
pub fn pair(conn: &mut Conn, hosts_path: &Path, progress: &Progress) -> Result<()> {
    let host = conn.welcome.host_name.clone();
    let hash = *conn.ch.handshake_hash();
    let mut note = None;
    loop {
        let pin = pair::generate_pin();
        fwlog!("pairing with \"{host}\": on the PC, run   framewall pair {pin}");
        progress.set(Status::Pairing {
            host: host.clone(),
            pin: pin.clone(),
            note: note.take(),
        });
        let (state, msg) = pair::start(&pin, &hash);
        conn.ch.send(&ClientMsg::PairStart { spake: msg })?;
        let key = loop {
            match conn.ch.recv::<HostMsg>().context("pairing")? {
                HostMsg::PairWaiting => {}
                HostMsg::PairSpake { spake } => break Some(state.finish(&spake)?),
                HostMsg::PairResult(Err(e)) => {
                    note = Some(e);
                    break None;
                }
                HostMsg::Stopped { reason } => bail!("pairing: {reason}"),
                _ => {}
            }
        };
        let Some(key) = key else {
            fwlog!("pairing: {}", note.as_deref().unwrap_or("failed"));
            continue;
        };
        conn.ch.send(&ClientMsg::PairConfirm {
            mac: key.client_mac(),
        })?;
        loop {
            match conn.ch.recv::<HostMsg>().context("pairing")? {
                HostMsg::PairResult(Ok(mac)) if key.check_host(&mac) => {
                    let mut hosts = Hosts::load(hosts_path);
                    hosts.pin(PinnedHost {
                        name: host.clone(),
                        address: conn.addr.ip().to_string(),
                        port: conn.addr.port(),
                        public_key: *conn.ch.peer_static(),
                        last_used: unix_now(),
                    });
                    if let Err(e) = hosts.save(hosts_path) {
                        fwlog!("hosts: can't save {}: {e}", hosts_path.display());
                    }
                    conn.trusted = true;
                    conn.welcome.paired = true;
                    fwlog!("pairing: paired with \"{host}\"");
                    return Ok(());
                }
                HostMsg::PairResult(Ok(_)) => {
                    bail!("the host's pairing proof is wrong: someone in the middle? not pairing")
                }
                HostMsg::PairResult(Err(e)) => {
                    fwlog!("pairing: {e}");
                    note = Some(e);
                    break;
                }
                HostMsg::Stopped { reason } => bail!("pairing: {reason}"),
                _ => {}
            }
        }
    }
}

/// Notes that we used this (trusted) host now, at this address.
pub fn touch_host(conn: &Conn, hosts_path: &Path) {
    let mut hosts = Hosts::load(hosts_path);
    if let Some(h) = hosts.find_key(conn.ch.peer_static()).cloned() {
        hosts.pin(PinnedHost {
            address: conn.addr.ip().to_string(),
            port: conn.addr.port(),
            name: conn.welcome.host_name.clone(),
            last_used: unix_now(),
            ..h
        });
        let _ = hosts.save(hosts_path);
    }
}

/// A UDP socket for media with a big receive buffer (a keyframe is a burst
/// of hundreds of datagrams).
pub fn media_socket() -> io::Result<UdpSocket> {
    let s = UdpSocket::bind(("0.0.0.0", 0))?;
    let size: libc::c_int = 4 << 20;
    // SAFETY: setsockopt with an int.
    unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &size as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    s.set_read_timeout(Some(Duration::from_millis(20)))?;
    Ok(s)
}

/// Asks the host to start the wall; returns what it started.
pub fn start(conn: &mut Conn, req: StartRequest) -> Result<Started> {
    conn.ch
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(60)))?;
    conn.ch.send(&ClientMsg::Start(req))?;
    loop {
        match conn.ch.recv::<HostMsg>().context("starting the wall")? {
            HostMsg::Started(s) => {
                conn.ch.get_ref().set_read_timeout(None)?;
                return Ok(s);
            }
            HostMsg::Stopped { reason } => bail!("the host couldn't start the wall: {reason}"),
            _ => {}
        }
    }
}

/// Live state of the session, shared by the network threads and the frame loop.
#[derive(Default)]
pub struct NetState {
    /// The PC's rumble for our pad: low << 16 | high.
    pub rumble: AtomicU32,
    pub rtt_us: AtomicU64,
    /// The session is over (the host stopped, or the connection dropped).
    pub ended: AtomicBool,
    pub reason: Mutex<Option<String>>,
    /// We're shutting down: errors are expected.
    pub stopping: AtomicBool,
    pub frames_received: AtomicU64,
    pub frames_lost: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub idr_requests: AtomicU64,
}

impl NetState {
    fn end(&self, reason: String) {
        if !self.stopping.load(Relaxed) && !self.ended.swap(true, Relaxed) {
            fwlog!("connection: {reason}");
            *self.reason.lock().unwrap() = Some(reason);
        }
    }
}

/// Sends what the frame loop queues, and a Ping every second.
pub fn writer_thread(mut w: Writer<TcpStream>, rx: Receiver<ClientMsg>, state: Arc<NetState>) {
    let epoch = Instant::now();
    let mut next_ping = Instant::now();
    loop {
        let now = Instant::now();
        if now >= next_ping {
            next_ping = now + Duration::from_secs(1);
            if let Err(e) = w.send(&ClientMsg::Ping {
                t_us: epoch.elapsed().as_micros() as u64,
            }) {
                lost(&state, e);
                return;
            }
        }
        match rx.recv_timeout(next_ping.saturating_duration_since(Instant::now())) {
            Ok(m) => {
                let stop = matches!(m, ClientMsg::Stop { .. });
                if let Err(e) = w.send(&m) {
                    lost(&state, e);
                    return;
                }
                if stop {
                    let _ = w.get_ref().shutdown(Shutdown::Write);
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// A send failed: the connection is gone. The reader usually sees it too,
/// after the host's Stopped and its reason, if one came: give it a moment.
fn lost(state: &NetState, e: impl std::fmt::Display) {
    std::thread::sleep(Duration::from_millis(300));
    state.end(format!("lost the connection to the host ({e})"));
}

/// Handles what the host sends while streaming.
pub fn reader_thread(mut r: Reader<TcpStream>, state: Arc<NetState>) {
    let epoch = Instant::now(); // close enough to the writer's: both start together
    loop {
        match r.recv::<HostMsg>() {
            Ok(HostMsg::Rumble { low, high }) => state
                .rumble
                .store((low as u32) << 16 | high as u32, Relaxed),
            Ok(HostMsg::Pong { t_us }) => {
                state.rtt_us.store(
                    (epoch.elapsed().as_micros() as u64).saturating_sub(t_us),
                    Relaxed,
                );
            }
            Ok(HostMsg::Stopped { reason }) => {
                state.end(format!("the host ended the stream: {reason}"));
                return;
            }
            Ok(_) => {}
            Err(e) => {
                state.end(format!("lost the connection to the host ({e})"));
                return;
            }
        }
    }
}

pub struct Media {
    pub sock: UdpSocket,
    pub host: SocketAddr, // its media port
    pub keys: MediaKeys,
    pub decoder: Option<Arc<Decoder>>,
    pub audio: Option<Audio>,
    pub tx: Sender<ClientMsg>,
    pub state: Arc<NetState>,
    pub started: Instant,
}

const BATCH: usize = 32;
const DGRAM: usize = 2048;

/// Receives media until the session ends: video to the decoder, audio to
/// the speakers; says hello every second and asks for keyframes when needed.
pub fn media_thread(mut m: Media) {
    let mut opener = Opener::new(&m.keys.host_to_client, Direction::HostToClient);
    let mut sealer = Sealer::new(&m.keys.client_to_host, Direction::ClientToHost);
    let mut reasm = VideoReassembler::new(Duration::from_millis(100));
    let mut bufs = vec![[0u8; DGRAM]; BATCH];
    let mut out = Vec::new();
    let mut pcm = Vec::new();
    let mut next_hello = Instant::now();
    let mut last_idr: Option<Instant> = None;
    let fd = m.sock.as_raw_fd();
    let mut recovered_seen = 0;
    while !m.state.ended.load(Relaxed) && !m.state.stopping.load(Relaxed) {
        let now = Instant::now();
        if now >= next_hello {
            next_hello = now + Duration::from_secs(1);
            let _ = m.sock.send_to(&sealer.seal(Kind::Hello, &[]), m.host);
        }
        // Receive a batch (waits up to the socket's 20 ms timeout for the first).
        let mut iov: Vec<libc::iovec> = bufs
            .iter_mut()
            .map(|b| libc::iovec {
                iov_base: b.as_mut_ptr() as *mut libc::c_void,
                iov_len: DGRAM,
            })
            .collect();
        // SAFETY: zeroed mmsghdrs pointing at our iovecs.
        let mut hdrs: Vec<libc::mmsghdr> = iov
            .iter_mut()
            .map(|v| {
                let mut h: libc::mmsghdr = unsafe { std::mem::zeroed() };
                h.msg_hdr.msg_iov = v;
                h.msg_hdr.msg_iovlen = 1;
                h
            })
            .collect();
        // SAFETY: BATCH headers, each with one valid iovec.
        let n = unsafe {
            libc::recvmmsg(
                fd,
                hdrs.as_mut_ptr(),
                BATCH as _,
                libc::MSG_WAITFORONE,
                std::ptr::null_mut(),
            )
        };
        let now = Instant::now();
        for i in 0..n.max(0) as usize {
            let len = hdrs[i].msg_len as usize;
            let Some((kind, payload)) = opener.open(&mut bufs[i][..len]) else {
                continue;
            };
            match kind {
                Kind::Video => reasm.push(payload, now, &mut out),
                Kind::Audio => {
                    if let (Some(a), Some(_)) =
                        (m.audio.as_mut(), media::parse_audio(payload, &mut pcm))
                    {
                        a.play(&pcm);
                    }
                }
                Kind::Hello => {}
            }
        }
        reasm.expire(now, &mut out);
        let mut lost = false;
        for r in out.drain(..) {
            match r {
                Reassembled::Frame { meta, data, .. } => {
                    m.state.frames_received.fetch_add(1, Relaxed);
                    if let Some(d) = &m.decoder {
                        d.submit(Au {
                            data,
                            keyframe: meta.keyframe,
                            fovea: meta.fovea,
                            received: now,
                        });
                    }
                }
                Reassembled::Lost { .. } => {
                    m.state.frames_lost.fetch_add(1, Relaxed);
                    if let Some(d) = &m.decoder {
                        d.lost();
                    }
                    lost = true;
                }
            }
        }
        if reasm.recovered_total != recovered_seen {
            m.state
                .fec_recovered
                .fetch_add(reasm.recovered_total - recovered_seen, Relaxed);
            recovered_seen = reasm.recovered_total;
        }
        // Keyframes: at the start (if none came within 300 ms) and after a
        // loss, at most one request per 200 ms.
        if let Some(d) = &m.decoder {
            let due = last_idr.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(200));
            let need = d.needs_keyframe()
                && (lost || now.duration_since(m.started) >= Duration::from_millis(300));
            if need && due {
                last_idr = Some(now);
                m.state.idr_requests.fetch_add(1, Relaxed);
                let _ = m.tx.send(ClientMsg::RequestIdr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use framewall_proto::discovery::Announce;

    fn found(name: &str, ip: &str, key: u8) -> Found {
        Found {
            addr: SocketAddr::new(ip.parse().unwrap(), DEFAULT_PORT),
            announce: Announce {
                name: name.into(),
                port: DEFAULT_PORT,
                public_key: [key; 32],
                version: PROTOCOL_VERSION,
            },
        }
    }

    #[test]
    fn merge_orders_and_forgets() {
        let mut hosts = Hosts::default();
        for (key, used) in [(2u8, 100u64), (3, 200)] {
            hosts.pin(PinnedHost {
                name: format!("pc {key}"),
                address: format!("10.0.0.{key}"),
                port: DEFAULT_PORT,
                public_key: [key; 32],
                last_used: used,
            });
        }
        let t0 = Instant::now();
        let mut list = Vec::new();
        merge(
            &mut list,
            &[
                found("zeta", "10.0.0.9", 9),
                found("Alpha", "10.0.0.8", 8),
                found("old", "10.0.0.2", 2),
                found("desk", "10.0.0.3", 3),
            ],
            &hosts,
            t0,
        );
        // Paired first, latest used at the top; then the others by name.
        let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["desk", "old", "Alpha", "zeta"]);
        assert!(list[0].paired && !list[2].paired);
        // A host that moved keeps its place, at its new address.
        merge(
            &mut list,
            &[found("desk", "10.0.0.33", 3)],
            &hosts,
            t0 + Duration::from_secs(1),
        );
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].addr.ip().to_string(), "10.0.0.33");
        // Silent for a while: gone.
        merge(
            &mut list,
            &[],
            &hosts,
            t0 + Duration::from_secs(6) + Duration::from_millis(500),
        );
        let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["desk"]);
        merge(&mut list, &[], &hosts, t0 + Duration::from_secs(8));
        assert!(list.is_empty());
    }

    #[test]
    fn another_version_is_listed_but_not_compatible() {
        let mut f = found("new pc", "10.0.0.5", 5);
        f.announce.version = PROTOCOL_VERSION + 1;
        let mut list = Vec::new();
        merge(&mut list, &[f], &Hosts::default(), Instant::now());
        assert!(!list[0].compatible());
    }
}
