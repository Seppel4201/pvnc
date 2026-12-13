//! Keyboard mapping from USB HID usage IDs (page 0x07, used on the wire) to native codes.
//!
//! The viewer sends *physical* keys; the host's keyboard layout turns them into
//! characters. So a German keyboard on both sides behaves exactly like a local one.

/// USB HID usage -> macOS virtual key code (`kVK_*`).
pub fn hid_to_mac(usage: u16) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, // A-M
        0x2D, 0x1F, 0x23, 0x0C, 0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06, // N-Z
    ];
    const DIGITS: [u16; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D]; // 1-0
    const F1_F12: [u16; 12] = [
        0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F,
    ];
    const F13_F20: [u16; 8] = [0x69, 0x6B, 0x71, 0x6A, 0x40, 0x4F, 0x50, 0x5A];
    const KP1_KP0: [u16; 10] = [0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C, 0x52];
    Some(match usage {
        0x04..=0x1D => LETTERS[(usage - 0x04) as usize],
        0x1E..=0x27 => DIGITS[(usage - 0x1E) as usize],
        0x28 => 0x24,        // Return
        0x29 => 0x35,        // Escape
        0x2A => 0x33,        // Backspace
        0x2B => 0x30,        // Tab
        0x2C => 0x31,        // Space
        0x2D => 0x1B,        // - (DE: ß)
        0x2E => 0x18,        // = (DE: ´)
        0x2F => 0x21,        // [ (DE: ü)
        0x30 => 0x1E,        // ] (DE: +)
        0x31 | 0x32 => 0x2A, // \ and ISO # (DE: #)
        0x33 => 0x29,        // ; (DE: ö)
        0x34 => 0x27,        // ' (DE: ä)
        // macOS swaps these two on ISO keyboards: the key left of "1" reports
        // kVK_ISO_Section and the key right of left Shift reports kVK_ANSI_Grave.
        0x35 => 0x0A, // ` / ISO ^ key
        0x36 => 0x2B, // ,
        0x37 => 0x2F, // .
        0x38 => 0x2C, // / (DE: -)
        0x39 => 0x39, // Caps Lock
        0x3A..=0x45 => F1_F12[(usage - 0x3A) as usize],
        0x46 => 0x69, // Print Screen -> F13
        0x47 => 0x6B, // Scroll Lock -> F14
        0x48 => 0x71, // Pause -> F15
        0x49 => 0x72, // Insert -> Help
        0x4A => 0x73, // Home
        0x4B => 0x74, // Page Up
        0x4C => 0x75, // Forward Delete
        0x4D => 0x77, // End
        0x4E => 0x79, // Page Down
        0x4F => 0x7C, // Right
        0x50 => 0x7B, // Left
        0x51 => 0x7D, // Down
        0x52 => 0x7E, // Up
        0x53 => 0x47, // Num Lock -> Keypad Clear
        0x54 => 0x4B, // KP /
        0x55 => 0x43, // KP *
        0x56 => 0x4E, // KP -
        0x57 => 0x45, // KP +
        0x58 => 0x4C, // KP Enter
        0x59..=0x62 => KP1_KP0[(usage - 0x59) as usize],
        0x63 => 0x41, // KP .
        0x64 => 0x32, // ISO < > key (see swap note above)
        0x67 => 0x51, // KP =
        0x68..=0x6F => F13_F20[(usage - 0x68) as usize],
        0x7F => 0x4A, // Mute
        0x80 => 0x48, // Volume Up
        0x81 => 0x49, // Volume Down
        0xE0 => 0x3B, // Left Control
        0xE1 => 0x38, // Left Shift
        0xE2 => 0x3A, // Left Option
        0xE3 => 0x37, // Left Command
        0xE4 => 0x3E, // Right Control
        0xE5 => 0x3C, // Right Shift
        0xE6 => 0x3D, // Right Option
        0xE7 => 0x36, // Right Command
        _ => return None,
    })
}

/// Flag set on Windows scan codes that need `KEYEVENTF_EXTENDEDKEY`.
pub const WIN_EXTENDED: u16 = 0xE000;

