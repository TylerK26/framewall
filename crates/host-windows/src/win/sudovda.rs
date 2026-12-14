//! The SudoVDA virtual display driver (sudovda-ioctl.h, protocol 0.2.x),
//! through SetupAPI and DeviceIoControl.

use anyhow::{bail, Result};
use windows::core::GUID;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::DeviceIoControl;

use crate::layout::Luid;

/// CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_ANY_ACCESS)
const fn ctl(function: u32) -> u32 {
    (0x22 << 16) | (function << 2)
}

const IOCTL_ADD_VIRTUAL_DISPLAY: u32 = ctl(0x800);
const IOCTL_REMOVE_VIRTUAL_DISPLAY: u32 = ctl(0x801);
const IOCTL_SET_RENDER_ADAPTER: u32 = ctl(0x802);
const IOCTL_GET_WATCHDOG: u32 = ctl(0x803);
const IOCTL_DRIVER_PING: u32 = ctl(0x888);
const IOCTL_GET_PROTOCOL_VERSION: u32 = ctl(0x8FF);
const SUVDA_INTERFACE_GUID: GUID = GUID::from_u128(0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d);
/// The major, minor this client speaks.
const PROTOCOL: (u8, u8) = (0, 2);

#[repr(C)]
struct AddParams {
    width: u32,
    height: u32,
    /// mHz
    refresh_rate: u32,
    monitor_guid: GUID,
    device_name: [u8; 14],
    serial_number: [u8; 14],
}

#[repr(C)]
#[derive(Default)]
struct AddOut {
    adapter_luid: windows::Win32::Foundation::LUID,
    target_id: u32,
}

#[repr(C)]
#[derive(Default)]
struct WatchdogOut {
    timeout: u32,
    countdown: u32,
}

#[repr(C)]
#[derive(Default)]
struct ProtocolVersion {
    major: u8,
    minor: u8,
    incremental: u8,
    test_build: u8,
}

/// A handle on the SudoVDA driver. Its watchdog removes every virtual
/// display a few seconds after the last call, so call [`SudoVda::ping`]
/// regularly (every `watchdog_timeout() / 3` seconds) while displays should
/// stay.
pub struct SudoVda {
    handle: HANDLE,
}

// The handle is a file handle: usable from any thread (calls are serialised
// by the owner's mutex).
unsafe impl Send for SudoVda {}

impl SudoVda {
    pub fn open() -> Result<SudoVda> {
        let v = SudoVda {
            handle: Self::open_device()?,
        };
        let (major, minor, inc) = v.protocol()?;
        if major != PROTOCOL.0 || minor < PROTOCOL.1 {
            bail!(
                "SudoVDA driver protocol {major}.{minor}.{inc} isn't supported (framewall speaks {}.{}): \
                 install the driver framewall ships (install.ps1)",
                PROTOCOL.0,
                PROTOCOL.1
            );
        }
        Ok(v)
    }

