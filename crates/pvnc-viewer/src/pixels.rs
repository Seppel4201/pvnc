//! Picture source for sessions that deliver finished pixels instead of video, such as
//! a VNC connection to the screen sharing built into the target.

use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// A changed area in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Damage {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Damage {
    fn union(self, o: Damage) -> Damage {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        Damage {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }
}

/// The remote mouse pointer's picture: RGBA, row by row, with the hotspot (the pixel
/// that points). An empty picture hides the pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

type Waker = Box<dyn Fn() + Send + Sync>;

/// The remote screen as BGRA pixels (blue, green, red, alpha), shared between the
/// session that fills it and the window that shows it.
pub struct Pixels {
    state: Mutex<State>,
    changed: Condvar,
    /// A pointer picture the window has not taken yet.
    cursor: Mutex<Option<CursorImage>>,
    /// Wakes the window when a pointer picture arrives.
    cursor_waker: Mutex<Option<Waker>>,
}

pub(crate) struct State {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Area not yet shown, `None` when the window is up to date.
    pub dirty: Option<Damage>,
    /// When the oldest change not yet shown arrived.
    pub dirty_since: Option<Instant>,
    /// The changes are only a piece of a picture: show them at this time, or earlier
    /// together with the next normal update.
    pub held_until: Option<Instant>,
}

