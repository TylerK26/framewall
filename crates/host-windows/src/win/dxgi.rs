//! GPUs and their outputs, from DXGI.

use anyhow::Result;
use framewall_host_api::Rect;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use super::from_wide;
use crate::layout::{AdapterInfo, Luid, OutputInfo};

pub fn factory() -> Result<IDXGIFactory1> {
    Ok(unsafe { CreateDXGIFactory1::<IDXGIFactory1>()? })
}

fn luid(l: windows::Win32::Foundation::LUID) -> Luid {
    (l.LowPart, l.HighPart)
}

fn hardware_adapters(f: &IDXGIFactory1) -> Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> {
    let mut out = Vec::new();
    for i in 0.. {
        let Ok(a) = (unsafe { f.EnumAdapters1(i) }) else {
            break;
        };
        let Ok(desc) = (unsafe { a.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        out.push((a, desc));
    }
    out
}

fn info(desc: &DXGI_ADAPTER_DESC1) -> AdapterInfo {
    AdapterInfo {
        description: from_wide(&desc.Description),
        luid: luid(desc.AdapterLuid),
        vendor: desc.VendorId,
        vram: desc.DedicatedVideoMemory as u64,
    }
}

/// The hardware GPUs (no software rasterizer).
pub fn adapters() -> Vec<AdapterInfo> {
    let Ok(f) = factory() else { return Vec::new() };
    hardware_adapters(&f).iter().map(|(_, d)| info(d)).collect()
}

/// The GPU adapter with this LUID.
pub fn adapter_by_luid(l: Luid) -> Result<(IDXGIAdapter1, AdapterInfo)> {
    let f = factory()?;
    hardware_adapters(&f)
        .into_iter()
        .find(|(_, d)| luid(d.AdapterLuid) == l)
        .map(|(a, d)| (a, info(&d)))
        .ok_or_else(|| anyhow::anyhow!("the GPU is gone"))
}

/// Every output attached to the desktop, on every GPU.
pub fn outputs() -> Vec<OutputInfo> {
    let Ok(f) = factory() else { return Vec::new() };
    let mut out = Vec::new();
    for (a, d) in hardware_adapters(&f) {
        for j in 0.. {
            let Ok(o) = (unsafe { a.EnumOutputs(j) }) else {
                break;
            };
            let Ok(od) = (unsafe { o.GetDesc() }) else {
                continue;
            };
            if !od.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = od.DesktopCoordinates;
            out.push(OutputInfo {
                name: from_wide(&od.DeviceName),
                adapter: luid(d.AdapterLuid),
                adapter_description: from_wide(&d.Description),
                rect: Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top),
                rotated: od.Rotation != DXGI_MODE_ROTATION_IDENTITY
                    && od.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED,
            });
        }
    }
    out
}

/// The output named `name` (\\.\DISPLAYn) on `adapter`.
pub fn output_by_name(adapter: &IDXGIAdapter1, name: &str) -> Option<IDXGIOutput1> {
    for j in 0.. {
        let Ok(o) = (unsafe { adapter.EnumOutputs(j) }) else {
            break;
        };
        let Ok(od) = (unsafe { o.GetDesc() }) else {
            continue;
        };
        if from_wide(&od.DeviceName) == name {
            return windows::core::Interface::cast::<IDXGIOutput1>(&o).ok();
        }
    }
    None
}

/// The GPU the wall renders, is captured and encoded on (see
/// [`crate::layout::capture_adapter`]); `wanted` is config.toml's `adapter`.
pub fn capture_adapter(wanted: &str) -> Result<Option<AdapterInfo>> {
    let ads = adapters();
    let paths = super::display::active_paths();
    let primary = super::display::displays().into_iter().find(|d| d.primary);
    let primary_luid = paths
        .iter()
        .find(|p| primary.as_ref().is_some_and(|d| d.name == p.gdi_name))
        .map(|p| p.source_adapter);
    let driving: Vec<Luid> = paths.iter().map(|p| p.source_adapter).collect();
    crate::layout::capture_adapter(&ads, primary_luid, &driving, wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes() {
        assert_eq!(std::mem::size_of::<DXGI_ADAPTER_DESC1>(), 312);
    }
}
