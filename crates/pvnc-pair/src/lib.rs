//! Login and trust.
//!
//! A viewer logs in to a host with a user name and password of the host computer
//! (see [`login`]). The login is encrypted to the host's WireGuard key. Afterwards the
//! host trusts the viewer's WireGuard key, permanently with "stay logged in" or for
//! one session. Only trusted keys can open a WireGuard session.

mod login;
mod store;

pub use login::{HostInfo, LOCKOUT, LoginRequest, MAX_FAILURES, login, serve_logins};
pub use store::{TrustStore, TrustedDevice, load_or_create_identity};
