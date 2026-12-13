use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use gotatun_crypto::x25519::{PublicKey, StaticSecret};
use sha2::{Digest, Sha256};

/// A peer's static WireGuard public key.
pub type PeerKey = [u8; 32];

/// This device's long-term key pair.
#[derive(Clone)]
pub struct Identity {
    secret: StaticSecret,
    public: PublicKey,
}

impl Identity {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        Self::from_secret_bytes(bytes)
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn from_base64(s: &str) -> Result<Self> {
        let raw = B64
            .decode(s.trim())
            .context("identity is not valid base64")?;
        let Ok(bytes) = <[u8; 32]>::try_from(raw.as_slice()) else {
            bail!("identity must be 32 bytes")
        };
        Ok(Self::from_secret_bytes(bytes))
    }

    pub fn secret_base64(&self) -> String {
        B64.encode(self.secret.to_bytes())
    }

    pub fn public_key(&self) -> PeerKey {
        *self.public.as_bytes()
    }

    /// X25519 shared secret with `peer`, or `None` for a degenerate (low-order) key.
    pub fn diffie_hellman(&self, peer: &PeerKey) -> Option<[u8; 32]> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(*peer));
        shared.was_contributory().then(|| shared.to_bytes())
    }

    pub(crate) fn secret(&self) -> &StaticSecret {
        &self.secret
    }

    pub(crate) fn public(&self) -> &PublicKey {
        &self.public
    }
}

/// Short human-readable fingerprint of a public key, e.g. `K7QF-2M9X-PA4D`.
/// Shown in the UI so users can recognise paired devices.
pub fn fingerprint(key: &PeerKey) -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ"; // no 0/O/1/I
    let digest = Sha256::digest(key);
    let mut bits: u64 = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    let mut out = String::with_capacity(14);
    for i in 0..12 {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(ALPHABET[(bits >> 59) as usize] as char);
        bits <<= 5;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        let id = Identity::generate();
        let back = Identity::from_base64(&id.secret_base64()).unwrap();
        assert_eq!(id.public_key(), back.public_key());
    }

    #[test]
    fn fingerprint_format() {
        let fp = fingerprint(&[7u8; 32]);
        assert_eq!(fp.len(), 14);
        assert_eq!(fp.matches('-').count(), 2);
    }
}
