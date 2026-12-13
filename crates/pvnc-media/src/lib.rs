//! Platform media layer: screen capture, hardware encoding, input injection.
//!
//! The rest of PVNC only sees [`EncodedFrame`]s (H.264 Annex-B access units) and
//! [`pvnc_proto::InputEvent`]s; everything OS-specific lives in `mac` / `windows` / `linux`.

pub mod annexb;
pub mod keymap;

#[cfg(target_os = "macos")]
pub mod mac;

#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(any(target_os = "linux", windows))]
pub mod soft;

/// Screen capture + encoding and input injection for the current platform.
#[cfg(target_os = "macos")]
pub use mac::{HostStream, Injector};

#[cfg(target_os = "linux")]
pub use linux::{HostStream, Injector};
#[cfg(windows)]
pub use windows::{HostStream, Injector};

use bytes::Bytes;

/// One encoded access unit in Annex-B format (start codes), ready for any decoder.
/// Keyframes carry their parameter sets (SPS/PPS) inline.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub keyframe: bool,
    /// Capture time, microseconds since the stream started.
    pub pts_us: u64,
}

/// A decoded picture in NV12 layout (Y plane, then interleaved UV plane at half
/// resolution), as produced by hardware decoders.
#[derive(Debug, Clone)]
pub struct Nv12Frame {
    /// Visible size.
    pub width: u32,
    pub height: u32,
    /// Bytes per row of both planes.
    pub pitch: u32,
    /// Allocated rows of the Y plane (>= height, decoders pad to 16).
    pub coded_height: u32,
    pub data: Vec<u8>,
}

impl Nv12Frame {
    pub fn y_plane(&self) -> &[u8] {
        &self.data[..(self.pitch * self.coded_height) as usize]
    }

    pub fn uv_plane(&self) -> &[u8] {
        let start = (self.pitch * self.coded_height) as usize;
        let len = (self.pitch * self.height.div_ceil(2)) as usize;
        &self.data[start..(start + len).min(self.data.len())]
    }
}

#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// Which display to capture; `None` = main display.
    pub display_id: Option<u32>,
    /// Upper bound for the encoded size; the display is scaled down to fit, keeping aspect.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub show_cursor: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            display_id: None,
            max_width: 3840,
            max_height: 2160,
            fps: 60,
            bitrate_bps: 20_000_000,
            show_cursor: true,
        }
    }
}

/// Fit `w`x`h` into `max_w`x`max_h` keeping aspect ratio; both results even (H.264 4:2:0).
pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_even() {
        assert_eq!(fit_size(5120, 2880, 3840, 2160), (3840, 2160));
        assert_eq!(fit_size(1920, 1080, 3840, 2160), (1920, 1080));
        assert_eq!(fit_size(3024, 1964, 1920, 1080), (1662, 1080));
        assert_eq!(fit_size(1365, 767, 4000, 4000), (1364, 766));
    }
}
