//! GNOME: Mutter's own ScreenCast D-Bus API records an area of the desktop,
//! pointer included, as one PipeWire stream (no portal dialog). The
//! recording lasts as long as the session (and this D-Bus connection).

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

use framewall_host_api::Rect;

use crate::pw::Target;

const BUS: &str = "org.gnome.Mutter.ScreenCast";
const CURSOR_EMBEDDED: u32 = 1;

pub struct MutterSession {
    conn: Connection,
    session: OwnedObjectPath,
}

impl MutterSession {
    /// Records `region` (logical pixels). For testing on other compositors
    /// that implement this API (niri), FRAMEWALL_MUTTER_MONITOR=<connector>
    /// records that monitor instead (RecordMonitor).
    pub fn start(region: Rect) -> Result<(MutterSession, Target)> {
        let conn = Connection::session().context("connecting to the session bus")?;
        let sc = Proxy::new(&conn, BUS, "/org/gnome/Mutter/ScreenCast", "org.gnome.Mutter.ScreenCast")?;
        let session: OwnedObjectPath = sc
            .call("CreateSession", &(HashMap::<&str, Value>::new(),))
            .context("Mutter ScreenCast CreateSession (is this GNOME?)")?;
        let ms = MutterSession { conn, session };
        let sp = Proxy::new(&ms.conn, BUS, ms.session.clone(), "org.gnome.Mutter.ScreenCast.Session")?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("cursor-mode", Value::U32(CURSOR_EMBEDDED));
        let stream: OwnedObjectPath = match std::env::var("FRAMEWALL_MUTTER_MONITOR") {
            Ok(connector) => sp.call("RecordMonitor", &(connector.as_str(), props))?,
            Err(_) => sp
                .call("RecordArea", &(region.x, region.y, region.w, region.h, props))
                .with_context(|| format!("Mutter couldn't record {}x{}+{}+{}", region.w, region.h, region.x, region.y))?,
        };
        let st = Proxy::new(&ms.conn, BUS, stream.clone(), "org.gnome.Mutter.ScreenCast.Stream")?;
        let signals = st.receive_signal("PipeWireStreamAdded")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for msg in signals {
                if let Ok((node,)) = msg.body().deserialize::<(u32,)>() {
                    let _ = tx.send(node);
                    break;
                }
            }
        });
        sp.call::<_, _, ()>("Start", &()).context("Mutter ScreenCast Start")?;
        let node = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("Mutter didn't announce the PipeWire stream within 5 s"))?;
        log::info!("Mutter: recording on PipeWire node {node}");
        Ok((ms, Target::Node(node)))
    }
}

impl Drop for MutterSession {
    fn drop(&mut self) {
        if let Ok(sp) = Proxy::new(&self.conn, BUS, self.session.clone(), "org.gnome.Mutter.ScreenCast.Session") {
            let _ = sp.call::<_, _, ()>("Stop", &());
        }
    }
}
