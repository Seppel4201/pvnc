//! Discovery without mDNS: viewers send a small UDP probe to every address of their
//! IPv4 subnets (plus broadcast), hosts answer with name, port and public key. This
//! finds hosts on networks that filter multicast, and it is what the "scan" button does.
//!
//! The answer carries the same public information as the mDNS record. Probes must be
//! padded to `PROBE_LEN` bytes and are only answered for private/link-local senders,
//! so the responder cannot be abused to amplify traffic.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use pvnc_net::PeerKey;

use crate::DiscoveredHost;

pub const PROBE_PORT: u16 = 47501;
const MAGIC: &[u8] = b"PVNC?1";
const ANSWER: &str = "PVNC!1";
const PROBE_LEN: usize = 256;
/// Largest subnet swept address by address (a /22); bigger ones get broadcast only.
const MAX_SWEEP: u32 = 1024;

/// Answers probes while alive (host side).
pub struct Responder {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Responder {
    pub fn start(name: &str, port: u16, key: &PeerKey) -> Result<Self> {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PROBE_PORT))
            .with_context(|| format!("UDP-Port {PROBE_PORT} belegt"))?;
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        let answer = encode_answer(name, port, key);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("pvnc-probe".into())
            .spawn(move || {
                let mut buf = [0u8; PROBE_LEN + 1];
                while !stopped.load(Ordering::Relaxed) {
                    let Ok((n, from)) = sock.recv_from(&mut buf) else {
                        continue;
                    };
                    if is_probe(&buf[..n]) && is_local(from.ip()) {
                        let _ = sock.send_to(answer.as_bytes(), from);
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn is_probe(data: &[u8]) -> bool {
    data.len() == PROBE_LEN && data.starts_with(MAGIC)
}

fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unique_local(),
    }
}

fn encode_answer(name: &str, port: u16, key: &PeerKey) -> String {
    // The name goes last: it may contain anything except a line break.
    let name: String = name.chars().filter(|c| *c != '\n').take(64).collect();
    format!("{ANSWER}\n{port}\n{}\n{name}", B64.encode(key))
}

fn decode_answer(data: &[u8], from: IpAddr) -> Option<DiscoveredHost> {
    let text = std::str::from_utf8(data).ok()?;
    let mut lines = text.splitn(4, '\n');
    if lines.next()? != ANSWER {
        return None;
    }
    let port: u16 = lines.next()?.parse().ok()?;
    let key = B64.decode(lines.next()?).ok()?;
    let key = PeerKey::try_from(key.as_slice()).ok()?;
    let name = lines.next()?.to_owned();
    Some(DiscoveredHost {
        name,
        key,
        addrs: vec![SocketAddr::new(from, port)],
        pairing_open: false,
    })
}

/// Every address to probe: each IPv4 subnet of this machine (up to a /22) and its
/// broadcast address.
fn targets(extra: &[Net]) -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    for net in extra {
        out.extend(net.targets());
    }
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        if v4.ip.is_loopback() {
            continue;
        }
        out.extend(subnet(v4.ip, v4.netmask));
    }
    // Keep the order (broadcast, extra networks, local subnets), drop duplicates.
    let mut seen = std::collections::HashSet::new();
    out.retain(|a| seen.insert(*a));
    out
}

/// Hosts of the subnet (without the network address) plus its broadcast address.
fn subnet(ip: Ipv4Addr, mask: Ipv4Addr) -> Vec<Ipv4Addr> {
    let (ip, mask) = (u32::from(ip), u32::from(mask));
    let net = ip & mask;
    let bcast = net | !mask;
    let mut out = vec![Ipv4Addr::from(bcast)];
    let size = (!mask).saturating_add(1);
    if (4..=MAX_SWEEP).contains(&size) {
        out.extend((net + 1..bcast).map(Ipv4Addr::from));
    }
    out
}

/// A network to scan in addition to the local ones, e.g. another VLAN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net {
    pub addr: Ipv4Addr,
    pub prefix: u8,
}

impl std::str::FromStr for Net {
    type Err = anyhow::Error;

    /// `192.168.20.0/24`, or a single address (`192.168.20.7`, treated as /32).
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, p.trim().parse::<u8>().context("ungültige Präfixlänge")?),
            None => (s, 32),
        };
        let addr: Ipv4Addr = addr.trim().parse().context("ungültige IPv4-Adresse")?;
        anyhow::ensure!(
            (22..=32).contains(&prefix),
            "Netz zu groß: höchstens /22 (1024 Adressen)"
        );
        Ok(Self { addr, prefix })
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl Net {
    fn targets(&self) -> Vec<Ipv4Addr> {
        if self.prefix >= 31 {
            return vec![self.addr];
        }
        let mask = Ipv4Addr::from(u32::MAX << (32 - self.prefix));
        subnet(self.addr, mask)
    }
}

