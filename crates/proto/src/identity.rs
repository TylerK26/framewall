//! A long-term X25519 key pair: who a host or headset is. Peers pin each
//! other's public key when they pair.

use std::path::Path;

#[derive(Clone)]
pub struct Identity {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl Identity {
    pub fn generate() -> Identity {
        let kp = snow::Builder::new(crate::channel::NOISE_PARAMS.parse().unwrap())
            .generate_keypair()
            .expect("X25519 key generation");
        let mut id = Identity { private: [0; 32], public: [0; 32] };
        id.private.copy_from_slice(&kp.private);
        id.public.copy_from_slice(&kp.public);
        id
    }

    /// Reads the key from `path` (32 private-key bytes), or creates it there
    /// (readable by the owner only).
    pub fn load_or_create(path: &Path) -> std::io::Result<Identity> {
        if let Ok(bytes) = std::fs::read(path) {
            if bytes.len() == 32 {
                let mut private = [0u8; 32];
                private.copy_from_slice(&bytes);
                return Ok(Identity::from_private(private));
            }
        }
        let id = Identity::generate();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_private(path, &id.private)?;
        Ok(id)
    }

    pub fn from_private(private: [u8; 32]) -> Identity {
        let public = x25519_public(&private);
        Identity { private, public }
    }

    /// Short, human-checkable form of the public key: 4 groups of 4 hex digits.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public)
    }
}

/// Short form of a public key, e.g. "3fa2-91c0-7b1e-d004".
pub fn fingerprint(public: &[u8; 32]) -> String {
    let h = crate::blake2s_mac(b"framewall fingerprint", &[public]);
    format!(
        "{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    )
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// X25519 public key of a private one (RFC 7748).
fn x25519_public(private: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::x25519(*private, x25519_dalek::X25519_BASEPOINT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x25519_rfc7748_vector() {
        // RFC 7748 section 6.1: Alice's key pair.
        let private = from_hex32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").unwrap();
        let public = from_hex32("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a").unwrap();
        assert_eq!(x25519_public(&private), public);
    }

    #[test]
    fn generated_public_matches_derived() {
        let id = Identity::generate();
        assert_eq!(Identity::from_private(id.private).public, id.public);
    }
}
