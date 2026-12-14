//! Input from the headset to the PC: mouse (absolute, in wall pixels),
//! keys, scrolling and one Xbox-style gamepad.
//!
//! Keys travel as Linux evdev key codes (`KEY_*` from
//! linux/input-event-codes.h): physical keys, independent of the layout.
//! The Windows host maps them to scan codes ([`evdev_to_scancode`]).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Gamepad buttons (bits of [`GamepadState::buttons`]).
pub mod pad {
    pub const A: u16 = 1 << 0;
    pub const B: u16 = 1 << 1;
    pub const X: u16 = 1 << 2;
    pub const Y: u16 = 1 << 3;
    pub const LB: u16 = 1 << 4;
    pub const RB: u16 = 1 << 5;
    pub const BACK: u16 = 1 << 6;
    pub const START: u16 = 1 << 7;
    pub const GUIDE: u16 = 1 << 8;
    pub const LS: u16 = 1 << 9;
    pub const RS: u16 = 1 << 10;
    pub const UP: u16 = 1 << 11;
    pub const DOWN: u16 = 1 << 12;
    pub const LEFT: u16 = 1 << 13;
    pub const RIGHT: u16 = 1 << 14;
}

/// One Xbox-style controller. Sticks are -32768..32767 with up = +.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadState {
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// The cursor to this wall pixel (the unwarped wall, even when the
    /// stream is foveated).
    MouseMove { x: i32, y: i32 },
    MouseButton { button: MouseButton, down: bool },
    /// 120 = one notch; vertical + = up, horizontal + = right.
    Scroll { vertical: i16, horizontal: i16 },
    /// An evdev key code.
    Key { code: u16, down: bool },
    /// The gamepad's whole state; `None` = unplugged.
    Gamepad(Option<GamepadState>),
}

/// The evdev key codes the headset's keyboard uses.
pub mod key {
    pub const ESC: u16 = 1;
    pub const N1: u16 = 2; // ... N0 = 11
    pub const MINUS: u16 = 12;
    pub const EQUAL: u16 = 13;
    pub const BACKSPACE: u16 = 14;
    pub const TAB: u16 = 15;
    pub const Q: u16 = 16;
    pub const W: u16 = 17;
    pub const E: u16 = 18;
    pub const R: u16 = 19;
    pub const T: u16 = 20;
    pub const Y: u16 = 21;
    pub const U: u16 = 22;
    pub const I: u16 = 23;
    pub const O: u16 = 24;
    pub const P: u16 = 25;
    pub const LEFTBRACE: u16 = 26;
    pub const RIGHTBRACE: u16 = 27;
    pub const ENTER: u16 = 28;
    pub const LEFTCTRL: u16 = 29;
    pub const A: u16 = 30;
    pub const S: u16 = 31;
    pub const D: u16 = 32;
    pub const F: u16 = 33;
    pub const G: u16 = 34;
    pub const H: u16 = 35;
    pub const J: u16 = 36;
    pub const K: u16 = 37;
    pub const L: u16 = 38;
    pub const SEMICOLON: u16 = 39;
    pub const APOSTROPHE: u16 = 40;
    pub const GRAVE: u16 = 41;
    pub const LEFTSHIFT: u16 = 42;
    pub const BACKSLASH: u16 = 43;
    pub const Z: u16 = 44;
    pub const X: u16 = 45;
    pub const C: u16 = 46;
    pub const V: u16 = 47;
    pub const B: u16 = 48;
    pub const N: u16 = 49;
    pub const M: u16 = 50;
    pub const COMMA: u16 = 51;
    pub const DOT: u16 = 52;
    pub const SLASH: u16 = 53;
    pub const RIGHTSHIFT: u16 = 54;
    pub const LEFTALT: u16 = 56;
    pub const SPACE: u16 = 57;
    pub const CAPSLOCK: u16 = 58;
    pub const F1: u16 = 59; // ... F10 = 68
    pub const F11: u16 = 87;
    pub const F12: u16 = 88;
    pub const RIGHTCTRL: u16 = 97;
    pub const RIGHTALT: u16 = 100;
    pub const HOME: u16 = 102;
    pub const UP: u16 = 103;
    pub const PAGEUP: u16 = 104;
    pub const LEFT: u16 = 105;
    pub const RIGHT: u16 = 106;
    pub const END: u16 = 107;
    pub const DOWN: u16 = 108;
    pub const PAGEDOWN: u16 = 109;
    pub const INSERT: u16 = 110;
    pub const DELETE: u16 = 111;
    pub const LEFTMETA: u16 = 125;
    pub const RIGHTMETA: u16 = 126;
    pub const MENU: u16 = 139;

    /// The digit key for 0..=9.
    pub const fn digit(d: u16) -> u16 {
        if d == 0 { 11 } else { N1 + d - 1 }
    }
    /// F1..=F12.
    pub const fn f(n: u16) -> u16 {
        if n <= 10 { F1 + n - 1 } else { F11 + n - 11 }
    }
}

/// The PC/AT set-1 scan code of an evdev key (what Windows' SendInput takes
/// with KEYEVENTF_SCANCODE), with 0xE0-prefixed codes as 0xE0xx.
/// None for keys without one.
pub fn evdev_to_scancode(code: u16) -> Option<u16> {
    // evdev codes 1..=88 are the set-1 scan codes themselves.
    match code {
        1..=83 | 87 | 88 => Some(code),
        86 => Some(0x56),
        96 => Some(0xE01C),  // KP enter
        97 => Some(0xE01D),  // right ctrl
        98 => Some(0xE035),  // KP slash
        99 => Some(0xE037),  // print screen (sysrq)
        100 => Some(0xE038), // right alt
        102 => Some(0xE047), // home
        103 => Some(0xE048), // up
        104 => Some(0xE049), // page up
        105 => Some(0xE04B), // left
        106 => Some(0xE04D), // right
        107 => Some(0xE04F), // end
        108 => Some(0xE050), // down
        109 => Some(0xE051), // page down
        110 => Some(0xE052), // insert
        111 => Some(0xE053), // delete
        119 => Some(0xE045), // pause (approximation)
        125 => Some(0xE05B), // left meta
        126 => Some(0xE05C), // right meta
        139 => Some(0xE05D), // menu
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancodes() {
        assert_eq!(evdev_to_scancode(key::A), Some(0x1E));
        assert_eq!(evdev_to_scancode(key::LEFT), Some(0xE04B));
        assert_eq!(key::digit(0), 11);
        assert_eq!(key::digit(5), 6);
        assert_eq!(key::f(10), 68);
        assert_eq!(key::f(12), 88);
    }
}