/// USB HID usage -> Windows PS/2 set-1 scan code (`WIN_EXTENDED` marks E0 keys).
pub fn hid_to_windows(usage: u16) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // A-M
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // N-Z
    ];
    const KP1_KP0: [u16; 10] = [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x52];
    const E: u16 = WIN_EXTENDED;
    Some(match usage {
        0x04..=0x1D => LETTERS[(usage - 0x04) as usize],
        0x1E..=0x27 => 0x02 + (usage - 0x1E), // 1..0
        0x28 => 0x1C,
        0x29 => 0x01,
        0x2A => 0x0E,
        0x2B => 0x0F,
        0x2C => 0x39,
        0x2D => 0x0C,
        0x2E => 0x0D,
        0x2F => 0x1A,
        0x30 => 0x1B,
        0x31 | 0x32 => 0x2B,
        0x33 => 0x27,
        0x34 => 0x28,
        0x35 => 0x29,
        0x36 => 0x33,
        0x37 => 0x34,
        0x38 => 0x35,
        0x39 => 0x3A,
        0x3A..=0x43 => 0x3B + (usage - 0x3A), // F1-F10
        0x44 => 0x57,                         // F11
        0x45 => 0x58,                         // F12
        0x46 => E | 0x37,                     // Print Screen
        0x47 => 0x46,                         // Scroll Lock
        0x48 => 0x45,                         // Pause (sent as VK by the injector)
        0x49 => E | 0x52,
        0x4A => E | 0x47,
        0x4B => E | 0x49,
        0x4C => E | 0x53,
        0x4D => E | 0x4F,
        0x4E => E | 0x51,
        0x4F => E | 0x4D,
        0x50 => E | 0x4B,
        0x51 => E | 0x50,
        0x52 => E | 0x48,
        0x53 => E | 0x45, // Num Lock
        0x54 => E | 0x35,
        0x55 => 0x37,
        0x56 => 0x4A,
        0x57 => 0x4E,
        0x58 => E | 0x1C,
        0x59..=0x62 => KP1_KP0[(usage - 0x59) as usize],
        0x63 => 0x53,
        0x64 => 0x56, // ISO < >
        0x65 => E | 0x5D,
        0x67 => 0x59,
        0x68..=0x6F => 0x64 + (usage - 0x68), // F13-F20
        0x7F => E | 0x20,
        0x80 => E | 0x30,
        0x81 => E | 0x2E,
        0xE0 => 0x1D,
        0xE1 => 0x2A,
        0xE2 => 0x38,
        0xE3 => E | 0x5B,
        0xE4 => E | 0x1D,
        0xE5 => 0x36,
        0xE6 => E | 0x38,
        0xE7 => E | 0x5C,
        _ => return None,
    })
}

/// USB HID usage -> Linux evdev key code (`KEY_*`, as in the kernel's `hid_keyboard`
/// table). X11 keycodes are these plus 8.
pub fn hid_to_linux(usage: u16) -> Option<u16> {
    #[rustfmt::skip]
    const TABLE: [u8; 0x74] = [
          0,   0,   0,   0,  30,  48,  46,  32,  18,  33,  34,  35,  23,  36,  37,  38,
         50,  49,  24,  25,  16,  19,  31,  20,  22,  47,  17,  45,  21,  44,   2,   3,
          4,   5,   6,   7,   8,   9,  10,  11,  28,   1,  14,  15,  57,  12,  13,  26,
         27,  43,  43,  39,  40,  41,  51,  52,  53,  58,  59,  60,  61,  62,  63,  64,
         65,  66,  67,  68,  87,  88,  99,  70, 119, 110, 102, 104, 111, 107, 109, 106,
        105, 108, 103,  69,  98,  55,  74,  78,  96,  79,  80,  81,  75,  76,  77,  71,
         72,  73,  82,  83,  86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190,
        191, 192, 193, 194,
    ];
    const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126]; // LCtrl..RMeta
    match usage {
        0xE0..=0xE7 => Some(MODIFIERS[(usage - 0xE0) as usize]),
        0x7F => Some(113), // Mute
        0x80 => Some(115), // Volume up
        0x81 => Some(114), // Volume down
        _ => TABLE
            .get(usage as usize)
            .copied()
            .filter(|&c| c != 0)
            .map(u16::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_modifiers() {
        assert_eq!(hid_to_mac(0x04), Some(0x00)); // A
        assert_eq!(hid_to_mac(0x1D), Some(0x06)); // Z
        assert_eq!(hid_to_mac(0xE3), Some(0x37)); // Command
        assert_eq!(hid_to_windows(0x04), Some(0x1E));
        assert_eq!(hid_to_windows(0x27), Some(0x0B)); // 0
        assert_eq!(hid_to_windows(0x52), Some(WIN_EXTENDED | 0x48)); // Up
    }

    #[test]
    fn linux_codes() {
        assert_eq!(hid_to_linux(0x04), Some(30)); // KEY_A
        assert_eq!(hid_to_linux(0x1D), Some(44)); // KEY_Z
        assert_eq!(hid_to_linux(0x28), Some(28)); // KEY_ENTER
        assert_eq!(hid_to_linux(0x52), Some(103)); // KEY_UP
        assert_eq!(hid_to_linux(0x64), Some(86)); // KEY_102ND (ISO < >)
        assert_eq!(hid_to_linux(0xE6), Some(100)); // KEY_RIGHTALT (AltGr)
        assert_eq!(hid_to_linux(0x00), None);
        // Every key the viewer can send maps to a code.
        for u in (0x04..=0x65).chain(0xE0..=0xE7) {
            assert!(hid_to_linux(u).is_some(), "{u:#x}");
        }
    }

    #[test]
    fn mac_codes_are_unique() {
        let mut seen = std::collections::HashMap::new();
        for u in 0..=0xFFu16 {
            if let Some(c) = hid_to_mac(u) {
                // Intentional aliases: \ and ISO #, PrintScreen/ScrollLock/Pause = F13/F14/F15.
                const ALIASES: [(u16, u16); 4] =
                    [(0x31, 0x32), (0x46, 0x68), (0x47, 0x69), (0x48, 0x6A)];
                if let Some(prev) = seen.insert(c, u) {
                    assert!(
                        ALIASES.contains(&(prev, u)),
                        "duplicate mac code {c:#x} for {prev:#x} and {u:#x}"
                    );
                }
            }
        }
    }
}
