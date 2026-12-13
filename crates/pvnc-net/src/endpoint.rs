use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use gotatun_crypto::x25519::PublicKey;
use gotatun_noise::errors::WireGuardError;
use gotatun_noise::handshake::parse_handshake_anon;
use gotatun_noise::index_table::IndexTable;
use gotatun_noise::rate_limiter::RateLimiter;
use gotatun_noise::{Tunn, TunnResult};
use gotatun_packet::{Packet, WgKind};
use parking_lot::Mutex;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::identity::{Identity, PeerKey};

/// Largest application payload per datagram.
pub const MTU_PAYLOAD: usize = 1400;
/// Upper bound for WireGuard's zero padding (payload + 2 byte length prefix, rounded up to 16).
const TUN_MTU: u16 = 1420;
/// Handshake initiations per second before cookies are required.
const HANDSHAKE_RATE_LIMIT: u64 = 100;
const TIMER_TICK: Duration = Duration::from_millis(250);
const HANDSHAKE_RETRY: Duration = Duration::from_millis(250);

/// Decides which peers may connect. Typically backed by the trust store of paired devices.
pub trait Authorizer: Send + Sync + 'static {
    fn is_authorized(&self, key: &PeerKey) -> bool;
}

impl<F: Fn(&PeerKey) -> bool + Send + Sync + 'static> Authorizer for F {
    fn is_authorized(&self, key: &PeerKey) -> bool {
        self(key)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A WireGuard session with this peer was established (or re-established).
    PeerUp(PeerKey),
    /// The session expired.
    PeerDown(PeerKey),
    /// A decrypted application datagram.
    Data { peer: PeerKey, payload: Bytes },
}

struct Peer {
    tunn: Tunn,
    addr: Option<SocketAddr>,
    up: bool,
}

#[derive(Default)]
struct State {
    peers: HashMap<PeerKey, Peer>,
    by_addr: HashMap<SocketAddr, PeerKey>,
}

struct Inner {
    socket: UdpSocket,
    identity: Identity,
    authorizer: Arc<dyn Authorizer>,
    rate_limiter: Arc<RateLimiter>,
    index_table: IndexTable,
    state: Mutex<State>,
    events: mpsc::Sender<Event>,
    up_notify: broadcast::Sender<PeerKey>,
}

