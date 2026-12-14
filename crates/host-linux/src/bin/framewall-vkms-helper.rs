//! framewall's virtual monitor helper (runs as root; systemd starts it per
//! connection on /run/framewall-vkms.sock, which only the user it was
//! installed for can open).
//!
//! It reads ONE command and answers one line:
//!   plug N    connect framewall's first N vkms connectors (1-8), disconnect
//!             the rest; creates the vkms device first if there is none
//!   unplug    disconnect them all
//!   status    "ok absent" or "ok connected=N"
//!
//! It never removes the vkms device: compositors can crash when a display
//! device disappears under them (niri 26.04 does). The device goes away at
//! the next reboot, or with `framewall-vkms-helper --remove-device` (root,
//! logged out).
//!
//! Only the standard library: this runs as root, so it stays small.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX: u32 = 8;
const CONNECTED: &str = "1";
const DISCONNECTED: &str = "2";

type Res<T> = Result<T, String>;

struct Helper {
    /// /sys/kernel/config/vkms
    configfs: PathBuf,
    /// Load the module when configfs/vkms is missing.
    modprobe: bool,
    /// Tests: a plain directory stands in for configfs; make the attribute
    /// files configfs would.
    fake: bool,
}

fn io<T>(what: &Path, r: std::io::Result<T>) -> Res<T> {
    r.map_err(|e| format!("{}: {e}", what.display()))
}

impl Helper {
    fn instance(&self) -> PathBuf {
        self.configfs.join("framewall")
    }

    fn read(&self, p: &Path) -> Res<String> {
        io(p, std::fs::read_to_string(p)).map(|s| s.trim().to_string())
    }

    fn write(&self, p: &Path, v: &str) -> Res<()> {
        io(p, std::fs::write(p, v))
    }

    fn mkdir(&self, p: &Path) -> Res<()> {
        if !p.is_dir() {
            io(p, std::fs::create_dir_all(p))?;
            if self.fake {
                let parent = p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()).unwrap_or("");
                let attrs: &[&str] = match parent {
                    "connectors" => &["status", "type"],
                    "planes" => &["type"],
                    "vkms" => &["enabled"],
                    _ => &[],
                };
                for a in attrs {
                    io(p, std::fs::write(p.join(a), "0\n"))?;
                }
                for sub in ["possible_crtcs", "possible_encoders"] {
                    let _ = std::fs::create_dir_all(p.join(sub));
                }
            }
        }
        Ok(())
    }

    fn ensure_module(&self) -> Res<()> {
        if !self.configfs.is_dir() && self.modprobe {
            // create_default_dev=0: no extra monitor of vkms's own
            let st = Command::new("/usr/bin/modprobe")
                .args(["vkms", "create_default_dev=0"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("modprobe: {e}"))?;
            if !st.success() {
                return Err(format!("modprobe vkms failed ({st})"));
            }
        }
        if !self.configfs.is_dir() {
            return Err("this kernel's vkms has no configfs support (a newer kernel is needed)".into());
        }
        Ok(())
    }

    /// MAX connectors, each with its own CRTC, primary plane and encoder,
    /// all disconnected; then enable the device.
    fn ensure_device(&self) -> Res<()> {
        let inst = self.instance();
        if inst.is_dir() && self.read(&inst.join("enabled"))? == "1" {
            return Ok(());
        }
        self.ensure_module()?;
        self.mkdir(&inst)?;
        for i in 0..MAX {
            let plane = inst.join("planes").join(format!("plane{i}"));
            let crtc = inst.join("crtcs").join(format!("crtc{i}"));
            let enc = inst.join("encoders").join(format!("encoder{i}"));
            let conn = inst.join("connectors").join(format!("connector{i}"));
            for d in [&plane, &crtc, &enc, &conn] {
                self.mkdir(d)?;
            }
            self.write(&plane.join("type"), "1")?; // primary
            for (dir, target) in
                [(plane.join("possible_crtcs"), &crtc), (enc.join("possible_crtcs"), &crtc), (conn.join("possible_encoders"), &enc)]
            {
                io(&dir, std::fs::create_dir_all(&dir))?; // configfs makes it; a no-op there
                let link = dir.join(target.file_name().unwrap());
                if std::fs::symlink_metadata(&link).is_err() {
                    io(&link, std::os::unix::fs::symlink(target, &link))?;
                }
            }
            if !conn.join("status").exists() {
                return Err("this kernel's vkms can't plug connectors on the fly (a newer kernel is needed)".into());
            }
            self.write(&conn.join("status"), DISCONNECTED)?;
        }
        self.write(&inst.join("enabled"), "1")
    }

    fn status_path(&self, i: u32) -> PathBuf {
        self.instance().join("connectors").join(format!("connector{i}")).join("status")
    }

    fn set_connected(&self, n: u32) -> Res<()> {
        for i in 0..MAX {
            let p = self.status_path(i);
            let want = if i < n { CONNECTED } else { DISCONNECTED };
            if self.read(&p)? != want {
                self.write(&p, want)?;
            }
        }
        Ok(())
    }

    fn connected(&self) -> Res<u32> {
        let mut n = 0;
        for i in 0..MAX {
            if self.read(&self.status_path(i))? == CONNECTED {
                n += 1;
            }
        }
        Ok(n)
    }

    fn handle(&self, line: &str) -> Res<String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["plug", n] => match n.parse::<u32>() {
                Ok(num) if (1..=MAX).contains(&num) && n.bytes().all(|b| b.is_ascii_digit()) => {
                    self.ensure_device()?;
                    self.set_connected(num)?;
                    Ok("ok".into())
                }
                _ => Ok("error: unknown command (plug N, unplug, status)".into()),
            },
            ["unplug"] => {
                if self.instance().is_dir() {
                    self.set_connected(0)?;
                }
                Ok("ok".into())
            }
            ["status"] => {
                let inst = self.instance();
                if !inst.is_dir() || self.read(&inst.join("enabled")).unwrap_or_default() != "1" {
                    return Ok("ok absent".into());
                }
                Ok(format!("ok connected={}", self.connected()?))
            }
            _ => Ok("error: unknown command (plug N, unplug, status)".into()),
        }
    }

    /// Only for uninstalling, as root, with no graphical session using it.
    fn remove_device(&self) -> Res<()> {
        let inst = self.instance();
        if !inst.is_dir() {
            return Ok(());
        }
        if self.read(&inst.join("enabled"))? == "1" {
            self.set_connected(0)?;
            self.write(&inst.join("enabled"), "0")?;
        }
        let list = |d: &Path| -> Res<Vec<PathBuf>> {
            Ok(io(d, std::fs::read_dir(d))?.flatten().map(|e| e.path()).collect())
        };
        for (kind, links) in [("planes", "possible_crtcs"), ("encoders", "possible_crtcs"), ("connectors", "possible_encoders")] {
            for item in list(&inst.join(kind))? {
                for link in list(&item.join(links))? {
                    io(&link, std::fs::remove_file(&link))?;
                }
            }
        }
        for kind in ["planes", "crtcs", "encoders", "connectors"] {
            for item in list(&inst.join(kind))? {
                io(&item, std::fs::remove_dir(&item))?;
            }
        }
        io(&inst, std::fs::remove_dir(&inst))
    }
}

