//! Putting a wall up (virtual monitors + moving screens) and taking it
//! down again (screens back where they were).
//!
//! The screens' original positions are kept in a file until the wall comes
//! down, so a crash or reboot doesn't lose them: the service puts them back
//! when it starts.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Result};
use framewall_host_api::{plan, Config, Desktop, Plan, Preset, Rect, Screen};
use framewall_proto::wall::{layout, WallDesc};

/// A wall that is up.
#[derive(Clone, Debug)]
pub struct WallUp {
    pub preset: Preset,
    pub virtual_names: Vec<String>,
    pub plan: Plan,
    /// What to capture, in desktop coordinates (read back after the move).
    pub region: Rect,
    /// Every screen, as the desktop reports them with the wall up.
    pub screens: Vec<Screen>,
    pub desc: WallDesc,
    pub since: Instant,
}

pub struct WallManager {
    pub desktop: Box<dyn Desktop>,
    cfg: Config,
    pub up: Option<WallUp>,
    /// Take the wall down at this time (after a headset went away).
    pub down_at: Option<Instant>,
}

impl WallManager {
    pub fn new(desktop: Box<dyn Desktop>, cfg: &Config) -> WallManager {
        WallManager { desktop, cfg: cfg.clone(), up: None, down_at: None }
    }

    fn saved_file(&self) -> PathBuf {
        self.cfg.dir().join("saved-layout.txt")
    }

    /// What a preset's wall would be with the screens as they are now.
    pub fn preview(&mut self, preset: &Preset) -> Result<Plan> {
        let screens = self.desktop.screens()?;
        let names: Vec<String> = (1..=preset.count).map(|i| format!("virtual{i}")).collect();
        Ok(plan::plan(&screens, &names, preset.width as i32, preset.height as i32, &self.cfg.physical))
    }

    /// Puts the preset's wall up (if a different one is up, it comes down
    /// first). Returns the wall.
    pub fn up(&mut self, preset: &Preset) -> Result<WallUp> {
        self.down_at = None;
        if let Some(u) = &self.up {
            if u.preset == *preset {
                return Ok(u.clone());
            }
            self.down()?;
        }
        // Snapshot the arrangement BEFORE adding virtual monitors: when they
        // appear, the desktop may restore a layout it remembers for that set
        // of screens, moving the physical screens before we look.
        let before = self.desktop.screens()?;
        let virtual_names = if preset.count > 0 { self.desktop.add_virtuals(preset)? } else { Vec::new() };
        match self.arrange(preset, &before, &virtual_names) {
            Ok(u) => {
                log::info!(
                    "wall up: {} virtual {}x{}@{} + {} screens -> {}x{} at {},{}",
                    preset.count,
                    preset.width,
                    preset.height,
                    preset.hz,
                    u.plan.in_wall.len(),
                    u.region.w,
                    u.region.h,
                    u.region.x,
                    u.region.y
                );
                self.up = Some(u.clone());
                Ok(u)
            }
            Err(e) => {
                if let Err(e2) = self.down() {
                    log::warn!("taking the half-built wall down: {e2:#}");
                }
                Err(e)
            }
        }
    }

