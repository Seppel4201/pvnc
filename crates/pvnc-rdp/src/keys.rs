//! USB HID key usages to PC scancodes (set 1), which RDP sends.
//!
//! Scancodes name key positions, not characters: the target's own keyboard layout turns
//! them into characters, just like a keyboard plugged into it.

/// A scancode: (extended, code). Extended keys carry the E0 prefix.
pub type Scancode = (bool, u8);

/// HID usage (keyboard page) to scancode, or `None` for keys RDP can't send this way.
pub fn from_hid(usage: u16) -> Option<Scancode> {
    const LETTERS: [u8; 26] = [
        0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    ];
    const KEYPAD_DIGITS: [u8; 10] = [0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49, 0x52];
    let plain = |c| Some((false, c));
    let ext = |c| Some((true, c));
    match usage {
        0x04..=0x1d => plain(LETTERS[(usage - 0x04) as usize]),
        // 1..9, 0
        0x1e..=0x27 => plain((usage - 0x1e) as u8 + 0x02),
        0x28 => plain(0x1c),        // Enter
        0x29 => plain(0x01),        // Escape
        0x2a => plain(0x0e),        // Backspace
        0x2b => plain(0x0f),        // Tab
        0x2c => plain(0x39),        // Space
        0x2d => plain(0x0c),        // - (ß on German keyboards)
        0x2e => plain(0x0d),        // =
        0x2f => plain(0x1a),        // [
        0x30 => plain(0x1b),        // ]
        0x31 | 0x32 => plain(0x2b), // \ and the non-US # key
        0x33 => plain(0x27),        // ;
        0x34 => plain(0x28),        // '
        0x35 => plain(0x29),        // `
        0x36 => plain(0x33),        // ,
        0x37 => plain(0x34),        // .
        0x38 => plain(0x35),        // /
        0x39 => plain(0x3a),        // Caps Lock
        // F1..F10, F11, F12
        0x3a..=0x43 => plain((usage - 0x3a) as u8 + 0x3b),
        0x44 => plain(0x57),
        0x45 => plain(0x58),
        0x46 => ext(0x37),   // Print Screen
        0x47 => plain(0x46), // Scroll Lock
        0x49 => ext(0x52),   // Insert
        0x4a => ext(0x47),   // Home
        0x4b => ext(0x49),   // Page Up
        0x4c => ext(0x53),   // Delete
        0x4d => ext(0x4f),   // End
        0x4e => ext(0x51),   // Page Down
        0x4f => ext(0x4d),   // Right
        0x50 => ext(0x4b),   // Left
        0x51 => ext(0x50),   // Down
        0x52 => ext(0x48),   // Up
        0x53 => plain(0x45), // Num Lock
        0x54 => ext(0x35),   // Keypad /
        0x55 => plain(0x37), // Keypad *
        0x56 => plain(0x4a), // Keypad -
        0x57 => plain(0x4e), // Keypad +
        0x58 => ext(0x1c),   // Keypad Enter
        0x59..=0x62 => plain(KEYPAD_DIGITS[(usage - 0x59) as usize]),
        0x63 => plain(0x53), // Keypad .
        0x64 => plain(0x56), // the extra key next to left Shift (< > on German keyboards)
        0x65 => ext(0x5d),   // Menu
        0xe0 => plain(0x1d), // Left Ctrl
        0xe1 => plain(0x2a), // Left Shift
        0xe2 => plain(0x38), // Left Alt
        0xe3 => ext(0x5b),   // Left Windows / Command
        0xe4 => ext(0x1d),   // Right Ctrl
        0xe5 => plain(0x36), // Right Shift
        0xe6 => ext(0x38),   // Right Alt (AltGr)
        0xe7 => ext(0x5c),   // Right Windows / Command
        _ => None,
    }
}

/// Ctrl, Shift, Alt and Windows keys.
pub fn is_modifier(sc: Scancode) -> bool {
    matches!(
        sc,
        (false, 0x1d | 0x2a | 0x38 | 0x36) | (true, 0x1d | 0x38 | 0x5b | 0x5c)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_keys() {
        assert_eq!(from_hid(0x04), Some((false, 0x1e))); // A
        assert_eq!(from_hid(0x1d), Some((false, 0x2c))); // Z (Y on German keyboards)
        assert_eq!(from_hid(0x1e), Some((false, 0x02))); // 1
        assert_eq!(from_hid(0x27), Some((false, 0x0b))); // 0
        assert_eq!(from_hid(0x3a), Some((false, 0x3b))); // F1
        assert_eq!(from_hid(0x43), Some((false, 0x44))); // F10
        assert_eq!(from_hid(0x45), Some((false, 0x58))); // F12
        assert_eq!(from_hid(0x52), Some((true, 0x48))); // Up
        assert_eq!(from_hid(0x62), Some((false, 0x52))); // Keypad 0
        assert_eq!(from_hid(0xe6), Some((true, 0x38))); // AltGr
        assert_eq!(from_hid(0x48), None); // Pause needs a special sequence
    }

    #[test]
    fn modifiers() {
        for usage in 0xe0..=0xe7 {
            assert!(is_modifier(from_hid(usage).unwrap()), "{usage:#x}");
        }
        assert!(!is_modifier(from_hid(0x04).unwrap()));
        assert!(!is_modifier(from_hid(0x52).unwrap()));
    }
}
