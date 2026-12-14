//! Even picture timing for sources that deliver pictures at an uneven rate, such as
//! a VNC server: 25-40 pictures a second that arrive 15 ms apart, then 50 ms apart,
//! look jerky even though enough arrive. The pacer shows real pictures only (nothing
//! is blended, so nothing smears), but holds a picture that comes early until the
//! usual gap since the last one has passed. Late pictures are shown at once.

use std::time::{Duration, Instant};

/// Gaps longer than this are pauses (nothing changed), not the picture rate.
const PAUSE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone)]
pub struct Pacer {
    /// Smoothed gap between arriving pictures, in seconds.
    gap: Option<f64>,
    last_arrival: Option<Instant>,
    last_shown: Option<Instant>,
    /// Share of the usual gap a picture must keep from the previous one.
    keep: f64,
    /// Longest a picture is held back.
    max_hold: Duration,
}

impl Default for Pacer {
    fn default() -> Self {
        Self {
            gap: None,
            last_arrival: None,
            last_shown: None,
            keep: 0.9,
            max_hold: Duration::from_millis(25),
        }
    }
}

impl Pacer {
    /// `keep`: share of the usual gap a picture keeps from the previous one;
    /// `max_hold`: longest a picture is held back.
    pub fn new(keep: f64, max_hold: Duration) -> Self {
        Self {
            keep,
            max_hold,
            ..Self::default()
        }
    }

    /// The setting from `PVNC_PACING`: `off` (each picture at once), `smooth` (evener,
    /// about 17 ms later), anything else the default (about 7 ms later). Measured with
    /// `pvnc sim --measure` at 30 fps ±50 %: spread of the gaps ±12 ms without pacing,
    /// ±7 ms by default, ±5 ms smooth.
    pub fn from_setting(setting: Option<&str>) -> Option<Self> {
        match setting.map(str::trim) {
            Some("off") => None,
            Some("smooth") => Some(Self::new(1.0, Duration::from_millis(40))),
            _ => Some(Self::default()),
        }
    }

    /// A picture arrived (its first change, if several were merged). Returns when it
    /// should be shown.
    pub fn arrived(&mut self, at: Instant) -> Instant {
        if let Some(prev) = self.last_arrival
            && let Some(d) = at.checked_duration_since(prev)
            && d < PAUSE
        {
            let d = d.as_secs_f64();
            self.gap = Some(match self.gap {
                Some(g) => g + (d - g) * 0.1,
                None => d,
            });
        }
        self.last_arrival = Some(at);
        let (Some(gap), Some(shown)) = (self.gap, self.last_shown) else {
            return at;
        };
        let even = shown + Duration::from_secs_f64(gap * self.keep);
        even.clamp(at, at + self.max_hold)
    }

    /// The picture is on screen now.
    pub fn shown(&mut self, at: Instant) {
        self.last_shown = Some(at);
    }

    /// Show times for a list of arrival times, for measurements.
    pub fn simulate(&mut self, arrivals: &[Instant]) -> Vec<Instant> {
        arrivals
            .iter()
            .map(|&a| {
                let t = self.arrived(a);
                self.shown(t);
                t
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn times(ms: &[u64]) -> (Instant, Vec<Instant>) {
        let t0 = Instant::now();
        (
            t0,
            ms.iter().map(|&m| t0 + Duration::from_millis(m)).collect(),
        )
    }

    fn gaps(t: &[Instant]) -> Vec<u64> {
        t.windows(2)
            .map(|w| (w[1] - w[0]).as_millis() as u64)
            .collect()
    }

    #[test]
    fn regular_pictures_are_not_delayed() {
        let (_, a) = times(&[0, 33, 66, 100, 133, 166, 200]);
        let shown = Pacer::default().simulate(&a);
        assert_eq!(shown, a);
    }

    #[test]
    fn an_early_picture_waits_for_an_even_gap() {
        // Steady 33 ms, then one late (50) and one early (17 after it).
        let (_, a) = times(&[0, 33, 66, 100, 133, 183, 200, 233]);
        let shown = Pacer::default().simulate(&a);
        let g = gaps(&shown);
        assert_eq!(g[4], 50, "late: shown at once");
        assert!(g[5] >= 27, "early one held: {g:?}");
        assert!(shown[7] - a[7] < Duration::from_millis(15), "catches up");
    }

    #[test]
    fn settings() {
        assert!(Pacer::from_setting(Some("off")).is_none());
        assert_eq!(Pacer::from_setting(Some("smooth")).unwrap().keep, 1.0);
        assert_eq!(Pacer::from_setting(None).unwrap().keep, 0.9);
    }

    #[test]
    fn never_held_longer_than_the_limit() {
        let (_, a) = times(&[0, 100, 110, 120, 121, 122]);
        let shown = Pacer::default().simulate(&a);
        for (s, a) in shown.iter().zip(&a) {
            assert!(*s - *a <= Duration::from_millis(25));
        }
    }
}
