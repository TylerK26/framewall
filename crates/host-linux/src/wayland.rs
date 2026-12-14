//! Connecting to the compositor: $WAYLAND_DISPLAY, or (for a service
//! started without the session's variables) the one socket in
//! $XDG_RUNTIME_DIR.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use framewall_host_api::{user_error, Result};
use wayland_client::Connection;

use crate::util;

pub fn connect() -> Result<Connection> {
    if util::env("WAYLAND_DISPLAY").is_some() || util::env("WAYLAND_SOCKET").is_some() {
        return Connection::connect_to_env()
            .map_err(|e| user_error(format!("can't connect to the Wayland compositor: {e}")));
    }
    for path in sockets() {
        if let Ok(s) = UnixStream::connect(&path) {
            log::debug!("WAYLAND_DISPLAY isn't set: using {}", path.display());
            return Connection::from_socket(s)
                .map_err(|e| user_error(format!("can't connect to {}: {e}", path.display())));
        }
    }
    Err(user_error("no Wayland compositor found (WAYLAND_DISPLAY isn't set, and no socket in $XDG_RUNTIME_DIR answers)"))
}

/// wayland-0, wayland-1, ... in the runtime dir.
fn sockets() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(util::runtime_dir())
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    n.starts_with("wayland-") && !n.ends_with(".lock")
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}
