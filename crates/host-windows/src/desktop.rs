//! The Windows desktop: virtual monitors from SudoVDA, screens moved with
//! ChangeDisplaySettingsEx.
//!
//! SudoVDA removes its virtual monitors a few seconds after the program that
//! made them stops pinging it, so this process (`framewall serve`) holds the
//! driver and pings it from a thread while the desktop exists. If it dies,
//! the virtual monitors go with it.
//!
//! When Windows mirrors a new virtual monitor onto an existing screen instead
//! of extending the desktop onto it (seen on a single-screen laptop), the
//! display topology is switched to Extend: a mirrored monitor has no desktop
//! of its own to capture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use framewall_host_api::{user_error, CaptureSpec, Config, Desktop, Plan, Preset, Result, Screen};
use log::{info, warn};

use crate::layout::{self, ADAPTER_NAME};
use crate::win::{display, dxgi, sudovda::SudoVda};

pub struct WindowsDesktop {
    adapter: String,
    vda: Option<Arc<Mutex<SudoVda>>>,
    stop_ping: Arc<AtomicBool>,
    pinging: Option<std::thread::JoinHandle<()>>,
    render_adapter_set: bool,
    guids: Vec<uuid::Uuid>,
    names: Vec<String>,
}

impl WindowsDesktop {
    pub fn new(cfg: &Config) -> WindowsDesktop {
        crate::win::set_dpi_aware();
        WindowsDesktop {
            adapter: cfg.adapter.clone(),
            vda: None,
            stop_ping: Arc::new(AtomicBool::new(false)),
            pinging: None,
            render_adapter_set: false,
            guids: Vec::new(),
            names: Vec::new(),
        }
    }

    fn vda(&mut self) -> Result<Arc<Mutex<SudoVda>>> {
        if let Some(v) = &self.vda {
            return Ok(v.clone());
        }
        let v = Arc::new(Mutex::new(
            SudoVda::open().map_err(|e| user_error(e.to_string()))?,
        ));
        self.vda = Some(v.clone());
        Ok(v)
    }

