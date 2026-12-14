//! The hosts this headset paired with: ~/.config/framewall-vr/hosts.toml.
//! A host is trusted when its public key is pinned here (from pairing).

use std::path::Path;

use framewall_proto::identity::{from_hex32, to_hex};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedHost {
    pub name: String,
    pub address: String,
    pub port: u16,
    pub public_key: [u8; 32],
    /// Unix time it was last used, to prefer the latest.
    pub last_used: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    host: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    address: String,
    port: u16,
    public_key: String,
    #[serde(default)]
    last_used: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hosts {
    pub hosts: Vec<PinnedHost>,
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Hosts {
    pub fn load(path: &Path) -> Hosts {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Hosts::default();
        };
        let file: File = match toml::from_str(&text) {
            Ok(f) => f,
            Err(e) => {
                crate::fwlog!("hosts: {}: {e}", path.display());
                return Hosts::default();
            }
        };
        let hosts = file
            .host
            .into_iter()
            .filter_map(|e| {
                Some(PinnedHost {
                    public_key: from_hex32(&e.public_key)?,
                    name: e.name,
                    address: e.address,
                    port: e.port,
                    last_used: e.last_used,
                })
            })
            .collect();
        Hosts { hosts }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let file = File {
            host: self
                .hosts
                .iter()
                .map(|h| Entry {
                    name: h.name.clone(),
                    address: h.address.clone(),
                    port: h.port,
                    public_key: to_hex(&h.public_key),
                    last_used: h.last_used,
                })
                .collect(),
        };
        let text = format!(
            "# Hosts this headset is paired with (framewall-vr --forget removes them).\n\n{}",
            toml::to_string(&file).map_err(std::io::Error::other)?
        );
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::settings::write_atomic(path, &text)
    }

    pub fn find_key(&self, key: &[u8; 32]) -> Option<&PinnedHost> {
        self.hosts.iter().find(|h| &h.public_key == key)
    }

    /// The most recently used host first.
    pub fn by_recent(&self) -> Vec<&PinnedHost> {
        let mut v: Vec<&PinnedHost> = self.hosts.iter().collect();
        v.sort_by_key(|h| std::cmp::Reverse(h.last_used));
        v
    }

    /// Pins (or refreshes) a host. Another key at the same address is
    /// replaced: that's the same PC with a new key, paired again.
    pub fn pin(&mut self, host: PinnedHost) {
        self.hosts.retain(|h| {
            h.public_key != host.public_key && !(h.address == host.address && h.port == host.port)
        });
        self.hosts.push(host);
    }

    /// Forgets the hosts whose name or address matches `which` (all of them
    /// with None). Returns how many.
    pub fn forget(&mut self, which: Option<&str>) -> usize {
        let before = self.hosts.len();
        match which {
            None => self.hosts.clear(),
            Some(w) => {
                let w = w.to_lowercase();
                self.hosts.retain(|h| {
                    h.name.to_lowercase() != w
                        && h.address.to_lowercase() != w
                        && format!("{}:{}", h.address, h.port) != w
                })
            }
        }
        before - self.hosts.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, addr: &str, key: u8, t: u64) -> PinnedHost {
        PinnedHost {
            name: name.into(),
            address: addr.into(),
            port: 48389,
            public_key: [key; 32],
            last_used: t,
        }
    }

    #[test]
    fn pin_save_load_forget() {
        let path =
            std::env::temp_dir().join(format!("framewall-vr-hosts-{}.toml", std::process::id()));
        let mut h = Hosts::default();
        h.pin(host("a wall", "10.0.0.2", 1, 5));
        h.pin(host("b wall", "10.0.0.3", 2, 9));
        h.pin(host("a wall", "10.0.0.2", 3, 10)); // re-paired: new key, same address
        assert_eq!(h.hosts.len(), 2);
        assert!(h.find_key(&[1; 32]).is_none());
        assert_eq!(h.by_recent()[0].public_key, [3; 32]);
        h.save(&path).unwrap();
        let back = Hosts::load(&path);
        assert_eq!(back, h);
        let mut back = back;
        assert_eq!(back.forget(Some("B WALL")), 1);
        assert_eq!(back.forget(None), 1);
        let _ = std::fs::remove_file(&path);
    }
}
