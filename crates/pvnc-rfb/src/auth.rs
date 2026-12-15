//! Apple's login for Screen Sharing: RFB security type 30.
//!
//! The server sends Diffie-Hellman parameters. The client derives a shared secret, takes
//! its MD5 as an AES-128 key and sends the account name and password encrypted with it,
//! followed by its own public key. Only the login is protected this way; the session
//! after it is not encrypted.

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use rand::RngCore;

/// Space for each of name and password in the encrypted block, including the final NUL.
pub const FIELD: usize = 64;

/// Diffie-Hellman parameters as the server sends them.
#[derive(Debug, Clone)]
pub struct DhParams {
    pub generator: BigUint,
    pub prime: BigUint,
    pub server_public: BigUint,
    /// Length in bytes of the prime and of both public keys on the wire.
    pub key_len: usize,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CredentialError {
    #[error("user name is too long (at most {} bytes)", FIELD - 1)]
    NameTooLong,
    #[error("password is too long (at most {} bytes)", FIELD - 1)]
    PasswordTooLong,
    #[error("user name and password must not contain a NUL character")]
    Nul,
}

/// Answer to the classic VNC password challenge: DES with the password (first 8 bytes,
/// each byte's bits reversed, as VNC has always done) over the two 8-byte halves.
pub fn vnc_response(challenge: &[u8; 16], password: &str) -> [u8; 16] {
    use des::Des;
    let mut key = [0u8; 8];
    for (k, b) in key.iter_mut().zip(password.as_bytes()) {
        *k = b.reverse_bits();
    }
    let cipher = Des::new(GenericArray::from_slice(&key));
    let mut out = *challenge;
    for block in out.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }
    out
}

/// Build the client's answer: 128 bytes of encrypted credentials, then our public key.
pub fn respond(
    params: &DhParams,
    username: &str,
    password: &str,
    rng: &mut impl RngCore,
) -> Result<Vec<u8>, CredentialError> {
    let mut block = [0u8; 2 * FIELD];
    rng.fill_bytes(&mut block);
    put_field(&mut block[..FIELD], username, CredentialError::NameTooLong)?;
    put_field(
        &mut block[FIELD..],
        password,
        CredentialError::PasswordTooLong,
    )?;

    let mut secret = vec![0u8; params.key_len];
    rng.fill_bytes(&mut secret);
    let private = BigUint::from_bytes_be(&secret) % &params.prime;
    let public = params.generator.modpow(&private, &params.prime);
    let shared = params.server_public.modpow(&private, &params.prime);

    let key = session_key(&shared, params.key_len);
    encrypt(&key, &mut block);

    let mut out = block.to_vec();
    out.extend_from_slice(&fixed_be(&public, params.key_len));
    Ok(out)
}

/// MD5 over the shared secret, written with the full key length.
pub fn session_key(shared: &BigUint, key_len: usize) -> [u8; 16] {
    Md5::digest(fixed_be(shared, key_len)).into()
}

/// AES-128 in ECB mode over a whole number of blocks, as the protocol uses it.
pub fn encrypt(key: &[u8; 16], data: &mut [u8]) {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    for chunk in data.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
    }
}

/// Big-endian with leading zeros up to `len` bytes.
pub fn fixed_be(n: &BigUint, len: usize) -> Vec<u8> {
    let bytes = n.to_bytes_be();
    let mut out = vec![0u8; len.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes[bytes.len().saturating_sub(len)..]);
    out
}

fn put_field(
    dst: &mut [u8],
    value: &str,
    too_long: CredentialError,
) -> Result<(), CredentialError> {
    let bytes = value.as_bytes();
    if bytes.contains(&0) {
        return Err(CredentialError::Nul);
    }
    if bytes.len() >= FIELD {
        return Err(too_long);
    }
    dst[..bytes.len()].copy_from_slice(bytes);
    dst[bytes.len()] = 0;
    Ok(())
}

#[cfg(test)]
pub(crate) mod server {
    //! The server's half, for tests.
    use super::*;
    use aes::cipher::BlockDecrypt;

