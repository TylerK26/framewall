//! The platform-neutral parts of the Windows desktop: which GPU captures,
//! which encoder it gets, virtual monitor GUIDs, and the display layout
//! changes a plan turns into. Tested on any OS.

use framewall_host_api::{user_error, Plan, Preset, Rect, Result, Screen};

/// What Windows calls SudoVDA's displays (their adapter's DeviceString).
pub const ADAPTER_NAME: &str = "SudoMaker Virtual Display Adapter";

/// framewall's namespace for its virtual monitor GUIDs.
const GUID_NS: uuid::Uuid = uuid::Uuid::from_u128(0x6f1c1d3e_5b0a_4b8e_9a51_6672616d6577);

/// The same GUID for virtual monitor `i` (1, 2, ...) every time, so Windows
/// remembers its settings (e.g. display scaling) between sessions. The same
/// GUIDs as framewall's earlier (Python) host.
pub fn monitor_guid(i: u32) -> uuid::Uuid {
    uuid::Uuid::new_v5(&GUID_NS, format!("wall{i}").as_bytes())
}

/// A LUID as (LowPart, HighPart).
pub type Luid = (u32, i32);

/// A hardware GPU, as DXGI lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterInfo {
    pub description: String,
    pub luid: Luid,
    pub vendor: u32,
    pub vram: u64,
}

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;

pub fn vendor_name(vendor: u32) -> &'static str {
    match vendor {
        VENDOR_NVIDIA => "NVIDIA",
        VENDOR_AMD => "AMD",
        VENDOR_INTEL => "Intel",
        _ => "unknown vendor",
    }
}

/// The GPU the wall renders, is captured and encoded on.
///
/// Desktop Duplication reads a display on the GPU it's attached to, so the
/// virtual monitors render on the GPU of the primary screen (SudoVDA's render
/// adapter) and capture and encoding happen there too. SudoVDA's own adapter
/// is listed under the render GPU's name, with its vendor and VRAM: prefer the
/// GPU driving the primary screen, then one driving any screen, then the most
/// VRAM (the first one on ties). `wanted` (config.toml's `adapter`) limits the
/// choice to GPUs of that name.
pub fn capture_adapter(
    adapters: &[AdapterInfo],
    primary_luid: Option<Luid>,
    driving: &[Luid],
    wanted: &str,
) -> Result<Option<AdapterInfo>> {
    let rank = |a: &AdapterInfo| {
        (
            Some(a.luid) == primary_luid,
            driving.contains(&a.luid),
            a.vram,
        )
    };
    let pool: Vec<&AdapterInfo> = if wanted.is_empty() {
        adapters.iter().collect()
    } else {
        let named: Vec<&AdapterInfo> = adapters
            .iter()
            .filter(|a| a.description == wanted)
            .collect();
        if named.is_empty() {
            let names: Vec<&str> = adapters.iter().map(|a| a.description.as_str()).collect();
            return Err(user_error(format!(
                "no GPU named '{wanted}' (GPUs: {})",
                names.join(", ")
            )));
        }
        named
    };
    // max_by_key keeps the last maximum: walk backwards to keep the first.
    Ok(pool.into_iter().rev().max_by_key(|a| rank(a)).cloned())
}

/// An output (display) as DXGI lists it, for choosing what to capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    /// \\.\DISPLAYn
    pub name: String,
    pub adapter: Luid,
    pub adapter_description: String,
    pub rect: Rect,
    pub rotated: bool,
}

/// The adapter whose outputs are captured: among those named like the
/// capture GPU (`wanted`, if any has an output in the region), the one with
/// the most of the region; else the one with the most of the region.
pub fn capture_luid(outputs: &[OutputInfo], region: Rect, wanted: Option<&str>) -> Option<Luid> {
    let area = |luid: Luid| -> i64 {
        outputs
            .iter()
            .filter(|o| o.adapter == luid)
            .filter_map(|o| o.rect.intersect(&region))
            .map(|r| r.w as i64 * r.h as i64)
            .sum()
    };
    let best = |filter: &dyn Fn(&OutputInfo) -> bool| -> Option<Luid> {
        let mut best: Option<(Luid, i64)> = None;
        for o in outputs.iter().filter(|o| filter(o)) {
            let a = area(o.adapter);
            if a > 0 && best.is_none_or(|(_, b)| a > b) {
                best = Some((o.adapter, a));
            }
        }
        best.map(|(l, _)| l)
    };
    if let Some(w) = wanted.filter(|w| !w.is_empty()) {
        if let Some(l) = best(&|o| o.adapter_description == w) {
            return Some(l);
        }
    }
    best(&|_| true)
}