struct Tasks(Vec<JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

/// A UDP socket that speaks WireGuard to any number of authorized peers.
///
/// Both sides of a session use the same type: the host binds and waits, the viewer
/// binds an ephemeral port and calls [`Endpoint::connect`].
#[derive(Clone)]
pub struct Endpoint {
    inner: Arc<Inner>,
    _tasks: Arc<Tasks>,
}

type Outgoing = Vec<(Packet, SocketAddr)>;

impl Endpoint {
    /// Bind to `addr` and start the receive and timer tasks.
    pub async fn bind(
        addr: SocketAddr,
        identity: Identity,
        authorizer: impl Authorizer,
    ) -> Result<(Self, mpsc::Receiver<Event>)> {
        let socket = bind_socket(addr)?;
        let (events, rx) = mpsc::channel(8192);
        let (up_notify, _) = broadcast::channel(64);
        let rate_limiter = Arc::new(RateLimiter::new(identity.public(), HANDSHAKE_RATE_LIMIT));
        let inner = Arc::new(Inner {
            socket,
            identity,
            authorizer: Arc::new(authorizer),
            rate_limiter,
            index_table: IndexTable::from_os_rng(),
            state: Mutex::new(State::default()),
            events,
            up_notify,
        });
        let recv = tokio::spawn(recv_loop(inner.clone()));
        let timers = tokio::spawn(timer_loop(inner.clone()));
        Ok((
            Self {
                inner,
                _tasks: Arc::new(Tasks(vec![recv, timers])),
            },
            rx,
        ))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.inner.socket.local_addr()?)
    }

    pub fn public_key(&self) -> PeerKey {
        self.inner.identity.public_key()
    }

    /// Establish a session with `peer` at `addr`, retrying the handshake until `timeout`.
    pub async fn connect(&self, addr: SocketAddr, peer: PeerKey, timeout: Duration) -> Result<()> {
        let mut up_rx = self.inner.up_notify.subscribe();
        {
            let mut st = self.inner.state.lock();
            let State { peers, by_addr } = &mut *st;
            let p = peers
                .entry(peer)
                .or_insert_with(|| self.inner.new_peer(peer));
            if let Some(old) = p.addr.replace(addr) {
                by_addr.remove(&old);
            }
            by_addr.insert(addr, peer);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let init = {
                let mut st = self.inner.state.lock();
                let p = st.peers.get_mut(&peer).context("peer removed")?;
                if p.up {
                    return Ok(());
                }
                p.tunn.format_handshake_initiation(true)
            };
            if let Some(init) = init {
                let pkt: Packet = WgKind::from(init).into();
                self.inner.socket.send_to(&pkt, addr).await?;
            }
            let wait = tokio::time::timeout(HANDSHAKE_RETRY, async {
                loop {
                    match up_rx.recv().await {
                        Ok(k) if k == peer => return true,
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return false,
                    }
                }
            })
            .await;
            if wait == Ok(true) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "no WireGuard handshake with {addr} within {timeout:?} (wrong key, not paired, or unreachable)"
                );
            }
        }
    }

    /// Encrypt and send one datagram to `peer`.
    ///
    /// If no session exists yet the datagram is queued and a handshake is started.
    pub async fn send(&self, peer: &PeerKey, payload: &[u8]) -> Result<()> {
        ensure!(
            payload.len() <= MTU_PAYLOAD,
            "datagram of {} bytes exceeds {MTU_PAYLOAD}",
            payload.len()
        );
        let (pkt, addr) = {
            let mut st = self.inner.state.lock();
            let p = st.peers.get_mut(peer).context("unknown peer")?;
            let addr = p.addr.context("peer has no known address")?;
            let mut buf = BytesMut::with_capacity(payload.len() + 2 + 16 + 32);
            buf.put_u16(payload.len() as u16);
            buf.extend_from_slice(payload);
            match p
                .tunn
                .handle_outgoing_packet(Packet::from_bytes(buf), || TUN_MTU)
            {
                Some(wg) => (Packet::from(wg), addr),
                None => return Ok(()), // queued until the handshake completes
            }
        };
        self.inner.socket.send_to(&pkt, addr).await?;
        Ok(())
    }

    /// Forget a peer (e.g. after unpairing). Its session is dropped immediately.
    pub fn remove_peer(&self, peer: &PeerKey) {
        let mut st = self.inner.state.lock();
        if let Some(p) = st.peers.remove(peer)
            && let Some(a) = p.addr
        {
            st.by_addr.remove(&a);
        }
    }

    pub fn peer_addr(&self, peer: &PeerKey) -> Option<SocketAddr> {
        self.inner.state.lock().peers.get(peer).and_then(|p| p.addr)
    }
}

fn bind_socket(addr: SocketAddr) -> Result<UdpSocket> {
    let std = std::net::UdpSocket::bind(addr).with_context(|| format!("bind UDP {addr}"))?;
    std.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(std)?)
}

impl Inner {
    fn new_peer(&self, key: PeerKey) -> Peer {
        Peer {
            tunn: Tunn::new(
                self.identity.secret().clone(),
                PublicKey::from(key),
                None,
                None,
                self.index_table.clone(),
                self.rate_limiter.clone(),
            ),
            addr: None,
            up: false,
        }
    }

