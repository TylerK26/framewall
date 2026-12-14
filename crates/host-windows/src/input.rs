//! The headset's input on Windows: SendInput for the mouse (absolute, over
//! the whole virtual desktop) and keys (scan codes), and ViGEmBus for the
//! gamepad (an Xbox 360 controller), with its rumble sent back.

use std::sync::{Arc, Mutex};

use framewall_host_api::{GamepadState, InputSink, MouseButton, Screen};
use log::{info, warn};
use vigem_client::{Client, TargetId, XGamepad, Xbox360Wired};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::layout::{absolute_coord, key_scan, xinput_buttons};

struct Pad {
    target: Xbox360Wired<Client>,
    notify: Option<std::thread::JoinHandle<()>>,
}

// The ViGEm client is a device handle, used from one thread at a time.
unsafe impl Send for Pad {}

pub struct WinInput {
    /// The virtual desktop: x, y, width, height.
    desktop: (i32, i32, i32, i32),
    keys: Vec<u16>,
    buttons: Vec<MouseButton>,
    pad: Option<Pad>,
    /// ViGEmBus isn't there (already said so).
    no_vigem: bool,
    rumble: Arc<Mutex<Option<(u16, u16)>>>,
}

fn virtual_desktop() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn send(inputs: &[INPUT]) {
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if (n as usize) < inputs.len() {
        // Blocked (e.g. UIPI: a window of an elevated program has focus).
        log::debug!("SendInput sent {n} of {}", inputs.len());
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

impl WinInput {
    pub fn new() -> WinInput {
        crate::win::set_dpi_aware();
        WinInput {
            desktop: virtual_desktop(),
            keys: Vec::new(),
            buttons: Vec::new(),
            pad: None,
            no_vigem: false,
            rumble: Arc::new(Mutex::new(None)),
        }
    }

    fn plug_pad(&mut self) -> Option<&mut Pad> {
        if self.pad.is_none() && !self.no_vigem {
            match Self::new_pad(self.rumble.clone()) {
                Ok(p) => {
                    info!("gamepad: an Xbox 360 controller (ViGEmBus)");
                    self.pad = Some(p);
                }
                Err(e) => {
                    warn!("gamepad: {e} (install ViGEmBus for the headset's controllers); ignoring gamepad input");
                    self.no_vigem = true;
                }
            }
        }
        self.pad.as_mut()
    }

    fn new_pad(rumble: Arc<Mutex<Option<(u16, u16)>>>) -> anyhow::Result<Pad> {
        let client = Client::connect().map_err(|e| anyhow::anyhow!("ViGEmBus: {e:?}"))?;
        let mut target = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
        target
            .plugin()
            .map_err(|e| anyhow::anyhow!("plugging in the controller: {e:?}"))?;
        target
            .wait_ready()
            .map_err(|e| anyhow::anyhow!("the controller isn't ready: {e:?}"))?;
        let notify = match target.request_notification() {
            Ok(n) => Some(n.spawn_thread(move |_, n| {
                // Large motor: low frequency.
                *rumble.lock().unwrap() =
                    Some((n.large_motor as u16 * 257, n.small_motor as u16 * 257));
            })),
            Err(e) => {
                warn!("gamepad rumble: {e:?}");
                None
            }
        };
        Ok(Pad { target, notify })
    }

    fn unplug_pad(&mut self) {
        if let Some(mut p) = self.pad.take() {
            let _ = p.target.unplug();
            if let Some(t) = p.notify.take() {
                // Ends once the target is gone (its request is aborted).
                let _ = t.join();
            }
            *self.rumble.lock().unwrap() = Some((0, 0));
        }
    }
}

impl Drop for WinInput {
    fn drop(&mut self) {
        self.release_all();
        self.unplug_pad();
    }
}

impl InputSink for WinInput {
    fn set_screens(&mut self, _screens: &[Screen]) {
        // Windows' own idea of the virtual desktop is what SendInput maps.
        self.desktop = virtual_desktop();
    }

    fn mouse_move(&mut self, x: i32, y: i32) {
        let (vx, vy, vw, vh) = self.desktop;
        send(&[mouse(
            absolute_coord(x, vx, vw),
            absolute_coord(y, vy, vh),
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )]);
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) {
        let flags = match (button, down) {
            (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
            (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
            (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        self.buttons.retain(|b| *b != button);
        if down {
            self.buttons.push(button);
        }
        send(&[mouse(0, 0, 0, flags)]);
    }

    fn scroll(&mut self, vertical: i16, horizontal: i16) {
        let mut v = Vec::new();
        if vertical != 0 {
            v.push(mouse(0, 0, vertical as i32, MOUSEEVENTF_WHEEL));
        }
        if horizontal != 0 {
            v.push(mouse(0, 0, horizontal as i32, MOUSEEVENTF_HWHEEL));
        }
        if !v.is_empty() {
            send(&v);
        }
    }

    fn key(&mut self, code: u16, down: bool) {
        let Some((scan, extended)) = key_scan(code) else {
            return;
        };
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        self.keys.retain(|k| *k != code);
        if down {
            self.keys.push(code);
        }
        send(&[INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }

    fn gamepad(&mut self, state: Option<GamepadState>) {
        let Some(s) = state else {
            self.unplug_pad();
            return;
        };
        let Some(pad) = self.plug_pad() else { return };
        let g = XGamepad {
            buttons: vigem_client::XButtons {
                raw: xinput_buttons(s.buttons),
            },
            left_trigger: s.lt,
            right_trigger: s.rt,
            thumb_lx: s.lx,
            thumb_ly: s.ly,
            thumb_rx: s.rx,
            thumb_ry: s.ry,
        };
        if let Err(e) = pad.target.update(&g) {
            warn!("gamepad: {e:?}; unplugging it");
            self.unplug_pad();
        }
    }

    fn take_rumble(&mut self) -> Option<(u16, u16)> {
        self.rumble.lock().unwrap().take()
    }

    fn release_all(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.key(k, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            self.mouse_button(b, false);
        }
        if self.pad.is_some() {
            self.gamepad(Some(GamepadState::default()));
        }
    }
}
