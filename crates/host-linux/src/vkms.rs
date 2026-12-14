//! Virtual monitors from the kernel's vkms driver, for compositors that
//! can't make their own (niri, labwc, ...). A vkms connector looks like a
//! monitor plugged into a display-only device: every compositor drives it
//! like a real screen, renders it on its own GPU, and can capture it.
//!
//! Making them needs root, so a small system helper does it
//! (framewall-vkms-helper, socket-activated: it runs only when asked, and
//! can only plug and unplug framewall's vkms connectors). It creates one
//! vkms device once and then only plugs and unplugs its connectors:
//! removing a display device while the compositor uses it can crash the
//! compositor (niri 26.04 does), so the device stays until the next reboot.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use framewall_host_api::{user_error, Result};

use crate::util;

pub const SOCKET: &str = "/run/framewall-vkms.sock";
/// /sys/kernel/config/vkms/<INSTANCE>
pub const INSTANCE: &str = "framewall";
/// Connectors created up front; `plug N` connects the first N.
pub const MAX_CONNECTORS: u32 = 8;

/// Sends one command to the helper; returns its reply without "ok".
pub fn request(cmd: &str) -> Result<String> {
    request_at(Path::new(SOCKET), cmd, Duration::from_secs(15))
}

pub fn request_at(socket: &Path, cmd: &str, timeout: Duration) -> Result<String> {
    let mut s = UnixStream::connect(socket).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => user_error(
            "framewall's virtual monitor helper isn't installed (run scripts/linux/install.sh again and say yes to the vkms helper)",
        ),
        std::io::ErrorKind::PermissionDenied => user_error(format!(
            "no permission for {}: the vkms helper was installed for another user (run scripts/linux/install.sh again as this user)",
            socket.display()
        )),
        _ => user_error(format!("the vkms helper didn't answer ({e}); see journalctl -u 'framewall-vkms@*'")),
    })?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(format!("{cmd}\n").as_bytes())?;
    let mut reply = String::new();
    BufReader::new(&s)
        .read_line(&mut reply)
        .map_err(|e| user_error(format!("the vkms helper didn't answer ({e}); see journalctl -u 'framewall-vkms@*'")))?;
    let text = reply.trim();
    if text == "ok" {
        return Ok(String::new());
    }
    if let Some(rest) = text.strip_prefix("ok ") {
        return Ok(rest.to_string());
    }
    Err(user_error(format!("vkms helper: {}", if text.is_empty() { "no answer" } else { text })))
}

pub fn available() -> bool {
    Path::new(SOCKET).exists()
}

pub fn plug(count: u32) -> Result<()> {
    if !(1..=MAX_CONNECTORS).contains(&count) {
        return Err(user_error(format!("vkms: 1 to {MAX_CONNECTORS} virtual monitors, not {count}")));
    }
    request(&format!("plug {count}")).map(|_| ())
}

pub fn unplug() -> Result<()> {
    request("unplug").map(|_| ())
}

/// framewall's vkms card: vkms names its device after the configfs
/// instance (/sys/devices/faux/framewall).
fn card(drm: &Path) -> Option<PathBuf> {
    let mut cards: Vec<PathBuf> = std::fs::read_dir(drm)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n.starts_with("card") && !n.contains('-')
        })
        .collect();
    cards.sort();
    cards.into_iter().find(|c| {
        std::fs::canonicalize(c.join("device"))
            .map(|d| {
                d.file_name().map(|n| n == INSTANCE).unwrap_or(false)
                    && d.parent().and_then(|p| p.file_name()).map(|n| n == "faux").unwrap_or(false)
            })
            .unwrap_or(false)
    })
}

/// framewall's vkms connector names, as compositors name the outputs
/// (Virtual-1, Virtual-2, ... in plug order).
pub fn connectors(connected_only: bool) -> Vec<String> {
    connectors_in(Path::new("/sys/class/drm"), connected_only)
}

pub fn connectors_in(drm: &Path, connected_only: bool) -> Vec<String> {
    let Some(card) = card(drm) else { return Vec::new() };
    let card_name = card.file_name().unwrap().to_string_lossy().into_owned();
    let prefix = format!("{card_name}-");
    let mut names: Vec<String> = std::fs::read_dir(drm)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let name = n.strip_prefix(&prefix)?.to_string();
                    if connected_only {
                        let st = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
                        if st.trim() != "connected" {
                            return None;
                        }
                    }
                    Some(name)
                })
                .collect()
        })
        .unwrap_or_default();
    util::sort_natural(&mut names);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_framewall_connectors() {
        let tmp = std::env::temp_dir().join(format!("fw-vkms-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let drm = tmp.join("class/drm");
        let faux = tmp.join("devices/faux/framewall");
        let other = tmp.join("devices/pci/0000:00:02.0");
        for d in [&drm, &faux, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&other, drm.join("card0")).unwrap();
        std::fs::create_dir_all(drm.join("card0-eDP-1")).unwrap();
        // card1 -> faux/framewall: a directory whose "device" link points there
        std::fs::create_dir_all(drm.join("card1")).unwrap();
        std::os::unix::fs::symlink(&faux, drm.join("card1/device")).unwrap();
        std::os::unix::fs::symlink(&other, drm.join("card0/device")).ok();
        for (n, st) in [("Virtual-1", "connected"), ("Virtual-2", "disconnected"), ("Virtual-10", "connected")] {
            let c = drm.join(format!("card1-{n}"));
            std::fs::create_dir_all(&c).unwrap();
            std::fs::write(c.join("status"), format!("{st}\n")).unwrap();
        }
        assert_eq!(connectors_in(&drm, false), ["Virtual-1", "Virtual-2", "Virtual-10"]);
        assert_eq!(connectors_in(&drm, true), ["Virtual-1", "Virtual-10"]);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn helper_replies() {
        use std::os::unix::net::UnixListener;
        let path = std::env::temp_dir().join(format!("fw-vkms-sock-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let l = UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            for reply in ["ok connected=2\n", "error: nope\n"] {
                let (s, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                assert!(line.ends_with('\n'));
                (&s).write_all(reply.as_bytes()).unwrap();
            }
        });
        assert_eq!(request_at(&path, "status", Duration::from_secs(5)).unwrap(), "connected=2");
        assert!(request_at(&path, "plug 2", Duration::from_secs(5)).unwrap_err().to_string().contains("nope"));
        t.join().unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(request_at(&path, "status", Duration::from_secs(1)).is_err());
    }
}