    /// Process one received UDP datagram. Never blocks; I/O happens in the caller.
    fn handle_datagram(
        &self,
        addr: SocketAddr,
        packet: Packet,
        out: &mut Outgoing,
        events: &mut Vec<Event>,
    ) {
        let kind = match self.rate_limiter.verify_packet(addr, packet) {
            Ok(k) => k,
            Err(TunnResult::WriteToNetwork(cookie)) => {
                out.push((cookie.into(), addr));
                return;
            }
            Err(_) => return,
        };

        let mut st = self.state.lock();
        let State { peers, by_addr } = &mut *st;
        let is_handshake = matches!(kind, WgKind::HandshakeInit(_) | WgKind::HandshakeResp(_));

        let key = match &kind {
            WgKind::HandshakeInit(p) => {
                let Ok(half) =
                    parse_handshake_anon(self.identity.secret(), self.identity.public(), p)
                else {
                    return;
                };
                let key = half.peer_static_public;
                if !self.authorizer.is_authorized(&key) {
                    tracing::info!(%addr, "rejected handshake from unpaired device");
                    return;
                }
                peers.entry(key).or_insert_with(|| self.new_peer(key));
                key
            }
            _ => match by_addr.get(&addr) {
                Some(k) => *k,
                None => return,
            },
        };
        let Some(peer) = peers.get_mut(&key) else {
            return;
        };

        match peer.tunn.handle_incoming_packet(kind) {
            TunnResult::Done => {}
            TunnResult::Err(e) => {
                tracing::trace!(?e, %addr, "dropped packet");
                return;
            }
            TunnResult::WriteToNetwork(p) => out.push((p.into(), addr)),
            TunnResult::WriteToTunnel(p) => {
                if let Some(payload) = unframe(p) {
                    events.push(Event::Data { peer: key, payload });
                }
            }
        }

        if is_handshake {
            // Roaming: the peer may have changed address (Wi-Fi <-> Ethernet, DHCP).
            if peer.addr != Some(addr) {
                if let Some(old) = peer.addr.replace(addr) {
                    by_addr.remove(&old);
                }
                by_addr.insert(addr, key);
            }
            if !peer.up {
                peer.up = true;
                events.push(Event::PeerUp(key));
            }
            for p in peer.tunn.get_queued_packets(|| TUN_MTU) {
                out.push((p.into(), addr));
            }
        }
    }
}

fn unframe(p: Packet) -> Option<Bytes> {
    let b: &[u8] = &p;
    if b.len() < 2 {
        return None; // keepalive
    }
    let len = u16::from_be_bytes([b[0], b[1]]) as usize;
    (2 + len <= b.len()).then(|| Bytes::copy_from_slice(&b[2..2 + len]))
}

async fn recv_loop(inner: Arc<Inner>) {
    let mut buf = vec![0u8; 65536];
    let mut out = Vec::new();
    let mut events = Vec::new();
    loop {
        let (n, addr) = match inner.socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                // ICMP port unreachable surfaces as an error on some platforms; keep going.
                tracing::debug!(?e, "recv_from");
                continue;
            }
        };
        inner.handle_datagram(
            addr,
            Packet::from_bytes(BytesMut::from(&buf[..n])),
            &mut out,
            &mut events,
        );
        for (pkt, to) in out.drain(..) {
            let _ = inner.socket.send_to(&pkt, to).await;
        }
        for ev in events.drain(..) {
            if let Event::PeerUp(k) = &ev {
                let _ = inner.up_notify.send(*k);
            }
            if let Err(mpsc::error::TrySendError::Full(_)) = inner.events.try_send(ev) {
                tracing::warn!("event queue full, dropping datagram");
            }
        }
    }
}

