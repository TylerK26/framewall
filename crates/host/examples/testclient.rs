//! A headset stand-in for testing the host on a PC: pairs (prints the PIN
//! to give `framewall pair`), starts a stream, receives and checks it.
//!
//!   cargo run -p framewall --example testclient -- --host 127.0.0.1:48389 --seconds 10
//!
//! Options: --host ADDR:PORT (default: discover), --port P (discovery),
//! --state DIR (identity and pinned host; default a temp dir), --seconds N,
//! --preset "2 1920x1080 60", --foveated, --loss PCT (drop received media
//! packets at random), --out FILE (write the video's access units),
//! --no-audio, --verify-fake (check the fake encoder's frames byte for byte),
//! --keep-wall, --no-input (send no mouse or gamepad events: a real desktop).

use std::io::Write;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use framewall_proto::channel::Channel;
use framewall_proto::fovea::FoveaParams;
use framewall_proto::identity::{fingerprint, from_hex32, to_hex};
use framewall_proto::input::{GamepadState, InputEvent};
use framewall_proto::media::{parse_audio, Direction, Kind, MediaKeys, Opener, Reassembled, Sealer, VideoReassembler};
use framewall_proto::msg::{ClientMsg, ClientStats, Hello, HostMsg, StartRequest};
use framewall_proto::{pair, Identity, DEFAULT_PORT, PROTOCOL_VERSION};

struct Opts {
    host: Option<SocketAddr>,
    port: u16,
    state: PathBuf,
    seconds: f64,
    preset: Option<String>,
    foveated: bool,
    loss: f64,
    out: Option<PathBuf>,
    audio: bool,
    verify_fake: bool,
    keep_wall: bool,
    input: bool,
}

fn opts() -> Result<Opts> {
    let mut o = Opts {
        host: None,
        port: DEFAULT_PORT,
        state: std::env::temp_dir().join("framewall-testclient"),
        seconds: 5.0,
        preset: None,
        foveated: false,
        loss: 0.0,
        out: None,
        audio: true,
        verify_fake: false,
        keep_wall: false,
        input: true,
    };
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        let mut v = || a.next().with_context(|| format!("{k} needs a value"));
        match k.as_str() {
            "--host" => o.host = Some(v()?.parse()?),
            "--port" => o.port = v()?.parse()?,
            "--state" => o.state = v()?.into(),
            "--seconds" => o.seconds = v()?.parse()?,
            "--preset" => o.preset = Some(v()?),
            "--foveated" => o.foveated = true,
            "--loss" => o.loss = v()?.parse::<f64>()? / 100.0,
            "--out" => o.out = Some(v()?.into()),
            "--no-audio" => o.audio = false,
            "--verify-fake" => o.verify_fake = true,
            "--keep-wall" => o.keep_wall = true,
            "--no-input" => o.input = false,
            _ => bail!("unknown option {k}"),
        }
    }
    Ok(o)
}

