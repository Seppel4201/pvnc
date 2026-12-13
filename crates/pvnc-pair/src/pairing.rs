use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use pvnc_net::PeerKey;
use rand::Rng;
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Wrong codes tolerated before the host ends the pairing window.
pub const MAX_ATTEMPTS: u32 = 3;
pub(crate) const MAGIC: &[u8; 9] = b"PVNCPAIR\x01";
const STEP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_NAME: usize = 64;

/// A one-time 6-digit pairing code.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode(String);

impl PairingCode {
    pub fn generate() -> Self {
        Self(format!(
            "{:06}",
            rand::rngs::OsRng.gen_range(0..1_000_000u32)
        ))
    }

    /// Parse user input, ignoring spaces and dashes.
    pub fn parse(input: &str) -> Result<Self> {
        let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
        ensure!(digits.len() == 6, "der Code muss 6 Ziffern haben");
        Ok(Self(digits))
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", &self.0[..3], &self.0[3..])
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(******)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingOutcome {
    pub name: String,
    pub key: PeerKey,
    pub addr: SocketAddr,
}

fn spake_ids() -> (SpakeId, SpakeId) {
    (SpakeId::new(b"pvnc-viewer"), SpakeId::new(b"pvnc-host"))
}

fn subkey(k: &[u8], label: &[u8]) -> ChaCha20Poly1305 {
    let mut h = Sha256::new();
    h.update(b"pvnc pairing v1 ");
    h.update(label);
    h.update(k);
    ChaCha20Poly1305::new(Key::from_slice(&h.finalize()))
}

fn seal(cipher: &ChaCha20Poly1305, key: &PeerKey, name: &str) -> Vec<u8> {
    let mut pt = key.to_vec();
    pt.extend_from_slice(truncate_name(name).as_bytes());
    // Each subkey encrypts exactly one message, so a zero nonce is safe.
    cipher
        .encrypt(Nonce::from_slice(&[0u8; 12]), pt.as_slice())
        .expect("encrypt")
}

fn open(cipher: &ChaCha20Poly1305, ct: &[u8]) -> Option<(PeerKey, String)> {
    let pt = cipher.decrypt(Nonce::from_slice(&[0u8; 12]), ct).ok()?;
    let key: PeerKey = pt.get(..32)?.try_into().ok()?;
    let name = String::from_utf8_lossy(&pt[32..]).into_owned();
    Some((key, name))
}

pub(crate) fn truncate_name(name: &str) -> &str {
    let mut end = name.len().min(MAX_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

pub(crate) async fn write_frame(s: &mut TcpStream, data: &[u8]) -> Result<()> {
    s.write_u16(data.len() as u16).await?;
    s.write_all(data).await?;
    Ok(())
}

pub(crate) async fn read_frame(s: &mut TcpStream) -> Result<Vec<u8>> {
    let len = s.read_u16().await? as usize;
    ensure!(len <= 1024, "frame too large");
    let mut buf = vec![0; len];
    s.read_exact(&mut buf).await?;
    Ok(buf)
}

pub(crate) async fn step<T>(f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(STEP_TIMEOUT, f)
        .await
        .context("Zeitüberschreitung beim Koppeln")?
}

/// Host side: accept pairing attempts on `listener` until one succeeds or
/// [`MAX_ATTEMPTS`] wrong codes were tried. Wrap in a timeout to limit the window.
pub async fn serve_pairing(
    listener: &TcpListener,
    code: &PairingCode,
    host_key: &PeerKey,
    host_name: &str,
) -> Result<PairingOutcome> {
    let mut failures = 0;
    loop {
        let (mut stream, addr) = listener.accept().await?;
        let exchange = async {
            let mut magic = [0u8; MAGIC.len()];
            stream.read_exact(&mut magic).await?;
            ensure!(&magic == MAGIC, "not a PVNC pairing request");
            host_exchange(&mut stream, code, host_key, host_name).await
        };
        match step(exchange).await {
            Ok(Some((key, name))) => return Ok(PairingOutcome { name, key, addr }),
            Ok(None) => {
                failures += 1;
                tracing::warn!(%addr, failures, "pairing attempt with wrong code");
                if failures >= MAX_ATTEMPTS {
                    bail!("zu viele falsche Codes, Kopplung abgebrochen");
                }
            }
            Err(e) => tracing::debug!(%addr, ?e, "pairing connection failed"),
        }
    }
}

/// Returns `Ok(None)` when the viewer used a wrong code. The magic bytes have been
/// read already.
pub(crate) async fn host_exchange(
    s: &mut TcpStream,
    code: &PairingCode,
    host_key: &PeerKey,
    host_name: &str,
) -> Result<Option<(PeerKey, String)>> {
    let (viewer_id, host_id) = spake_ids();
    let (state, msg) =
        Spake2::<Ed25519Group>::start_b(&Password::new(code.0.as_bytes()), &viewer_id, &host_id);
    let their_msg = read_frame(s).await?;
    write_frame(s, &msg).await?;
    let k = state
        .finish(&their_msg)
        .map_err(|e| anyhow::anyhow!("spake2: {e:?}"))?;

    let sealed = read_frame(s).await?;
    let Some((viewer_key, viewer_name)) = open(&subkey(&k, b"viewer->host"), &sealed) else {
        return Ok(None); // wrong code: the viewer derived a different key
    };
    write_frame(s, &seal(&subkey(&k, b"host->viewer"), host_key, host_name)).await?;
    s.flush().await?;
    Ok(Some((viewer_key, viewer_name)))
}

/// Viewer side: pair with the host at `addr` using the code shown on the host.
pub async fn pair_with_host(
    addr: SocketAddr,
    code: &PairingCode,
    viewer_key: &PeerKey,
    viewer_name: &str,
) -> Result<PairingOutcome> {
    step(async {
        let mut s = TcpStream::connect(addr)
            .await
            .with_context(|| format!("Verbindung zu {addr}"))?;
        s.set_nodelay(true)?;
        s.write_all(MAGIC).await?;
        let (viewer_id, host_id) = spake_ids();
        let (state, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(code.0.as_bytes()),
            &viewer_id,
            &host_id,
        );
        write_frame(&mut s, &msg).await?;
        let their_msg = read_frame(&mut s).await?;
        let k = state
            .finish(&their_msg)
            .map_err(|e| anyhow::anyhow!("spake2: {e:?}"))?;
        write_frame(
            &mut s,
            &seal(&subkey(&k, b"viewer->host"), viewer_key, viewer_name),
        )
        .await?;
        let sealed = match read_frame(&mut s).await {
            Ok(f) => f,
            Err(_) => bail!("falscher Code"),
        };
        let (key, name) = open(&subkey(&k, b"host->viewer"), &sealed).context("falscher Code")?;
        Ok(PairingOutcome { name, key, addr })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use pvnc_net::Identity;

    #[test]
    fn code_parsing() {
        let c = PairingCode::parse("123 456").unwrap();
        assert_eq!(c.to_string(), "123 456");
        assert!(PairingCode::parse("12345").is_err());
        assert_eq!(format!("{c:?}"), "PairingCode(******)");
    }

    #[tokio::test]
    async fn pairing_exchanges_keys() {
        let host = Identity::generate().public_key();
        let viewer = Identity::generate().public_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let code = PairingCode::generate();
        let c2 = code.clone();
        let h = tokio::spawn(async move { serve_pairing(&listener, &c2, &host, "Mac mini").await });
        let got = pair_with_host(addr, &code, &viewer, "Büro-PC")
            .await
            .unwrap();
        assert_eq!(got.key, host);
        assert_eq!(got.name, "Mac mini");
        let at_host = h.await.unwrap().unwrap();
        assert_eq!(at_host.key, viewer);
        assert_eq!(at_host.name, "Büro-PC");
    }

    #[tokio::test]
    async fn wrong_code_fails_and_host_gives_up() {
        let host = Identity::generate().public_key();
        let viewer = Identity::generate().public_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let code = PairingCode::parse("111111").unwrap();
        let h = tokio::spawn(async move { serve_pairing(&listener, &code, &host, "Mac").await });
        let wrong = PairingCode::parse("222222").unwrap();
        for _ in 0..MAX_ATTEMPTS {
            assert!(pair_with_host(addr, &wrong, &viewer, "x").await.is_err());
        }
        assert!(
            h.await.unwrap().is_err(),
            "host must abort after too many wrong codes"
        );
    }
}
