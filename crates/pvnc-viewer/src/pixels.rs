//! Picture source for sessions that deliver finished pixels instead of video, such as
//! a VNC connection to the screen sharing built into the target.

use std::time::Duration;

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

/// The remote mouse pointer, drawn by this computer's own window system so it moves
/// without any delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    /// Red, green, blue, alpha; `width * height * 4` bytes. Empty = hide the pointer.
    pub rgba: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
}

type Waker = Box<dyn Fn() + Send + Sync>;

/// The remote screen as BGRA pixels (blue, green, red, alpha), shared between the
/// session that fills it and the window that shows it.
pub struct Pixels {
    state: Mutex<State>,
    changed: Condvar,
    /// Latest pointer shape and a counter that grows with every new one.
    cursor: Mutex<(u64, Option<CursorImage>)>,
    /// Wakes the window when the pointer changed.
    waker: Mutex<Option<Waker>>,
}

pub(crate) struct State {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Area not yet shown, `None` when the window is up to date.
    pub dirty: Option<Damage>,
}

impl Pixels {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            state: Mutex::new(State {
                width,
                height,
                data: vec![0; (width * height * 4) as usize],
                dirty: None,
            }),
            changed: Condvar::new(),
            cursor: Mutex::new((0, None)),
            waker: Mutex::new(None),
        }
    }

    /// A new pointer shape from the remote computer.
    pub fn set_cursor(&self, c: CursorImage) {
        {
            let mut cur = self.cursor.lock();
            cur.0 += 1;
            cur.1 = Some(c);
        }
        if let Some(w) = &*self.waker.lock() {
            w();
        }
    }

    pub(crate) fn set_waker(&self, w: Waker) {
        *self.waker.lock() = Some(w);
    }

    /// The pointer shape, if it is newer than generation `seen` (which is updated).
    pub(crate) fn new_cursor(&self, seen: &mut u64) -> Option<CursorImage> {
        let cur = self.cursor.lock();
        if cur.0 == *seen {
            return None;
        }
        *seen = cur.0;
        cur.1.clone()
    }

    pub fn size(&self) -> (u32, u32) {
        let s = self.state.lock();
        (s.width, s.height)
    }

    /// Copy the changed area from a full picture of `width` x `height` pixels.
    /// A new size replaces everything.
    pub fn update(&self, width: u32, height: u32, data: &[u8], damage: Damage) {
        let stride = width as usize * 4;
        assert!(data.len() >= stride * height as usize, "picture too small");
        let mut s = self.state.lock();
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
        drop(s);
        self.changed.notify_one();
    }

    /// Wait up to `timeout` for a change, then hand the picture and the changed area to
    /// `f` (under the lock, so keep it short) and mark it as shown.
    pub(crate) fn take(&self, timeout: Duration, f: impl FnOnce(&State, Damage)) -> bool {
        let mut s = self.state.lock();
        if s.dirty.is_none() {
            self.changed.wait_for(&mut s, timeout);
        }
        let Some(d) = s.dirty.take() else {
            return false;
        };
        f(&s, d);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_pointer_wakes_the_window_once() {
        let p = Pixels::new(4, 4);
        let woken = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let w = woken.clone();
        p.set_waker(Box::new(move || {
            w.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        let mut seen = 0;
        assert_eq!(p.new_cursor(&mut seen), None);
        let c = CursorImage {
            rgba: vec![1; 16],
            width: 2,
            height: 2,
            hot_x: 1,
            hot_y: 0,
        };
        p.set_cursor(c.clone());
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(p.new_cursor(&mut seen), Some(c));
        assert_eq!(p.new_cursor(&mut seen), None, "only once");
    }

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
