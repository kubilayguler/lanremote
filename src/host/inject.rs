//! Injects mouse/keyboard input on the host with SendInput.
use crate::proto::InputEvent;
use std::collections::HashSet;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
    MOUSEINPUT, SendInput, VIRTUAL_KEY,
};

#[derive(Default)]
pub struct Injector {
    keys: HashSet<(u16, u16, bool)>,
    buttons: [bool; 5],
    chars: HashSet<u32>,
}

fn send(input: INPUT) {
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: crate::proto::INJECT_TAG },
        },
    });
}

fn key(scan: u16, vk: u16, extended: bool, down: bool) {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    let (w_vk, w_scan) = if scan != 0 {
        flags |= KEYEVENTF_SCANCODE;
        (0, scan)
    } else {
        (vk, 0)
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(w_vk),
                wScan: w_scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: crate::proto::INJECT_TAG,
            },
        },
    });
}

fn unicode(code: u32, down: bool) {
    let Some(c) = char::from_u32(code) else { return };
    let mut units = [0u16; 2];
    for &u in c.encode_utf16(&mut units).iter() {
        let mut flags = KEYEVENTF_UNICODE;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        send(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: crate::proto::INJECT_TAG,
                },
            },
        });
    }
}

fn button(idx: u8, down: bool) {
    let (flags, data) = match (idx, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, 1),
        (3, false) => (MOUSEEVENTF_XUP, 1),
        (4, true) => (MOUSEEVENTF_XDOWN, 2),
        (4, false) => (MOUSEEVENTF_XUP, 2),
        _ => return,
    };
    mouse(0, 0, data, flags);
}

impl Injector {
    pub fn apply(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::MouseAbs { x, y } => {
                let nx = (x.clamp(0.0, 1.0) * 65535.0).round() as i32;
                let ny = (y.clamp(0.0, 1.0) * 65535.0).round() as i32;
                mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE);
            }
            InputEvent::MouseRel { dx, dy } => mouse(dx, dy, 0, MOUSEEVENTF_MOVE),
            InputEvent::MouseButton { button: b, down } => {
                if let Some(state) = self.buttons.get_mut(b as usize) {
                    *state = down;
                }
                button(b, down);
            }
            InputEvent::Wheel { dx, dy } => {
                if dy != 0 {
                    mouse(0, 0, dy, MOUSEEVENTF_WHEEL);
                }
                if dx != 0 {
                    mouse(0, 0, dx, MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { scan, vk, extended, down } => {
                crate::proto::debug_log(&format!("host key scan={scan:#04x} vk={vk:#04x} ext={extended} down={down}"));
                if down {
                    self.keys.insert((scan, vk, extended));
                } else {
                    self.keys.remove(&(scan, vk, extended));
                }
                key(scan, vk, extended, down);
            }
            InputEvent::Char { code, down } => {
                if down {
                    self.chars.insert(code);
                } else {
                    self.chars.remove(&code);
                }
                unicode(code, down);
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    /// Releases every key/button the client pressed (on focus loss or disconnect).
    pub fn release_all(&mut self) {
        for (scan, vk, ext) in self.keys.drain() {
            key(scan, vk, ext, false);
        }
        for code in self.chars.drain() {
            unicode(code, false);
        }
        for (i, down) in self.buttons.iter_mut().enumerate() {
            if *down {
                *down = false;
                button(i as u8, false);
            }
        }
    }
}
