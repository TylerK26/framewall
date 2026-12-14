//! Reading and moving screens with wlr-output-management
//! (zwlr_output_manager_v1): what wlr-randr does, without wlr-randr.

use std::collections::HashMap;

use framewall_host_api::{user_error, Result, Screen};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_output::Transform, wl_registry};
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

/// A mode: size in pixels, refresh in mHz (0: unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub refresh: i32,
}

/// One head (output) as the compositor describes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Head {
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub x: i32,
    pub y: i32,
    pub transform: Option<Transform>,
    pub scale: f64,
    /// The current mode; None for outputs with a custom mode the compositor
    /// doesn't list (Hyprland's headless outputs).
    pub mode: Option<Mode>,
    pub adaptive_sync: Option<bool>,
}

fn rotated(t: Option<Transform>) -> bool {
    matches!(t, Some(Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270))
}

/// The heads as [`Screen`]s. `ours`: framewall's virtual outputs; `sizes`:
/// the size of outputs that list no current mode.
pub fn to_screens(heads: &[Head], ours: &[String], sizes: &HashMap<String, (i32, i32)>) -> Vec<Screen> {
    let mut out = Vec::new();
    for h in heads.iter().filter(|h| h.enabled) {
        let (mut w, mut hgt) = match (h.mode, sizes.get(&h.name)) {
            (Some(m), _) => (m.width, m.height),
            (None, Some(&(w, hh))) => (w, hh),
            (None, None) => continue,
        };
        if rotated(h.transform) {
            std::mem::swap(&mut w, &mut hgt);
        }
        let scale = if h.scale > 0.0 { h.scale } else { 1.0 };
        let is_ours = ours.contains(&h.name);
        // HEADLESS-n (Sway, Hyprland), FRAMEWALL-n: a compositor's own virtual outputs.
        let other_virtual = h.name.starts_with("HEADLESS-") || h.name.starts_with("FRAMEWALL-");
        out.push(Screen {
            name: h.name.clone(),
            x: h.x,
            y: h.y,
            width: (w as f64 / scale).round() as i32,
            height: (hgt as f64 / scale).round() as i32,
            scale,
            physical: !is_ours && !other_virtual,
            primary: false,
            label: h.description.clone(),
            ours: is_ours,
        });
    }
    // No "primary" in wlr: the screen at 0,0, else the top-left one.
    if let Some(p) = out
        .iter_mut()
        .filter(|s| s.physical)
        .min_by_key(|s| (s.x != 0 || s.y != 0, s.y, s.x))
    {
        p.primary = true;
    }
    out
}

#[derive(Default)]
struct HeadState {
    proxy: Option<ZwlrOutputHeadV1>,
    head: Head,
    current_mode: Option<ObjectId>,
    finished: bool,
}

#[derive(Default)]
struct State {
    manager: Option<ZwlrOutputManagerV1>,
    heads: Vec<(ObjectId, HeadState)>,
    modes: HashMap<ObjectId, (ZwlrOutputModeV1, Mode)>,
    serial: Option<u32>,
    done: bool,
    result: Option<std::result::Result<(), String>>,
}

impl State {
    fn head(&mut self, id: &ObjectId) -> &mut HeadState {
        if let Some(i) = self.heads.iter().position(|(h, _)| h == id) {
            return &mut self.heads[i].1;
        }
        self.heads.push((id.clone(), HeadState { head: Head { scale: 1.0, ..Head::default() }, ..HeadState::default() }));
        &mut self.heads.last_mut().unwrap().1
    }
}

/// A connection to the compositor's output manager.
pub struct Outputs {
    _conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Outputs {
    pub fn connect() -> Result<Outputs> {
        let conn = crate::wayland::connect()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state).map_err(|e| user_error(format!("Wayland: {e}")))?;
        if state.manager.is_none() {
            return Err(user_error(
                "this compositor doesn't offer wlr-output-management (zwlr_output_manager_v1), which framewall needs to arrange the screens",
            ));
        }
        let mut o = Outputs { _conn: conn, queue, state };
        o.wait_done()?;
        Ok(o)
    }

