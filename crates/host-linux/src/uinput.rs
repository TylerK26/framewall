//! The headset's input on the PC, as uinput devices:
//!
//! - a pointer with absolute axes over the bounding box of all screens
//!   (compositors map such a device across the whole layout, like a VM's
//!   tablet), mouse buttons and both wheels (hi-res and notches);
//! - a keyboard with every key;
//! - an Xbox 360 pad (created when the headset's gamepad appears, removed
//!   when it goes) with rumble: a thread answers the game's effect uploads
//!   and tracks what plays.
//!
//! /dev/uinput must be writable: the udev rule scripts/linux/install.sh
//! installs gives it to the user at the seat.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use framewall_host_api::proto::input::pad;
use framewall_host_api::{user_error, GamepadState, InputSink, MouseButton, Result, Screen};

// ---- linux/input-event-codes.h, linux/uinput.h --------------------------------------

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_FF: u16 = 0x15;
pub const EV_UINPUT: u16 = 0x0101;
pub const SYN_REPORT: u16 = 0;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0b;
pub const REL_HWHEEL_HI_RES: u16 = 0x0c;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_Z: u16 = 0x02;
pub const ABS_RX: u16 = 0x03;
pub const ABS_RY: u16 = 0x04;
pub const ABS_RZ: u16 = 0x05;
pub const ABS_HAT0X: u16 = 0x10;
pub const ABS_HAT0Y: u16 = 0x11;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_A: u16 = 0x130;
pub const BTN_B: u16 = 0x131;
pub const BTN_X: u16 = 0x133;
pub const BTN_Y: u16 = 0x134;
pub const BTN_TL: u16 = 0x136;
pub const BTN_TR: u16 = 0x137;
pub const BTN_SELECT: u16 = 0x13a;
pub const BTN_START: u16 = 0x13b;
pub const BTN_MODE: u16 = 0x13c;
pub const BTN_THUMBL: u16 = 0x13d;
pub const BTN_THUMBR: u16 = 0x13e;
pub const FF_RUMBLE: u16 = 0x50;
pub const FF_GAIN: u16 = 0x60;
pub const UI_FF_UPLOAD: u16 = 1;
pub const UI_FF_ERASE: u16 = 2;
const BUS_USB: u16 = 0x03;
const BUS_VIRTUAL: u16 = 0x06;

/// The absolute pointer's range (0..=ABS_MAX on both axes).
pub const ABS_MAX: i32 = 65535;

const fn ioc(dir: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | ((b'U' as u64) << 8) | nr
}
const W: u64 = 1;
const RW: u64 = 3;
pub const UI_DEV_CREATE: u64 = ioc(0, 1, 0);
pub const UI_DEV_DESTROY: u64 = ioc(0, 2, 0);
pub const UI_DEV_SETUP: u64 = ioc(W, 3, std::mem::size_of::<UinputSetup>() as u64);
pub const UI_ABS_SETUP: u64 = ioc(W, 4, std::mem::size_of::<UinputAbsSetup>() as u64);
pub const UI_SET_EVBIT: u64 = ioc(W, 100, 4);
pub const UI_SET_KEYBIT: u64 = ioc(W, 101, 4);
pub const UI_SET_RELBIT: u64 = ioc(W, 102, 4);
pub const UI_SET_ABSBIT: u64 = ioc(W, 103, 4);
pub const UI_SET_FFBIT: u64 = ioc(W, 107, 4);
pub const UI_BEGIN_FF_UPLOAD: u64 = ioc(RW, 200, std::mem::size_of::<UinputFfUpload>() as u64);
pub const UI_END_FF_UPLOAD: u64 = ioc(W, 201, std::mem::size_of::<UinputFfUpload>() as u64);
pub const UI_BEGIN_FF_ERASE: u64 = ioc(RW, 202, std::mem::size_of::<UinputFfErase>() as u64);
pub const UI_END_FF_ERASE: u64 = ioc(W, 203, std::mem::size_of::<UinputFfErase>() as u64);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    absinfo: AbsInfo,
}

