//! Inject viewer input on macOS with CGEvent.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType,
    CGMainDisplayID, CGMouseButton, CGScrollEventUnit,
};
use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;

use crate::keymap::hid_to_mac;

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Posts input events onto the captured display.
pub struct Injector {
    display_id: u32,
    pos: CGPoint,
    buttons: [bool; 5],
    flags: CGEventFlags,
    pressed_keys: Vec<u16>,
    last_click: Option<(MouseButton, Instant, CGPoint)>,
    click_count: i64,
}

// SAFETY: only plain data; CGEvent objects are created and posted within a call.
unsafe impl Send for Injector {}

fn button_index(b: MouseButton) -> usize {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn modifier_flag(mac_key: u16) -> Option<CGEventFlags> {
    Some(match mac_key {
        0x38 | 0x3C => CGEventFlags::MaskShift,
        0x3B | 0x3E => CGEventFlags::MaskControl,
        0x3A | 0x3D => CGEventFlags::MaskAlternate,
        0x37 | 0x36 => CGEventFlags::MaskCommand,
        _ => return None,
    })
}

fn post(ev: Option<CFRetained<CGEvent>>) {
    if let Some(ev) = ev {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
    }
}

impl Injector {
    /// `display_id`: the captured display; `None` = main display.
    pub fn new(display_id: Option<u32>) -> Self {
        let display_id = display_id.unwrap_or_else(|| CGMainDisplayID());
        let b = CGDisplayBounds(display_id);
        Self {
            display_id,
            pos: CGPoint {
                x: b.origin.x + b.size.width / 2.0,
                y: b.origin.y + b.size.height / 2.0,
            },
            buttons: [false; 5],
            flags: CGEventFlags::empty(),
            pressed_keys: Vec::new(),
            last_click: None,
            click_count: 1,
        }
    }

    pub fn inject(&mut self, ev: &InputEvent) {
        match ev {
            InputEvent::MouseMove { x, y } => self.mouse_move(*x, *y),
            InputEvent::MouseButton { button, down } => self.mouse_button(*button, *down),
            InputEvent::Scroll { dx, dy } => {
                // 120 units = one notch = ~16 px of smooth scrolling.
                let px = |v: i16| (v as i32 * 16 / 120).clamp(-2000, 2000);
                post(CGEvent::new_scroll_wheel_event2(
                    None,
                    CGScrollEventUnit::Pixel,
                    2,
                    px(*dy),
                    px(*dx),
                    0,
                ));
            }
            InputEvent::Key { hid_usage, down } => self.key(*hid_usage, *down),
            InputEvent::Text(text) => self.text(text),
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn mouse_move(&mut self, x: u16, y: u16) {
        let b = CGDisplayBounds(self.display_id);
        self.pos = CGPoint {
            x: b.origin.x + b.size.width * (x as f64 / 65535.0),
            y: b.origin.y + b.size.height * (y as f64 / 65535.0),
        };
        let (ty, btn) = if self.buttons[0] {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        } else if self.buttons[1] {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        } else if self.buttons[2..].iter().any(|b| *b) {
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left)
        };
        let ev = CGEvent::new_mouse_event(None, ty, self.pos, btn);
        if let Some(e) = &ev {
            CGEvent::set_flags(Some(e), self.flags);
        }
        post(ev);
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) {
        let idx = button_index(button);
        if self.buttons[idx] == down {
            return;
        }
        self.buttons[idx] = down;
        let (ty, btn) = match (button, down) {
            (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
            (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        if down {
            let now = Instant::now();
            self.click_count = match self.last_click {
                Some((b, t, p))
                    if b == button
                        && now.duration_since(t) < DOUBLE_CLICK
                        && (p.x - self.pos.x).abs() < 4.0
                        && (p.y - self.pos.y).abs() < 4.0 =>
                {
                    self.click_count + 1
                }
                _ => 1,
            };
            self.last_click = Some((button, now, self.pos));
        }
        let Some(ev) = CGEvent::new_mouse_event(None, ty, self.pos, btn) else {
            return;
        };
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::MouseEventClickState,
            self.click_count,
        );
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::MouseEventButtonNumber,
            idx as i64,
        );
        CGEvent::set_flags(Some(&ev), self.flags);
        post(Some(ev));
    }

    fn key(&mut self, hid: u16, down: bool) {
        let Some(code) = hid_to_mac(hid) else {
            tracing::debug!(hid, "unmapped key");
            return;
        };
        if let Some(flag) = modifier_flag(code) {
            if down {
                self.flags |= flag;
            } else {
                self.flags &= !flag;
            }
        }
        if down {
            if !self.pressed_keys.contains(&code) {
                self.pressed_keys.push(code);
            }
        } else {
            self.pressed_keys.retain(|k| *k != code);
        }
        let Some(ev) = CGEvent::new_keyboard_event(None, code, down) else {
            return;
        };
        CGEvent::set_flags(Some(&ev), self.flags);
        post(Some(ev));
    }

    fn text(&mut self, text: &str) {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        // CGEvent carries at most 20 UTF-16 units per event.
        for chunk in utf16.chunks(20) {
            for down in [true, false] {
                let Some(ev) = CGEvent::new_keyboard_event(None, 0, down) else {
                    continue;
                };
                // No modifiers: with AltGr held on the viewer, Control+Option are down
                // here, and the character must not turn into a shortcut.
                CGEvent::set_flags(Some(&ev), CGEventFlags::empty());
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&ev),
                        chunk.len() as _,
                        chunk.as_ptr(),
                    )
                };
                post(Some(ev));
            }
        }
    }

    fn release_all(&mut self) {
        for code in std::mem::take(&mut self.pressed_keys) {
            post(CGEvent::new_keyboard_event(None, code, false));
        }
        self.flags = CGEventFlags::empty();
        for (i, b) in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ]
        .into_iter()
        .enumerate()
        {
            if self.buttons[i] {
                self.mouse_button(b, false);
            }
        }
    }
}