fn main() {
    let helper = Helper { configfs: PathBuf::from("/sys/kernel/config/vkms"), modprobe: true, fake: false };
    if std::env::args().nth(1).as_deref() == Some("--remove-device") {
        if let Err(e) = helper.remove_device() {
            eprintln!("framewall-vkms-helper: {e}");
            std::process::exit(1);
        }
        return;
    }
    let mut line = String::new();
    let _ = std::io::stdin().lock().take(256).read_line(&mut line);
    let reply = helper.handle(&line).unwrap_or_else(|e| {
        // report, don't leave the client waiting
        eprintln!("framewall-vkms-helper: {:?}: {e}", line.trim());
        format!("error: {e}")
    });
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{reply}");
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plug_unplug_status() {
        let root = std::env::temp_dir().join(format!("fw-vkms-helper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let configfs = root.join("vkms");
        let h = Helper { configfs: configfs.clone(), modprobe: false, fake: true };
        // no vkms configfs: an error reply, not a hang
        assert!(h.handle("plug 2\n").unwrap_err().contains("configfs"));
        std::fs::create_dir_all(&configfs).unwrap();
        assert_eq!(h.handle("status\n").unwrap(), "ok absent");
        assert_eq!(h.handle("unplug\n").unwrap(), "ok");
        assert_eq!(h.handle("plug 2\n").unwrap(), "ok");
        assert_eq!(h.handle("status").unwrap(), "ok connected=2");
        let inst = configfs.join("framewall");
        assert_eq!(std::fs::read_to_string(inst.join("enabled")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(inst.join("planes/plane3/type")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(inst.join("connectors/connector1/status")).unwrap(), CONNECTED);
        assert_eq!(std::fs::read_to_string(inst.join("connectors/connector2/status")).unwrap(), DISCONNECTED);
        assert_eq!(
            std::fs::read_link(inst.join("connectors/connector5/possible_encoders/encoder5")).unwrap(),
            inst.join("encoders/encoder5")
        );
        assert_eq!(h.handle("plug 8").unwrap(), "ok");
        assert_eq!(h.handle("status").unwrap(), "ok connected=8");
        assert_eq!(h.handle("unplug").unwrap(), "ok");
        assert_eq!(h.handle("status").unwrap(), "ok connected=0");
        for bad in ["plug 0", "plug 9", "plug x", "plug", "plug 1 2", "rm -rf /", "", "plug +1"] {
            assert!(h.handle(bad).unwrap().starts_with("error: unknown command"), "{bad}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