    /// Waits (up to 2 s) for the compositor's `done` after a change.
    fn wait_done(&mut self) -> Result<()> {
        for i in 0..100 {
            if self.state.done {
                return Ok(());
            }
            self.queue.roundtrip(&mut self.state).map_err(|e| user_error(format!("Wayland: {e}")))?;
            if !self.state.done && i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        Err(user_error("the compositor never finished describing its outputs"))
    }

    /// Every head the compositor has, enabled or not.
    pub fn heads(&self) -> Vec<Head> {
        self.state
            .heads
            .iter()
            .filter(|(_, h)| !h.finished && h.proxy.is_some())
            .map(|(_, h)| {
                let mut head = h.head.clone();
                head.mode = h.current_mode.as_ref().and_then(|id| self.state.modes.get(id)).map(|(_, m)| *m);
                head
            })
            .collect()
    }

    /// Reads the heads again (after a change).
    pub fn refresh(&mut self) -> Result<()> {
        self.state.done = false;
        self.queue.roundtrip(&mut self.state).map_err(|e| user_error(format!("Wayland: {e}")))?;
        self.state.done = true;
        Ok(())
    }

    /// One configuration: every enabled head keeps its mode, transform and
    /// scale; the ones in `positions` move; the ones in `custom` get that
    /// custom mode (refresh in mHz) at scale 1.
    pub fn apply(&mut self, positions: &[(String, i32, i32)], custom: &[(String, Mode)]) -> Result<()> {
        for attempt in 0..3 {
            match self.try_apply(positions, custom)? {
                Some(Ok(())) => return Ok(()),
                Some(Err(e)) => return Err(user_error(format!("the compositor refused the screen arrangement: {e}"))),
                None if attempt < 2 => {
                    // Cancelled: the outputs changed meanwhile. Their new
                    // state (and serial) may already be here, or still on
                    // its way: wait a moment for it, then try again with
                    // whatever is newest.
                    self.state.done = false;
                    let _ = self.wait_done();
                }
                None => {}
            }
        }
        Err(user_error("the outputs kept changing: couldn't arrange the screens"))
    }

    fn try_apply(
        &mut self,
        positions: &[(String, i32, i32)],
        custom: &[(String, Mode)],
    ) -> Result<Option<std::result::Result<(), String>>> {
        let qh = self.queue.handle();
        let manager = self.state.manager.clone().unwrap();
        let serial = self.state.serial.unwrap_or(0);
        let config = manager.create_configuration(serial, &qh, ());
        for (_, h) in self.state.heads.iter().filter(|(_, h)| !h.finished) {
            let Some(proxy) = &h.proxy else { continue };
            if !h.head.enabled {
                config.disable_head(proxy);
                continue;
            }
            let ch = config.enable_head(proxy, &qh, ());
            if let Some((_, m)) = custom.iter().find(|(n, _)| *n == h.head.name) {
                ch.set_custom_mode(m.width, m.height, m.refresh);
                ch.set_scale(1.0);
            } else {
                if let Some((mode, _)) = h.current_mode.as_ref().and_then(|id| self.state.modes.get(id)) {
                    ch.set_mode(mode);
                }
                ch.set_scale(h.head.scale);
            }
            let (x, y) =
                positions.iter().find(|(n, _, _)| *n == h.head.name).map(|(_, x, y)| (*x, *y)).unwrap_or((h.head.x, h.head.y));
            ch.set_position(x, y);
            if let Some(t) = h.head.transform {
                ch.set_transform(t);
            }
            if let Some(a) = h.head.adaptive_sync {
                if ch.version() >= 4 {
                    ch.set_adaptive_sync(if a {
                        zwlr_output_head_v1::AdaptiveSyncState::Enabled
                    } else {
                        zwlr_output_head_v1::AdaptiveSyncState::Disabled
                    });
                }
            }
        }
        config.apply();
        self.state.result = None;
        let mut cancelled = false;
        for _ in 0..200 {
            self.queue.blocking_dispatch(&mut self.state).map_err(|e| user_error(format!("Wayland: {e}")))?;
            if let Some(r) = self.state.result.take() {
                config.destroy();
                if r.as_ref().err().map(|e| e == "cancelled").unwrap_or(false) {
                    cancelled = true;
                    break;
                }
                // Let the new state arrive before anyone reads the heads.
                self.state.done = false;
                let _ = self.wait_done();
                return Ok(Some(r));
            }
        }
        if cancelled {
            return Ok(None);
        }
        Err(user_error("the compositor didn't answer the screen arrangement"))
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            if interface == ZwlrOutputManagerV1::interface().name && state.manager.is_none() {
                state.manager = Some(registry.bind(name, version.min(4), qh, ()));
            }
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                let id = head.id();
                state.head(&id).proxy = Some(head);
            }
            zwlr_output_manager_v1::Event::Done { serial } => {
                state.serial = Some(serial);
                state.done = true;
            }
            zwlr_output_manager_v1::Event::Finished => {}
            _ => {}
        }
    }

    event_created_child!(State, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event as E;
        let id = proxy.id();
        match event {
            E::Name { name } => state.head(&id).head.name = name,
            E::Description { description } => state.head(&id).head.description = description,
            E::Mode { mode } => {
                state.modes.insert(mode.id(), (mode, Mode::default()));
            }
            E::Enabled { enabled } => {
                let h = state.head(&id);
                h.head.enabled = enabled != 0;
                if enabled == 0 {
                    h.current_mode = None;
                }
            }
            E::CurrentMode { mode } => state.head(&id).current_mode = Some(mode.id()),
            E::Position { x, y } => {
                let h = state.head(&id);
                h.head.x = x;
                h.head.y = y;
            }
            E::Transform { transform } => {
                state.head(&id).head.transform = match transform {
                    WEnum::Value(t) => Some(t),
                    WEnum::Unknown(_) => None,
                }
            }
            E::Scale { scale } => state.head(&id).head.scale = scale,
            E::AdaptiveSync { state: s } => {
                state.head(&id).head.adaptive_sync =
                    Some(matches!(s, WEnum::Value(zwlr_output_head_v1::AdaptiveSyncState::Enabled)))
            }
            E::Finished => {
                state.head(&id).finished = true;
                proxy.release();
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = proxy.id();
        let entry = state.modes.entry(id).or_insert_with(|| (proxy.clone(), Mode::default()));
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                entry.1.width = width;
                entry.1.height = height;
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => entry.1.refresh = refresh,
            zwlr_output_mode_v1::Event::Finished
                if proxy.version() >= 3 => {
                    proxy.release();
                }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.result = match event {
            zwlr_output_configuration_v1::Event::Succeeded => Some(Ok(())),
            zwlr_output_configuration_v1::Event::Failed => Some(Err("failed".into())),
            zwlr_output_configuration_v1::Event::Cancelled => Some(Err("cancelled".into())),
            _ => return,
        };
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrOutputConfigurationHeadV1,
        _: <ZwlrOutputConfigurationHeadV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(name: &str, x: i32, y: i32, w: i32, h: i32) -> Head {
        Head {
            name: name.into(),
            enabled: true,
            x,
            y,
            scale: 1.0,
            mode: Some(Mode { width: w, height: h, refresh: 60000 }),
            ..Head::default()
        }
    }

    #[test]
    fn screens_from_heads() {
        let heads = vec![
            Head { scale: 1.5, description: "BOE 0x0BCA".into(), ..head("eDP-1", 0, 0, 2880, 1800) },
            Head { transform: Some(Transform::_90), ..head("DP-1", 1920, -200, 2560, 1440) },
            Head { enabled: false, ..head("DP-2", 0, 0, 1920, 1080) },
            head("Virtual-1", 5000, 0, 1920, 1080),
            Head { mode: None, ..head("FRAMEWALL-1", 0, 2000, 0, 0) },
            Head { mode: None, ..head("HEADLESS-9", 0, 3000, 0, 0) },
        ];
        let sizes = HashMap::from([("FRAMEWALL-1".to_string(), (1920, 1080))]);
        let s = to_screens(&heads, &["Virtual-1".into()], &sizes);
        let names: Vec<&str> = s.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["eDP-1", "DP-1", "Virtual-1", "FRAMEWALL-1"]);
        assert_eq!((s[0].width, s[0].height, s[0].primary, s[0].label.as_str()), (1920, 1200, true, "BOE 0x0BCA"));
        assert_eq!((s[1].width, s[1].height, s[1].primary, s[1].physical), (1440, 2560, false, true));
        assert!(s[2].ours && !s[2].physical);
        assert!(!s[3].ours && !s[3].physical);
        assert_eq!((s[3].width, s[3].height), (1920, 1080));
    }

    #[test]
    fn primary_is_top_left_without_origin() {
        let heads = vec![head("A", 1920, 0, 1920, 1080), head("B", 100, 0, 1920, 1080), head("C", 0, 1080, 800, 600)];
        let s = to_screens(&heads, &[], &HashMap::new());
        assert_eq!(s.iter().find(|s| s.primary).unwrap().name, "B");
    }

    /// Reads (never changes) the live compositor's outputs, when there is one
    /// with wlr-output-management: `cargo test -- --ignored live_outputs`.
    #[test]
    #[ignore]
    fn live_outputs() {
        let o = Outputs::connect().unwrap();
        let heads = o.heads();
        eprintln!("{heads:#?}");
        let s = to_screens(&heads, &[], &HashMap::new());
        eprintln!("{s:#?}");
        assert!(!s.is_empty());
    }
}
