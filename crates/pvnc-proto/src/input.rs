use serde::{Deserialize, Serialize};

/// Mouse buttons, platform neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// An input event sent from the viewer to the host.
///
/// Pointer coordinates are normalized to `0..=65535` across the captured display so the
/// viewer does not need to know the host resolution or scaling factor.
/// Keys use USB HID usage IDs (page 0x07), which every OS layer maps to its own codes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// Scroll in "lines * 120" units (like Windows WHEEL_DELTA), positive = up / right.
    Scroll {
        dx: i16,
        dy: i16,
    },
    Key {
        hid_usage: u16,
        down: bool,
    },
    /// Text that has no direct key mapping (IME, emoji).
    Text(String),
    /// Release every pressed key and button, sent on focus loss.
    ReleaseAll,
}