    /// RFC 2409 Oakley group 2 (1024 bit), the size Screen Sharing uses.
    pub const PRIME_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381FFFFFFFFFFFFFFFF";

    pub struct Server {
        pub params: DhParams,
        private: BigUint,
    }

    impl Server {
        pub fn new(rng: &mut impl RngCore) -> Self {
            let prime = BigUint::parse_bytes(PRIME_HEX.as_bytes(), 16).unwrap();
            let generator = BigUint::from(2u32);
            let mut secret = [0u8; 128];
            rng.fill_bytes(&mut secret);
            let private = BigUint::from_bytes_be(&secret) % &prime;
            let server_public = generator.modpow(&private, &prime);
            Self {
                params: DhParams {
                    generator,
                    prime,
                    server_public,
                    key_len: 128,
                },
                private,
            }
        }

        /// Recover name and password from the client's answer.
        pub fn open(&self, answer: &[u8]) -> (String, String) {
            let len = self.params.key_len;
            let client_public = BigUint::from_bytes_be(&answer[2 * FIELD..2 * FIELD + len]);
            let shared = client_public.modpow(&self.private, &self.params.prime);
            let key = session_key(&shared, len);
            let cipher = Aes128::new(GenericArray::from_slice(&key));
            let mut block = answer[..2 * FIELD].to_vec();
            for chunk in block.as_chunks_mut::<16>().0 {
                cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
            }
            let field = |b: &[u8]| {
                let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                String::from_utf8_lossy(&b[..end]).into_owned()
            };
            (field(&block[..FIELD]), field(&block[FIELD..]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vnc_response_is_des_with_reversed_key_bits() {
        use aes::cipher::BlockDecrypt;
        let challenge: [u8; 16] = core::array::from_fn(|i| i as u8 * 17);
        let answer = vnc_response(&challenge, "secret12-ignored");
        assert_ne!(answer, challenge);
        // Only the first 8 characters count.
        assert_eq!(answer, vnc_response(&challenge, "secret12"));
        let key: Vec<u8> = b"secret12".iter().map(|b| b.reverse_bits()).collect();
        let des = des::Des::new(GenericArray::from_slice(&key));
        let mut back = answer;
        for block in back.as_chunks_mut::<8>().0 {
            des.decrypt_block(GenericArray::from_mut_slice(block));
        }
        assert_eq!(back, challenge);
    }

    #[test]
    fn server_recovers_the_credentials() {
        let mut rng = rand::thread_rng();
        let server = server::Server::new(&mut rng);
        let answer = respond(&server.params, "seppel", "geheim ä", &mut rng).unwrap();
        assert_eq!(answer.len(), 2 * FIELD + 128);
        assert_eq!(
            server.open(&answer),
            ("seppel".to_string(), "geheim ä".to_string())
        );
    }

    #[test]
    fn the_password_is_not_sent_in_clear() {
        let mut rng = rand::thread_rng();
        let server = server::Server::new(&mut rng);
        let answer = respond(&server.params, "seppel", "Sommer2026!", &mut rng).unwrap();
        assert!(!answer.windows(11).any(|w| w == b"Sommer2026!"));
    }

    #[test]
    fn too_long_fields_are_refused() {
        let mut rng = rand::thread_rng();
        let server = server::Server::new(&mut rng);
        let long = "x".repeat(FIELD);
        assert_eq!(
            respond(&server.params, &long, "pw", &mut rng).unwrap_err(),
            CredentialError::NameTooLong
        );
        assert_eq!(
            respond(&server.params, "name", &long, &mut rng).unwrap_err(),
            CredentialError::PasswordTooLong
        );
        assert_eq!(
            respond(&server.params, "na\0me", "pw", &mut rng).unwrap_err(),
            CredentialError::Nul
        );
    }

    #[test]
    fn fixed_be_pads_and_keeps_length() {
        assert_eq!(fixed_be(&BigUint::from(0x0102u32), 4), vec![0, 0, 1, 2]);
        assert_eq!(fixed_be(&BigUint::from(0u32), 2), vec![0, 0]);
    }
}
