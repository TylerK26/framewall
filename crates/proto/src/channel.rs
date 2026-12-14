//! The control connection: a byte stream (TCP) encrypted with Noise XX.
//!
//! Every message on the wire is a big-endian u16 length and that many bytes:
//! first the three handshake messages, then Noise transport messages, each
//! one postcard-encoded control message (see [`crate::msg`]).
//!
//! After the handshake both ends know each other's static public key
//! ([`Channel::peer_static`]); whether to trust it is up to them (pinned from
//! pairing, or pairing now: [`crate::pair`]). The handshake hash
//! ([`Channel::handshake_hash`]) binds pairing and the media keys
//! ([`crate::media::MediaKeys`]) to this connection.
//!
//! [`Channel::split`] gives a reader and a writer that can live on different
//! threads (each direction keeps its own nonce).

use std::io::{Read, Write};
use std::sync::Arc;

use serde::{de::DeserializeOwned, Serialize};

use crate::{proto_err, Identity, Result};

pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"framewall control 1";
const MAX_MSG: usize = 65535;
const TAG: usize = 16;
/// The largest control message (encoded) that fits one Noise message.
pub const MAX_PLAINTEXT: usize = MAX_MSG - TAG;

fn write_frame(w: &mut impl Write, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_MSG {
        return proto_err("control message too large");
    }
    let mut buf = Vec::with_capacity(2 + bytes.len());
    buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(bytes);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

fn read_frame(r: &mut impl Read, buf: &mut Vec<u8>) -> Result<()> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len)?;
    buf.resize(u16::from_be_bytes(len) as usize, 0);
    r.read_exact(buf)?;
    Ok(())
}

/// One end of an established control connection.
pub struct Channel<S> {
    stream: S,
    noise: Arc<snow::StatelessTransportState>,
    send_nonce: u64,
    recv_nonce: u64,
    peer_static: [u8; 32],
    hash: [u8; 32],
    buf: Vec<u8>,
}

impl<S: Read + Write> Channel<S> {
    /// The connecting side (the headset).
    pub fn connect(stream: S, id: &Identity) -> Result<Channel<S>> {
        let hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .local_private_key(&id.private)?
            .prologue(PROLOGUE)?
            .build_initiator()?;
        Self::handshake(stream, hs, true)
    }

    /// The listening side (the host).
    pub fn accept(stream: S, id: &Identity) -> Result<Channel<S>> {
        let hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .local_private_key(&id.private)?
            .prologue(PROLOGUE)?
            .build_responder()?;
        Self::handshake(stream, hs, false)
    }

    fn handshake(mut stream: S, mut hs: snow::HandshakeState, initiator: bool) -> Result<Channel<S>> {
        let mut out = vec![0u8; MAX_MSG];
        let mut inbuf = Vec::new();
        let mut payload = vec![0u8; MAX_MSG];
        // XX: -> e; <- e, ee, s, es; -> s, se
        let mut my_turn = initiator;
        while !hs.is_handshake_finished() {
            if my_turn {
                let n = hs.write_message(&[], &mut out)?;
                write_frame(&mut stream, &out[..n])?;
            } else {
                read_frame(&mut stream, &mut inbuf)?;
                hs.read_message(&inbuf, &mut payload)?;
            }
            my_turn = !my_turn;
        }
        let mut peer_static = [0u8; 32];
        match hs.get_remote_static() {
            Some(k) if k.len() == 32 => peer_static.copy_from_slice(k),
            _ => return proto_err("peer sent no static key"),
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(hs.get_handshake_hash());
        let noise = hs.into_stateless_transport_mode()?;
        Ok(Channel {
            stream,
            noise: Arc::new(noise),
            send_nonce: 0,
            recv_nonce: 0,
            peer_static,
            hash,
            buf: Vec::new(),
        })
    }

    pub fn peer_static(&self) -> &[u8; 32] {
        &self.peer_static
    }

    /// Unique to this connection, known to both ends: binds pairing and the
    /// media keys to it.
    pub fn handshake_hash(&self) -> &[u8; 32] {
        &self.hash
    }

    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    pub fn send<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        send_with(&mut self.stream, &self.noise, &mut self.send_nonce, msg)
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        recv_with(&mut self.stream, &self.noise, &mut self.recv_nonce, &mut self.buf)
    }

    /// A reader and a writer for two threads. `clone` duplicates the stream
    /// (e.g. `TcpStream::try_clone`).
    pub fn split(self, clone: impl FnOnce(&S) -> std::io::Result<S>) -> Result<(Reader<S>, Writer<S>)> {
        let other = clone(&self.stream)?;
        Ok((
            Reader { stream: self.stream, noise: self.noise.clone(), nonce: self.recv_nonce, buf: self.buf },
            Writer { stream: other, noise: self.noise, nonce: self.send_nonce },
        ))
    }
}

fn send_with<T: Serialize>(
    w: &mut impl Write,
    noise: &snow::StatelessTransportState,
    nonce: &mut u64,
    msg: &T,
) -> Result<()> {
    let plain = postcard::to_allocvec(msg)?;
    if plain.len() > MAX_PLAINTEXT {
        return proto_err(format!("control message of {} bytes is too large", plain.len()));
    }
    let mut out = vec![0u8; plain.len() + TAG];
    let n = noise.write_message(*nonce, &plain, &mut out)?;
    *nonce += 1;
    write_frame(w, &out[..n])
}

fn recv_with<T: DeserializeOwned>(
    r: &mut impl Read,
    noise: &snow::StatelessTransportState,
    nonce: &mut u64,
    buf: &mut Vec<u8>,
) -> Result<T> {
    read_frame(r, buf)?;
    let mut plain = vec![0u8; buf.len()];
    let n = noise.read_message(*nonce, buf, &mut plain)?;
    *nonce += 1;
    Ok(postcard::from_bytes(&plain[..n])?)
}

/// The receiving half of a split [`Channel`].
pub struct Reader<S> {
    stream: S,
    noise: Arc<snow::StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

impl<S: Read> Reader<S> {
    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        recv_with(&mut self.stream, &self.noise, &mut self.nonce, &mut self.buf)
    }
    pub fn get_ref(&self) -> &S {
        &self.stream
    }
}

/// The sending half of a split [`Channel`].
pub struct Writer<S> {
    stream: S,
    noise: Arc<snow::StatelessTransportState>,
    nonce: u64,
}

impl<S: Write> Writer<S> {
    pub fn send<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        send_with(&mut self.stream, &self.noise, &mut self.nonce, msg)
    }
    pub fn get_ref(&self) -> &S {
        &self.stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn handshake_and_messages() {
        let host_id = Identity::generate();
        let client_id = Identity::generate();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (hpub, cpub) = (host_id.public, client_id.public);
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut ch = Channel::accept(s, &host_id).unwrap();
            assert_eq!(ch.peer_static(), &cpub);
            let m: String = ch.recv().unwrap();
            ch.send(&format!("echo {m}")).unwrap();
            *ch.handshake_hash()
        });
        let s = TcpStream::connect(addr).unwrap();
        let ch = Channel::connect(s, &client_id).unwrap();
        assert_eq!(ch.peer_static(), &hpub);
        let hash = *ch.handshake_hash();
        let (mut r, mut w) = ch.split(|s| s.try_clone()).unwrap();
        w.send(&"hi".to_string()).unwrap();
        let reply: String = r.recv().unwrap();
        assert_eq!(reply, "echo hi");
        assert_eq!(t.join().unwrap(), hash);
    }
}
