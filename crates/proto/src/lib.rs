//! framewall's wire protocol, shared by the PC host (`framewall`) and the
//! headset app (`framewall-vr`).
//!
//! - [`channel`]: the control connection, TCP encrypted with Noise
//!   (`Noise_XX_25519_ChaChaPoly_BLAKE2s`); both ends have a long-term
//!   [`Identity`] and pin each other's public key once paired.
//! - [`pair`]: pairing with a 4-digit PIN shown in the headset (SPAKE2,
//!   bound to the Noise handshake so nobody in between can take part).
//! - [`msg`]: the control messages (postcard-encoded).
//! - [`media`]: UDP media packets (video shards with Reed-Solomon FEC,
//!   audio), encrypted with ChaCha20-Poly1305 under keys derived from the
//!   control handshake.
//! - [`wall`]: presets, the wall's layout (where each monitor sits in the
//!   stream), and [`fovea`]: the foveated-streaming warp both ends share.
//! - [`discovery`]: finding hosts on the LAN (UDP broadcast).
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

pub mod channel;
pub mod discovery;
pub mod fovea;
pub mod identity;
pub mod input;
pub mod media;
pub mod msg;
pub mod pair;
pub mod wall;

pub use identity::Identity;

/// Protocol version: both ends must speak the same one.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default port: TCP for the control connection, UDP for media and
/// discovery (the same number for both).
pub const DEFAULT_PORT: u16 = 48389;

/// Errors from the protocol layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("noise: {0}")]
    Noise(#[from] snow::Error),
    #[error("message encoding: {0}")]
    Encoding(#[from] postcard::Error),
    #[error("{0}")]
    Protocol(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn proto_err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Protocol(msg.into()))
}

/// Keyed BLAKE2s-256: the protocol's KDF and MAC.
pub fn blake2s_mac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    use blake2::digest::{Mac, Update};
    let mut m = <blake2::Blake2sMac256 as blake2::digest::KeyInit>::new_from_slice(key)
        .expect("BLAKE2s key of at most 32 bytes");
    for p in parts {
        Update::update(&mut m, p);
    }
    m.finalize().into_bytes().into()
}

/// Constant-time comparison of two MACs.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
