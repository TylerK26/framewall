//! KWin: zkde_screencast_unstable_v1 `stream_region` (version 3+) records a
//! region of the desktop, pointer included, as one PipeWire stream.
//!
//! KWin only offers the interface to programs whose .desktop file lists it
//! (X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1); `framewall
//! install` writes that file.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

use framewall_host_api::Rect;

use crate::pw::Target;

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, missing_docs, clippy::all)]
pub mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/zkde-screencast-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/zkde-screencast-unstable-v1.xml");
}

use protocol::zkde_screencast_stream_unstable_v1 as stream_v1;
use protocol::zkde_screencast_unstable_v1 as screencast_v1;

#[derive(Default)]
struct State {
    node: Option<u32>,
    serial: Option<u64>,
    failed: Option<String>,
    closed: bool,
}

pub struct KWinStream {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    stream: stream_v1::ZkdeScreencastStreamUnstableV1,
    screencast: screencast_v1::ZkdeScreencastUnstableV1,
}

impl KWinStream {
    /// Asks KWin to record `region` (logical pixels); returns the stream and
    /// the PipeWire node to read.
    pub fn start(region: Rect) -> Result<(KWinStream, Target)> {
        let conn = Connection::connect_to_env().context("connecting to KWin")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let screencast: screencast_v1::ZkdeScreencastUnstableV1 = globals.bind(&qh, 3..=6, ()).map_err(|_| {
            anyhow::anyhow!(
                "KWin doesn't let framewall record the screen (zkde_screencast_unstable_v1 version 3+ is missing): \
                 run `framewall install` again, then log out and back in"
            )
        })?;
        let stream = screencast.stream_region(region.x, region.y, region.w as u32, region.h as u32, 1.0, 2, &qh, ());
        let mut state = State::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            conn.flush()?;
            if let Some(guard) = queue.prepare_read() {
                let mut p = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut p, 1, 100) } > 0 {
                    let _ = guard.read();
                }
            }
            queue.dispatch_pending(&mut state)?;
            if let Some(e) = state.failed.take() {
                bail!("KWin couldn't record {}x{}+{}+{}: {e}", region.w, region.h, region.x, region.y);
            }
            if state.closed {
                bail!("KWin closed the recording");
            }
            // Version 6 sends the object serial; older ones the node id.
            if let Some(s) = state.serial {
                let k = KWinStream { conn, queue, state, stream, screencast };
                return Ok((k, Target::Serial(s)));
            }
            // (Version 6 may send both: give the serial a second.)
            let serial_wait = screencast.version() >= 6 && Instant::now() + Duration::from_secs(4) < deadline;
            if let Some(n) = state.node.filter(|_| !serial_wait) {
                let k = KWinStream { conn, queue, state, stream, screencast };
                return Ok((k, Target::Node(n)));
            }
            if Instant::now() > deadline {
                bail!("KWin didn't start the recording within 5 s");
            }
        }
    }

    /// Handles KWin's events without waiting; Err once it stops recording.
    pub fn poll(&mut self) -> Result<()> {
        self.conn.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            let mut p = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, 0) } > 0 {
                let _ = guard.read();
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        if self.state.closed {
            bail!("KWin stopped the recording");
        }
        if let Some(e) = self.state.failed.take() {
            bail!("KWin's recording failed: {e}");
        }
        Ok(())
    }
}

use wayland_client::Proxy;

impl Drop for KWinStream {
    fn drop(&mut self) {
        self.stream.close();
        if self.screencast.version() >= 1 {
            self.screencast.destroy();
        }
        let _ = self.conn.flush();
    }
}

impl Dispatch<stream_v1::ZkdeScreencastStreamUnstableV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &stream_v1::ZkdeScreencastStreamUnstableV1,
        event: stream_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            stream_v1::Event::Created { node } => state.node = Some(node),
            stream_v1::Event::Serial { object_serial_hi, object_serial_low } => {
                state.serial = Some(((object_serial_hi as u64) << 32) | object_serial_low as u64)
            }
            stream_v1::Event::Failed { error } => state.failed = Some(error),
            stream_v1::Event::Closed => state.closed = true,
        }
    }
}

impl Dispatch<screencast_v1::ZkdeScreencastUnstableV1, ()> for State {
    fn event(_: &mut Self, _: &screencast_v1::ZkdeScreencastUnstableV1, _: screencast_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
