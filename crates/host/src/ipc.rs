//! The CLI talks to the running service over a local socket (a Unix socket
//! in $XDG_RUNTIME_DIR on Linux, a per-user named pipe on Windows): one
//! request line, then the reply until the connection closes. The reply's
//! first line is "ok" or "error"; the rest is text for the user.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use interprocess::local_socket::{prelude::*, GenericFilePath, GenericNamespaced, Listener, ListenerOptions, Name, Stream};

/// FRAMEWALL_SOCKET overrides it (tests running a second service).
fn socket_path() -> PathBuf {
    match std::env::var_os("FRAMEWALL_SOCKET") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => framewall_host_api::config::runtime_dir().join("framewall.sock"),
    }
}

fn name() -> Result<Name<'static>> {
    if cfg!(windows) {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        let user: String = user.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        let suffix = std::env::var("FRAMEWALL_SOCKET").unwrap_or_default();
        let suffix: String = suffix.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        Ok(format!("framewall-{user}{suffix}").to_ns_name::<GenericNamespaced>()?.into_owned())
    } else {
        Ok(socket_path().to_fs_name::<GenericFilePath>()?.into_owned())
    }
}

/// Sends one request to the service; returns its reply text.
/// Err(NotRunning) when no service is listening.
pub fn request(line: &str) -> std::result::Result<String, RequestError> {
    let n = name().map_err(RequestError::Other)?;
    let conn = Stream::connect(n).map_err(|_| RequestError::NotRunning)?;
    let mut conn = BufReader::new(conn);
    conn.get_mut().write_all(format!("{line}\n").as_bytes()).map_err(|e| RequestError::Other(e.into()))?;
    let mut status = String::new();
    conn.read_line(&mut status).map_err(|e| RequestError::Other(e.into()))?;
    let mut rest = String::new();
    conn.read_to_string(&mut rest).map_err(|e| RequestError::Other(e.into()))?;
    match status.trim() {
        "ok" => Ok(rest),
        "error" => Err(RequestError::Failed(rest.trim_end().to_string())),
        s => Err(RequestError::Other(anyhow::anyhow!("unexpected reply from the service: {s}"))),
    }
}

#[derive(Debug)]
pub enum RequestError {
    NotRunning,
    /// The service ran the request and it failed (the message).
    Failed(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::NotRunning => write!(f, "framewall isn't running (`framewall install` starts it at login; or run `framewall serve`)"),
            RequestError::Failed(m) => write!(f, "{m}"),
            RequestError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for RequestError {}

/// The service's end. Fails if another service already listens.
pub fn listen() -> Result<Listener> {
    if request("ping").is_ok() {
        bail!("framewall is already running (`framewall status`)");
    }
    if !cfg!(windows) {
        let p = socket_path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        // A stale socket from a service that died.
        let _ = std::fs::remove_file(&p);
    }
    let l = ListenerOptions::new().name(name()?).create_sync().context("creating the local control socket")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(socket_path(), std::fs::Permissions::from_mode(0o600));
    }
    Ok(l)
}

/// Serves requests on `l` forever, each on its own thread: `handle` gets
/// the request line and returns the reply text (or an error message).
pub fn serve(l: Listener, handle: impl Fn(&str) -> Result<String> + Send + Sync + 'static) {
    let handle = std::sync::Arc::new(handle);
    for conn in l.incoming() {
        let Ok(conn) = conn else { continue };
        let handle = handle.clone();
        std::thread::spawn(move || {
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            if conn.read_line(&mut line).is_err() {
                return;
            }
            let reply = match handle(line.trim()) {
                Ok(text) => format!("ok\n{text}"),
                Err(e) => format!("error\n{e:#}"),
            };
            let _ = conn.get_mut().write_all(reply.as_bytes());
            let _ = conn.get_mut().flush();
        });
    }
}
