//! A thread running a PipeWire main loop. PipeWire objects can't leave the
//! thread that made them, so work is sent to it as jobs; what a job makes
//! (streams and their listeners) is kept in [`Ctx::keep`] until the thread
//! stops (on drop).

use std::any::Any;
use std::cell::RefCell;
use std::sync::mpsc;
use std::thread::JoinHandle;

use framewall_host_api::{user_error, Result};
use pipewire as pw;

pub struct Ctx {
    pub mainloop: pw::main_loop::MainLoopRc,
    pub core: pw::core::CoreRc,
    /// Objects to keep alive until the thread stops.
    pub keep: RefCell<Vec<Box<dyn Any>>>,
}

type Job = Box<dyn FnOnce(&Ctx) + Send>;

pub struct PwThread {
    tx: Option<pw::channel::Sender<Option<Job>>>,
    thread: Option<JoinHandle<()>>,
}

impl PwThread {
    pub fn spawn(name: &str) -> Result<PwThread> {
        let (tx, rx) = pw::channel::channel::<Option<Job>>();
        let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
        let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
            pw::init();
            let setup = || -> std::result::Result<Ctx, pw::Error> {
                let mainloop = pw::main_loop::MainLoopRc::new(None)?;
                let context = pw::context::ContextRc::new(&mainloop, None)?;
                let core = context.connect_rc(None)?;
                Ok(Ctx { mainloop, core, keep: RefCell::new(Vec::new()) })
            };
            let ctx = match setup() {
                Ok(c) => c,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let ctx = std::rc::Rc::new(ctx);
            let c2 = ctx.clone();
            let _attached = rx.attach(ctx.mainloop.loop_(), move |job: Option<Job>| match job {
                Some(job) => job(&c2),
                None => c2.mainloop.quit(),
            });
            let _ = ready_tx.send(Ok(()));
            ctx.mainloop.run();
            ctx.keep.borrow_mut().clear();
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(PwThread { tx: Some(tx), thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(user_error(format!("can't connect to PipeWire: {e}")))
            }
            Err(_) => {
                let _ = thread.join();
                Err(user_error("the PipeWire thread stopped"))
            }
        }
    }

    /// Runs `job` on the PipeWire thread.
    pub fn run(&self, job: impl FnOnce(&Ctx) + Send + 'static) -> Result<()> {
        self.tx
            .as_ref()
            .unwrap()
            .send(Some(Box::new(job)))
            .map_err(|_| user_error("the PipeWire thread stopped"))
    }
}

impl Drop for PwThread {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A serialized SPA pod.
pub fn pod_bytes(obj: pw::spa::pod::Object) -> Vec<u8> {
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .expect("serializing a pod")
    .0
    .into_inner()
}