/// Which encoder family a GPU uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    Nvenc,
    Amf,
    Qsv,
    Software,
}

impl EncoderKind {
    /// FFmpeg's encoder name for it.
    pub fn ffmpeg_name(self, hevc: bool) -> &'static str {
        match (self, hevc) {
            (EncoderKind::Nvenc, true) => "hevc_nvenc",
            (EncoderKind::Nvenc, false) => "h264_nvenc",
            (EncoderKind::Amf, true) => "hevc_amf",
            (EncoderKind::Amf, false) => "h264_amf",
            (EncoderKind::Qsv, true) => "hevc_qsv",
            (EncoderKind::Qsv, false) => "h264_qsv",
            (EncoderKind::Software, true) => "libx265",
            (EncoderKind::Software, false) => "libx264",
        }
    }
}

/// config.toml's `encoder` (auto | nvenc | amf | qsv | software) for a GPU
/// of `vendor`.
pub fn encoder_kind(configured: &str, vendor: Option<u32>) -> Result<EncoderKind> {
    Ok(match configured.trim() {
        "" | "auto" => match vendor {
            Some(VENDOR_NVIDIA) => EncoderKind::Nvenc,
            Some(VENDOR_AMD) => EncoderKind::Amf,
            Some(VENDOR_INTEL) => EncoderKind::Qsv,
            _ => EncoderKind::Software,
        },
        "nvenc" => EncoderKind::Nvenc,
        "amf" => EncoderKind::Amf,
        "qsv" => EncoderKind::Qsv,
        "software" => EncoderKind::Software,
        other => {
            return Err(user_error(format!(
                "encoder = '{other}' isn't one framewall knows on Windows (auto, nvenc, amf, qsv, software)"
            )))
        }
    })
}

/// One display's new position (and, for a virtual monitor, its mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutChange {
    pub name: String,
    pub x: i32,
    pub y: i32,
    /// width, height, refresh rate (Hz).
    pub mode: Option<(u32, u32, u32)>,
}

/// The changes for apply_positions: every screen moves; with a preset the
/// virtual monitors also get its mode.
pub fn layout_changes(
    positions: &[(String, i32, i32)],
    preset: Option<&Preset>,
    virtual_names: &[String],
) -> Vec<LayoutChange> {
    positions
        .iter()
        .map(|(name, x, y)| LayoutChange {
            name: name.clone(),
            x: *x,
            y: *y,
            mode: preset
                .filter(|_| virtual_names.contains(name))
                .map(|p| (p.width, p.height, p.hz)),
        })
        .collect()
}

/// ChangeDisplaySettingsEx's result, for messages.
pub fn disp_change_text(code: i32) -> String {
    match code {
        0 => "ok".into(),
        1 => "restart needed".into(),
        -1 => "failed".into(),
        -2 => "bad mode".into(),
        -3 => "not updated".into(),
        -4 => "bad flags".into(),
        -5 => "bad parameter".into(),
        -6 => "bad dual view".into(),
        c => format!("error {c}"),
    }
}

/// Windows keeps the primary screen at 0,0: move the whole plan so the
/// primary screen stays where it is.
pub fn keep_primary(plan: Plan, screens: &[Screen]) -> Plan {
    let Some(primary) = screens.iter().find(|s| s.primary) else {
        return plan;
    };
    match plan.position(&primary.name) {
        Some((x, y)) => plan.shifted(primary.x - x, primary.y - y),
        None => plan,
    }
}

