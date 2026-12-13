//! Pairing and trust.
//!
//! Usually two devices pair by confirmation (see [`confirm`](crate::pair_by_confirmation)):
//! both screens show the same number, the host allows, the viewer confirms.
//!
//! Without anyone at the host, the code flow works instead: the host shows a 6-digit
//! code, the user types it on the
//! viewer. SPAKE2 turns the code into a strong shared key without ever sending it, so a
//! network attacker gets exactly one guess per attempt (1 in 1,000,000) and the host
//! stops after [`MAX_ATTEMPTS`]. The shared key then protects the exchange of both
//! devices' WireGuard public keys. After that, only those keys can connect.

mod confirm;
mod pairing;
mod store;

pub use confirm::{
    CodeWindow, ConfirmCode, DECISION_TIMEOUT, Request, pair_by_confirmation, serve_host,
};
pub use pairing::{MAX_ATTEMPTS, PairingCode, PairingOutcome, pair_with_host, serve_pairing};
pub use store::{TrustStore, TrustedDevice, load_or_create_identity};
