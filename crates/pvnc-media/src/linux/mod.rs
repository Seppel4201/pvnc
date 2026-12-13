//! Linux media layer (X11, and Wayland through xdg-desktop-portal + PipeWire). H.264 runs in software via OpenH264, compiled in, so
//! the binary needs no codec library on the system.

mod decoder;
mod input;
mod portal;
mod stream;
mod wayland;
mod wayland_input;

pub use crate::soft::HostStream;
pub use decoder::H264Decoder;

/// Ask for the Wayland screen sharing permission up front (no-op on X11), so the
/// desktop dialog appears when the host starts and not when the first viewer connects.
pub fn prepare_host() -> anyhow::Result<()> {
    if portal::is_wayland() {
        portal::Portal::get()?;
    }
    Ok(())
}

/// Input injection: XTEST on X11, the portal's RemoteDesktop session on Wayland.
pub enum Injector {
    X11(Box<input::X11Injector>),
    Wayland(wayland_input::WaylandInjector),
}

impl Injector {
    pub fn new(display_id: Option<u32>) -> Self {
        if portal::is_wayland() {
            Self::Wayland(Default::default())
        } else {
            Self::X11(Box::new(input::X11Injector::new(display_id)))
        }
    }

    pub fn inject(&mut self, ev: &pvnc_proto::InputEvent) {
        match self {
            Self::X11(i) => i.inject(ev),
            Self::Wayland(i) => i.inject(ev),
        }
    }
}
