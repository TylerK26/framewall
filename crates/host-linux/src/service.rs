//! The systemd user service that runs `framewall serve` at every login,
//! and the .desktop file that lets it use KWin's screencast interface.

use std::path::{Path, PathBuf};
use std::time::Duration;

use framewall_host_api::{config, user_error, Result};

use crate::util;

pub const SERVICE: &str = "framewall.service";
const T: Duration = Duration::from_secs(60);

fn unit_dir() -> PathBuf {
    util::env("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| config::home().join(".config")).join("systemd/user")
}

fn apps_dir() -> PathBuf {
    util::env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join(".local/share"))
        .join("applications")
}

/// Quotes a path for a systemd command line.
fn quote(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.into_owned()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// framewall.service. The desktop is detected each time the service starts
/// (it starts at every login), so one install covers every desktop you log
/// into; FRAMEWALL_BACKEND set when installing pins one instead.
pub fn unit_text(exe: &Path, backend_env: &str) -> String {
    let cmd = quote(exe);
    format!(
        "[Unit]
Description=framewall: monitor wall for the headset (virtual monitors on demand)
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Environment={backend_env}
ExecStart={cmd} serve
# Virtual monitors that outlive the process (vkms, Sway, Hyprland) go too.
ExecStopPost=-{cmd} down
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
"
    )
}

/// KWin offers zkde_screencast only to programs a .desktop file names.
pub fn kwin_desktop_text(exe: &Path) -> String {
    format!(
        "[Desktop Entry]
Type=Application
Name=framewall
Comment=Monitor wall for the headset (lets framewall use KWin's virtual monitors and screen capture)
Exec={}
NoDisplay=true
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1
",
        exe.display()
    )
}

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    let mut a = vec!["--user"];
    a.extend_from_slice(args);
    util::run("systemctl", &a, T)
}

pub fn install(exe: &Path) -> Result<()> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let backend_env = match util::env("FRAMEWALL_BACKEND") {
        Some(b) => format!("FRAMEWALL_BACKEND={b}"),
        None => format!("FRAMEWALL_DEFAULT_BACKEND={}", crate::detect_name()),
    };
    let dir = unit_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(SERVICE), unit_text(&exe, &backend_env))?;
    let apps = apps_dir();
    std::fs::create_dir_all(&apps)?;
    std::fs::write(apps.join("framewall-kwin.desktop"), kwin_desktop_text(&exe))?;
    systemctl(&["daemon-reload"])?;
    let o = systemctl(&["enable", SERVICE])?;
    if !o.status.success() {
        return Err(user_error(format!("systemctl --user enable {SERVICE} failed: {}", util::complaint(&o))));
    }
    restart()
}

pub fn uninstall() -> Result<()> {
    let _ = systemctl(&["disable", "--now", SERVICE]);
    let _ = std::fs::remove_file(unit_dir().join(SERVICE));
    let _ = std::fs::remove_file(apps_dir().join("framewall-kwin.desktop"));
    let _ = systemctl(&["daemon-reload"]);
    Ok(())
}

pub fn restart() -> Result<()> {
    let o = systemctl(&["restart", SERVICE])?;
    if !o.status.success() {
        return Err(user_error(format!(
            "systemctl --user restart {SERVICE} failed: {} (journalctl --user -u framewall)",
            util::complaint(&o)
        )));
    }
    Ok(())
}

/// "framewall.service: active (running) since ..., enabled", or why not.
pub fn status() -> String {
    let show = systemctl(&[
        "show",
        SERVICE,
        "--property=LoadState,ActiveState,SubState,UnitFileState,ActiveEnterTimestamp,MainPID",
    ]);
    let Ok(o) = show else { return format!("{SERVICE}: systemctl not available") };
    let text = util::stdout(&o);
    let get = |k: &str| {
        text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::trim).unwrap_or("").to_string()
    };
    if get("LoadState") == "not-found" || get("LoadState").is_empty() {
        return format!("{SERVICE}: not installed (run `framewall install`)");
    }
    let mut s = format!("{SERVICE}: {} ({})", get("ActiveState"), get("SubState"));
    let since = get("ActiveEnterTimestamp");
    if get("ActiveState") == "active" && !since.is_empty() {
        s += &format!(" since {since}");
    }
    let pid = get("MainPID");
    if !pid.is_empty() && pid != "0" {
        s += &format!(", pid {pid}");
    }
    let enabled = get("UnitFileState");
    if !enabled.is_empty() {
        s += &format!(", {enabled}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit() {
        let u = unit_text(Path::new("/home/a b/.local/bin/framewall"), "FRAMEWALL_DEFAULT_BACKEND=wlr");
        assert!(u.contains("ExecStart=\"/home/a b/.local/bin/framewall\" serve\n"));
        assert!(u.contains("Environment=FRAMEWALL_DEFAULT_BACKEND=wlr\n"));
        assert!(u.contains("PartOf=graphical-session.target"));
        let u = unit_text(Path::new("/usr/bin/framewall"), "FRAMEWALL_BACKEND=kwin");
        assert!(u.contains("ExecStart=/usr/bin/framewall serve\n"));
        let d = kwin_desktop_text(Path::new("/usr/bin/framewall"));
        assert!(d.contains("Exec=/usr/bin/framewall\n"));
        assert!(d.contains("X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1"));
    }
}
