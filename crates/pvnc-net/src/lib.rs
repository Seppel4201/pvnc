//! Encrypted, authenticated UDP transport.
//!
//! Uses the WireGuard protocol (Noise IK, Curve25519, ChaCha20-Poly1305) via Mullvad's
//! GotaTun implementation, embedded directly in the application: no VPN client, no
//! virtual network interface, no admin rights. Only peers whose static public key is
//! accepted by the [`Authorizer`] can complete a handshake; everything else is dropped
//! before any state is allocated.

mod endpoint;
mod identity;

pub use endpoint::{Authorizer, Endpoint, Event, MTU_PAYLOAD};
pub use identity::{Identity, PeerKey, fingerprint};
