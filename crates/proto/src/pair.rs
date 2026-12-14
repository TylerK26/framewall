//! Pairing: the headset shows a 4-digit PIN, you type it on the PC
//! (`framewall pair 1234`).
//!
//! Inside an established Noise channel (whose static keys aren't trusted yet)
//! both ends run SPAKE2 with the PIN; each then proves it derived the same
//! key with a MAC over the channel's handshake hash, which covers both
//! static keys. Someone in the middle would have to guess the PIN in one
//! try (the host takes one attempt per PIN entered), and an eavesdropper
//! learns nothing to test PINs against offline. On success the host pins
//! the headset's key and the headset pins the host's.
//!
//! ```text
//! headset: PairStart { spake }      (shows the PIN, waits)
//! host:    PairWaiting              (until a PIN is entered on the PC)
//! host:    PairSpake { spake }
//! headset: PairConfirm { mac_c }
//! host:    PairResult(Ok(mac_h))    or Err(reason)
//! ```

use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};

use crate::{blake2s_mac, ct_eq, proto_err, Result};

/// A fresh random PIN, "0000".."9999".
pub fn generate_pin() -> String {
    use rand::Rng;
    format!("{:04}", rand::thread_rng().gen_range(0..10000))
}

/// Accepts "1234", "12 34", "12-34".
pub fn normalize_pin(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    (digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit())).then_some(digits)
}

/// One side's half-done SPAKE2.
pub struct PairState {
    spake: Spake2<Ed25519Group>,
    hash: [u8; 32],
}

/// Start pairing with `pin` on the channel with this handshake hash.
/// Returns the state and the message to send.
pub fn start(pin: &str, handshake_hash: &[u8; 32]) -> (PairState, Vec<u8>) {
    let (spake, msg) =
        Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin.as_bytes()), &SpakeId::new(b"framewall pairing"));
    (PairState { spake, hash: *handshake_hash }, msg)
}

/// The shared key after both SPAKE2 messages.
pub struct PairKey {
    key: Vec<u8>,
    hash: [u8; 32],
}

impl PairState {
    pub fn finish(self, peer_msg: &[u8]) -> Result<PairKey> {
        match self.spake.finish(peer_msg) {
            Ok(key) => Ok(PairKey { key, hash: self.hash }),
            Err(e) => proto_err(format!("pairing: bad SPAKE2 message ({e:?})")),
        }
    }
}

impl PairKey {
    /// The headset's proof.
    pub fn client_mac(&self) -> [u8; 32] {
        blake2s_mac(&self.mac_key(), &[b"client", &self.hash])
    }
    /// The host's proof.
    pub fn host_mac(&self) -> [u8; 32] {
        blake2s_mac(&self.mac_key(), &[b"host", &self.hash])
    }
    pub fn check_client(&self, mac: &[u8; 32]) -> bool {
        ct_eq(mac, &self.client_mac())
    }
    pub fn check_host(&self, mac: &[u8; 32]) -> bool {
        ct_eq(mac, &self.host_mac())
    }
    fn mac_key(&self) -> [u8; 32] {
        blake2s_mac(b"framewall pairing key", &[&self.key])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_pin_pairs() {
        let h = [7u8; 32];
        let (a, ma) = start("1234", &h);
        let (b, mb) = start("1234", &h);
        let ka = a.finish(&mb).unwrap();
        let kb = b.finish(&ma).unwrap();
        assert!(kb.check_client(&ka.client_mac()));
        assert!(ka.check_host(&kb.host_mac()));
        assert!(!ka.check_host(&kb.client_mac()));
    }

    #[test]
    fn wrong_pin_fails() {
        let h = [7u8; 32];
        let (a, ma) = start("1234", &h);
        let (b, mb) = start("4321", &h);
        let ka = a.finish(&mb).unwrap();
        let kb = b.finish(&ma).unwrap();
        assert!(!kb.check_client(&ka.client_mac()));
    }

    #[test]
    fn other_channel_fails() {
        let (a, ma) = start("1234", &[1u8; 32]);
        let (b, mb) = start("1234", &[2u8; 32]);
        let ka = a.finish(&mb).unwrap();
        let kb = b.finish(&ma).unwrap();
        assert!(!kb.check_client(&ka.client_mac()));
    }

    #[test]
    fn pins() {
        assert_eq!(normalize_pin("12 34").as_deref(), Some("1234"));
        assert_eq!(normalize_pin("123"), None);
        assert_eq!(generate_pin().len(), 4);
    }
}
