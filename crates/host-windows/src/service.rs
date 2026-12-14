//! `framewall serve` at login, for this user, without administrator rights:
//! the HKCU Run key starts `framewallw.exe serve` (the windows-subsystem
//! build: no console window).
//!
//! The running service is found by its single-instance mutex
//! ([`SERVE_MUTEX`], taken by the host core) and asked to stop through a
//! named event ([`watch_stop`]); one that doesn't stop within 10 s is
//! terminated (its virtual monitors then go with SudoVDA's watchdog).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::*;

use crate::win::{from_wide, WideStr};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "framewall";
/// The single-instance mutex `framewall serve` holds (the host core takes it).
pub const SERVE_MUTEX: &str = r"Local\framewall-serve";
/// Set to ask `framewall serve` to stop.
pub const STOP_EVENT: &str = r"Local\framewall-serve-stop";
const SERVICE_EXE: &str = "framewallw.exe";

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The program the Run key starts: framewallw.exe next to `exe` (framewall.exe
/// if there's none, e.g. a development build).
fn service_exe(exe: &Path) -> PathBuf {
    let w = exe.with_file_name(SERVICE_EXE);
    if w.exists() {
        w
    } else {
        exe.to_path_buf()
    }
}

fn run_command(exe: &Path) -> String {
    format!("\"{}\" serve", service_exe(exe).display())
}

fn open_run_key(access: REG_SAM_FLAGS) -> Result<HKEY> {
    let mut k = HKEY::default();
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            WideStr::new(RUN_KEY).pcwstr(),
            None,
            access,
            &mut k,
        )
    };
    if r != ERROR_SUCCESS {
        bail!("opening HKCU\\{RUN_KEY}: {}", crate::win::error_text(r.0));
    }
    Ok(k)
}

fn run_value() -> Option<String> {
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            WideStr::new(RUN_KEY).pcwstr(),
            WideStr::new(RUN_VALUE).pcwstr(),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    (r == ERROR_SUCCESS).then(|| from_wide(&buf))
}

fn set_run_value(cmd: &str) -> Result<()> {
    let k = open_run_key(KEY_SET_VALUE)?;
    let data: Vec<u8> = crate::win::wide(cmd)
        .iter()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    let r = unsafe {
        RegSetValueExW(
            k,
            WideStr::new(RUN_VALUE).pcwstr(),
            None,
            REG_SZ,
            Some(&data),
        )
    };
    unsafe {
        let _ = RegCloseKey(k);
    }
    if r != ERROR_SUCCESS {
        bail!(
            "writing HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            crate::win::error_text(r.0)
        );
    }
    Ok(())
}

fn delete_run_value() -> Result<()> {
    let k = open_run_key(KEY_SET_VALUE)?;
    let r = unsafe { RegDeleteValueW(k, WideStr::new(RUN_VALUE).pcwstr()) };
    unsafe {
        let _ = RegCloseKey(k);
    }
    if r != ERROR_SUCCESS && r != ERROR_FILE_NOT_FOUND {
        bail!(
            "removing HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            crate::win::error_text(r.0)
        );
    }
    Ok(())
}

/// True while a `framewall serve` holds its mutex in this session, or a
/// framewallw.exe of this session runs.
pub fn running() -> bool {
    holds_mutex() || !service_pids().is_empty()
}

fn holds_mutex() -> bool {
    match unsafe {
        OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            WideStr::new(SERVE_MUTEX).pcwstr(),
        )
    } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

/// framewallw.exe processes of this session (not this one).
fn service_pids() -> Vec<u32> {
    let me = unsafe { GetCurrentProcessId() };
    let mut my_session = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(me, &mut my_session);
    }
    let mut out = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut e = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while ok {
        let mut session = u32::MAX;
        if e.th32ProcessID != me
            && from_wide(&e.szExeFile).eq_ignore_ascii_case(SERVICE_EXE)
            && unsafe { ProcessIdToSessionId(e.th32ProcessID, &mut session) }.is_ok()
            && session == my_session
        {
            out.push(e.th32ProcessID);
        }
        ok = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    out
}

fn wait_stopped(timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if !running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !running()
}

