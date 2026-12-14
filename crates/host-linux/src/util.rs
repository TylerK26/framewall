//! Small helpers every Linux desktop uses.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use framewall_host_api::{config, user_error, Result, Screen};

/// Runs a program and waits for it (up to `timeout`), capturing its output.
pub fn run(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    run_env(program, args, &[], timeout)
}

pub fn run_env(program: &str, args: &[&str], env: &[(&str, &str)], timeout: Duration) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            user_error(format!("{program} not found"))
        } else {
            user_error(format!("can't run {program}: {e}"))
        }
    })?;
    wait_timeout(child, program, timeout)
}

fn wait_timeout(mut child: std::process::Child, program: &str, timeout: Duration) -> Result<Output> {
    // Read the pipes on threads so a chatty program can't block on a full pipe.
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_end(o, &mut v);
        }
        v
    });
    let t_err = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = std::io::Read::read_to_end(e, &mut v);
        }
        v
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{program} didn't finish within {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Output { status, stdout: t_out.join().unwrap_or_default(), stderr: t_err.join().unwrap_or_default() })
}

/// stdout as text.
pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// What a failed program said (stderr, else stdout, else its exit status).
pub fn complaint(o: &Output) -> String {
    let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
    if !e.is_empty() {
        return e;
    }
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if !s.is_empty() {
        return s;
    }
    o.status.to_string()
}

/// Whether a program is on $PATH.
pub fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(program)).find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// $XDG_RUNTIME_DIR.
pub fn runtime_dir() -> PathBuf {
    config::runtime_dir()
}

pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Natural order: "Virtual-2" before "Virtual-10".
pub fn natural_key(name: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let mut digits = String::new();
    let mut text = String::new();
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !text.is_empty() {
                out.push((u64::MAX, std::mem::take(&mut text)));
            }
            digits.push(c);
        } else {
            if !digits.is_empty() {
                out.push((digits.parse().unwrap_or(u64::MAX - 1), String::new()));
                digits.clear();
            }
            text.push(c);
        }
    }
    if !text.is_empty() {
        out.push((u64::MAX, text));
    }
    if !digits.is_empty() {
        out.push((digits.parse().unwrap_or(u64::MAX - 1), String::new()));
    }
    out
}

pub fn sort_natural(names: &mut [String]) {
    names.sort_by_key(|n| natural_key(n));
}

/// Whether a process is running.
pub fn alive(pid: &str) -> bool {
    !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && Path::new("/proc").join(pid).exists()
}

/// Polls `f` until it gives Some, or `timeout` passes.
pub fn wait_for<T>(timeout: Duration, step: Duration, mut f: impl FnMut() -> Result<Option<T>>) -> Result<Option<T>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f()? {
            return Ok(Some(v));
        }
        if Instant::now() > deadline {
            return Ok(None);
        }
        std::thread::sleep(step);
    }
}

/// The physical screens at a scale other than 100 %.
pub fn scaling_warning(screens: &[Screen]) -> Vec<String> {
    let scaled: Vec<&str> =
        screens.iter().filter(|s| s.physical && (s.scale - 1.0).abs() > 1e-3).map(|s| s.display_name()).collect();
    if scaled.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "{} use{} display scaling: the wall may be cut off or offset (set {} to 100% for streaming)",
        scaled.join(", "),
        if scaled.len() == 1 { "s" } else { "" },
        if scaled.len() == 1 { "it" } else { "them" }
    )]
}

/// Lines for `status`: one per screen.
pub fn describe_screens(screens: &[Screen]) -> Vec<String> {
    screens
        .iter()
        .map(|s| {
            let tag = if s.primary {
                " [primary]"
            } else if s.ours {
                " [virtual]"
            } else if !s.physical {
                " [other virtual]"
            } else {
                ""
            };
            let label = if !s.label.is_empty() && s.label != s.name { format!(" ({})", s.label) } else { String::new() };
            let scale = if (s.scale - 1.0).abs() > 1e-3 { format!(" (scale {})", s.scale) } else { String::new() };
            format!("{}{label}{tag}: {}x{} at {},{}{scale}", s.name, s.width, s.height, s.x, s.y)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v: Vec<String> = ["Virtual-10", "Virtual-2", "HEADLESS-1", "Virtual-1"].iter().map(|s| s.to_string()).collect();
        sort_natural(&mut v);
        assert_eq!(v, ["HEADLESS-1", "Virtual-1", "Virtual-2", "Virtual-10"]);
    }

    #[test]
    fn run_captures() {
        let o = run("sh", &["-c", "echo hi; echo err >&2; exit 3"], Duration::from_secs(5)).unwrap();
        assert_eq!(stdout(&o), "hi\n");
        assert_eq!(complaint(&o), "err");
        assert!(!o.status.success());
        assert!(run("sh", &["-c", "sleep 5"], Duration::from_millis(100)).is_err());
        assert!(run("framewall-no-such-program", &[], Duration::from_secs(1)).is_err());
    }
}
