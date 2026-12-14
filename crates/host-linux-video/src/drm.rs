//! GPUs as the kernel sees them: render nodes, vendors, DRM fourccs, and
//! waiting for a DMA-BUF's writers.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ash::vk;

/// DRM format modifiers.
pub const MOD_LINEAR: u64 = 0;
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24
}

pub const XRGB8888: u32 = fourcc(b"XR24");
pub const ARGB8888: u32 = fourcc(b"AR24");
pub const XBGR8888: u32 = fourcc(b"XB24");
pub const ABGR8888: u32 = fourcc(b"AB24");
pub const XRGB2101010: u32 = fourcc(b"XR30");
pub const ARGB2101010: u32 = fourcc(b"AR30");
pub const XBGR2101010: u32 = fourcc(b"XB30");
pub const ABGR2101010: u32 = fourcc(b"AB30");
pub const R8: u32 = fourcc(b"R8  ");
pub const GR88: u32 = fourcc(b"GR88");

/// The Vulkan format that samples a DRM fourcc's pixels as R, G, B (the
/// alpha or padding channel is never read).
pub fn vk_format(fourcc: u32) -> Option<vk::Format> {
    Some(match fourcc {
        XRGB8888 | ARGB8888 => vk::Format::B8G8R8A8_UNORM,
        XBGR8888 | ABGR8888 => vk::Format::R8G8B8A8_UNORM,
        XRGB2101010 | ARGB2101010 => vk::Format::A2R10G10B10_UNORM_PACK32,
        XBGR2101010 | ABGR2101010 => vk::Format::A2B10G10R10_UNORM_PACK32,
        R8 => vk::Format::R8_UNORM,
        GR88 => vk::Format::R8G8_UNORM,
        _ => return None,
    })
}

pub fn fourcc_name(f: u32) -> String {
    f.to_le_bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { ' ' }).collect::<String>().trim_end().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Intel,
    Amd,
    Nvidia,
    Other(u16),
}

impl Vendor {
    pub fn from_pci(id: u32) -> Vendor {
        match id {
            0x8086 => Vendor::Intel,
            0x1002 | 0x1022 => Vendor::Amd,
            0x10de => Vendor::Nvidia,
            v => Vendor::Other(v as u16),
        }
    }

    pub fn name(self) -> String {
        match self {
            Vendor::Intel => "Intel".into(),
            Vendor::Amd => "AMD".into(),
            Vendor::Nvidia => "NVIDIA".into(),
            Vendor::Other(v) => format!("vendor {v:04x}"),
        }
    }

    /// The encoder `auto` picks.
    pub fn encoder(self) -> &'static str {
        match self {
            Vendor::Intel | Vendor::Amd => "vaapi",
            Vendor::Nvidia => "nvenc",
            Vendor::Other(_) => "software",
        }
    }
}

/// (major, minor) of a device file.
pub fn rdev(path: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    let d = m.rdev();
    Some((libc::major(d), libc::minor(d)))
}

fn sys_device(major: u32, minor: u32) -> Option<PathBuf> {
    std::fs::canonicalize(format!("/sys/dev/char/{major}:{minor}/device")).ok()
}

/// The render node of the GPU with this device number (a card or render
/// node).
pub fn render_node_for_dev(major: u32, minor: u32) -> Option<PathBuf> {
    let want = sys_device(major, minor)?;
    render_nodes().into_iter().find(|n| rdev(n).and_then(|(a, b)| sys_device(a, b)).as_ref() == Some(&want))
}

pub fn render_nodes() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The render node of the GPU the firmware booted with (boot_vga), else the
/// first one.
pub fn boot_vga_render_node() -> Option<PathBuf> {
    for node in render_nodes() {
        let name = node.file_name()?.to_str()?.to_string();
        let vga = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/boot_vga")).unwrap_or_default();
        if vga.trim() == "1" {
            return Some(node);
        }
    }
    render_nodes().into_iter().next()
}

pub fn vendor(node: &Path) -> Vendor {
    let name = node.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let v = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor")).unwrap_or_default();
    Vendor::from_pci(u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).unwrap_or(0))
}

/// Waits (up to `timeout`) until every write to a DMA-BUF has finished
/// (implicit sync: the compositor's rendering into it).
pub fn wait_writes(fd: BorrowedFd<'_>, timeout: Duration) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let r = unsafe { libc::poll(&mut p, 1, timeout.as_millis() as i32) };
    r > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourccs() {
        assert_eq!(XRGB8888, 0x34325258);
        assert_eq!(fourcc_name(XRGB8888), "XR24");
        assert_eq!(vk_format(XRGB8888), Some(vk::Format::B8G8R8A8_UNORM));
    }
}
