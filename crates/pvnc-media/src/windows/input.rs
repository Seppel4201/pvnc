//! Input injection with SendInput.

use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_PAUSE,
};

use crate::keymap::{WIN_EXTENDED, hid_to_windows};

const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;
const HID_PAUSE: u16 = 0x48;

pub struct Injector {
    pressed_keys: Vec<u16>,
    pressed_buttons: Vec<MouseButton>,
}

impl Injector {
    /// The captured display is always the primary monitor, which is exactly the area
    /// that absolute SendInput coordinates cover, so no display id is needed.
    pub fn new(_display_id: Option<u32>) -> Self {
        Self {
            pressed_keys: Vec::new(),
            pressed_buttons: Vec::new(),
        }
    }

    pub fn inject(&mut self, ev: &InputEvent) {
        match ev {
            InputEvent::MouseMove { x, y } => {
                send(&[mouse(
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    *x as i32,
                    *y as i32,
                    0,
                )]);
            }
            InputEvent::MouseButton { button, down } => {
                self.pressed_buttons.retain(|b| b != button);
                if *down {
                    self.pressed_buttons.push(*button);
                }
                send(&[button_input(*button, *down)]);
            }
            InputEvent::Scroll { dx, dy } => {
                let mut v = Vec::new();
                if *dy != 0 {
                    v.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, *dy as i32 as u32));
                }
                if *dx != 0 {
                    v.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, *dx as i32 as u32));
                }
                send(&v);
            }
            InputEvent::Key { hid_usage, down } => {
                if hid_to_windows(*hid_usage).is_none() {
                    return;
                }
                self.pressed_keys.retain(|k| k != hid_usage);
                if *down {
                    self.pressed_keys.push(*hid_usage);
                }
                send(&[key_input(*hid_usage, *down)]);
            }
            InputEvent::Text(text) => {
                // Held modifiers (e.g. AltGr on the viewer) would turn characters into
                // shortcuts, so lift them around the text and restore them afterwards.
                let held = self.pressed_keys.clone();
                let mut v: Vec<INPUT> = held.iter().map(|k| key_input(*k, false)).collect();
                for unit in text.encode_utf16() {
                    v.push(unicode(unit, true));
                    v.push(unicode(unit, false));
                }
                v.extend(held.iter().map(|k| key_input(*k, true)));
                send(&v);
            }
            InputEvent::ReleaseAll => {
                let mut v: Vec<INPUT> = self
                    .pressed_keys
                    .drain(..)
                    .map(|k| key_input(k, false))
                    .collect();
                v.extend(
                    self.pressed_buttons
                        .drain(..)
                        .map(|b| button_input(b, false)),
                );
                send(&v);
            }
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.inject(&InputEvent::ReleaseAll);
    }
}

fn send(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // Blocked by UIPI: the foreground window belongs to an elevated process.
        tracing::debug!(
            "SendInput: {sent} von {} Eingaben angenommen (Fenster mit Adminrechten im Vordergrund?)",
            inputs.len()
        );
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn button_input(button: MouseButton, down: bool) -> INPUT {
    let (flags, data) = match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
    };
    mouse(flags, 0, 0, data)
}

fn keyboard(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Keys go out as scan codes, so the host's own keyboard layout decides the character
/// (matching a physical keyboard plugged into the host).
fn key_input(hid: u16, down: bool) -> INPUT {
    let up = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    match hid_to_windows(hid) {
        // Pause has no plain scan code (it is an E1 sequence); use the virtual key.
        _ if hid == HID_PAUSE => keyboard(VK_PAUSE, 0, up),
        Some(code) => {
            let mut flags = KEYEVENTF_SCANCODE | up;
            if code & WIN_EXTENDED != 0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            keyboard(VIRTUAL_KEY(0), code & 0xFF, flags)
        }
        None => keyboard(VIRTUAL_KEY(0), 0, up),
    }
}

fn unicode(unit: u16, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(VIRTUAL_KEY(0), unit, flags)
}