/// struct ff_effect (64-bit layout: the union holds a pointer).
#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    type_: u16,
    id: i16,
    direction: u16,
    trigger: [u16; 2],
    replay_length: u16,
    replay_delay: u16,
    _pad: u16,
    u: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputFfUpload {
    request_id: u32,
    retval: i32,
    effect: FfEffect,
    old: FfEffect,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UinputFfErase {
    request_id: u32,
    retval: i32,
    effect_id: u32,
}

/// struct input_event: timeval, type, code, value.
pub const EVENT_SIZE: usize = 24;

/// Events as the bytes uinput reads (time left 0: the kernel stamps them).
pub fn encode(events: &[(u16, u16, i32)], out: &mut Vec<u8>) {
    for &(t, c, v) in events {
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&t.to_ne_bytes());
        out.extend_from_slice(&c.to_ne_bytes());
        out.extend_from_slice(&v.to_ne_bytes());
    }
}

pub fn decode(buf: &[u8]) -> Vec<(u16, u16, i32)> {
    buf.as_chunks::<EVENT_SIZE>().0.iter()
        .map(|e| {
            (
                u16::from_ne_bytes([e[16], e[17]]),
                u16::from_ne_bytes([e[18], e[19]]),
                i32::from_ne_bytes([e[20], e[21], e[22], e[23]]),
            )
        })
        .collect()
}

// ---- one device --------------------------------------------------------------

struct Device {
    fd: Arc<OwnedFd>,
    buf: Vec<u8>,
}