impl Pixels {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            state: Mutex::new(State {
                width,
                height,
                data: vec![0; (width * height * 4) as usize],
                dirty: None,
                dirty_since: None,
                held_until: None,
            }),
            changed: Condvar::new(),
            cursor: Mutex::new(None),
            cursor_waker: Mutex::new(None),
        }
    }

    /// The remote pointer has a new picture. The window draws it as its own mouse
    /// pointer, so it moves without waiting for the network.
    pub fn set_cursor(&self, c: CursorImage) {
        *self.cursor.lock() = Some(c);
        if let Some(wake) = &*self.cursor_waker.lock() {
            wake();
        }
    }

    pub(crate) fn take_cursor(&self) -> Option<CursorImage> {
        self.cursor.lock().take()
    }

    pub(crate) fn on_cursor(&self, wake: Waker) {
        *self.cursor_waker.lock() = Some(wake);
    }

    pub fn size(&self) -> (u32, u32) {
        let s = self.state.lock();
        (s.width, s.height)
    }

    /// Copy the changed area from a full picture of `width` x `height` pixels.
    /// A new size replaces everything.
    pub fn update(&self, width: u32, height: u32, data: &[u8], damage: Damage) {
        self.store(width, height, data, damage, None);
    }

    /// Like [`Pixels::update`], for a change that is probably only a piece of the next
    /// picture: it is shown with the next update, or after `at_most` on its own.
    pub fn hold(&self, width: u32, height: u32, data: &[u8], damage: Damage, at_most: Duration) {
        self.store(width, height, data, damage, Some(at_most));
    }

    fn store(&self, width: u32, height: u32, data: &[u8], damage: Damage, hold: Option<Duration>) {
        let stride = width as usize * 4;
        assert!(data.len() >= stride * height as usize, "picture too small");
        let mut s = self.state.lock();
        match hold {
            // The earliest deadline counts, so pieces are never held longer.
            Some(d) => {
                let until = Instant::now() + d;
                s.held_until = Some(s.held_until.map_or(until, |t| t.min(until)));
            }
            None => s.held_until = None,
        }
        let damage = if (s.width, s.height) != (width, height) {
            s.width = width;
            s.height = height;
            s.data = data[..stride * height as usize].to_vec();
            s.dirty = None;
            Damage {
                x: 0,
                y: 0,
                w: width,
                h: height,
            }
        } else {
            let x0 = damage.x.min(width) as usize * 4;
            let x1 = (damage.x + damage.w).min(width) as usize * 4;
            for row in damage.y.min(height)..(damage.y + damage.h).min(height) {
                let o = row as usize * stride;
                s.data[o + x0..o + x1].copy_from_slice(&data[o + x0..o + x1]);
            }
            damage
        };
        if damage.w == 0 || damage.h == 0 {
            return;
        }
        s.dirty = Some(match s.dirty {
            Some(d) => d.union(damage),
            None => damage,
        });
        s.dirty_since.get_or_insert_with(Instant::now);
        drop(s);
        self.changed.notify_one();
    }

    /// Wait up to `timeout` for a change; when one is there, return when it arrived.
    pub(crate) fn wait(&self, timeout: Duration) -> Option<Instant> {
        let mut s = self.state.lock();
        if self.ready(&mut s, timeout) {
            s.dirty_since
        } else {
            None
        }
    }

    /// Wait up to `timeout` until there is a change to show that is not held back.
    fn ready(&self, s: &mut parking_lot::MutexGuard<'_, State>, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if s.dirty.is_some() {
                match s.held_until {
                    None => return true,
                    Some(t) if t <= now => {
                        s.held_until = None;
                        return true;
                    }
                    Some(_) => {}
                }
            }
            if now >= end {
                return false;
            }
            let until = match (s.dirty, s.held_until) {
                (Some(_), Some(t)) => t.min(end),
                _ => end,
            };
            self.changed.wait_until(s, until);
        }
    }

    /// Wait up to `timeout` for a change, then hand the picture and the changed area to
    /// `f` (under the lock, so keep it short) and mark it as shown.
    pub(crate) fn take(&self, timeout: Duration, f: impl FnOnce(&State, Damage)) -> bool {
        let mut s = self.state.lock();
        if !self.ready(&mut s, timeout) {
            return false;
        }
        let Some(d) = s.dirty.take() else {
            return false;
        };
        s.dirty_since = None;
        f(&s, d);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u32, h: u32, v: u8) -> Vec<u8> {
        vec![v; (w * h * 4) as usize]
    }

    #[test]
    fn only_the_damaged_area_is_copied_and_merged() {
        let p = Pixels::new(4, 4);
        p.update(
            4,
            4,
            &picture(4, 4, 7),
            Damage {
                x: 1,
                y: 1,
                w: 1,
                h: 1,
            },
        );
        p.update(
            4,
            4,
            &picture(4, 4, 7),
            Damage {
                x: 3,
                y: 2,
                w: 1,
                h: 2,
            },
        );
        let mut seen = None;
        assert!(p.take(Duration::ZERO, |s, d| {
            seen = Some(d);
            assert_eq!(s.data[(4 + 1) * 4], 7);
            assert_eq!(s.data[0], 0, "outside the damage stays old");
        }));
        assert_eq!(
            seen,
            Some(Damage {
                x: 1,
                y: 1,
                w: 3,
                h: 3
            })
        );
        assert!(!p.take(Duration::ZERO, |_, _| unreachable!()));
    }

    #[test]
    fn a_held_piece_waits_for_the_next_update_or_its_deadline() {
        let p = Pixels::new(4, 4);
        let all = Damage {
            x: 0,
            y: 0,
            w: 4,
            h: 1,
        };
        p.hold(4, 4, &picture(4, 4, 1), all, Duration::from_millis(200));
        assert!(!p.take(Duration::from_millis(20), |_, _| {}), "held");
        p.update(
            4,
            4,
            &picture(4, 4, 2),
            Damage {
                x: 0,
                y: 3,
                w: 4,
                h: 1,
            },
        );
        let mut seen = None;
        assert!(p.take(Duration::ZERO, |s, d| {
            seen = Some(d);
            assert_eq!(s.data[0], 1);
            assert_eq!(s.data[15 * 4], 2);
        }));
        assert_eq!(
            seen,
            Some(Damage {
                x: 0,
                y: 0,
                w: 4,
                h: 4
            }),
            "shown together"
        );

        p.hold(4, 4, &picture(4, 4, 3), all, Duration::from_millis(30));
        let start = Instant::now();
        assert!(
            p.take(Duration::from_millis(500), |_, _| {}),
            "shown alone after the deadline"
        );
        assert!(start.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn a_new_size_replaces_everything() {
        let p = Pixels::new(4, 4);
        p.update(
            2,
            3,
            &picture(2, 3, 9),
            Damage {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
        );
        assert_eq!(p.size(), (2, 3));
        assert!(p.take(Duration::ZERO, |s, d| {
            assert_eq!(
                d,
                Damage {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 3
                }
            );
            assert_eq!(s.data.len(), 24);
        }));
    }
}
