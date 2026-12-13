//! Linux media layer (X11). H.264 runs in software via OpenH264, compiled in, so
//! the binary needs no codec library on the system.

mod convert;
mod decoder;
mod input;
mod stream;

pub use decoder::H264Decoder;
pub use input::Injector;
pub use stream::HostStream;
