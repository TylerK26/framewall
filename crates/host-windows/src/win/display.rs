//! Displays and their layout: EnumDisplayDevices/EnumDisplaySettingsEx,
//! ChangeDisplaySettingsEx, and the active display paths (which GPU drives
//! which display) from QueryDisplayConfig.

use anyhow::Result;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows::Win32::Graphics::Gdi::*;

use super::{from_wide, WideStr};
use crate::layout::{disp_change_text, LayoutChange, Luid};

/// A display attached to the desktop.
#[derive(Clone, Debug)]
pub struct Display {
    /// \\.\DISPLAYn
    pub name: String,
    /// The display adapter's description (for an IDD monitor: the IDD adapter).
    pub adapter: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

fn current_mode(name: &WideStr) -> Option<DEVMODEW> {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        EnumDisplaySettingsExW(
            name.pcwstr(),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .as_bool()
    .then_some(dm)
}

/// Every display attached to the desktop, with its position and mode.
pub fn displays() -> Vec<Display> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(windows::core::PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        if dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == DISPLAY_DEVICE_STATE_FLAGS(0) {
            continue;
        }
        let name = from_wide(&dd.DeviceName);
        let Some(dm) = current_mode(&WideStr::new(&name)) else {
            continue;
        };
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        out.push(Display {
            name,
            adapter: from_wide(&dd.DeviceString),
            x: pos.x,
            y: pos.y,
            width: dm.dmPelsWidth as i32,
            height: dm.dmPelsHeight as i32,
            primary: dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != DISPLAY_DEVICE_STATE_FLAGS(0),
        });
    }
    out
}

/// Moves displays and sets modes, all applied at once. Returns the problems
/// (empty: all applied).
pub fn set_layout(changes: &[LayoutChange]) -> Vec<String> {
    let mut problems = Vec::new();
    for c in changes {
        let name = WideStr::new(&c.name);
        let Some(mut dm) = current_mode(&name) else {
            problems.push(format!("{}: not found", c.name));
            continue;
        };
        dm.dmFields = DM_POSITION;
        dm.Anonymous1.Anonymous2.dmPosition.x = c.x;
        dm.Anonymous1.Anonymous2.dmPosition.y = c.y;
        if let Some((w, h, hz)) = c.mode {
            dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
            dm.dmPelsWidth = w;
            dm.dmPelsHeight = h;
            dm.dmDisplayFrequency = hz;
        }
        let r = unsafe {
            ChangeDisplaySettingsExW(
                name.pcwstr(),
                Some(&dm),
                None,
                CDS_UPDATEREGISTRY | CDS_NORESET,
                None,
            )
        };
        if r != DISP_CHANGE_SUCCESSFUL {
            problems.push(format!("{}: {}", c.name, disp_change_text(r.0)));
        }
    }
    // Apply everything stored above in one go.
    let r = unsafe {
        ChangeDisplaySettingsExW(windows::core::PCWSTR::null(), None, None, CDS_TYPE(0), None)
    };
    if r != DISP_CHANGE_SUCCESSFUL {
        problems.push(format!("apply: {}", disp_change_text(r.0)));
    }
    problems
}

/// Switches the display topology to Extend. Windows sometimes mirrors a new
/// (virtual) monitor onto an existing screen; mirrored, it has no desktop of
/// its own (no \\.\DISPLAYn) and can't be captured.
pub fn extend_desktop() -> Result<()> {
    let r = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if r != 0 {
        anyhow::bail!(
            "SetDisplayConfig(extend) failed: {}",
            super::error_text(r as u32)
        );
    }
    Ok(())
}

/// An active display path: which GPU (source adapter) drives a display.
#[derive(Clone, Debug)]
pub struct Path {
    pub gdi_name: String,
    pub source_adapter: Luid,
    pub target_adapter: Luid,
    pub target_id: u32,
}

fn luid(l: windows::Win32::Foundation::LUID) -> Luid {
    (l.LowPart, l.HighPart)
}

/// The active display paths.
pub fn active_paths() -> Vec<Path> {
    for _ in 0..3 {
        // The configuration can change between the two calls.
        let (mut np, mut nm) = (0u32, 0u32);
        if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) }
            != ERROR_SUCCESS
        {
            return Vec::new();
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let r = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                None,
            )
        };
        if r == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if r != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut out = Vec::new();
        for p in &paths[..np as usize] {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            name.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            name.header.adapterId = p.sourceInfo.adapterId;
            name.header.id = p.sourceInfo.id;
            if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0 {
                out.push(Path {
                    gdi_name: from_wide(&name.viewGdiDeviceName),
                    source_adapter: luid(p.sourceInfo.adapterId),
                    target_adapter: luid(p.targetInfo.adapterId),
                    target_id: p.targetInfo.id,
                });
            }
        }
        return out;
    }
    Vec::new()
}

/// The \\.\DISPLAYn of a display target (e.g. a virtual monitor SudoVDA
/// made), once Windows shows it as a display of its own.
pub fn gdi_name_of_target(adapter: Luid, target_id: u32) -> Option<String> {
    active_paths()
        .into_iter()
        .find(|p| p.target_adapter == adapter && p.target_id == target_id)
        .map(|p| p.gdi_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The struct sizes the C headers give (64-bit), as the Python host checked.
    #[test]
    fn struct_sizes() {
        use std::mem::size_of;
        assert_eq!(size_of::<DISPLAY_DEVICEW>(), 840);
        assert_eq!(size_of::<DEVMODEW>(), 220);
        assert_eq!(size_of::<DISPLAYCONFIG_PATH_INFO>(), 72);
        assert_eq!(size_of::<DISPLAYCONFIG_MODE_INFO>(), 64);
        assert_eq!(size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(), 84);
    }
}
