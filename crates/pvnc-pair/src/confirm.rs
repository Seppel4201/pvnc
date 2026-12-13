//! Pairing by confirmation, without typing a code ("numeric comparison").
//!
//! The viewer asks to pair; both devices then show the same 6-digit number, derived
//! from both public keys and a random value from each side. The person at the host
//! allows the request, the person at the viewer confirms that the numbers match.
//! Only if both agree do the devices trust each other's keys.
//!
//! The host commits to its random value before it sees the viewer's, so a
//! man-in-the-middle cannot steer both numbers to the same value: with substituted
//! keys the two screens show matching numbers only with probability 1 in 1,000,000.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use pvnc_net::PeerKey;
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::pairing::{
    MAGIC as CODE_MAGIC, host_exchange, read_frame, step, truncate_name, write_frame,
};
use crate::{MAX_ATTEMPTS, PairingCode, PairingOutcome};

pub(crate) const MAGIC: &[u8; 9] = b"PVNCCONF\x01";
const STEP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a person has to answer.
pub const DECISION_TIMEOUT: Duration = Duration::from_secs(90);

/// The number both screens show.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ConfirmCode(u32);

impl fmt::Display for ConfirmCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

impl fmt::Debug for ConfirmCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConfirmCode({self})")
    }
}

/// A pairing request as the host sees it.
#[derive(Debug, Clone)]
pub struct Request {
    pub name: String,
    pub key: PeerKey,
    pub addr: SocketAddr,
    pub code: ConfirmCode,
}

fn commitment(nonce: &[u8; 32], host: &PeerKey, viewer: &PeerKey) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"pvnc confirm v1 commit");
    h.update(nonce);
    h.update(host);
    h.update(viewer);
    h.finalize().into()
}

fn code(viewer: &PeerKey, host: &PeerKey, nv: &[u8; 32], nh: &[u8; 32]) -> ConfirmCode {
    let mut h = Sha256::new();
    h.update(b"pvnc confirm v1 code");
    h.update(viewer);
    h.update(host);
    h.update(nv);
    h.update(nh);
    let d = h.finalize();
    ConfirmCode(u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000)
}

fn nonce() -> [u8; 32] {
    let mut n = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut n);
    n
}

fn split_key(frame: &[u8]) -> Result<(PeerKey, &[u8])> {
    let key: PeerKey = frame
        .get(..32)
        .and_then(|k| k.try_into().ok())
        .context("ungültige Nachricht")?;
    Ok((key, &frame[32..]))
}

async fn read_decision(s: &mut TcpStream) -> Result<bool> {
    let f = tokio::time::timeout(DECISION_TIMEOUT + STEP_TIMEOUT, read_frame(s))
        .await
        .context("keine Antwort")??;
    Ok(f.first() == Some(&1))
}

/// Host side: handle one confirmation request on an accepted connection whose magic
/// bytes were already read. `decide` asks the person at the host. Returns the viewer
/// only if both sides agreed.
pub(crate) async fn host_confirm<F, Fut>(
    s: &mut TcpStream,
    addr: SocketAddr,
    host_key: &PeerKey,
    host_name: &str,
    decide: F,
) -> Result<Option<PairingOutcome>>
where
    F: FnOnce(Request) -> Fut,
    Fut: Future<Output = bool>,
{
    let (viewer_key, nv, name) = step(async {
        let hello = read_frame(s).await?;
        let (viewer_key, name) = split_key(&hello)?;
        let name = truncate_name(&String::from_utf8_lossy(name)).to_owned();
        let nh = nonce();
        let mut msg = host_key.to_vec();
        msg.extend_from_slice(&commitment(&nh, host_key, &viewer_key));
        msg.extend_from_slice(truncate_name(host_name).as_bytes());
        write_frame(s, &msg).await?;
        let nv: [u8; 32] = read_frame(s)
            .await?
            .as_slice()
            .try_into()
            .context("ungültige Nachricht")?;
        write_frame(s, &nh).await?;
        Ok((viewer_key, nv, (name, nh)))
    })
    .await?;
    let (name, nh) = name;
    let code = code(&viewer_key, host_key, &nv, &nh);
    let request = Request {
        name: name.clone(),
        key: viewer_key,
        addr,
        code,
    };
    let allowed = tokio::time::timeout(DECISION_TIMEOUT, decide(request))
        .await
        .unwrap_or(false);
    write_frame(s, &[allowed as u8]).await?;
    s.flush().await?;
    if !allowed {
        return Ok(None);
    }
    // The viewer confirms that its screen shows the same number.
    if !read_decision(s).await.unwrap_or(false) {
        bail!("am anderen Gerät abgebrochen");
    }
    Ok(Some(PairingOutcome {
        name,
        key: viewer_key,
        addr,
    }))
}