/// Probe the local subnets and `extra` networks (other VLANs, reached through the
/// router) and collect answers for `wait`. Blocking.
pub fn probe(wait: Duration, extra: &[Net]) -> Result<Vec<DiscoveredHost>> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sock.set_broadcast(true)?;
    let mut msg = [0u8; PROBE_LEN];
    msg[..MAGIC.len()].copy_from_slice(MAGIC);
    let targets = targets(extra);
    // Send from a second thread: on some systems each send to a not yet resolved
    // neighbour takes a moment, and answers must be read meanwhile.
    let sender = sock.try_clone()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let half = wait / 2;
    std::thread::spawn(move || {
        let started = Instant::now();
        for round in 0..2 {
            if round == 1 {
                // UDP may drop a probe; send a second round halfway through.
                std::thread::sleep(half.saturating_sub(started.elapsed()));
            }
            for t in &targets {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let _ = sender.send_to(&msg, SocketAddrV4::new(*t, PROBE_PORT));
            }
        }
    });
    let deadline = Instant::now() + wait;
    let mut found: Vec<DiscoveredHost> = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        sock.set_read_timeout(Some((deadline - now).min(Duration::from_millis(100))))?;
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if let Some(h) = decode_answer(&buf[..n], from.ip()) {
            merge(&mut found, h);
        }
    }
    stop.store(true, Ordering::Relaxed);
    Ok(found)
}

/// Add a host, combining entries for the same key (several addresses, mDNS + probe).
pub fn merge(list: &mut Vec<DiscoveredHost>, h: DiscoveredHost) {
    match list.iter_mut().find(|e| e.key == h.key) {
        Some(e) => {
            for a in h.addrs {
                if !e.addrs.contains(&a) {
                    e.addrs.push(a);
                }
            }
            e.pairing_open |= h.pairing_open;
        }
        None => list.push(h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_roundtrip() {
        let key = [7u8; 32];
        let a = encode_answer("Büro-PC\nX", 47500, &key);
        let h = decode_answer(a.as_bytes(), "192.168.1.5".parse().unwrap()).unwrap();
        assert_eq!(h.name, "Büro-PCX");
        assert_eq!(h.key, key);
        assert_eq!(h.addrs, vec!["192.168.1.5:47500".parse().unwrap()]);
        assert!(decode_answer(b"PVNC!1\nx\n", "10.0.0.1".parse().unwrap()).is_none());
    }

    #[test]
    fn rejects_short_and_foreign_probes() {
        assert!(!is_probe(MAGIC));
        let mut m = [0u8; PROBE_LEN];
        m[..MAGIC.len()].copy_from_slice(MAGIC);
        assert!(is_probe(&m));
        m[0] = b'X';
        assert!(!is_probe(&m));
        assert!(!is_local("8.8.8.8".parse().unwrap()));
        assert!(is_local("192.168.50.91".parse().unwrap()));
    }

    #[test]
    fn subnet_sweep() {
        let ip = "192.168.50.91".parse().unwrap();
        let s = subnet(ip, "255.255.255.0".parse().unwrap());
        assert_eq!(s[0], Ipv4Addr::new(192, 168, 50, 255));
        assert_eq!(s.len(), 1 + 254); // broadcast + .1..=.254
        assert!(!s.contains(&Ipv4Addr::new(192, 168, 50, 0)));
        // Large networks: broadcast only.
        let big = subnet("10.1.2.3".parse().unwrap(), "255.0.0.0".parse().unwrap());
        assert_eq!(big, vec![Ipv4Addr::new(10, 255, 255, 255)]);
    }

    #[test]
    fn parses_extra_networks() {
        let n: Net = "192.168.20.0/24".parse().unwrap();
        assert_eq!(n.targets().len(), 255);
        let one: Net = " 10.0.5.7 ".parse().unwrap();
        assert_eq!(one.targets(), vec![Ipv4Addr::new(10, 0, 5, 7)]);
        assert!("10.0.0.0/8".parse::<Net>().is_err());
        assert!("keine-ip".parse::<Net>().is_err());
        assert_eq!(n.to_string(), "192.168.20.0/24");
    }

    #[test]
    fn finds_local_responder() {
        let key = [9u8; 32];
        let Ok(_r) = Responder::start("Testhost", 47500, &key) else {
            return; // port taken on this machine
        };
        let found = probe(Duration::from_millis(400), &["127.0.0.1".parse().unwrap()]).unwrap();
        assert!(found.iter().any(|h| h.key == key && h.name == "Testhost"));
    }
}
