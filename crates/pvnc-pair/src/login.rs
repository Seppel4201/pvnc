//! Log in to a host with a user name and password of the host computer.
//!
//! The viewer first learns the host's public WireGuard key. It then encrypts the
//! login to that key: the session key comes from X25519 with a fresh ephemeral key
//! and with the viewer's own key, so only the real host can read the password, and
//! the host knows the request comes from the holder of the viewer key it will trust.
//! A viewer that remembers a host's key refuses to send the password when the key
//! changed. Like SSH, the very first login trusts the key it is shown (the start
//! window shows its fingerprint).
//!
//! On success the host trusts the viewer's key: permanently with "stay logged in",
//! otherwise for one session. Wrong passwords are slowed down and, after
//! [`MAX_FAILURES`] from one address, refused for [`LOCKOUT`].

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use pvnc_net::{Identity, PeerKey};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAGIC: &[u8; 9] = b"PVNCLOGN\x01";
const STEP_TIMEOUT: Duration = Duration::from_secs(15);
/// The password check itself may take a while (PAM delays after a failure).
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_NAME: usize = 64;
/// Wrong logins per address before it is locked out.
pub const MAX_FAILURES: u32 = 5;
pub const LOCKOUT: Duration = Duration::from_secs(10 * 60);
/// Pause after every wrong password.
#[cfg(not(test))]
const FAILURE_DELAY: Duration = Duration::from_secs(2);
#[cfg(test)]
const FAILURE_DELAY: Duration = Duration::from_millis(10);

const OK: u8 = 1;
const WRONG: u8 = 0;
const LOCKED: u8 = 2;

/// The host as the viewer sees it before logging in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub name: String,
    pub key: PeerKey,
    pub addr: SocketAddr,
}

/// A login as the host sees it.
#[derive(Clone)]
pub struct LoginRequest {
    pub user: String,
    pub password: String,
    /// Device name the viewer gave.
    pub name: String,
    pub key: PeerKey,
    pub addr: SocketAddr,
    /// "Stay logged in": trust this viewer permanently.
    pub keep: bool,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("user", &self.user)
            .field("password", &"******")
            .field("name", &self.name)
            .field("addr", &self.addr)
            .field("keep", &self.keep)
            .finish()
    }
}

impl Drop for LoginRequest {
    fn drop(&mut self) {
        wipe(&mut self.password);
    }
}

fn wipe(s: &mut str) {
    // SAFETY: zero bytes are valid UTF-8.
    unsafe { s.as_bytes_mut().fill(0) };
}

