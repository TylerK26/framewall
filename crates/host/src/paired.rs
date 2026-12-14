//! paired.toml: the headsets this PC trusts (their public keys).
//!
//! Read from the file each time, so `framewall forget` works whether the
//! service runs or not; written atomically.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use framewall_proto::identity::{fingerprint, from_hex32, to_hex};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Headset {
    pub name: String,
    /// The headset's public key, hex.
    pub key: String,
    /// When it was paired (UTC).
    #[serde(default)]
    pub paired: String,
}

impl Headset {
    pub fn public_key(&self) -> Option<[u8; 32]> {
        from_hex32(&self.key)
    }
    pub fn fingerprint(&self) -> String {
        self.public_key().map(|k| fingerprint(&k)).unwrap_or_else(|| "(bad key)".into())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    headset: Vec<Headset>,
}

pub struct Paired {
    path: PathBuf,
}

impl Paired {
    pub fn new(path: &Path) -> Paired {
        Paired { path: path.to_path_buf() }
    }

    pub fn list(&self) -> Vec<Headset> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => match toml::from_str::<File>(&t) {
                Ok(f) => f.headset,
                Err(e) => {
                    log::warn!("{}: {e}", self.path.display());
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        }
    }

    pub fn find(&self, key: &[u8; 32]) -> Option<Headset> {
        self.list().into_iter().find(|h| h.public_key().as_ref() == Some(key))
    }

    /// Adds (or renames) a headset.
    pub fn add(&self, name: &str, key: &[u8; 32]) -> Result<()> {
        let mut list = self.list();
        list.retain(|h| h.public_key().as_ref() != Some(key));
        list.push(Headset { name: name.to_string(), key: to_hex(key), paired: crate::logger::timestamp()[..16].to_string() });
        self.write(list)
    }

    /// Removes the headsets whose name or fingerprint is `what` ("all":
    /// every one); returns them.
    pub fn forget(&self, what: &str) -> Result<Vec<Headset>> {
        let list = self.list();
        let what_l = what.to_lowercase();
        let (gone, keep): (Vec<_>, Vec<_>) = list
            .into_iter()
            .partition(|h| what_l == "all" || h.name.to_lowercase() == what_l || h.fingerprint() == what_l);
        if !gone.is_empty() {
            self.write(keep)?;
        }
        Ok(gone)
    }

    fn write(&self, headset: Vec<Headset>) -> Result<()> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let text = format!(
            "# Headsets paired with this PC (`framewall paired`, `framewall forget NAME`).\n\n{}",
            toml::to_string(&File { headset })?
        );
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("writing {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_find_forget() {
        let dir = std::env::temp_dir().join(format!("framewall-paired-test-{}", std::process::id()));
        let p = Paired::new(&dir.join("paired.toml"));
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        p.add("Frame", &k1).unwrap();
        p.add("Other", &k2).unwrap();
        p.add("Frame renamed", &k1).unwrap();
        assert_eq!(p.list().len(), 2);
        assert_eq!(p.find(&k1).unwrap().name, "Frame renamed");
        let fp = fingerprint(&k2);
        assert_eq!(p.forget(&fp).unwrap().len(), 1);
        assert!(p.find(&k2).is_none());
        assert_eq!(p.forget("all").unwrap().len(), 1);
        assert!(p.list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