    fn arrange(&mut self, preset: &Preset, before: &[Screen], virtual_names: &[String]) -> Result<WallUp> {
        let p = plan::plan(before, virtual_names, preset.width as i32, preset.height as i32, &self.cfg.physical);
        let p = self.desktop.place(p, preset)?;
        for w in &p.warnings {
            log::warn!("{w}");
        }
        if p.positions.is_empty() {
            bail!("nothing to show: no virtual monitors and no physical screens selected (config: physical)");
        }
        // Every screen's original position, put back by down() (kept if a
        // previous wall's file is still there: that one has the originals).
        let file = self.saved_file();
        if !file.exists() {
            let text: String = p.saved.iter().map(|(n, x, y)| format!("{n}\t{x}\t{y}\n")).collect();
            if let Some(d) = file.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&file, text)?;
        }
        let now = self.desktop.screens()?;
        if !virtual_names.is_empty() || !same_positions(&now, &p.positions) {
            self.desktop.apply_positions(&p.positions, Some(preset), virtual_names)?;
        }
        // The desktop has the final say on positions: read them back.
        let screens = self.desktop.screens()?;
        let wall_rects: Vec<Rect> =
            screens.iter().filter(|s| p.positions.iter().any(|(n, _, _)| *n == s.name)).map(|s| s.rect()).collect();
        let region = Rect::bbox(&wall_rects).unwrap_or(p.region);
        if (region.w, region.h) != p.wall {
            log::warn!(
                "the desktop arranged the wall as {}x{} instead of the planned {}x{}",
                region.w,
                region.h,
                p.wall.0,
                p.wall.1
            );
        }
        let (_, _, panels) = layout(preset, (p.block.0 as u32, p.block.1 as u32));
        let desc = WallDesc {
            width: region.w as u32,
            height: region.h as u32,
            hz: preset.hz,
            panels,
            screens: p.in_wall.clone(),
        };
        Ok(WallUp {
            preset: *preset,
            virtual_names: virtual_names.to_vec(),
            plan: p,
            region,
            screens,
            desc,
            since: Instant::now(),
        })
    }

    /// Removes the virtual monitors and puts the screens back.
    pub fn down(&mut self) -> Result<()> {
        self.down_at = None;
        let was_up = self.up.take().is_some();
        let mut err = None;
        if let Err(e) = self.desktop.remove_virtuals() {
            err = Some(e);
        }
        let file = self.saved_file();
        if let Ok(text) = std::fs::read_to_string(&file) {
            let saved: Vec<(String, i32, i32)> = text
                .lines()
                .filter_map(|l| {
                    let mut it = l.rsplitn(3, '\t');
                    let y = it.next()?.parse().ok()?;
                    let x = it.next()?.parse().ok()?;
                    Some((it.next()?.to_string(), x, y))
                })
                .collect();
            if !saved.is_empty() {
                let now = self.desktop.screens().unwrap_or_default();
                // Only screens that still exist.
                let saved: Vec<_> = saved.into_iter().filter(|(n, _, _)| now.iter().any(|s| &s.name == n)).collect();
                if !saved.is_empty() && !same_positions(&now, &saved) {
                    if let Err(e) = self.desktop.apply_positions(&saved, None, &[]) {
                        err.get_or_insert(e);
                    }
                }
            }
            if err.is_none() {
                let _ = std::fs::remove_file(&file);
            }
            log::info!("wall down: screens put back");
        } else if was_up {
            log::info!("wall down");
        }
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Whether a wall (or a saved layout from one) is left over.
    pub fn leftover(&self) -> bool {
        self.saved_file().exists()
    }
}

fn same_positions(screens: &[Screen], positions: &[(String, i32, i32)]) -> bool {
    positions.iter().all(|(n, x, y)| screens.iter().any(|s| &s.name == n && s.x == *x && s.y == *y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fake::FakeDesktop;

    fn cfg() -> Config {
        let dir = std::env::temp_dir().join(format!("framewall-wall-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        Config { path: Some(dir.join("config.toml")), ..Config::default() }
    }

    #[test]
    fn up_and_down() {
        let cfg = cfg();
        let mut wm = WallManager::new(Box::new(FakeDesktop::new()), &cfg);
        let p: Preset = "2 1280x720 60".parse().unwrap();
        let u = wm.up(&p).unwrap();
        assert_eq!((u.region.w, u.region.h), (1280 * 2 + 1920, 1080));
        assert_eq!(u.desc.panels.len(), 3);
        assert_eq!(u.desc.panels[1].rect, Rect::new(1280, 0, 1920, 1080));
        assert!(wm.leftover());
        // The physical screen moved right of virtual 1.
        let s = wm.desktop.screens().unwrap();
        assert_eq!(s.iter().find(|s| s.name == "FAKE-1").unwrap().x, 1280);
        wm.down().unwrap();
        let s = wm.desktop.screens().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].x, 0);
        assert!(!wm.leftover());
        let _ = std::fs::remove_dir_all(cfg.dir());
    }

    #[test]
    fn screens_only() {
        let cfg = cfg();
        let mut wm = WallManager::new(Box::new(FakeDesktop::new()), &cfg);
        let u = wm.up(&"0 1920x1080 60".parse().unwrap()).unwrap();
        assert_eq!(u.region, Rect::new(0, 0, 1920, 1080));
        wm.down().unwrap();
        let _ = std::fs::remove_dir_all(cfg.dir());
    }
}