fn truncate(name: &str) -> &str {
    let mut end = name.len().min(MAX_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

async fn write_frame(s: &mut TcpStream, data: &[u8]) -> Result<()> {
    s.write_u16(data.len() as u16).await?;
    s.write_all(data).await?;
    s.flush().await?;
    Ok(())
}

async fn read_frame(s: &mut TcpStream) -> Result<Vec<u8>> {
    let len = s.read_u16().await? as usize;
    ensure!(len <= 4096, "Nachricht zu groß");
    let mut buf = vec![0; len];
    s.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn step<T>(f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(STEP_TIMEOUT, f)
        .await
        .context("Zeitüberschreitung bei der Anmeldung")?
}

struct Keys {
    to_host: ChaCha20Poly1305,
    to_viewer: ChaCha20Poly1305,
}

fn keys(
    dh_eph: &[u8; 32],
    dh_static: &[u8; 32],
    host: &PeerKey,
    eph: &PeerKey,
    viewer: &PeerKey,
) -> Keys {
    let mut h = Sha256::new();
    h.update(b"pvnc login v1");
    h.update(dh_eph);
    h.update(dh_static);
    h.update(host);
    h.update(eph);
    h.update(viewer);
    let k = h.finalize();
    let sub = |label: &[u8]| {
        let mut h = Sha256::new();
        h.update(label);
        h.update(k);
        ChaCha20Poly1305::new(Key::from_slice(&h.finalize()))
    };
    Keys {
        to_host: sub(b"viewer->host"),
        to_viewer: sub(b"host->viewer"),
    }
}

// Every key encrypts exactly one message, so a fixed nonce is safe.
const NONCE: [u8; 12] = [0; 12];

fn encode_login(user: &str, password: &str, name: &str, keep: bool) -> Vec<u8> {
    let mut p = vec![keep as u8];
    for field in [user, password] {
        p.extend_from_slice(&(field.len() as u16).to_be_bytes());
        p.extend_from_slice(field.as_bytes());
    }
    p.extend_from_slice(truncate(name).as_bytes());
    p
}

fn decode_login(p: &[u8]) -> Option<(String, String, String, bool)> {
    let keep = *p.first()? == 1;
    let mut rest = &p[1..];
    let mut fields = Vec::new();
    for _ in 0..2 {
        let len = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?) as usize;
        fields.push(String::from_utf8(rest.get(2..2 + len)?.to_vec()).ok()?);
        rest = &rest[2 + len..];
    }
    let name = String::from_utf8_lossy(rest).into_owned();
    let password = fields.pop()?;
    let user = fields.pop()?;
    Some((user, password, name, keep))
}

/// Viewer side: log in at `addr`. `check_host` sees the host's key before anything
/// secret is sent and can refuse (e.g. the key differs from the remembered one).
pub async fn login(
    addr: SocketAddr,
    identity: &Identity,
    viewer_name: &str,
    user: &str,
    password: &str,
    keep: bool,
    check_host: impl FnOnce(&HostInfo) -> Result<()>,
) -> Result<HostInfo> {
    let (mut s, host) = step(async {
        let mut s = TcpStream::connect(addr)
            .await
            .with_context(|| format!("Verbindung zu {addr}"))?;
        s.set_nodelay(true)?;
        s.write_all(MAGIC).await?;
        let hello = read_frame(&mut s).await?;
        ensure!(hello.len() >= 32, "ungültige Antwort");
        let key: PeerKey = hello[..32].try_into().unwrap();
        let name = String::from_utf8_lossy(&hello[32..]).into_owned();
        Ok((s, HostInfo { name, key, addr }))
    })
    .await?;
    check_host(&host)?;

    let eph = Identity::generate();
    let viewer = identity.public_key();
    let dh_eph = eph
        .diffie_hellman(&host.key)
        .context("ungültiger Host-Schlüssel")?;
    let dh_static = identity
        .diffie_hellman(&host.key)
        .context("ungültiger Host-Schlüssel")?;
    let k = keys(&dh_eph, &dh_static, &host.key, &eph.public_key(), &viewer);
    let mut payload = encode_login(user, password, viewer_name, keep);
    let sealed = k
        .to_host
        .encrypt(Nonce::from_slice(&NONCE), payload.as_slice())
        .map_err(|_| anyhow!("Verschlüsselung fehlgeschlagen"))?;
    payload.fill(0);
    let mut msg = eph.public_key().to_vec();
    msg.extend_from_slice(&viewer);
    msg.extend_from_slice(&sealed);
    step(write_frame(&mut s, &msg)).await?;

    let reply = tokio::time::timeout(CHECK_TIMEOUT + STEP_TIMEOUT, read_frame(&mut s))
        .await
        .context("keine Antwort vom Host")??;
    let status = k
        .to_viewer
        .decrypt(Nonce::from_slice(&NONCE), reply.as_slice())
        .map_err(|_| anyhow!("Antwort des Hosts ist nicht echt"))?;
    match status.first() {
        Some(&OK) => Ok(host),
        Some(&LOCKED) => bail!("Zu viele Fehlversuche. Bitte in 10 Minuten erneut versuchen."),
        _ => bail!("Benutzername oder Passwort falsch"),
    }
}

/// Host side: answer logins on `listener` forever, one at a time. `check` verifies
/// user and password (against the computer's accounts); `granted` is called for each
/// successful login so the host can trust the viewer's key.
pub async fn serve_logins<C, CFut, G>(
    listener: TcpListener,
    identity: Identity,
    host_name: String,
    mut check: C,
    mut granted: G,
) -> Result<()>
where
    C: FnMut(&LoginRequest) -> CFut,
    CFut: Future<Output = bool>,
    G: FnMut(&LoginRequest),
{
    let mut failures: HashMap<IpAddr, (u32, Instant)> = HashMap::new();
    loop {
        let (mut s, addr) = listener.accept().await?;
        let res = handle(
            &mut s,
            addr,
            &identity,
            &host_name,
            &mut failures,
            &mut check,
        )
        .await;
        match res {
            Ok(Some(req)) => {
                tracing::info!(user = req.user, name = req.name, %addr, keep = req.keep, "Anmeldung erfolgreich");
                granted(&req);
            }
            Ok(None) => {}
            Err(e) => tracing::debug!(%addr, "Anmeldung abgebrochen: {e:#}"),
        }
    }
}

async fn handle<C, CFut>(
    s: &mut TcpStream,
    addr: SocketAddr,
    identity: &Identity,
    host_name: &str,
    failures: &mut HashMap<IpAddr, (u32, Instant)>,
    check: &mut C,
) -> Result<Option<LoginRequest>>
where
    C: FnMut(&LoginRequest) -> CFut,
    CFut: Future<Output = bool>,
{
    let host_key = identity.public_key();
    let (eph, viewer, sealed) = step(async {
        let mut magic = [0u8; MAGIC.len()];
        s.read_exact(&mut magic).await?;
        ensure!(&magic == MAGIC, "keine Anmeldung");
        let mut hello = host_key.to_vec();
        hello.extend_from_slice(truncate(host_name).as_bytes());
        write_frame(s, &hello).await?;
        let msg = read_frame(s).await?;
        ensure!(msg.len() > 64, "ungültige Anmeldung");
        let eph: PeerKey = msg[..32].try_into().unwrap();
        let viewer: PeerKey = msg[32..64].try_into().unwrap();
        Ok((eph, viewer, msg[64..].to_vec()))
    })
    .await?;
    let dh_eph = identity
        .diffie_hellman(&eph)
        .context("ungültiger Schlüssel")?;
    let dh_static = identity
        .diffie_hellman(&viewer)
        .context("ungültiger Schlüssel")?;
    let k = keys(&dh_eph, &dh_static, &host_key, &eph, &viewer);
    let mut plain = k
        .to_host
        .decrypt(Nonce::from_slice(&NONCE), sealed.as_slice())
        .map_err(|_| anyhow!("Anmeldung nicht lesbar"))?;
    let decoded = decode_login(&plain);
    plain.fill(0);
    let (user, password, name, keep) = decoded.context("ungültige Anmeldung")?;
    let req = LoginRequest {
        user,
        password,
        name,
        key: viewer,
        addr,
        keep,
    };

    let ip = addr.ip();
    let now = Instant::now();
    failures.retain(|_, (_, since)| now.duration_since(*since) < LOCKOUT);
    let locked = failures.get(&ip).is_some_and(|(n, _)| *n >= MAX_FAILURES);
    let status = if locked {
        tracing::warn!(%addr, "Anmeldung gesperrt: zu viele Fehlversuche");
        LOCKED
    } else if tokio::time::timeout(CHECK_TIMEOUT, check(&req))
        .await
        .unwrap_or(false)
    {
        failures.remove(&ip);
        OK
    } else {
        let e = failures.entry(ip).or_insert((0, now));
        e.0 += 1;
        tracing::warn!(%addr, user = req.user, failures = e.0, "Anmeldung fehlgeschlagen");
        tokio::time::sleep(FAILURE_DELAY).await;
        WRONG
    };
    let reply = k
        .to_viewer
        .encrypt(Nonce::from_slice(&NONCE), [status].as_slice())
        .map_err(|_| anyhow!("Verschlüsselung fehlgeschlagen"))?;
    step(write_frame(s, &reply)).await?;
    Ok((status == OK).then_some(req))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    async fn host() -> (SocketAddr, PeerKey, Arc<Mutex<Vec<LoginRequest>>>) {
        let id = Identity::generate();
        let key = id.public_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let granted = Arc::new(Mutex::new(Vec::new()));
        let g = granted.clone();
        tokio::spawn(serve_logins(
            listener,
            id,
            "Büro-PC".into(),
            |r: &LoginRequest| {
                let ok = r.user == "seppel" && r.password == "geheim";
                async move { ok }
            },
            move |r: &LoginRequest| g.lock().unwrap().push(r.clone()),
        ));
        (addr, key, granted)
    }

    #[tokio::test]
    async fn correct_login_is_granted() {
        let (addr, key, granted) = host().await;
        let me = Identity::generate();
        let h = login(addr, &me, "Laptop", "seppel", "geheim", true, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(h.key, key);
        assert_eq!(h.name, "Büro-PC");
        let g = granted.lock().unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].key, me.public_key());
        assert_eq!(g[0].name, "Laptop");
        assert!(g[0].keep);
    }

    #[tokio::test]
    async fn wrong_password_is_refused_and_locked_out() {
        let (addr, _, granted) = host().await;
        let me = Identity::generate();
        for _ in 0..MAX_FAILURES {
            let e = login(addr, &me, "x", "seppel", "falsch", false, |_| Ok(()))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("falsch"), "{e}");
        }
        // Even the right password is refused while locked out.
        let e = login(addr, &me, "x", "seppel", "geheim", false, |_| Ok(()))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("Fehlversuche"), "{e}");
        assert!(granted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn password_is_not_sent_to_an_unexpected_host() {
        let (addr, _, granted) = host().await;
        let me = Identity::generate();
        let res = login(addr, &me, "x", "seppel", "geheim", true, |_| {
            bail!("Schlüssel geändert")
        })
        .await;
        assert!(res.is_err());
        assert!(granted.lock().unwrap().is_empty());
    }

    #[test]
    fn login_payload_roundtrip() {
        let p = encode_login("dom\\user", "pä:ss", "Laptop", true);
        let (u, pw, n, keep) = decode_login(&p).unwrap();
        assert_eq!(
            (u.as_str(), pw.as_str(), n.as_str(), keep),
            ("dom\\user", "pä:ss", "Laptop", true)
        );
        assert!(decode_login(&[1, 0, 9, b'a']).is_none());
    }

    #[test]
    fn only_the_host_key_can_read_the_login() {
        let host = Identity::generate();
        let other = Identity::generate();
        let viewer = Identity::generate();
        let eph = Identity::generate();
        let k = keys(
            &eph.diffie_hellman(&host.public_key()).unwrap(),
            &viewer.diffie_hellman(&host.public_key()).unwrap(),
            &host.public_key(),
            &eph.public_key(),
            &viewer.public_key(),
        );
        let ct = k
            .to_host
            .encrypt(Nonce::from_slice(&NONCE), b"x".as_slice())
            .unwrap();
        let wrong = keys(
            &other.diffie_hellman(&eph.public_key()).unwrap(),
            &other.diffie_hellman(&viewer.public_key()).unwrap(),
            &host.public_key(),
            &eph.public_key(),
            &viewer.public_key(),
        );
        assert!(
            wrong
                .to_host
                .decrypt(Nonce::from_slice(&NONCE), ct.as_slice())
                .is_err()
        );
    }
}
