//! Input on Wayland through the portal's RemoteDesktop session (evdev codes, keysyms).

use std::sync::atomic::{AtomicU64, Ordering};

use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;

use super::input::char_to_keysym;
use super::portal::{Axis, Cmd, Portal};
use crate::keymap::hid_to_linux;

const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const BTN_SIDE: i32 = 0x113;
const BTN_EXTRA: i32 = 0x114;

/// Pixel size of the captured stream, used when the portal reports no logical size.
static STREAM_SIZE: AtomicU64 = AtomicU64::new(0);

pub(super) fn set_stream_size(w: usize, h: usize) {
    STREAM_SIZE.store(((w as u64) << 32) | h as u64, Ordering::Relaxed);
}

#[derive(Default)]
pub struct WaylandInjector {
    pressed_keys: Vec<i32>,
    pressed_buttons: Vec<i32>,
    scroll: (i32, i32),
}

impl WaylandInjector {
    pub fn inject(&mut self, ev: &InputEvent) {
        // The session is opened by the capture side; without it there is nowhere to send.
        let Some(portal) = Portal::current() else {
            return;
        };
        match ev {
            InputEvent::MouseMove { x, y } => {
                let (w, h) = portal.logical_size.map_or_else(
                    || {
                        let s = STREAM_SIZE.load(Ordering::Relaxed);
                        ((s >> 32) as f64, (s & 0xFFFF_FFFF) as f64)
                    },
                    |(w, h)| (w as f64, h as f64),
                );
                if w > 0.0 && h > 0.0 {
                    let fx = *x as f64 / 65535.0 * (w - 1.0);
                    let fy = *y as f64 / 65535.0 * (h - 1.0);
                    portal.send(Cmd::Motion(fx, fy));
                }
            }
            InputEvent::MouseButton { button, down } => {
                let b = match button {
                    MouseButton::Left => BTN_LEFT,
                    MouseButton::Right => BTN_RIGHT,
                    MouseButton::Middle => BTN_MIDDLE,
                    MouseButton::Back => BTN_SIDE,
                    MouseButton::Forward => BTN_EXTRA,
                };
                if track(&mut self.pressed_buttons, b, *down) {
                    portal.send(Cmd::Button(b, *down));
                }
            }
            InputEvent::Scroll { dx, dy } => {
                // Discrete steps: 120 units per notch; Wayland counts positive = down/right.
                self.scroll.0 += *dx as i32;
                self.scroll.1 += *dy as i32;
                let (sx, sy) = (self.scroll.0 / 120, self.scroll.1 / 120);
                self.scroll.0 -= sx * 120;
                self.scroll.1 -= sy * 120;
                if sy != 0 {
                    portal.send(Cmd::Scroll(Axis::Vertical, -sy));
                }
                if sx != 0 {
                    portal.send(Cmd::Scroll(Axis::Horizontal, sx));
                }
            }
            InputEvent::Key { hid_usage, down } => {
                let Some(code) = hid_to_linux(*hid_usage) else {
                    return;
                };
                let code = code as i32;
                if track(&mut self.pressed_keys, code, *down) {
                    portal.send(Cmd::Key(code, *down));
                }
            }
            InputEvent::Text(text) => {
                // Lift held modifiers (AltGr arrives as Ctrl+Alt) so they don't apply.
                for k in &self.pressed_keys {
                    portal.send(Cmd::Key(*k, false));
                }
                for ch in text.chars() {
                    let sym = char_to_keysym(ch) as i32;
                    portal.send(Cmd::Keysym(sym, true));
                    portal.send(Cmd::Keysym(sym, false));
                }
                for k in &self.pressed_keys {
                    portal.send(Cmd::Key(*k, true));
                }
            }
            InputEvent::ReleaseAll => {
                for k in self.pressed_keys.drain(..) {
                    portal.send(Cmd::Key(k, false));
                }
                for b in self.pressed_buttons.drain(..) {
                    portal.send(Cmd::Button(b, false));
                }
            }
        }
    }
}

impl Drop for WaylandInjector {
    fn drop(&mut self) {
        self.inject(&InputEvent::ReleaseAll);
    }
}

/// Update the pressed set; false if the event repeats the current state.
fn track(set: &mut Vec<i32>, code: i32, down: bool) -> bool {
    if down == set.contains(&code) {
        return false;
    }
    if down {
        set.push(code);
    } else {
        set.retain(|c| *c != code);
    }
    true
}