/// Viewer side: ask the host at `addr` to pair. `on_code` shows the number and
/// resolves to true once the person confirmed that the host shows the same one; it
/// runs while the host is asked.
pub async fn pair_by_confirmation<F, Fut>(
    addr: SocketAddr,
    viewer_key: &PeerKey,
    viewer_name: &str,
    on_code: F,
) -> Result<PairingOutcome>
where
    F: FnOnce(ConfirmCode, String) -> Fut,
    Fut: Future<Output = bool>,
{
    let (mut s, host_key, host_name, code) = step(async {
        let mut s = TcpStream::connect(addr)
            .await
            .with_context(|| format!("Verbindung zu {addr}"))?;
        s.set_nodelay(true)?;
        s.write_all(MAGIC).await?;
        let mut hello = viewer_key.to_vec();
        hello.extend_from_slice(truncate_name(viewer_name).as_bytes());
        write_frame(&mut s, &hello).await?;
        let reply = read_frame(&mut s).await?;
        let (host_key, rest) = split_key(&reply)?;
        ensure!(rest.len() >= 32, "ungültige Nachricht");
        let commit: [u8; 32] = rest[..32].try_into().unwrap();
        let host_name = String::from_utf8_lossy(&rest[32..]).into_owned();
        let nv = nonce();
        write_frame(&mut s, &nv).await?;
        let nh: [u8; 32] = read_frame(&mut s)
            .await?
            .as_slice()
            .try_into()
            .context("ungültige Nachricht")?;
        ensure!(
            commitment(&nh, &host_key, viewer_key) == commit,
            "Kopplung manipuliert: Antwort des Hosts passt nicht zur Zusage"
        );
        Ok((
            s,
            host_key,
            host_name,
            code(viewer_key, &host_key, &nv, &nh),
        ))
    })
    .await?;

    let (mine, host_allowed) = tokio::join!(
        tokio::time::timeout(DECISION_TIMEOUT, on_code(code, host_name.clone())),
        read_decision(&mut s),
    );
    let mine = mine.unwrap_or(false);
    let host_allowed = host_allowed.unwrap_or(false);
    // Tell the host what this side decided, even when it declined.
    let _ = write_frame(&mut s, &[(mine && host_allowed) as u8]).await;
    let _ = s.flush().await;
    if !host_allowed {
        bail!("„{host_name}“ hat die Anfrage abgelehnt oder nicht beantwortet");
    }
    if !mine {
        bail!("Kopplung abgebrochen");
    }
    Ok(PairingOutcome {
        name: host_name,
        key: host_key,
        addr,
    })
}

/// A pairing code window on the host (`pvnc host --pair`), for setups without
/// anyone at the host to confirm.
pub struct CodeWindow {
    pub code: PairingCode,
    pub until: Instant,
}

