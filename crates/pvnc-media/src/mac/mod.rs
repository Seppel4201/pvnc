//! macOS: ScreenCaptureKit capture, VideoToolbox H.264 encoding, CGEvent input.
//!
//! Requires the "Screen Recording" and "Accessibility" permissions (System Settings >
//! Privacy & Security). [`permissions`] checks and requests them.

mod input;
mod stream;
mod video_layer;

pub use input::Injector;
pub use stream::{DisplayInfo, HostStream, list_displays};
pub use video_layer::VideoLayer;

/// Screen Recording / Accessibility permission state.
pub mod permissions {
    /// True if this process may capture the screen. Does not prompt.
    pub fn has_screen_recording() -> bool {
        objc2_core_graphics::CGPreflightScreenCaptureAccess()
    }

    /// Ask for screen recording permission (shows the system dialog once).
    pub fn request_screen_recording() -> bool {
        objc2_core_graphics::CGRequestScreenCaptureAccess()
    }

    /// True if this process may post keyboard/mouse events. Does not prompt.
    pub fn has_accessibility() -> bool {
        objc2_core_graphics::CGPreflightPostEventAccess()
    }

    /// Ask for accessibility (input injection) permission.
    pub fn request_accessibility() -> bool {
        objc2_core_graphics::CGRequestPostEventAccess()
    }
}
