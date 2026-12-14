//! Thin wrappers over the Win32 APIs the host uses: displays and their
//! layout (user32), GPUs and outputs (DXGI), and the SudoVDA driver.

pub mod display;
pub mod dxgi;
pub mod sudovda;

use windows::core::PCWSTR;

/// A NUL-terminated UTF-16 string.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A fixed UTF-16 buffer (NUL-terminated or full) as a String.
pub fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Keeps a wide string alive while its PCWSTR is in use.
pub struct WideStr(Vec<u16>);

impl WideStr {
    pub fn new(s: &str) -> WideStr {
        WideStr(wide(s))
    }
    pub fn pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

/// The message for a Win32 error code.
pub fn error_text(code: u32) -> String {
    let e = windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(code));
    format!("{} ({code})", e.message().trim())
}

/// Positions and sizes in physical pixels (per-monitor DPI aware v2), as
/// Desktop Duplication sees them. Once per process; later calls do nothing.
pub fn set_dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}
