//! Keys for VNC: X11 keysyms.
//!
//! Characters are sent as the keysym of the character itself, so the layout of the
//! viewer's keyboard counts (QWERTZ stays QWERTZ). Keys without a character (arrows,
//! F keys, modifiers) come as USB HID usages and map to their fixed keysyms.

/// Keysyms of the modifier keys, used to release and restore them around typed text.
pub const SHIFT_L: u32 = 0xffe1;
pub const SHIFT_R: u32 = 0xffe2;
pub const CONTROL_L: u32 = 0xffe3;
pub const CONTROL_R: u32 = 0xffe4;
pub const ALT_L: u32 = 0xffe9;
pub const ALT_R: u32 = 0xffea;
pub const SUPER_L: u32 = 0xffeb;
pub const SUPER_R: u32 = 0xffec;

pub fn is_modifier(keysym: u32) -> bool {
    matches!(keysym, 0xffe1..=0xffee)
}

/// The keysym for a typed character.
pub fn from_char(c: char) -> u32 {
    let cp = c as u32;
    match cp {
        // Latin-1 keysyms equal the code point.
        0x20..=0x7e | 0xa0..=0xff => cp,
        0x08 => 0xff08, // BackSpace
        0x09 => 0xff09, // Tab
        0x0a | 0x0d => 0xff0d,
        0x1b => 0xff1b,
        0x7f => 0xffff,   // Delete
        0x20ac => 0x20ac, // EuroSign has its own keysym with the same value
        // Everything else: the Unicode keysym range.
        _ => 0x0100_0000 | cp,
    }
}

/// The keysym for a key position (USB HID usage, page 0x07), US layout for the
/// character keys.
#[rustfmt::skip]
pub fn from_hid(usage: u16) -> Option<u32> {
    const DIGITS: [u32; 10] = [0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30];
    Some(match usage {
        0x04..=0x1d => 0x61 + (usage - 0x04) as u32, // a-z
        0x1e..=0x27 => DIGITS[(usage - 0x1e) as usize],
        0x28 => 0xff0d, // Return
        0x29 => 0xff1b, // Escape
        0x2a => 0xff08, // BackSpace
        0x2b => 0xff09, // Tab
        0x2c => 0x20,   // space
        0x2d => 0x2d, 0x2e => 0x3d, 0x2f => 0x5b, 0x30 => 0x5d, 0x31 | 0x32 => 0x5c,
        0x33 => 0x3b, 0x34 => 0x27, 0x35 => 0x60, 0x36 => 0x2c, 0x37 => 0x2e, 0x38 => 0x2f,
        0x39 => 0xffe5, // Caps_Lock
        0x3a..=0x45 => 0xffbe + (usage - 0x3a) as u32, // F1-F12
        0x46 => 0xff61, // Print
        0x47 => 0xff14, // Scroll_Lock
        0x48 => 0xff13, // Pause
        0x49 => 0xff63, // Insert
        0x4a => 0xff50, // Home
        0x4b => 0xff55, // Prior
        0x4c => 0xffff, // Delete
        0x4d => 0xff57, // End
        0x4e => 0xff56, // Next
        0x4f => 0xff53, // Right
        0x50 => 0xff51, // Left
        0x51 => 0xff54, // Down
        0x52 => 0xff52, // Up
        0x53 => 0xff7f, // Num_Lock
        0x54 => 0xffaf, 0x55 => 0xffaa, 0x56 => 0xffad, 0x57 => 0xffab, 0x58 => 0xff8d,
        0x59..=0x61 => 0xffb1 + (usage - 0x59) as u32, // KP_1-KP_9
        0x62 => 0xffb0, // KP_0
        0x63 => 0xffae, // KP_Decimal
        0x64 => 0x3c,   // ISO key next to left Shift
        0x65 => 0xff67, // Menu
        0x67 => 0xffbd, // KP_Equal
        0x68..=0x6f => 0xffca + (usage - 0x68) as u32, // F13-F20
        0x7f => 0x1008ff12, // XF86AudioMute
        0x80 => 0x1008ff13, // XF86AudioRaiseVolume
        0x81 => 0x1008ff11, // XF86AudioLowerVolume
        0xe0 => CONTROL_L,
        0xe1 => SHIFT_L,
        0xe2 => ALT_L,
        0xe3 => SUPER_L, // Windows key: Command on a Mac
        0xe4 => CONTROL_R,
        0xe5 => SHIFT_R,
        0xe6 => ALT_R,
        0xe7 => SUPER_R,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters() {
        assert_eq!(from_char('a'), 0x61);
        assert_eq!(from_char('@'), 0x40);
        assert_eq!(from_char('ü'), 0xfc);
        assert_eq!(from_char('ß'), 0xdf);
        assert_eq!(from_char('€'), 0x20ac);
        assert_eq!(from_char('😀'), 0x0101_f600);
        assert_eq!(from_char('\n'), 0xff0d);
    }

    #[test]
    fn key_positions() {
        assert_eq!(from_hid(0x04), Some(0x61));
        assert_eq!(from_hid(0x27), Some(0x30));
        assert_eq!(from_hid(0x3a), Some(0xffbe));
        assert_eq!(from_hid(0x45), Some(0xffc9));
        assert_eq!(from_hid(0x61), Some(0xffb9));
        assert_eq!(from_hid(0xe3), Some(SUPER_L));
        assert!(is_modifier(SHIFT_L) && is_modifier(SUPER_R) && !is_modifier(0x61));
        assert_eq!(from_hid(0x00), None);
    }
}
