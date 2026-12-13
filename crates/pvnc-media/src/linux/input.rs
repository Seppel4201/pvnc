//! Input injection on X11 via the XTEST extension.

use anyhow::{Context, Result};
use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, Keycode, Keysym, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::keymap::hid_to_linux;

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION: u8 = 6;
/// X11 keycodes are evdev codes plus 8.
const EVDEV_OFFSET: u16 = 8;
const SHIFT_L: Keycode = 42 + 8;

pub struct X11Injector {
    conn: Option<RustConnection>,
    root: Window,
    size: (u16, u16),
    pressed_keys: Vec<Keycode>,
    pressed_buttons: Vec<u8>,
    scroll: (i32, i32),
    keymap: Keymap,
}

impl X11Injector {
    /// Without an X display (or XTEST) input is ignored and a warning is logged.
    pub fn new(_display_id: Option<u32>) -> Self {
        let conn = match Self::connect() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!("Maus/Tastatur nicht verfügbar: {e:#}");
                None
            }
        };
        let (root, size) = conn.as_ref().map_or((0, (1, 1)), |(c, s)| {
            let r = &c.setup().roots[*s];
            (r.root, (r.width_in_pixels, r.height_in_pixels))
        });
        let conn = conn.map(|(c, _)| c);
        let keymap = conn
            .as_ref()
            .and_then(|c| Keymap::load(c).ok())
            .unwrap_or_default();
        Self {
            conn,
            root,
            size,
            pressed_keys: Vec::new(),
            pressed_buttons: Vec::new(),
            scroll: (0, 0),
            keymap,
        }
    }

    fn connect() -> Result<(RustConnection, usize)> {
        let (c, s) = x11rb::connect(None).context("keine X11-Anzeige")?;
        c.xtest_get_version(2, 2)?
            .reply()
            .context("X-Server ohne XTEST")?;
        Ok((c, s))
    }

    pub fn inject(&mut self, ev: &InputEvent) {
        if self.conn.is_none() {
            return;
        }
        if let Err(e) = self.try_inject(ev) {
            tracing::debug!("Eingabe fehlgeschlagen: {e:#}");
        }
    }

    fn fake(&self, ty: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        let c = self.conn.as_ref().context("keine Verbindung")?;
        c.xtest_fake_input(ty, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)?;
        Ok(())
    }

    fn try_inject(&mut self, ev: &InputEvent) -> Result<()> {
        match ev {
            InputEvent::MouseMove { x, y } => {
                let sx = (*x as u32 * (self.size.0.max(1) as u32 - 1) / 65535) as i16;
                let sy = (*y as u32 * (self.size.1.max(1) as u32 - 1) / 65535) as i16;
                self.fake(MOTION, 0, sx, sy)?;
            }
            InputEvent::MouseButton { button, down } => {
                let b = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 9,
                };
                if *down == self.pressed_buttons.contains(&b) {
                    return Ok(());
                }
                if *down {
                    self.pressed_buttons.push(b);
                } else {
                    self.pressed_buttons.retain(|p| *p != b);
                }
                self.fake(if *down { BUTTON_PRESS } else { BUTTON_RELEASE }, b, 0, 0)?;
            }
            InputEvent::Scroll { dx, dy } => {
                // X11 scrolls in notches (buttons 4-7); accumulate 120 units per notch.
                self.scroll.0 += *dx as i32;
                self.scroll.1 += *dy as i32;
                while self.scroll.1.abs() >= 120 {
                    let up = self.scroll.1 > 0;
                    self.click(if up { 4 } else { 5 })?;
                    self.scroll.1 -= if up { 120 } else { -120 };
                }
                while self.scroll.0.abs() >= 120 {
                    let left = self.scroll.0 < 0;
                    self.click(if left { 6 } else { 7 })?;
                    self.scroll.0 += if left { 120 } else { -120 };
                }
            }
            InputEvent::Key { hid_usage, down } => {
                let Some(code) = hid_to_linux(*hid_usage) else {
                    return Ok(());
                };
                let kc = (code + EVDEV_OFFSET) as Keycode;
                if *down {
                    if !self.pressed_keys.contains(&kc) {
                        self.pressed_keys.push(kc);
                    }
                } else {
                    self.pressed_keys.retain(|k| *k != kc);
                }
                self.fake(if *down { KEY_PRESS } else { KEY_RELEASE }, kc, 0, 0)?;
            }
            InputEvent::Text(text) => self.text(text)?,
            InputEvent::ReleaseAll => {
                for kc in std::mem::take(&mut self.pressed_keys) {
                    self.fake(KEY_RELEASE, kc, 0, 0)?;
                }
                for b in std::mem::take(&mut self.pressed_buttons) {
                    self.fake(BUTTON_RELEASE, b, 0, 0)?;
                }
            }
        }
        if let Some(c) = &self.conn {
            c.flush()?;
        }
        Ok(())
    }

    fn click(&self, button: u8) -> Result<()> {
        self.fake(BUTTON_PRESS, button, 0, 0)?;
        self.fake(BUTTON_RELEASE, button, 0, 0)
    }

    /// Type text independent of the host's layout: use a key that already produces the
    /// character, otherwise temporarily map a spare keycode to it.
    fn text(&mut self, text: &str) -> Result<()> {
        // Modifiers held for the viewer (e.g. Ctrl+Alt for AltGr) must not apply here.
        let held: Vec<Keycode> = self.pressed_keys.clone();
        for kc in &held {
            self.fake(KEY_RELEASE, *kc, 0, 0)?;
        }
        for ch in text.chars() {
            let sym = char_to_keysym(ch);
            let (kc, shift) = match self.keymap.find(sym) {
                Some(found) => found,
                None => {
                    let c = self.conn.as_ref().context("keine Verbindung")?;
                    let Some(kc) = self.keymap.map_spare(c, sym)? else {
                        continue;
                    };
                    (kc, false)
                }
            };
            if shift {
                self.fake(KEY_PRESS, SHIFT_L, 0, 0)?;
            }
            self.fake(KEY_PRESS, kc, 0, 0)?;
            self.fake(KEY_RELEASE, kc, 0, 0)?;
            if shift {
                self.fake(KEY_RELEASE, SHIFT_L, 0, 0)?;
            }
        }
        for kc in &held {
            self.fake(KEY_PRESS, *kc, 0, 0)?;
        }
        Ok(())
    }
}