fn main() -> Result<()> {
    let o = opts()?;
    std::fs::create_dir_all(&o.state)?;
    let id = Identity::load_or_create(&o.state.join("identity.key"))?;
    let addr = match o.host {
        Some(a) => a,
        None => {
            let found = framewall_proto::discovery::discover(o.port, Duration::from_secs(1), &[])?;
            let f = found.first().context("no framewall host found on the network")?;
            println!("found \"{}\" at {} (key {})", f.announce.name, f.addr, fingerprint(&f.announce.public_key));
            f.addr
        }
    };
    let pinned_file = o.state.join("host.key");
    let pinned = std::fs::read_to_string(&pinned_file).ok().and_then(|s| from_hex32(&s));

    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    tcp.set_nodelay(true)?;
    let mut ch = Channel::connect(tcp, &id)?;
    let host_key = *ch.peer_static();
    let trusts = pinned == Some(host_key);
    ch.send(&ClientMsg::Hello(Hello { version: PROTOCOL_VERSION, name: "testclient".into(), trusts_host: trusts }))?;
    let HostMsg::Welcome(w) = ch.recv()? else { bail!("expected Welcome") };
    println!("host \"{}\": paired {}, presets {:?}, running {:?}", w.host_name, w.paired, w.presets.iter().map(|p| p.to_string()).collect::<Vec<_>>(), w.running);

    if !w.paired || !trusts {
        let pin = pair::generate_pin();
        let hash = *ch.handshake_hash();
        let (state, msg) = pair::start(&pin, &hash);
        println!("PIN {pin}");
        std::io::stdout().flush()?;
        ch.send(&ClientMsg::PairStart { spake: msg })?;
        let key = loop {
            match ch.recv::<HostMsg>()? {
                HostMsg::PairWaiting => println!("waiting for `framewall pair {pin}` on the PC"),
                HostMsg::PairSpake { spake } => break state.finish(&spake)?,
                HostMsg::PairResult(Err(e)) => bail!("pairing: {e}"),
                other => bail!("unexpected {other:?} while pairing"),
            }
        };
        ch.send(&ClientMsg::PairConfirm { mac: key.client_mac() })?;
        match ch.recv::<HostMsg>()? {
            HostMsg::PairResult(Ok(mac)) if key.check_host(&mac) => {
                std::fs::write(&pinned_file, to_hex(&host_key))?;
                println!("paired; host key {} pinned", fingerprint(&host_key));
            }
            HostMsg::PairResult(Ok(_)) => bail!("the host's pairing proof is wrong: someone in the middle?"),
            HostMsg::PairResult(Err(e)) => bail!("pairing failed: {e}"),
            other => bail!("unexpected {other:?}"),
        }
    }

    let media = UdpSocket::bind(("0.0.0.0", 0))?;
    media.set_read_timeout(Some(Duration::from_millis(20)))?;
    let media_port = media.local_addr()?.port();
    let keys = MediaKeys::derive(ch.handshake_hash());
    ch.send(&ClientMsg::Start(StartRequest {
        preset: o.preset.as_deref().map(|p| p.parse()).transpose().map_err(anyhow::Error::msg)?,
        display_hz: 90.0,
        foveation: o.foveated.then(FoveaParams::default),
        bitrate_kbps: None,
        audio: o.audio,
        max_datagram: 1400,
        media_port,
    }))?;
    let started = match ch.recv::<HostMsg>()? {
        HostMsg::Started(s) => s,
        HostMsg::Stopped { reason } => bail!("the host refused: {reason}"),
        other => bail!("unexpected {other:?}"),
    };
    println!(
        "started: preset {}, wall {}x{} ({}), video {}x{} @ {} {} kbit/s, {}, audio {:?}",
        started.preset,
        started.wall.width,
        started.wall.height,
        started.wall.panels.iter().map(|p| format!("{} {:?}", p.name, p.rect)).collect::<Vec<_>>().join(", "),
        started.video.width,
        started.video.height,
        started.video.fps,
        started.video.bitrate_kbps,
        started.video.encoder,
        started.audio
    );
    let media_dest = SocketAddr::new(addr.ip(), started.media_port);
    let (mut reader, writer) = ch.split(|s| s.try_clone())?;
    let writer = Arc::new(Mutex::new(writer));

    // Control replies.
    let rtt_us = Arc::new(AtomicU64::new(0));
    let rumbles = Arc::new(AtomicU64::new(0));
    let stopped = Arc::new(AtomicBool::new(false));
    let epoch = Instant::now();
    {
        let (rtt_us, rumbles, stopped) = (rtt_us.clone(), rumbles.clone(), stopped.clone());
        std::thread::spawn(move || loop {
            match reader.recv::<HostMsg>() {
                Ok(HostMsg::Pong { t_us }) => rtt_us.store(epoch.elapsed().as_micros() as u64 - t_us, Ordering::Relaxed),
                Ok(HostMsg::Rumble { .. }) => {
                    rumbles.fetch_add(1, Ordering::Relaxed);
                }
                Ok(HostMsg::Stopped { reason }) => {
                    println!("host stopped the stream: {reason}");
                    stopped.store(true, Ordering::Relaxed);
                    return;
                }
                Ok(other) => println!("host: {other:?}"),
                Err(_) => {
                    stopped.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
    }

    let mut sealer = Sealer::new(&keys.client_to_host, Direction::ClientToHost);
    let mut opener = Opener::new(&keys.host_to_client, Direction::HostToClient);
    let mut ra = VideoReassembler::new(Duration::from_millis(100));
    let mut out_file = match &o.out {
        Some(p) => Some(std::fs::File::create(p)?),
        None => None,
    };
    let mut buf = vec![0u8; 2048];
    let mut done = Vec::new();
    let mut pcm = Vec::new();
    let (mut frames, mut lost, mut bad, mut keyframes, mut bytes, mut audio_packets, mut dropped_sim) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut waiting_key = true;
    let mut last_hello = Instant::now() - Duration::from_secs(2);
    let mut last_ping = Instant::now();
    let mut last_idr_req = Instant::now() - Duration::from_secs(1);
    let mut last_stats = Instant::now();
    let mut first_frame: Option<Instant> = None;
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut input_n = 0i32;
    let t0 = Instant::now();
    while t0.elapsed().as_secs_f64() < o.seconds && !stopped.load(Ordering::Relaxed) {
        if last_hello.elapsed() >= Duration::from_secs(1) {
            media.send_to(&sealer.seal(Kind::Hello, &[]), media_dest)?;
            last_hello = Instant::now();
        }
        if last_ping.elapsed() >= Duration::from_secs(1) {
            let mut w = writer.lock().unwrap();
            w.send(&ClientMsg::Ping { t_us: epoch.elapsed().as_micros() as u64 })?;
            // Some input: the fake host echoes the gamepad's triggers as rumble.
            input_n += 1;
            if o.input {
                w.send(&ClientMsg::Input(InputEvent::MouseMove { x: 100 * input_n, y: 50 }))?;
                w.send(&ClientMsg::Input(InputEvent::Gamepad(Some(GamepadState { lt: 200, ..Default::default() }))))?;
            }
            if o.foveated {
                w.send(&ClientMsg::Fovea { cx: 160 * input_n, cy: 400 })?;
            }
            last_ping = Instant::now();
        }
        if last_stats.elapsed() >= Duration::from_secs(5) {
            writer.lock().unwrap().send(&ClientMsg::Stats(ClientStats {
                frames_received: frames,
                frames_lost: lost,
                frames_decoded: frames,
                frames_shown: frames,
                fec_recovered: ra.recovered_total,
            }))?;
            last_stats = Instant::now();
        }
        let n = match media.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => {
                ra.expire(Instant::now(), &mut done);
                0
            }
        };
        if n > 0 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            if (rng % 10_000) as f64 / 10_000.0 < o.loss {
                dropped_sim += 1;
            } else if let Some((kind, payload)) = opener.open(&mut buf[..n]) {
                match kind {
                    Kind::Video => ra.push(payload, Instant::now(), &mut done),
                    Kind::Audio => {
                        if parse_audio(payload, &mut pcm).is_some() {
                            audio_packets += 1;
                        }
                    }
                    Kind::Hello => {}
                }
            }
        }
        for r in done.drain(..) {
            match r {
                Reassembled::Frame { meta, data, .. } => {
                    first_frame.get_or_insert_with(Instant::now);
                    if meta.keyframe {
                        keyframes += 1;
                        waiting_key = false;
                    }
                    if waiting_key {
                        continue;
                    }
                    frames += 1;
                    bytes += data.len() as u64;
                    if o.verify_fake && framewall::platform::fake::check_frame(&data).is_none() {
                        bad += 1;
                    }
                    if let Some(f) = &mut out_file {
                        f.write_all(&data)?;
                    }
                }
                Reassembled::Lost { .. } => {
                    lost += 1;
                    waiting_key = true;
                    if last_idr_req.elapsed() > Duration::from_millis(200) {
                        writer.lock().unwrap().send(&ClientMsg::RequestIdr)?;
                        last_idr_req = Instant::now();
                    }
                }
            }
        }
        // Started: if no keyframe came soon, ask for one.
        if waiting_key && last_idr_req.elapsed() > Duration::from_millis(300) && t0.elapsed() > Duration::from_millis(300) {
            writer.lock().unwrap().send(&ClientMsg::RequestIdr)?;
            last_idr_req = Instant::now();
        }
    }
    let secs = first_frame.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0).max(0.001);
    let _ = writer.lock().unwrap().send(&ClientMsg::Stop { keep_wall: o.keep_wall });
    println!(
        "{frames} frames ({:.1} fps, {:.1} Mbit/s), {keyframes} keyframes, {lost} lost, {} rebuilt with FEC, {bad} corrupt, \
         {audio_packets} audio packets, {dropped_sim} packets dropped on purpose, rtt {:.1} ms, {} rumble messages",
        frames as f64 / secs,
        bytes as f64 * 8.0 / secs / 1e6,
        ra.recovered_total,
        rtt_us.load(Ordering::Relaxed) as f64 / 1000.0,
        rumbles.load(Ordering::Relaxed)
    );
    std::thread::sleep(Duration::from_millis(200));
    if frames == 0 || bad > 0 {
        bail!("stream check failed");
    }
    Ok(())
}
