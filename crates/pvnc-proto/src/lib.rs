//! PVNC wire protocol.
//!
//! Every datagram that travels through the encrypted tunnel starts with a one byte
//! [`Kind`]. Video uses a compact hand-written header because it is the hot path;
//! everything else is serialized with `postcard`.

pub mod input;
pub mod message;
pub mod video;

pub use input::InputEvent;
pub use message::{Control, Datagram, DecodeError};
pub use video::{Fragmenter, ReassembledFrame, Reassembler, ReassemblyEvent, VideoFragment};

/// Protocol version. Bumped on any incompatible change.
pub const PROTOCOL_VERSION: u16 = 1;

/// Largest plaintext datagram we hand to the tunnel.
///
/// 1500 (Ethernet MTU) - 40 (IPv6) - 8 (UDP) - 32 (WireGuard data overhead)
/// - 16 (worst case WireGuard padding) - 2 (our length prefix) = 1402, rounded down.
pub const MAX_DATAGRAM: usize = 1400;