impl Drop for X11Injector {
    fn drop(&mut self) {
        let _ = self.try_inject(&InputEvent::ReleaseAll);
        if let Some(c) = &self.conn {
            self.keymap.restore(c);
            let _ = c.flush();
        }
    }
}

/// Unicode character -> X11 keysym (Latin-1 directly, everything else via 0x0100_0000 + code point).
pub(super) fn char_to_keysym(ch: char) -> Keysym {
    match ch as u32 {
        cp @ (0x20..=0x7E | 0xA0..=0xFF) => cp,
        0x0A | 0x0D => 0xFF0D, // Return
        0x09 => 0xFF09,        // Tab
        cp => 0x0100_0000 | cp,
    }
}

/// The server's keycode -> keysym table, plus spare keycodes we borrowed for text.
#[derive(Default)]
struct Keymap {
    min: Keycode,
    per_code: usize,
    syms: Vec<Keysym>,
    /// Keycodes with no symbols, usable for temporary mappings.
    spare: Vec<Keycode>,
    /// Borrowed spare keycodes in use order (oldest first) and their keysym.
    borrowed: Vec<(Keycode, Keysym)>,
}

impl Keymap {
    fn load(c: &RustConnection) -> Result<Self> {
        let (min, max) = (c.setup().min_keycode, c.setup().max_keycode);
        let r = c.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per_code = r.keysyms_per_keycode as usize;
        let spare = (min..=max)
            .filter(|kc| {
                let i = (*kc - min) as usize * per_code;
                r.keysyms[i..i + per_code].iter().all(|s| *s == 0)
            })
            // Leave the lowest ones alone; some are reserved by XKB.
            .rev()
            .take(8)
            .collect();
        Ok(Self {
            min,
            per_code,
            syms: r.keysyms,
            spare,
            borrowed: Vec::new(),
        })
    }

    /// A keycode producing `sym` at level 1 (plain) or 2 (with Shift).
    fn find(&self, sym: Keysym) -> Option<(Keycode, bool)> {
        if let Some((kc, _)) = self.borrowed.iter().find(|(_, s)| *s == sym) {
            return Some((*kc, false));
        }
        if self.per_code == 0 {
            return None;
        }
        for level in 0..2.min(self.per_code) {
            for (i, chunk) in self.syms.chunks(self.per_code).enumerate() {
                if chunk[level] == sym {
                    return Some((self.min + i as Keycode, level == 1));
                }
            }
        }
        None
    }

    /// Map a spare keycode to `sym` (reusing the least recently borrowed one).
    fn map_spare(&mut self, c: &RustConnection, sym: Keysym) -> Result<Option<Keycode>> {
        let kc = if let Some(kc) = self.spare.pop() {
            kc
        } else if !self.borrowed.is_empty() {
            self.borrowed.remove(0).0
        } else {
            return Ok(None);
        };
        c.change_keyboard_mapping(1, kc, 2, &[sym, sym])?.check()?;
        self.borrowed.push((kc, sym));
        Ok(Some(kc))
    }

    fn restore(&mut self, c: &RustConnection) {
        for (kc, _) in std::mem::take(&mut self.borrowed) {
            let _ = c.change_keyboard_mapping(1, kc, 2, &[0, 0]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms() {
        assert_eq!(char_to_keysym('a'), 0x61);
        assert_eq!(char_to_keysym('ä'), 0xE4);
        assert_eq!(char_to_keysym('€'), 0x0100_20AC);
        assert_eq!(char_to_keysym('\n'), 0xFF0D);
    }
}