async fn timer_loop(inner: Arc<Inner>) {
    let mut tick = tokio::time::interval(TIMER_TICK);
    let mut out = Vec::new();
    let mut down = Vec::new();
    loop {
        tick.tick().await;
        {
            let mut st = inner.state.lock();
            for (key, peer) in st.peers.iter_mut() {
                match peer.tunn.update_timers() {
                    Ok(Some(p)) => {
                        if let Some(a) = peer.addr {
                            out.push((Packet::from(p), a));
                        }
                    }
                    Ok(None) => {}
                    Err(WireGuardError::ConnectionExpired) => {
                        if peer.up {
                            peer.up = false;
                            down.push(*key);
                        }
                    }
                    Err(e) => tracing::trace!(?e, "timer"),
                }
            }
        }
        for (pkt, to) in out.drain(..) {
            let _ = inner.socket.send_to(&pkt, to).await;
        }
        for k in down.drain(..) {
            let _ = inner.events.send(Event::PeerDown(k)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn recv_data(rx: &mut mpsc::Receiver<Event>) -> (PeerKey, Bytes) {
        loop {
            if let Event::Data { peer, payload } =
                tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("timeout")
                    .expect("closed")
            {
                return (peer, payload);
            }
        }
    }

    #[tokio::test]
    async fn handshake_and_bidirectional_data() {
        let host_id = Identity::generate();
        let viewer_id = Identity::generate();
        let viewer_pub = viewer_id.public_key();
        let host_pub = host_id.public_key();

        let (host, mut host_rx) = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            host_id,
            move |k: &PeerKey| *k == viewer_pub,
        )
        .await
        .unwrap();
        let (viewer, mut viewer_rx) = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            viewer_id,
            move |k: &PeerKey| *k == host_pub,
        )
        .await
        .unwrap();

        viewer
            .connect(host.local_addr().unwrap(), host_pub, Duration::from_secs(3))
            .await
            .unwrap();

        viewer.send(&host_pub, b"hallo host").await.unwrap();
        let (from, data) = recv_data(&mut host_rx).await;
        assert_eq!(from, viewer_pub);
        assert_eq!(&data[..], b"hallo host");

        let big = vec![0xAB; MTU_PAYLOAD];
        host.send(&viewer_pub, &big).await.unwrap();
        let (from, data) = recv_data(&mut viewer_rx).await;
        assert_eq!(from, host_pub);
        assert_eq!(&data[..], &big[..]);

        // Many datagrams in a row arrive intact and in order on loopback. Sent in
        // bursts of 25: 500 at once can overflow the socket buffer on a busy CI
        // runner, and UDP may then drop some, which is not what this checks.
        for burst in (0u32..500).collect::<Vec<_>>().chunks(25) {
            for i in burst {
                viewer.send(&host_pub, &i.to_be_bytes()).await.unwrap();
            }
            for i in burst {
                let (_, d) = recv_data(&mut host_rx).await;
                assert_eq!(&d[..], &i.to_be_bytes());
            }
        }
    }

    #[tokio::test]
    async fn unpaired_device_is_rejected() {
        let host_id = Identity::generate();
        let host_pub = host_id.public_key();
        let checks = Arc::new(AtomicUsize::new(0));
        let c = checks.clone();
        let (host, _rx) = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            host_id,
            move |_: &PeerKey| {
                c.fetch_add(1, Ordering::SeqCst);
                false
            },
        )
        .await
        .unwrap();
        let (intruder, _irx) = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            Identity::generate(),
            |_: &PeerKey| true,
        )
        .await
        .unwrap();
        let res = intruder
            .connect(
                host.local_addr().unwrap(),
                host_pub,
                Duration::from_millis(800),
            )
            .await;
        assert!(res.is_err());
        assert!(
            checks.load(Ordering::SeqCst) >= 1,
            "host must have seen and rejected the handshake"
        );
    }

    #[tokio::test]
    async fn wrong_host_key_fails() {
        let host_id = Identity::generate();
        let (host, _rx) =
            Endpoint::bind("127.0.0.1:0".parse().unwrap(), host_id, |_: &PeerKey| true)
                .await
                .unwrap();
        let (viewer, _vrx) = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            Identity::generate(),
            |_: &PeerKey| true,
        )
        .await
        .unwrap();
        let impostor_key = Identity::generate().public_key();
        let res = viewer
            .connect(
                host.local_addr().unwrap(),
                impostor_key,
                Duration::from_millis(800),
            )
            .await;
        assert!(
            res.is_err(),
            "viewer must not connect when the host key does not match"
        );
    }
}
