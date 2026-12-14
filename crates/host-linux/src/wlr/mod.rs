//! wlroots-style compositors: niri, Sway, Hyprland, and others that speak
//! the wlr protocols (labwc, Wayfire, river, COSMIC, ...).
//!
//! - Screens are read and moved with wlr-output-management ([`outputs`]).
//! - Virtual monitors: Sway's and Hyprland's own headless outputs there,
//!   vkms everywhere else ([`virt`]).
//! - Capture: wlr-screencopy, one output at a time, combined on the GPU.

pub mod outputs;
pub mod virt;

use std::time::Duration;

use framewall_host_api::{user_error, CaptureSpec, Desktop, Preset, Result, Screen};

use crate::util;
use outputs::{Mode, Outputs};
use virt::Virtuals;

pub fn compositor_name() -> String {
    if util::env("NIRI_SOCKET").is_some() {
        return "niri".into();
    }
    if virt::hyprland_signature().is_some() {
        return "Hyprland".into();
    }
    if virt::sway_socket().is_some() {
        return "Sway".into();
    }
    util::env("XDG_CURRENT_DESKTOP")
        .and_then(|d| d.split(':').next().map(String::from))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "the compositor".into())
}

/// Whether Hyprland has applied our monitor rule to this head: scale 1, at
/// the place asked, and the size asked when it reports a mode (headless
/// outputs' custom modes aren't listed).
fn hypr_rule_applied(h: &outputs::Head, ruled: &[(String, i32, i32, i32, i32)]) -> bool {
    ruled.iter().any(|(name, w, hgt, x, y)| {
        h.name == *name
            && h.enabled
            && (h.scale - 1.0).abs() < 0.01
            && (h.x, h.y) == (*x, *y)
            && h.mode.map(|m| (m.width, m.height) == (*w, *hgt)).unwrap_or(true)
    })
}

pub struct WlrDesktop {
    virt: Virtuals,
}

impl WlrDesktop {
    pub fn new() -> WlrDesktop {
        WlrDesktop { virt: Virtuals::pick() }
    }

    fn read(&self) -> Result<Vec<Screen>> {
        let o = Outputs::connect()?;
        Ok(outputs::to_screens(&o.heads(), &self.virt.ours(), &self.virt.sizes()))
    }
}

impl Default for WlrDesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl Desktop for WlrDesktop {
    fn name(&self) -> &'static str {
        "wlr"
    }

    fn label(&self) -> String {
        compositor_name()
    }

    fn check(&mut self) -> Result<()> {
        Outputs::connect()?;
        self.virt.check()
    }

    fn screens(&mut self) -> Result<Vec<Screen>> {
        self.read()
    }

    fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>> {
        if let Err(e) = self.virt.add(preset.count) {
            let _ = self.remove_virtuals();
            return Err(e);
        }
        // The compositor sees them as hotplugged monitors: wait until it uses them.
        let count = preset.count;
        let virt = &self.virt;
        let got = util::wait_for(Duration::from_secs(15), Duration::from_millis(200), || {
            let names = virt.expected(count);
            // While monitors are being hotplugged a read can fail: not yet.
            let Ok(o) = Outputs::connect() else { return Ok(None) };
            let enabled: Vec<String> = o.heads().into_iter().filter(|h| h.enabled).map(|h| h.name).collect();
            Ok((names.len() == count as usize && names.iter().all(|n| enabled.contains(n))).then_some(names))
        });
        match got {
            Ok(Some(names)) => Ok(names),
            Ok(None) => {
                let names = self.virt.expected(count);
                let _ = self.remove_virtuals();
                Err(user_error(format!(
                    "the virtual monitors ({}) didn't appear in {} within 15 s",
                    if names.is_empty() { "none".into() } else { names.join(" ") },
                    compositor_name()
                )))
            }
            Err(e) => {
                let _ = self.remove_virtuals();
                Err(e)
            }
        }
    }

    fn remove_virtuals(&mut self) -> Result<()> {
        self.virt.remove()
    }

    fn apply_positions(
        &mut self,
        positions: &[(String, i32, i32)],
        preset: Option<&Preset>,
        virtual_names: &[String],
    ) -> Result<()> {
        // One configuration: compositors may rearrange screens moved one at
        // a time.
        let mut rest = Vec::new();
        let mut custom = Vec::new();
        let mut ruled = Vec::new();
        for (name, x, y) in positions {
            let ours = virtual_names.contains(name);
            if let (Some(p), true) = (preset, ours) {
                if self.virt.hypr_set_mode(name, p.width, p.height, p.hz, *x, *y)? {
                    ruled.push((name.clone(), p.width as i32, p.height as i32, *x, *y));
                    continue;
                }
                custom.push((
                    name.clone(),
                    Mode { width: p.width as i32, height: p.height as i32, refresh: (p.hz * 1000) as i32 },
                ));
            }
            rest.push((name.clone(), *x, *y));
        }
        if !rest.is_empty() {
            // Hyprland applies monitor rules a moment later: a configuration
            // read before then would carry the outputs' old mode and scale
            // and undo the rule.
            if !ruled.is_empty() {
                let settled = util::wait_for(Duration::from_secs(3), Duration::from_millis(50), || {
                    let Ok(o) = Outputs::connect() else { return Ok(None) };
                    Ok(o.heads().iter().filter(|h| hypr_rule_applied(h, &ruled)).count().eq(&ruled.len()).then_some(()))
                })?;
                if settled.is_none() {
                    log::warn!("Hyprland hasn't applied the virtual monitors' mode after 3 s");
                }
            }
            Outputs::connect()?.apply(&rest, &custom)?;
        }
        if preset.is_some() {
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn warnings(&mut self) -> Vec<String> {
        self.read().map(|s| util::scaling_warning(&s)).unwrap_or_default()
    }

    fn capture_spec(&self) -> CaptureSpec {
        CaptureSpec::WlrScreencopy
    }

    fn status(&mut self) -> String {
        let mut lines = vec![format!("desktop: {} (wlr-output-management)", compositor_name())];
        match self.read() {
            Ok(s) => lines.extend(util::describe_screens(&s)),
            Err(e) => lines.push(format!("screens: {e}")),
        }
        lines.push(self.virt.status());
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hypr_rule_waits_for_scale_and_place() {
        let ruled = vec![("FRAMEWALL-2".to_string(), 1920, 1080, 3200, 0)];
        let mut h = outputs::Head {
            name: "FRAMEWALL-2".into(),
            enabled: true,
            x: 1920,
            y: 0,
            scale: 2.0,
            mode: Some(Mode { width: 1920, height: 1080, refresh: 60000 }),
            ..Default::default()
        };
        assert!(!hypr_rule_applied(&h, &ruled), "freshly created: scale 2, wrong place");
        (h.x, h.scale) = (3200, 1.0);
        assert!(hypr_rule_applied(&h, &ruled));
        h.mode = None;
        assert!(hypr_rule_applied(&h, &ruled), "custom modes aren't listed");
        h.name = "DP-1".into();
        assert!(!hypr_rule_applied(&h, &ruled));
    }

    /// Read-only against the live compositor: `cargo test -- --ignored live_status`.
    #[test]
    #[ignore]
    fn live_status() {
        let mut d = WlrDesktop::new();
        eprintln!("check: {:?}", d.check());
        eprintln!("{}", d.status());
        eprintln!("warnings: {:?}", d.warnings());
        assert!(!d.screens().unwrap().is_empty());
    }
}