    /// Pings SudoVDA's watchdog from a thread, from the first virtual
    /// monitor until this desktop is dropped.
    fn start_pinging(&mut self, vda: Arc<Mutex<SudoVda>>) {
        if self.pinging.is_some() {
            return;
        }
        let timeout = vda.lock().unwrap().watchdog_timeout().unwrap_or(0);
        info!("SudoVDA watchdog: {timeout} s");
        let interval = if timeout > 0 {
            Duration::from_secs_f32((timeout as f32 / 3.0).max(0.5))
        } else {
            Duration::from_secs(1)
        };
        let stop = self.stop_ping.clone();
        self.pinging = Some(
            std::thread::Builder::new()
                .name("sudovda-ping".into())
                .spawn(move || {
                    let mut failures = 0u32;
                    let step = Duration::from_millis(100);
                    let mut waited = Duration::ZERO;
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(step);
                        waited += step;
                        if waited < interval {
                            continue;
                        }
                        waited = Duration::ZERO;
                        match vda.lock().unwrap().ping() {
                            Ok(()) => failures = 0,
                            Err(e) => {
                                failures += 1;
                                warn!("SudoVDA ping failed ({failures}): {e}");
                            }
                        }
                    }
                })
                .expect("thread"),
        );
    }

    /// Virtual monitors render (and are captured and encoded) on the capture
    /// GPU.
    fn set_render_adapter(&mut self, vda: &Mutex<SudoVda>) {
        if self.render_adapter_set {
            return;
        }
        self.render_adapter_set = true;
        match dxgi::capture_adapter(&self.adapter) {
            Ok(Some(ad)) => match vda.lock().unwrap().set_render_adapter(ad.luid) {
                Ok(()) => info!("virtual monitors render on {}", ad.description),
                Err(e) => warn!("can't choose the GPU for the virtual monitors: {e}"),
            },
            Ok(None) => warn!("no GPU found for the virtual monitors"),
            Err(e) => warn!("{e}"),
        }
    }

    fn remove_all(&mut self) {
        if self.guids.is_empty() {
            return;
        }
        if let Some(v) = &self.vda {
            let v = v.lock().unwrap();
            for g in &self.guids {
                v.remove(*g);
            }
        }
        info!("removed virtual monitors {}", self.names.join(" "));
        let gone: Vec<String> = std::mem::take(&mut self.names);
        self.guids.clear();
        // Until Windows has let go of them.
        for _ in 0..30 {
            if !display::displays().iter().any(|d| gone.contains(&d.name)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for WindowsDesktop {
    fn drop(&mut self) {
        self.remove_all();
        self.stop_ping.store(true, Ordering::Relaxed);
        if let Some(t) = self.pinging.take() {
            let _ = t.join();
        }
    }
}

impl Desktop for WindowsDesktop {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn label(&self) -> String {
        "Windows".into()
    }

    fn check(&mut self) -> Result<()> {
        self.vda().map(|_| ())
    }

    fn screens(&mut self) -> Result<Vec<Screen>> {
        Ok(display::displays()
            .into_iter()
            .map(|d| {
                let virt = d.adapter == ADAPTER_NAME || self.names.contains(&d.name);
                // Windows positions are physical pixels, and so is Desktop
                // Duplication: display scaling doesn't change the wall.
                Screen {
                    label: format!("{} ({})", d.name, d.adapter),
                    physical: !virt,
                    ours: virt,
                    primary: d.primary,
                    ..Screen::new(&d.name, d.x, d.y, d.width, d.height)
                }
            })
            .collect())
    }

    fn add_virtuals(&mut self, preset: &Preset) -> Result<Vec<String>> {
        self.remove_all();
        let vda = self.vda()?;
        self.set_render_adapter(&vda);
        self.start_pinging(vda.clone());
        for i in 1..=preset.count {
            let guid = layout::monitor_guid(i);
            let added = vda.lock().unwrap().add(
                guid,
                preset.width,
                preset.height,
                preset.hz,
                &format!("framewall {i}"),
                &format!("FW{i:02}"),
            );
            let (adapter, target) = match added {
                Ok(a) => a,
                Err(e) => {
                    self.remove_all();
                    return Err(user_error(format!("virtual monitor {i}: {e}")));
                }
            };
            self.guids.push(guid);
            let mut name = None;
            let mut extended = false;
            for k in 0..50 {
                // Until Windows shows it as a display.
                name = display::gdi_name_of_target(adapter, target);
                if name.is_some() {
                    break;
                }
                if k == 10 && !extended {
                    // After ~1 s: Windows mirrored it onto an existing screen.
                    // Give it a desktop of its own.
                    extended = true;
                    info!("virtual monitor {i} isn't a display of its own: switching Windows to Extend");
                    if let Err(e) = display::extend_desktop() {
                        warn!("{e}");
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let Some(name) = name else {
                self.remove_all();
                return Err(user_error(format!(
                    "virtual monitor {i} never appeared (Windows didn't extend the desktop onto it; \
                     try Win+P > Extend, then start the stream again)"
                )));
            };
            info!(
                "virtual monitor {i}: {name} {}x{}@{}",
                preset.width, preset.height, preset.hz
            );
            self.names.push(name);
        }
        Ok(self.names.clone())
    }

    fn remove_virtuals(&mut self) -> Result<()> {
        self.remove_all();
        Ok(())
    }

    fn place(&mut self, plan: Plan, _preset: &Preset) -> Result<Plan> {
        let screens = self.screens()?;
        Ok(layout::keep_primary(plan, &screens))
    }

    fn apply_positions(
        &mut self,
        positions: &[(String, i32, i32)],
        preset: Option<&Preset>,
        virtual_names: &[String],
    ) -> Result<()> {
        let changes = layout::layout_changes(positions, preset, virtual_names);
        for problem in display::set_layout(&changes) {
            warn!("display layout: {problem}");
        }
        if preset.is_some() {
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn capture_spec(&self) -> CaptureSpec {
        CaptureSpec::DesktopDuplication
    }

    fn status(&mut self) -> String {
        let mut lines = Vec::new();
        match &self.vda {
            Some(_) => lines.push(format!(
                "SudoVDA: open{}",
                if self.names.is_empty() {
                    String::new()
                } else {
                    format!(", virtual monitors: {}", self.names.join(" "))
                }
            )),
            None => match SudoVda::open().and_then(|v| v.protocol()) {
                Ok((a, b, c)) => lines.push(format!("SudoVDA: installed (protocol {a}.{b}.{c})")),
                Err(e) => lines.push(format!("SudoVDA: {e}")),
            },
        }
        match dxgi::capture_adapter(&self.adapter) {
            Ok(Some(a)) => lines.push(format!(
                "capture GPU: {} ({})",
                a.description,
                layout::vendor_name(a.vendor)
            )),
            Ok(None) => lines.push("capture GPU: none found".into()),
            Err(e) => lines.push(format!("capture GPU: {e}")),
        }
        if let Ok(screens) = self.screens() {
            for s in screens {
                lines.push(format!(
                    "{}{}{}: {}x{} at {},{}",
                    s.label,
                    if s.primary { " [primary]" } else { "" },
                    if s.ours { " [virtual]" } else { "" },
                    s.width,
                    s.height,
                    s.x,
                    s.y
                ));
            }
        }
        lines.join("\n")
    }
}
