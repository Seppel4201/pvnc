//! Pairing and trust.
//!
//! Two devices pair once: the host shows a 6-digit code, the user types it on the
//! viewer. SPAKE2 turns the code into a strong shared key without ever sending it, so a
//! network attacker gets exactly one guess per attempt (1 in 1,000,000) and the host
//! stops after [`MAX_ATTEMPTS`]. The shared key then protects the exchange of both
//! devices' WireGuard public keys. After that, only those keys can connect.

mod pairing;
mod store;

pub use pairing::{MAX_ATTEMPTS, PairingCode, PairingOutcome, pair_with_host, serve_pairing};
pub use store::{TrustStore, TrustedDevice, load_or_create_identity};