    fn open_device() -> Result<HANDLE> {
        let info = unsafe {
            SetupDiGetClassDevsW(
                Some(&SUVDA_INTERFACE_GUID),
                windows::core::PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(|e| anyhow::anyhow!("SetupDiGetClassDevs failed: {}", e.message()))?;
        let result = (|| {
            for i in 0.. {
                let mut data = SP_DEVICE_INTERFACE_DATA {
                    cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if unsafe {
                    SetupDiEnumDeviceInterfaces(info, None, &SUVDA_INTERFACE_GUID, i, &mut data)
                }
                .is_err()
                {
                    break;
                }
                let mut need = 0u32;
                let _ = unsafe {
                    SetupDiGetDeviceInterfaceDetailW(info, &data, None, 0, Some(&mut need), None)
                };
                if need < 8 {
                    continue;
                }
                // u32-aligned buffer for SP_DEVICE_INTERFACE_DETAIL_DATA_W.
                let mut buf = vec![0u32; (need as usize).div_ceil(4)];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                unsafe {
                    (*detail).cbSize =
                        std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32
                };
                if unsafe {
                    SetupDiGetDeviceInterfaceDetailW(info, &data, Some(detail), need, None, None)
                }
                .is_err()
                {
                    continue;
                }
                let path = unsafe {
                    windows::core::PCWSTR(std::ptr::addr_of!((*detail).DevicePath) as *const u16)
                };
                let h = unsafe {
                    CreateFileW(
                        path,
                        (GENERIC_READ | GENERIC_WRITE).0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                };
                if let Ok(h) = h {
                    return Ok(h);
                }
            }
            bail!(
                "the SudoVDA virtual display driver isn't installed (run framewall's install.ps1)"
            )
        })();
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(info);
        }
        result
    }

    fn ioctl<I, O>(&self, code: u32, input: Option<&I>, output: Option<&mut O>) -> Result<()> {
        let mut got = 0u32;
        let (ip, il) = match input {
            Some(i) => (
                Some(i as *const I as *const _),
                std::mem::size_of::<I>() as u32,
            ),
            None => (None, 0),
        };
        let (op, ol) = match output {
            Some(o) => (Some(o as *mut O as *mut _), std::mem::size_of::<O>() as u32),
            None => (None, 0),
        };
        unsafe { DeviceIoControl(self.handle, code, ip, il, op, ol, Some(&mut got), None) }
            .map_err(|e| anyhow::anyhow!("SudoVDA ioctl {code:#x} failed: {}", e.message()))
    }

    pub fn protocol(&self) -> Result<(u8, u8, u8)> {
        let mut v = ProtocolVersion::default();
        self.ioctl::<(), _>(IOCTL_GET_PROTOCOL_VERSION, None, Some(&mut v))?;
        Ok((v.major, v.minor, v.incremental))
    }

    /// Seconds until the watchdog removes the displays without a ping.
    pub fn watchdog_timeout(&self) -> Result<u32> {
        let mut w = WatchdogOut::default();
        self.ioctl::<(), _>(IOCTL_GET_WATCHDOG, None, Some(&mut w))?;
        Ok(w.timeout)
    }

    pub fn ping(&self) -> Result<()> {
        self.ioctl::<(), ()>(IOCTL_DRIVER_PING, None, None)
    }

    /// The GPU the virtual displays render on.
    pub fn set_render_adapter(&self, l: Luid) -> Result<()> {
        let l = windows::Win32::Foundation::LUID {
            LowPart: l.0,
            HighPart: l.1,
        };
        self.ioctl::<_, ()>(IOCTL_SET_RENDER_ADAPTER, Some(&l), None)
    }

    /// Adds a display (an existing GUID returns the display it already has).
    /// Returns its adapter LUID and target id.
    pub fn add(
        &self,
        guid: uuid::Uuid,
        width: u32,
        height: u32,
        hz: u32,
        name: &str,
        serial: &str,
    ) -> Result<(Luid, u32)> {
        let fixed = |s: &str| {
            let mut b = [0u8; 14];
            for (d, c) in b.iter_mut().zip(s.bytes().take(13)) {
                *d = c;
            }
            b
        };
        let p = AddParams {
            width,
            height,
            refresh_rate: hz * 1000,
            monitor_guid: GUID::from_u128(guid.as_u128()),
            device_name: fixed(name),
            serial_number: fixed(serial),
        };
        let mut out = AddOut::default();
        self.ioctl(IOCTL_ADD_VIRTUAL_DISPLAY, Some(&p), Some(&mut out))?;
        Ok((
            (out.adapter_luid.LowPart, out.adapter_luid.HighPart),
            out.target_id,
        ))
    }

    pub fn remove(&self, guid: uuid::Uuid) -> bool {
        let g = GUID::from_u128(guid.as_u128());
        self.ioctl::<_, ()>(IOCTL_REMOVE_VIRTUAL_DISPLAY, Some(&g), None)
            .is_ok()
    }
}

impl Drop for SudoVda {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes() {
        use std::mem::size_of;
        assert_eq!(size_of::<AddParams>(), 56);
        assert_eq!(size_of::<AddOut>(), 12);
        assert_eq!(size_of::<SP_DEVICE_INTERFACE_DATA>(), 32);
        assert_eq!(IOCTL_ADD_VIRTUAL_DISPLAY, 0x222000);
        // Windows' GUID layout matches the uuid's.
        let u = crate::layout::monitor_guid(1);
        assert_eq!(GUID::from_u128(u.as_u128()).data1, 0xb6e1ca3a);
    }
}