/// Host side: answer pairing requests on `listener` forever, one at a time.
/// Confirmation requests go to `decide` (the person at the host); code requests are
/// accepted while `code` is open, at most [`MAX_ATTEMPTS`] wrong codes. `paired` is
/// called for every completed pairing.
pub async fn serve_host<D, DFut, P>(
    listener: TcpListener,
    host_key: PeerKey,
    host_name: String,
    mut code: Option<CodeWindow>,
    mut decide: D,
    mut paired: P,
) -> Result<()>
where
    D: FnMut(Request) -> DFut,
    DFut: Future<Output = bool>,
    P: FnMut(PairingOutcome),
{
    let mut failures = 0;
    loop {
        let (mut s, addr) = listener.accept().await?;
        let mut magic = [0u8; MAGIC.len()];
        let ok = tokio::time::timeout(STEP_TIMEOUT, s.read_exact(&mut magic))
            .await
            .is_ok_and(|r| r.is_ok());
        if !ok {
            continue;
        }
        if &magic == MAGIC {
            match host_confirm(&mut s, addr, &host_key, &host_name, &mut decide).await {
                Ok(Some(dev)) => paired(dev),
                Ok(None) => tracing::info!(%addr, "Kopplungsanfrage abgelehnt"),
                Err(e) => tracing::info!(%addr, "Kopplung nicht abgeschlossen: {e:#}"),
            }
        } else if &magic == CODE_MAGIC {
            let Some(window) = code.as_ref().filter(|w| Instant::now() < w.until) else {
                tracing::info!(%addr, "Kopplung per Code angefragt, aber kein Code aktiv");
                continue;
            };
            match step(host_exchange(&mut s, &window.code, &host_key, &host_name)).await {
                Ok(Some((key, name))) => {
                    code = None; // one-time code
                    paired(PairingOutcome { name, key, addr });
                }
                Ok(None) => {
                    failures += 1;
                    tracing::warn!(%addr, failures, "Kopplung mit falschem Code");
                    if failures >= MAX_ATTEMPTS {
                        code = None;
                        tracing::warn!("zu viele falsche Codes, Code-Kopplung beendet");
                    }
                }
                Err(e) => tracing::debug!(%addr, "Kopplung fehlgeschlagen: {e:#}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pvnc_net::Identity;
    use std::sync::{Arc, Mutex};

    async fn setup(
        host_says: bool,
    ) -> (
        SocketAddr,
        PeerKey,
        Arc<Mutex<Vec<PairingOutcome>>>,
        Arc<Mutex<Option<ConfirmCode>>>,
    ) {
        let host = Identity::generate().public_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let paired = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::new(Mutex::new(None));
        let (p, s) = (paired.clone(), seen.clone());
        tokio::spawn(serve_host(
            listener,
            host,
            "Büro-PC".into(),
            None,
            move |req: Request| {
                *s.lock().unwrap() = Some(req.code);
                async move { host_says }
            },
            move |dev| p.lock().unwrap().push(dev),
        ));
        (addr, host, paired, seen)
    }

    #[tokio::test]
    async fn both_agree_and_see_the_same_code() {
        let (addr, host, paired, seen) = setup(true).await;
        let viewer = Identity::generate().public_key();
        let shown = Arc::new(Mutex::new(None));
        let sh = shown.clone();
        let got = pair_by_confirmation(addr, &viewer, "Laptop", |c, host_name| {
            *sh.lock().unwrap() = Some((c, host_name));
            async { true }
        })
        .await
        .unwrap();
        assert_eq!(got.key, host);
        assert_eq!(got.name, "Büro-PC");
        let (code, name) = shown.lock().unwrap().take().unwrap();
        assert_eq!(name, "Büro-PC");
        assert_eq!(Some(code), *seen.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let p = paired.lock().unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].key, viewer);
        assert_eq!(p[0].name, "Laptop");
    }

    #[tokio::test]
    async fn host_declines() {
        let (addr, _, paired, _) = setup(false).await;
        let viewer = Identity::generate().public_key();
        let res = pair_by_confirmation(addr, &viewer, "Fremd", |_, _| async { true }).await;
        assert!(res.is_err(), "viewer must not trust a host that declined");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(paired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn viewer_cancels() {
        let (addr, _, paired, _) = setup(true).await;
        let viewer = Identity::generate().public_key();
        let res = pair_by_confirmation(addr, &viewer, "Laptop", |_, _| async { false }).await;
        assert!(res.is_err());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            paired.lock().unwrap().is_empty(),
            "host must not trust a viewer that cancelled"
        );
    }

    #[tokio::test]
    async fn rejects_host_that_breaks_its_commitment() {
        // A fake host that commits to one nonce and reveals another (what a
        // man-in-the-middle would need to steer the number).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fake = Identity::generate().public_key();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut magic = [0u8; MAGIC.len()];
            s.read_exact(&mut magic).await.unwrap();
            let hello = read_frame(&mut s).await.unwrap();
            let (viewer, _) = split_key(&hello).unwrap();
            let mut msg = fake.to_vec();
            msg.extend_from_slice(&commitment(&[1; 32], &fake, &viewer));
            write_frame(&mut s, &msg).await.unwrap();
            let _ = read_frame(&mut s).await.unwrap();
            write_frame(&mut s, &[2; 32]).await.unwrap();
            write_frame(&mut s, &[1]).await.unwrap();
            let _ = read_frame(&mut s).await;
        });
        let viewer = Identity::generate().public_key();
        let res = pair_by_confirmation(addr, &viewer, "Laptop", |_, _| async { true }).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn code_requests_need_an_open_window() {
        let (addr, _, paired, _) = setup(true).await;
        let viewer = Identity::generate().public_key();
        let code = PairingCode::generate();
        let res = crate::pair_with_host(addr, &code, &viewer, "x").await;
        assert!(res.is_err(), "no code window: code pairing must fail");
        assert!(paired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn code_window_pairs_once() {
        let host = Identity::generate().public_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let code = PairingCode::generate();
        let paired = Arc::new(Mutex::new(Vec::new()));
        let p = paired.clone();
        tokio::spawn(serve_host(
            listener,
            host,
            "Mac".into(),
            Some(CodeWindow {
                code: code.clone(),
                until: Instant::now() + Duration::from_secs(60),
            }),
            |_| async { false },
            move |dev| p.lock().unwrap().push(dev),
        ));
        let v1 = Identity::generate().public_key();
        assert_eq!(
            crate::pair_with_host(addr, &code, &v1, "a")
                .await
                .unwrap()
                .key,
            host
        );
        // The code is used up.
        let v2 = Identity::generate().public_key();
        assert!(crate::pair_with_host(addr, &code, &v2, "b").await.is_err());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(paired.lock().unwrap().len(), 1);
    }

    #[test]
    fn code_depends_on_every_input() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let (n1, n2) = ([3u8; 32], [4u8; 32]);
        let c = code(&a, &b, &n1, &n2);
        assert_ne!(c, code(&b, &a, &n1, &n2));
        assert_ne!(c, code(&a, &b, &n2, &n1));
        assert_eq!(c.to_string().len(), 7);
    }
}
