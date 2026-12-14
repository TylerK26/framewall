//! Finding framewall hosts on the LAN: the headset broadcasts a probe to
//! the default port over UDP; every host answers (from its media socket) with
//! its name, control port and public key.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const PROBE: &[u8] = b"FRAMEWALL?1";
const REPLY_MAGIC: &[u8] = b"FRAMEWALL!1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announce {
    pub name: String,
    /// The control (TCP) port; media uses the same number over UDP.
    pub port: u16,
    pub public_key: [u8; 32],
    pub version: u32,
}

impl Announce {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = REPLY_MAGIC.to_vec();
        v.extend(postcard::to_allocvec(self).unwrap_or_default());
        v
    }

    pub fn decode(b: &[u8]) -> Option<Announce> {
        postcard::from_bytes(b.strip_prefix(REPLY_MAGIC)?).ok()
    }
}

/// Whether a datagram is a discovery probe.
pub fn is_probe(b: &[u8]) -> bool {
    b == PROBE
}

/// A host found on the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub addr: SocketAddr,
    pub announce: Announce,
}

/// Broadcasts probes for `wait` and collects the answers (one per host key).
/// `extra` addresses are probed directly too (hosts on another subnet).
pub fn discover(port: u16, wait: Duration, extra: &[SocketAddr]) -> std::io::Result<Vec<Found>> {
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut found: Vec<Found> = Vec::new();
    let end = Instant::now() + wait;
    let mut next_probe = Instant::now();
    let mut buf = [0u8; 1500];
    while Instant::now() < end {
        if Instant::now() >= next_probe {
            let _ = sock.send_to(PROBE, ("255.255.255.255", port));
            for a in extra {
                let _ = sock.send_to(PROBE, a);
            }
            next_probe = Instant::now() + Duration::from_millis(300);
        }
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                if let Some(a) = Announce::decode(&buf[..n]) {
                    let addr = SocketAddr::new(from.ip(), a.port);
                    if !found.iter().any(|f| f.announce.public_key == a.public_key) {
                        found.push(Found { addr, announce: a });
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announce_round_trip() {
        let a = Announce { name: "pc wall".into(), port: 48389, public_key: [5; 32], version: 1 };
        assert_eq!(Announce::decode(&a.encode()), Some(a));
        assert!(Announce::decode(b"nope").is_none());
    }

    #[test]
    fn discover_on_loopback() {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = host.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, from) = host.recv_from(&mut buf).unwrap();
            assert!(is_probe(&buf[..n]));
            let a = Announce { name: "x wall".into(), port: 1234, public_key: [1; 32], version: 1 };
            host.send_to(&a.encode(), from).unwrap();
        });
        let found = discover(port, Duration::from_millis(400), &[([127, 0, 0, 1], port).into()]).unwrap();
        t.join().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].addr.port(), 1234);
    }
}