/// Stops a running `framewall serve` of this session: asks it, then ends it.
pub fn stop_running() {
    if !running() {
        return;
    }
    if let Ok(ev) =
        unsafe { OpenEventW(EVENT_MODIFY_STATE, false, WideStr::new(STOP_EVENT).pcwstr()) }
    {
        unsafe {
            let _ = SetEvent(ev);
            let _ = CloseHandle(ev);
        }
        if wait_stopped(Duration::from_secs(10)) && service_pids().is_empty() {
            return;
        }
    }
    for pid in service_pids() {
        if let Ok(p) = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) } {
            log::warn!("framewall serve (pid {pid}) didn't stop: ending it");
            unsafe {
                let _ = TerminateProcess(p, 1);
                let _ = WaitForSingleObject(p, 5000);
                let _ = CloseHandle(p);
            }
        }
    }
    wait_stopped(Duration::from_secs(2));
}

/// For `framewall serve`: calls `stop` (once, on a thread) when
/// `framewall uninstall`/`restart`/`install` asks this service to stop.
/// Keep the returned guard while serving.
pub fn watch_stop(stop: impl FnOnce() + Send + 'static) -> Result<StopWatch> {
    let ev = unsafe { CreateEventW(None, true, false, WideStr::new(STOP_EVENT).pcwstr()) }
        .context("creating the stop event")?;
    // The thread waits on its own handle, so the guard can go first.
    let mut dup = HANDLE::default();
    unsafe {
        windows::Win32::Foundation::DuplicateHandle(
            GetCurrentProcess(),
            ev,
            GetCurrentProcess(),
            &mut dup,
            0,
            false,
            windows::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )?;
        // Clear a request left over from an earlier run.
        let _ = ResetEvent(ev);
    }
    let raw = dup.0 as usize;
    std::thread::Builder::new()
        .name("stop-watch".into())
        .spawn(move || {
            let h = HANDLE(raw as *mut _);
            if unsafe { WaitForSingleObject(h, INFINITE) } == WAIT_OBJECT_0 {
                stop();
            }
            unsafe {
                let _ = CloseHandle(h);
            }
        })?;
    Ok(StopWatch(ev))
}

/// Takes the single-instance mutex for `framewall serve` (held until the
/// guard drops). Err if another `framewall serve` of this session holds it.
pub fn take_serve_mutex() -> Result<ServeMutex> {
    let h = unsafe { CreateMutexW(None, true, WideStr::new(SERVE_MUTEX).pcwstr()) }
        .context("creating the single-instance mutex")?;
    if unsafe { windows::Win32::Foundation::GetLastError() } == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(h);
        }
        bail!("framewall is already running (`framewall status`)");
    }
    Ok(ServeMutex(h))
}

/// Holds [`SERVE_MUTEX`].
pub struct ServeMutex(HANDLE);

unsafe impl Send for ServeMutex {}

impl Drop for ServeMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Keeps the stop event alive.
pub struct StopWatch(HANDLE);

unsafe impl Send for StopWatch {}

impl Drop for StopWatch {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn start_detached(cmd_exe: &Path) -> Result<()> {
    let dir = cmd_exe.parent().map(Path::to_path_buf).unwrap_or_default();
    std::process::Command::new(cmd_exe)
        .arg("serve")
        .current_dir(dir)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", cmd_exe.display()))?;
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if running() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("framewall serve didn't start (see framewall.log in %APPDATA%\\framewall)")
}

/// Starts `framewall serve` now and at every login (replacing a running one).
pub fn install(exe: &Path) -> Result<()> {
    set_run_value(&run_command(exe))?;
    stop_running();
    start_detached(&service_exe(exe))
}

/// Stops it and its login entry.
pub fn uninstall() -> Result<()> {
    delete_run_value()?;
    stop_running();
    Ok(())
}

/// Stops and starts it again (the program the login entry names, else the
/// one next to this one).
pub fn restart() -> Result<()> {
    stop_running();
    let exe = run_value()
        .and_then(|v| {
            v.strip_prefix('"')
                .and_then(|s| s.split('"').next())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| service_exe(&std::env::current_exe().unwrap_or_default()));
    start_detached(&exe)
}

pub fn status() -> String {
    let mut lines = Vec::new();
    if running() {
        let pids = service_pids();
        lines.push(match pids.as_slice() {
            [] => "framewall serve: running".to_string(),
            p => format!(
                "framewall serve: running (pid {})",
                p.iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    } else {
        lines.push("framewall serve: not running".into());
    }
    lines.push(match run_value() {
        Some(cmd) => format!("starts at login: {cmd}"),
        None => "doesn't start at login (run `framewall install`)".into(),
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line() {
        let exe = Path::new(r"C:\nowhere\framewall.exe");
        assert_eq!(run_command(exe), "\"C:\\nowhere\\framewall.exe\" serve");
    }
}