/// The headset's gamepad buttons (framewall_proto::input::pad) as XInput's.
pub fn xinput_buttons(pad: u16) -> u16 {
    use framewall_host_api::proto::input::pad;
    const MAP: [(u16, u16); 15] = [
        (pad::UP, 0x0001),
        (pad::DOWN, 0x0002),
        (pad::LEFT, 0x0004),
        (pad::RIGHT, 0x0008),
        (pad::START, 0x0010),
        (pad::BACK, 0x0020),
        (pad::LS, 0x0040),
        (pad::RS, 0x0080),
        (pad::LB, 0x0100),
        (pad::RB, 0x0200),
        (pad::GUIDE, 0x0400),
        (pad::A, 0x1000),
        (pad::B, 0x2000),
        (pad::X, 0x4000),
        (pad::Y, 0x8000),
    ];
    MAP.iter()
        .filter(|(p, _)| pad & p != 0)
        .fold(0, |acc, (_, x)| acc | x)
}

/// SendInput's absolute coordinates (0..65535 over the virtual desktop) for
/// a desktop pixel.
pub fn absolute_coord(v: i32, origin: i32, size: i32) -> i32 {
    let size = size.max(2) as i64;
    let rel = (v as i64 - origin as i64).clamp(0, size - 1);
    // The centre of the pixel, so rounding in Windows lands on it.
    ((rel * 65536 + 32768) / size).clamp(0, 65535) as i32
}