fn ioctl_int(fd: &OwnedFd, req: u64, v: i32) -> std::io::Result<()> {
    if unsafe { libc::ioctl(fd.as_raw_fd(), req as _, v as libc::c_int) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_ptr<T>(fd: &OwnedFd, req: u64, v: *mut T) -> std::io::Result<()> {
    if unsafe { libc::ioctl(fd.as_raw_fd(), req as _, v) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

struct Spec<'a> {
    name: &'a str,
    id: InputId,
    keys: Vec<u16>,
    rels: Vec<u16>,
    abs: Vec<(u16, AbsInfo)>,
    rumble: bool,
}

impl Device {
    fn create(spec: &Spec) -> Result<Device> {
        let path = c"/dev/uinput";
        let flags = libc::O_NONBLOCK | libc::O_CLOEXEC | if spec.rumble { libc::O_RDWR } else { libc::O_WRONLY };
        let raw = unsafe { libc::open(path.as_ptr(), flags) };
        if raw < 0 {
            let e = std::io::Error::last_os_error();
            return Err(match e.kind() {
                std::io::ErrorKind::PermissionDenied => user_error(
                    "no permission for /dev/uinput, so the headset's mouse, keys and gamepad can't reach this PC \
                     (run scripts/linux/install.sh: it installs a udev rule giving it to you; then log out and in)",
                ),
                std::io::ErrorKind::NotFound => {
                    user_error("/dev/uinput doesn't exist (load the uinput module: sudo modprobe uinput)")
                }
                _ => user_error(format!("can't open /dev/uinput: {e}")),
            });
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let setup = || -> std::io::Result<()> {
            if !spec.keys.is_empty() {
                ioctl_int(&fd, UI_SET_EVBIT, EV_KEY as i32)?;
                for k in &spec.keys {
                    ioctl_int(&fd, UI_SET_KEYBIT, *k as i32)?;
                }
            }
            if !spec.rels.is_empty() {
                ioctl_int(&fd, UI_SET_EVBIT, EV_REL as i32)?;
                for r in &spec.rels {
                    ioctl_int(&fd, UI_SET_RELBIT, *r as i32)?;
                }
            }
            if !spec.abs.is_empty() {
                ioctl_int(&fd, UI_SET_EVBIT, EV_ABS as i32)?;
                for (code, info) in &spec.abs {
                    ioctl_int(&fd, UI_SET_ABSBIT, *code as i32)?;
                    let mut s = UinputAbsSetup { code: *code, absinfo: *info };
                    ioctl_ptr(&fd, UI_ABS_SETUP, &mut s)?;
                }
            }
            if spec.rumble {
                ioctl_int(&fd, UI_SET_EVBIT, EV_FF as i32)?;
                ioctl_int(&fd, UI_SET_FFBIT, FF_RUMBLE as i32)?;
                ioctl_int(&fd, UI_SET_FFBIT, FF_GAIN as i32)?;
            }
            let mut s = UinputSetup { id: spec.id, name: [0; 80], ff_effects_max: if spec.rumble { 16 } else { 0 } };
            let n = spec.name.len().min(79);
            s.name[..n].copy_from_slice(&spec.name.as_bytes()[..n]);
            ioctl_ptr(&fd, UI_DEV_SETUP, &mut s)?;
            ioctl_int(&fd, UI_DEV_CREATE, 0)?;
            Ok(())
        };
        setup().map_err(|e| user_error(format!("can't create the uinput device \"{}\": {e}", spec.name)))?;
        Ok(Device { fd: Arc::new(fd), buf: Vec::with_capacity(EVENT_SIZE * 8) })
    }

    /// Writes the events and a SYN_REPORT.
    fn send(&mut self, events: &[(u16, u16, i32)]) {
        if events.is_empty() {
            return;
        }
        self.buf.clear();
        encode(events, &mut self.buf);
        encode(&[(EV_SYN, SYN_REPORT, 0)], &mut self.buf);
        let mut off = 0;
        while off < self.buf.len() {
            let n = unsafe {
                libc::write(self.fd.as_raw_fd(), self.buf[off..].as_ptr() as *const libc::c_void, self.buf.len() - off)
            };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("uinput: {e}");
                return;
            }
            off += n as usize;
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = ioctl_int(&self.fd, UI_DEV_DESTROY, 0);
    }
}

// ---- rumble --------------------------------------------------------------------

#[derive(Default)]
struct Rumble {
    /// effect id -> (strong, weak, length)
    effects: HashMap<i16, (u16, u16, Duration)>,
    /// effect id -> until (None: forever)
    playing: HashMap<i16, Option<Instant>>,
    gain: u32,
    current: (u16, u16),
    reported: (u16, u16),
}

impl Rumble {
    fn new() -> Rumble {
        Rumble { gain: 0xffff, ..Rumble::default() }
    }

    /// An EV_FF event: play (value > 0 = repeat count) or stop an effect, or set the gain.
    fn event(&mut self, code: u16, value: i32, now: Instant) {
        if code == FF_GAIN {
            self.gain = value.clamp(0, 0xffff) as u32;
            return;
        }
        let id = code as i16;
        if value > 0 {
            if let Some(&(_, _, len)) = self.effects.get(&id) {
                let until = (!len.is_zero()).then(|| now + len * value as u32);
                self.playing.insert(id, until);
            }
        } else {
            self.playing.remove(&id);
        }
    }

    fn upload(&mut self, id: i16, strong: u16, weak: u16, length_ms: u16) {
        self.effects.insert(id, (strong, weak, Duration::from_millis(length_ms as u64)));
    }

    fn erase(&mut self, id: i16) {
        self.effects.remove(&id);
        self.playing.remove(&id);
    }

    /// The strength now (the strongest playing effect per motor).
    fn update(&mut self, now: Instant) -> (u16, u16) {
        self.playing.retain(|_, until| until.map(|u| u > now).unwrap_or(true));
        let (mut s, mut w) = (0u32, 0u32);
        for id in self.playing.keys() {
            if let Some(&(es, ew, _)) = self.effects.get(id) {
                s = s.max(es as u32);
                w = w.max(ew as u32);
            }
        }
        self.current = ((s * self.gain / 0xffff) as u16, (w * self.gain / 0xffff) as u16);
        self.current
    }

    fn take(&mut self) -> Option<(u16, u16)> {
        (self.current != self.reported).then(|| {
            self.reported = self.current;
            self.current
        })
    }
}

/// Answers the pad's force-feedback requests until stopped.
fn rumble_thread(fd: Arc<OwnedFd>, rumble: Arc<Mutex<Rumble>>, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; EVENT_SIZE * 16];
    while !stop.load(Ordering::Relaxed) {
        let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut p, 1, 20) };
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        let now = Instant::now();
        let mut r = rumble.lock().unwrap();
        if n > 0 {
            for (t, code, value) in decode(&buf[..n as usize]) {
                match (t, code) {
                    (EV_UINPUT, UI_FF_UPLOAD) => {
                        let mut up: UinputFfUpload = unsafe { std::mem::zeroed() };
                        up.request_id = value as u32;
                        if ioctl_ptr(&fd, UI_BEGIN_FF_UPLOAD, &mut up).is_ok() {
                            if up.effect.type_ == FF_RUMBLE {
                                let u = up.effect.u[0];
                                let strong = (u & 0xffff) as u16;
                                let weak = ((u >> 16) & 0xffff) as u16;
                                r.upload(up.effect.id, strong, weak, up.effect.replay_length);
                                up.retval = 0;
                            } else {
                                up.retval = -libc::EINVAL;
                            }
                            let _ = ioctl_ptr(&fd, UI_END_FF_UPLOAD, &mut up);
                        }
                    }
                    (EV_UINPUT, UI_FF_ERASE) => {
                        let mut er = UinputFfErase { request_id: value as u32, ..Default::default() };
                        if ioctl_ptr(&fd, UI_BEGIN_FF_ERASE, &mut er).is_ok() {
                            r.erase(er.effect_id as i16);
                            er.retval = 0;
                            let _ = ioctl_ptr(&fd, UI_END_FF_ERASE, &mut er);
                        }
                    }
                    (EV_FF, _) => r.event(code, value, now),
                    _ => {}
                }
            }
        }
        r.update(now);
    }
}

struct Pad {
    dev: Device,
    state: GamepadState,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Pad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The pad's events for a change of state (all of it if `old` is None).
pub fn pad_events(old: Option<&GamepadState>, new: &GamepadState) -> Vec<(u16, u16, i32)> {
    const BUTTONS: [(u16, u16); 11] = [
        (pad::A, BTN_A),
        (pad::B, BTN_B),
        (pad::X, BTN_X),
        (pad::Y, BTN_Y),
        (pad::LB, BTN_TL),
        (pad::RB, BTN_TR),
        (pad::BACK, BTN_SELECT),
        (pad::START, BTN_START),
        (pad::GUIDE, BTN_MODE),
        (pad::LS, BTN_THUMBL),
        (pad::RS, BTN_THUMBR),
    ];
    fn hat(b: u16, neg: u16, pos: u16) -> i32 {
        (b & pos != 0) as i32 - (b & neg != 0) as i32
    }
    // evdev sticks: up = negative.
    fn inv(v: i16) -> i32 {
        (-(v as i32)).clamp(-32768, 32767)
    }
    let axes = |s: &GamepadState| {
        [
            (ABS_X, s.lx as i32),
            (ABS_Y, inv(s.ly)),
            (ABS_RX, s.rx as i32),
            (ABS_RY, inv(s.ry)),
            (ABS_Z, s.lt as i32),
            (ABS_RZ, s.rt as i32),
            (ABS_HAT0X, hat(s.buttons, pad::LEFT, pad::RIGHT)),
            (ABS_HAT0Y, hat(s.buttons, pad::UP, pad::DOWN)),
        ]
    };
    let mut ev = Vec::new();
    for (bit, code) in BUTTONS {
        let now = new.buttons & bit != 0;
        if old.map(|o| (o.buttons & bit != 0) != now).unwrap_or(true) {
            ev.push((EV_KEY, code, now as i32));
        }
    }
    let new_axes = axes(new);
    let old_axes = old.map(axes);
    for (i, (code, v)) in new_axes.iter().enumerate() {
        if old_axes.map(|o| o[i].1 != *v).unwrap_or(true) {
            ev.push((EV_ABS, *code, *v));
        }
    }
    ev
}

// ---- the input sink -----------------------------------------------------------

pub struct Uinput {
    pointer: Device,
    keyboard: Device,
    pad: Option<Pad>,
    rumble: Arc<Mutex<Rumble>>,
    /// Bounding box of all screens.
    bbox: (i32, i32, i32, i32),
    wheel: (i32, i32),
    keys: Vec<u16>,
    buttons: Vec<u16>,
}

/// A desktop position to the absolute pointer's range.
pub fn to_abs(v: i32, origin: i32, size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    // centre of the pixel: libinput maps value * size / (ABS_MAX + 1)
    let p = (v - origin).clamp(0, size - 1) as i64;
    (((2 * p + 1) * (ABS_MAX as i64 + 1)) / (2 * size as i64)).clamp(0, ABS_MAX as i64) as i32
}

/// Wheel: hi-res units (120 per notch) plus whole notches.
pub fn wheel(acc: &mut i32, v: i16) -> (i32, i32) {
    *acc += v as i32;
    let notches = *acc / 120;
    *acc -= notches * 120;
    (v as i32, notches)
}

pub fn open() -> Result<Box<dyn InputSink>> {
    let id = InputId { bustype: BUS_VIRTUAL, vendor: 0x1209, product: 0xf7a1, version: 1 };
    let abs = AbsInfo { minimum: 0, maximum: ABS_MAX, ..AbsInfo::default() };
    let pointer = Device::create(&Spec {
        name: "framewall pointer",
        id,
        keys: vec![BTN_LEFT, BTN_RIGHT, BTN_MIDDLE],
        rels: vec![REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES],
        abs: vec![(ABS_X, abs), (ABS_Y, abs)],
        rumble: false,
    })?;
    // Every keyboard key; not BTN_* (0x100-0x15f) or BTN_TRIGGER_HAPPY
    // (0x2c0-): those would make it look like a joystick.
    let keys: Vec<u16> = (1..0x100).chain(0x160..0x2c0).collect();
    let keyboard = Device::create(&Spec {
        name: "framewall keyboard",
        id: InputId { product: 0xf7a2, ..id },
        keys,
        rels: vec![],
        abs: vec![],
        rumble: false,
    })?;
    Ok(Box::new(Uinput {
        pointer,
        keyboard,
        pad: None,
        rumble: Arc::new(Mutex::new(Rumble::new())),
        bbox: (0, 0, 1920, 1080),
        wheel: (0, 0),
        keys: Vec::new(),
        buttons: Vec::new(),
    }))
}

fn create_pad(rumble: Arc<Mutex<Rumble>>) -> Result<Pad> {
    let stick = AbsInfo { minimum: -32768, maximum: 32767, fuzz: 16, flat: 128, ..AbsInfo::default() };
    let trigger = AbsInfo { minimum: 0, maximum: 255, ..AbsInfo::default() };
    let hat = AbsInfo { minimum: -1, maximum: 1, ..AbsInfo::default() };
    let dev = Device::create(&Spec {
        name: "Microsoft X-Box 360 pad",
        id: InputId { bustype: BUS_USB, vendor: 0x045e, product: 0x028e, version: 0x110 },
        keys: vec![
            BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_SELECT, BTN_START, BTN_MODE, BTN_THUMBL, BTN_THUMBR,
        ],
        rels: vec![],
        abs: vec![
            (ABS_X, stick),
            (ABS_Y, stick),
            (ABS_RX, stick),
            (ABS_RY, stick),
            (ABS_Z, trigger),
            (ABS_RZ, trigger),
            (ABS_HAT0X, hat),
            (ABS_HAT0Y, hat),
        ],
        rumble: true,
    })?;
    *rumble.lock().unwrap() = Rumble::new();
    let stop = Arc::new(AtomicBool::new(false));
    let (fd, s2) = (dev.fd.clone(), stop.clone());
    let thread = std::thread::Builder::new()
        .name("framewall-rumble".into())
        .spawn(move || rumble_thread(fd, rumble, s2))?;
    Ok(Pad { dev, state: GamepadState::default(), stop, thread: Some(thread) })
}

impl InputSink for Uinput {
    fn set_screens(&mut self, screens: &[Screen]) {
        if screens.is_empty() {
            return;
        }
        let x0 = screens.iter().map(|s| s.x).min().unwrap();
        let y0 = screens.iter().map(|s| s.y).min().unwrap();
        let x1 = screens.iter().map(|s| s.right()).max().unwrap();
        let y1 = screens.iter().map(|s| s.bottom()).max().unwrap();
        self.bbox = (x0, y0, x1 - x0, y1 - y0);
    }

    fn mouse_move(&mut self, x: i32, y: i32) {
        let (bx, by, bw, bh) = self.bbox;
        self.pointer.send(&[(EV_ABS, ABS_X, to_abs(x, bx, bw)), (EV_ABS, ABS_Y, to_abs(y, by, bh))]);
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
        };
        self.buttons.retain(|b| *b != code);
        if down {
            self.buttons.push(code);
        }
        self.pointer.send(&[(EV_KEY, code, down as i32)]);
    }

    fn scroll(&mut self, vertical: i16, horizontal: i16) {
        let mut ev = Vec::new();
        if vertical != 0 {
            let (hi, n) = wheel(&mut self.wheel.0, vertical);
            ev.push((EV_REL, REL_WHEEL_HI_RES, hi));
            if n != 0 {
                ev.push((EV_REL, REL_WHEEL, n));
            }
        }
        if horizontal != 0 {
            let (hi, n) = wheel(&mut self.wheel.1, horizontal);
            ev.push((EV_REL, REL_HWHEEL_HI_RES, hi));
            if n != 0 {
                ev.push((EV_REL, REL_HWHEEL, n));
            }
        }
        self.pointer.send(&ev);
    }

    fn key(&mut self, code: u16, down: bool) {
        if code == 0 || code >= 0x2c0 || (0x100..0x160).contains(&code) {
            return;
        }
        self.keys.retain(|k| *k != code);
        if down {
            self.keys.push(code);
        }
        self.keyboard.send(&[(EV_KEY, code, down as i32)]);
    }

    fn gamepad(&mut self, state: Option<GamepadState>) {
        let Some(state) = state else {
            self.pad = None;
            *self.rumble.lock().unwrap() = Rumble::new();
            return;
        };
        if self.pad.is_none() {
            match create_pad(self.rumble.clone()) {
                Ok(mut p) => {
                    let ev = pad_events(None, &state);
                    p.dev.send(&ev);
                    p.state = state;
                    self.pad = Some(p);
                }
                Err(e) => log::warn!("{e}"),
            }
            return;
        }
        let p = self.pad.as_mut().unwrap();
        let ev = pad_events(Some(&p.state), &state);
        p.dev.send(&ev);
        p.state = state;
    }

    fn take_rumble(&mut self) -> Option<(u16, u16)> {
        self.pad.as_ref()?;
        self.rumble.lock().unwrap().take()
    }

    fn release_all(&mut self) {
        let keys: Vec<(u16, u16, i32)> = self.keys.drain(..).map(|k| (EV_KEY, k, 0)).collect();
        self.keyboard.send(&keys);
        let buttons: Vec<(u16, u16, i32)> = self.buttons.drain(..).map(|b| (EV_KEY, b, 0)).collect();
        self.pointer.send(&buttons);
        if let Some(p) = self.pad.as_mut() {
            let rest = GamepadState::default();
            let ev = pad_events(Some(&p.state), &rest);
            p.dev.send(&ev);
            p.state = rest;
        }
        self.wheel = (0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers() {
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
        assert_eq!(std::mem::size_of::<FfEffect>(), 48);
        assert_eq!(std::mem::size_of::<UinputFfUpload>(), 104);
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_DEV_SETUP, 0x405c5503);
        assert_eq!(UI_ABS_SETUP, 0x401c5504);
        assert_eq!(UI_SET_EVBIT, 0x40045564);
        assert_eq!(UI_SET_KEYBIT, 0x40045565);
        assert_eq!(UI_SET_FFBIT, 0x4004556b);
        assert_eq!(UI_BEGIN_FF_UPLOAD, 0xc06855c8);
        assert_eq!(UI_END_FF_UPLOAD, 0x406855c9);
        assert_eq!(UI_BEGIN_FF_ERASE, 0xc00c55ca);
        assert_eq!(UI_END_FF_ERASE, 0x400c55cb);
    }

    #[test]
    fn event_bytes() {
        let mut b = Vec::new();
        encode(&[(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)], &mut b);
        assert_eq!(b.len(), 2 * EVENT_SIZE);
        assert_eq!(&b[16..24], &[1, 0, 30, 0, 1, 0, 0, 0]);
        assert_eq!(decode(&b), [(EV_KEY, 30, 1), (EV_SYN, 0, 0)]);
    }

    #[test]
    fn absolute_mapping() {
        // 3 screens side by side, from -1920
        assert_eq!(to_abs(-1920, -1920, 5760), 5);
        assert_eq!(to_abs(3839, -1920, 5760), ABS_MAX - 5);
        // libinput's transform back to pixels lands in the same pixel
        for px in [0, 1, 959, 1920, 5759] {
            let v = to_abs(px - 1920, -1920, 5760) as i64;
            assert_eq!(v * 5760 / (ABS_MAX as i64 + 1), px as i64);
        }
        assert_eq!(to_abs(-5000, 0, 100), 327);
        assert_eq!(to_abs(10, 0, 0), 0);
    }

    #[test]
    fn wheel_notches() {
        let mut acc = 0;
        assert_eq!(wheel(&mut acc, 60), (60, 0));
        assert_eq!(wheel(&mut acc, 60), (60, 1));
        assert_eq!(wheel(&mut acc, -240), (-240, -2));
        assert_eq!(acc, 0);
    }

    #[test]
    fn pad_changes() {
        let s = GamepadState { buttons: pad::A | pad::UP | pad::RIGHT, lt: 255, ly: 32767, lx: -32768, ..Default::default() };
        let all = pad_events(None, &s);
        assert_eq!(all.len(), 11 + 8);
        assert!(all.contains(&(EV_KEY, BTN_A, 1)));
        assert!(all.contains(&(EV_KEY, BTN_B, 0)));
        assert!(all.contains(&(EV_ABS, ABS_Y, -32767)));
        assert!(all.contains(&(EV_ABS, ABS_X, -32768)));
        assert!(all.contains(&(EV_ABS, ABS_Z, 255)));
        assert!(all.contains(&(EV_ABS, ABS_HAT0X, 1)));
        assert!(all.contains(&(EV_ABS, ABS_HAT0Y, -1)));
        let s2 = GamepadState { buttons: pad::A | pad::DOWN, ly: -32768, ..s };
        let d = pad_events(Some(&s), &s2);
        assert_eq!(d, [(EV_ABS, ABS_Y, 32767), (EV_ABS, ABS_HAT0X, 0), (EV_ABS, ABS_HAT0Y, 1)]);
        assert!(pad_events(Some(&s2), &s2).is_empty());
    }

    #[test]
    fn rumble_effects() {
        let t0 = Instant::now();
        let mut r = Rumble::new();
        r.upload(0, 40000, 1000, 100);
        r.upload(1, 0, 60000, 0);
        assert_eq!(r.update(t0), (0, 0));
        assert_eq!(r.take(), None);
        r.event(0, 1, t0);
        r.event(1, 1, t0);
        assert_eq!(r.update(t0), (40000, 60000));
        assert_eq!(r.take(), Some((40000, 60000)));
        assert_eq!(r.take(), None);
        // effect 0 runs out after 100 ms; effect 1 (length 0) plays until stopped
        assert_eq!(r.update(t0 + Duration::from_millis(150)), (0, 60000));
        r.event(FF_GAIN, 0x7fff, t0);
        assert_eq!(r.update(t0 + Duration::from_millis(150)), (0, 29999));
        r.event(1, 0, t0);
        assert_eq!(r.update(t0 + Duration::from_millis(150)), (0, 0));
        r.event(0, 1, t0);
        r.erase(0);
        assert_eq!(r.update(t0), (0, 0));
        assert_eq!(r.take(), Some((0, 0)));
    }
}
