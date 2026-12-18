//! Cleaner pictures while a window is dragged.
//!
//! Apple's Screen Sharing sends a dragged window only about ten times a second, and
//! sometimes in pieces: a thin strip of the new position first, the rest about 80 ms
//! later (the title bar looks torn), and the old position is cleaned up late (a ghost of
//! the old title bar stays for up to 200 ms). Two remedies, both only while a mouse
//! button is down or was just released:
//!
//! - refresh: after each large update, ask for the whole recently changed area again
//!   (non-incremental), so ghosts at old positions are replaced by the current picture;
//!   once more when the button is released.
//! - hold: a thin strip that is much smaller than the recent large updates is marked
//!   [`crate::Update::hold`], so the viewer shows it together with the next update
//!   (at most [`HOLD_MAX`] later) instead of on its own.
//!
//! `PVNC_VNC_DRAGFIX=off|refresh|hold|both` (default both) chooses, for comparing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::Rect;

/// Which remedies are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragFix {
    pub refresh: bool,
    pub hold: bool,
}

impl Default for DragFix {
    fn default() -> Self {
        DragFix {
            refresh: true,
            hold: true,
        }
    }
}

impl DragFix {
    pub fn from_env() -> Self {
        Self::parse(std::env::var("PVNC_VNC_DRAGFIX").ok().as_deref())
    }

    fn parse(v: Option<&str>) -> Self {
        let (refresh, hold) = match v.map(str::trim) {
            Some("off") => (false, false),
            Some("refresh") => (true, false),
            Some("hold") => (false, true),
            _ => (true, true),
        };
        DragFix { refresh, hold }
    }
}

/// A held strip is shown at the latest this long after it arrived.
pub const HOLD_MAX: Duration = Duration::from_millis(100);
/// Changes older than this no longer count as part of the drag.
const RECENT: Duration = Duration::from_millis(300);
/// The drag still counts this long after the button went up.
const AFTER_RELEASE: Duration = Duration::from_millis(200);
/// At most one refresh request per this time.
const REFRESH_GAP: Duration = Duration::from_millis(90);
/// An update this large (pixels) is a moved window, not a detail.
const LARGE: u32 = 100_000;
/// A held strip is at most this high (or wide).
const STRIP: u16 = 96;

fn area(r: Rect) -> u32 {
    r.w as u32 * r.h as u32
}

/// What to do with one update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Decision {
    pub hold: bool,
    /// Ask for this area completely again.
    pub refresh: Option<Rect>,
}

pub(crate) struct Tracker {
    fix: DragFix,
    recent: VecDeque<(Instant, Rect)>,
    pressed: bool,
    released_at: Option<Instant>,
    last_refresh: Option<Instant>,
    /// The area last asked for completely; its answer is not a new change.
    asked: Option<Rect>,
}

impl Tracker {
    pub fn new(fix: DragFix) -> Self {
        Tracker {
            fix,
            recent: VecDeque::new(),
            pressed: false,
            released_at: None,
            last_refresh: None,
            asked: None,
        }
    }

    /// A mouse button state was sent. When a drag just ended, returns the area to ask
    /// for completely once more, so nothing stale stays on screen.
    pub fn buttons(&mut self, now: Instant, down: bool) -> Option<Rect> {
        let was = self.pressed;
        self.pressed = down;
        if down {
            self.released_at = None;
            return None;
        }
        if !was {
            return None;
        }
        self.released_at = Some(now);
        if !self.fix.refresh {
            return None;
        }
        self.asked = self.recent_area(now);
        self.asked
    }

    fn dragging(&self, now: Instant) -> bool {
        self.pressed
            || self
                .released_at
                .is_some_and(|t| now.saturating_duration_since(t) < AFTER_RELEASE)
    }