/// A key's scan code for SendInput: (scan, extended).
pub fn key_scan(evdev: u16) -> Option<(u16, bool)> {
    framewall_host_api::proto::input::evdev_to_scancode(evdev)
        .map(|c| (c & 0xFF, c & 0xFF00 == 0xE000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use framewall_host_api::plan;

    #[test]
    fn guids_match_the_python_host() {
        assert_eq!(
            monitor_guid(1).to_string(),
            "b6e1ca3a-7e36-52c1-89e2-82036109f88f"
        );
        assert_eq!(
            monitor_guid(2).to_string(),
            "27495644-0490-5515-8675-c38d32e717af"
        );
        // Windows' GUID struct is little-endian in its first three fields.
        let g = monitor_guid(3);
        let (d1, d2, d3, d4) = g.as_fields();
        assert_eq!((d1, d2, d3), (0x2d848ee7, 0x1e15, 0x5a2e));
        assert_eq!(d4, &[0xac, 0x6b, 0x4d, 0xc8, 0xe4, 0x89, 0x92, 0xe7]);
    }

    fn ad(d: &str, luid: u32, vendor: u32, vram: u64) -> AdapterInfo {
        AdapterInfo {
            description: d.into(),
            luid: (luid, 0),
            vendor,
            vram,
        }
    }

    #[test]
    fn capture_adapter_ranking() {
        let ads = [
            ad("Intel", 1, VENDOR_INTEL, 128),
            ad("RTX", 2, VENDOR_NVIDIA, 8000),
            ad("RTX", 3, VENDOR_NVIDIA, 8000),
        ];
        // The primary screen's GPU wins over VRAM.
        assert_eq!(
            capture_adapter(&ads, Some((1, 0)), &[(1, 0)], "")
                .unwrap()
                .unwrap()
                .luid,
            (1, 0)
        );
        // A GPU driving a screen wins over one that doesn't.
        assert_eq!(
            capture_adapter(&ads, None, &[(3, 0)], "")
                .unwrap()
                .unwrap()
                .luid,
            (3, 0)
        );
        // Ties: the first one.
        assert_eq!(
            capture_adapter(&ads, None, &[], "").unwrap().unwrap().luid,
            (2, 0)
        );
        // By name.
        assert_eq!(
            capture_adapter(&ads, Some((1, 0)), &[(1, 0)], "RTX")
                .unwrap()
                .unwrap()
                .luid,
            (2, 0)
        );
        assert!(capture_adapter(&ads, None, &[], "Radeon").is_err());
        assert_eq!(capture_adapter(&[], None, &[], "").unwrap(), None);
    }

    fn out(name: &str, luid: u32, desc: &str, x: i32, w: i32) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            adapter: (luid, 0),
            adapter_description: desc.into(),
            rect: Rect::new(x, 0, w, 1080),
            rotated: false,
        }
    }

    #[test]
    fn capture_luid_choice() {
        let outs = [
            out("A", 1, "Intel", 0, 1920),
            out("B", 2, "RTX", 1920, 1920),
            out("C", 2, "RTX", 3840, 1920),
        ];
        let region = Rect::new(0, 0, 5760, 1080);
        assert_eq!(capture_luid(&outs, region, None), Some((2, 0)));
        assert_eq!(capture_luid(&outs, region, Some("Intel")), Some((1, 0)));
        // A named GPU without outputs in the region: the most area.
        assert_eq!(
            capture_luid(&outs, Rect::new(1920, 0, 3840, 1080), Some("Intel")),
            Some((2, 0))
        );
        assert_eq!(capture_luid(&outs, Rect::new(9000, 0, 10, 10), None), None);
    }

    #[test]
    fn encoders() {
        assert_eq!(
            encoder_kind("auto", Some(VENDOR_NVIDIA)).unwrap(),
            EncoderKind::Nvenc
        );
        assert_eq!(
            encoder_kind("", Some(VENDOR_AMD)).unwrap(),
            EncoderKind::Amf
        );
        assert_eq!(
            encoder_kind("auto", Some(VENDOR_INTEL)).unwrap(),
            EncoderKind::Qsv
        );
        assert_eq!(encoder_kind("auto", None).unwrap(), EncoderKind::Software);
        assert_eq!(
            encoder_kind("software", Some(VENDOR_NVIDIA)).unwrap(),
            EncoderKind::Software
        );
        assert!(encoder_kind("vaapi", None).is_err());
        assert_eq!(EncoderKind::Qsv.ffmpeg_name(true), "hevc_qsv");
        assert_eq!(EncoderKind::Software.ffmpeg_name(false), "libx264");
    }

    #[test]
    fn layout() {
        let preset: Preset = "2 1920x1080 120".parse().unwrap();
        let pos = vec![
            ("\\\\.\\DISPLAY1".to_string(), 0, 0),
            ("\\\\.\\DISPLAY5".to_string(), 1920, 0),
        ];
        let virt = vec!["\\\\.\\DISPLAY5".to_string()];
        let c = layout_changes(&pos, Some(&preset), &virt);
        assert_eq!(c[0].mode, None);
        assert_eq!(c[1].mode, Some((1920, 1080, 120)));
        assert_eq!((c[1].x, c[1].y), (1920, 0));
        assert!(layout_changes(&pos, None, &virt)
            .iter()
            .all(|c| c.mode.is_none()));
        assert_eq!(disp_change_text(-2), "bad mode");
        assert_eq!(disp_change_text(-9), "error -9");
    }

    #[test]
    fn primary_stays_at_its_place() {
        let mut main = Screen::new("\\\\.\\DISPLAY1", 0, 0, 2560, 1440);
        main.primary = true;
        let screens = vec![main];
        let virt = vec!["V1".to_string(), "V2".to_string()];
        let p = plan::plan(&screens, &virt, 1920, 1080, "all");
        let moved = keep_primary(p.clone(), &screens);
        assert_eq!(moved.position("\\\\.\\DISPLAY1"), Some((0, 0)));
        let (px, py) = p.position("\\\\.\\DISPLAY1").unwrap();
        let (vx, vy) = p.position("V1").unwrap();
        assert_eq!(moved.position("V1"), Some((vx - px, vy - py)));
        assert_eq!(moved.region.x, p.region.x - px);
        // No primary screen in the plan: unchanged.
        assert_eq!(keep_primary(p.clone(), &[]), p);
    }

    #[test]
    fn input_mapping() {
        use framewall_host_api::proto::input::{key, pad};
        assert_eq!(
            xinput_buttons(pad::A | pad::UP | pad::LB),
            0x1000 | 0x0001 | 0x0100
        );
        assert_eq!(xinput_buttons(0), 0);
        assert_eq!(xinput_buttons(0x7FFF), 0xF7FF);
        assert_eq!(key_scan(key::A), Some((0x1E, false)));
        assert_eq!(key_scan(key::RIGHTCTRL), Some((0x1D, true)));
        assert_eq!(key_scan(key::LEFTMETA), Some((0x5B, true)));
        assert_eq!(key_scan(500), None);
        assert_eq!(absolute_coord(0, 0, 1920), 17);
        assert_eq!(absolute_coord(1919, 0, 1920), 65518);
        assert_eq!(
            absolute_coord(-100, -1920, 3840),
            absolute_coord(1820, 0, 3840)
        );
        assert_eq!(
            absolute_coord(99999, 0, 1920),
            absolute_coord(1919, 0, 1920)
        );
    }
}
