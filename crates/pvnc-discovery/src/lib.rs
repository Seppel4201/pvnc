//! LAN discovery via mDNS (Bonjour). Hosts announce themselves; viewers list them.
//!
//! Nothing secret is announced: only the device name, port and the WireGuard public key.
//! The public key lets the viewer verify it reached the device it paired with, so a
//! spoofed announcement cannot redirect a connection.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use pvnc_net::PeerKey;

pub mod probe;

pub use probe::{Net, PROBE_PORT, Responder};

pub const SERVICE_TYPE: &str = "_pvnc._udp.local.";

/// Keeps the host announced while alive.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// Announce this host. `pairing_open` tells viewers that a pairing code is shown.
    pub fn start(name: &str, port: u16, key: &PeerKey, pairing_open: bool) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("start mDNS")?;
        let host = format!("{}.local.", sanitize_host(name));
        let props = [
            ("v", "1".to_owned()),
            ("pk", B64.encode(key)),
            ("pair", if pairing_open { "1" } else { "0" }.to_owned()),
        ];
        let info = ServiceInfo::new(SERVICE_TYPE, name, &host, (), port, &props[..])
            .context("build mDNS record")?
            .enable_addr_auto();
        let fullname = info.get_fullname().to_owned();
        daemon.register(info).context("register mDNS service")?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub name: String,
    pub key: PeerKey,
    pub addrs: Vec<SocketAddr>,
    pub pairing_open: bool,
}

/// Browse the LAN for `wait` and return every host found. Blocking; call from a
/// blocking thread (`tokio::task::spawn_blocking`).
pub fn browse(wait: Duration) -> Result<Vec<DiscoveredHost>> {
    let daemon = ServiceDaemon::new().context("start mDNS")?;
    let rx = daemon.browse(SERVICE_TYPE).context("browse")?;
    let deadline = Instant::now() + wait;
    let mut found: HashMap<String, DiscoveredHost> = HashMap::new();
    while let Ok(ev) = rx.recv_deadline(deadline) {
        match ev {
            ServiceEvent::ServiceResolved(svc) => {
                let Some(key) = svc
                    .get_property_val_str("pk")
                    .and_then(|s| B64.decode(s).ok())
                    .and_then(|v| <PeerKey>::try_from(v.as_slice()).ok())
                else {
                    continue;
                };
                let mut addrs: Vec<SocketAddr> = svc
                    .addresses
                    .iter()
                    .map(|ip| SocketAddr::new(ip.to_ip_addr(), svc.port))
                    .collect();
                // Prefer IPv4 private addresses: they work on every LAN without scope ids.
                addrs.sort_by_key(|a| match a.ip() {
                    IpAddr::V4(v4) if v4.is_private() => 0,
                    IpAddr::V4(_) => 1,
                    IpAddr::V6(_) => 2,
                });
                found.insert(
                    svc.fullname.clone(),
                    DiscoveredHost {
                        name: mdns_sd::instance_name_unescaped(&svc.fullname),
                        key,
                        addrs,
                        pairing_open: svc.get_property_val_str("pair") == Some("1"),
                    },
                );
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                found.remove(&fullname);
            }
            _ => {}
        }
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
    let mut hosts: Vec<_> = found.into_values().collect();
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(hosts)
}

/// Everything a "scan" finds: mDNS and the UDP subnet probe, run in parallel and
/// merged by public key. Blocking.
pub fn scan(wait: Duration, extra: &[Net]) -> Result<Vec<DiscoveredHost>> {
    let extra = extra.to_vec();
    let probe = std::thread::spawn(move || probe::probe(wait, &extra));
    let mut hosts = browse(wait).unwrap_or_default();
    if let Ok(Ok(found)) = probe.join() {
        for h in found {
            probe::merge(&mut hosts, h);
        }
    }
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(hosts)
}

fn sanitize_host(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "pvnc-host".to_owned()
    } else {
        format!("{s}-pvnc")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_are_valid() {
        assert_eq!(sanitize_host("Mac mini von Kim"), "mac-mini-von-kim-pvnc");
        assert_eq!(sanitize_host("Büro"), "b-ro-pvnc");
        assert_eq!(sanitize_host("äöü"), "pvnc-host");
    }
}