    fn forget_old(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > RECENT)
        {
            self.recent.pop_front();
        }
    }

    fn recent_area(&mut self, now: Instant) -> Option<Rect> {
        self.forget_old(now);
        let r = self
            .recent
            .iter()
            .fold(Rect::default(), |a, (_, r)| a.union(*r));
        (!r.is_empty()).then_some(r)
    }

    /// An update with this changed area arrived.
    pub fn update(&mut self, now: Instant, damage: Rect) -> Decision {
        self.forget_old(now);
        if !damage.is_empty() && self.asked == Some(damage) {
            // The answer to our own request: counting it would make every later
            // request bigger and bigger.
            self.asked = None;
            return Decision::default();
        }
        if damage.is_empty() || !self.dragging(now) {
            if !damage.is_empty() {
                self.recent.push_back((now, damage));
            }
            return Decision::default();
        }
        let large = self.recent.iter().map(|(_, r)| area(*r)).max().unwrap_or(0);
        let a = area(damage);
        let hold = self.fix.hold
            && large >= LARGE
            && a * 4 < large
            && (damage.h <= STRIP || damage.w <= STRIP);
        self.recent.push_back((now, damage));
        let mut refresh = None;
        if self.fix.refresh
            && a >= LARGE
            && a * 2 >= large
            && self
                .last_refresh
                .is_none_or(|t| now.saturating_duration_since(t) >= REFRESH_GAP)
        {
            self.last_refresh = Some(now);
            refresh = self.recent_area(now);
            self.asked = refresh;
        }
        Decision { hold, refresh }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect { x, y, w, h }
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn settings_from_the_environment_value() {
        assert_eq!(DragFix::parse(None), DragFix::default());
        assert_eq!(
            DragFix::parse(Some("off")),
            DragFix {
                refresh: false,
                hold: false
            }
        );
        assert!(DragFix::parse(Some("hold")).hold);
        assert!(!DragFix::parse(Some("hold")).refresh);
        assert!(DragFix::parse(Some("refresh")).refresh);
    }

    #[test]
    fn nothing_happens_without_a_drag() {
        let mut t = Tracker::new(DragFix::default());
        let t0 = Instant::now();
        assert_eq!(t.update(t0, r(0, 50, 1700, 950)), Decision::default());
        assert_eq!(
            t.update(t0 + 20 * MS, r(0, 44, 1700, 64)),
            Decision::default()
        );
    }

    /// The pattern from a real Mac: a large window update, then a thin strip.
    #[test]
    fn a_thin_strip_during_a_drag_is_held_and_large_updates_refresh() {
        let mut t = Tracker::new(DragFix::default());
        let t0 = Instant::now();
        assert_eq!(t.buttons(t0, true), None);
        let first = t.update(t0, r(0, 25, 1700, 968));
        assert!(!first.hold);
        assert_eq!(first.refresh, Some(r(0, 25, 1700, 968)));
        let strip = t.update(t0 + 20 * MS, r(0, 44, 1720, 64));
        assert!(strip.hold, "thin strip right after a large update");
        assert_eq!(strip.refresh, None);
        // The next large update, too soon after the last refresh: no new request.
        let soon = t.update(t0 + 50 * MS, r(0, 57, 1829, 936));
        assert_eq!(soon.refresh, None);
        let later = t.update(t0 + 150 * MS, r(389, 68, 1531, 925));
        assert_eq!(
            later.refresh,
            Some(r(0, 25, 1920, 968)),
            "everything changed lately, including the old position"
        );
        // The answer to that request is neither a change nor a reason to ask again.
        assert_eq!(
            t.update(t0 + 260 * MS, r(0, 25, 1920, 968)),
            Decision::default()
        );
        // The Dock and other small things that are not strips are shown as they come.
        assert!(!t.update(t0 + 270 * MS, r(1378, 26, 293, 159)).hold);
    }

    #[test]
    fn releasing_the_button_asks_for_the_dragged_area_once_more() {
        let mut t = Tracker::new(DragFix::default());
        let t0 = Instant::now();
        t.buttons(t0, true);
        t.update(t0, r(100, 100, 800, 600));
        t.update(t0 + 100 * MS, r(200, 120, 800, 600));
        assert_eq!(t.buttons(t0 + 150 * MS, false), Some(r(100, 100, 900, 620)));
        // Pointer moves without a button: nothing more.
        assert_eq!(t.buttons(t0 + 160 * MS, false), None);
        // Shortly after the release a late strip is still held ...
        assert!(t.update(t0 + 200 * MS, r(0, 100, 1000, 40)).hold);
        // ... but not once the drag is over.
        assert!(!t.update(t0 + 500 * MS, r(0, 100, 1000, 40)).hold);
    }

    #[test]
    fn switched_off_remedies_do_nothing() {
        let mut t = Tracker::new(DragFix::parse(Some("off")));
        let t0 = Instant::now();
        t.buttons(t0, true);
        assert_eq!(t.update(t0, r(0, 25, 1700, 968)), Decision::default());
        assert_eq!(
            t.update(t0 + 20 * MS, r(0, 44, 1720, 64)),
            Decision::default()
        );
        assert_eq!(t.buttons(t0 + 30 * MS, false), None);
    }
}
