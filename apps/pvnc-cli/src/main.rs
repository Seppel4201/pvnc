//! `pvnc` command line tool.
//!
//! Until the native capture/encoder layers land, `host --bench` streams synthetic video
//! frames of realistic size so the encrypted transport can be measured on a real LAN.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use pvnc_discovery::{Advertiser, DiscoveredHost};
use pvnc_net::{Endpoint, Event, Identity, PeerKey, fingerprint};
use pvnc_pair::{PairingCode, TrustStore, TrustedDevice, load_or_create_identity};
use pvnc_proto::message::Codec;
use pvnc_proto::{Control, Datagram, Fragmenter, PROTOCOL_VERSION, Reassembler, ReassemblyEvent};
use tokio::net::TcpListener;

const DEFAULT_PORT: u16 = 47500;

#[derive(Parser)]
#[command(
    name = "pvnc",
    version,
    about = "PVNC: schneller Remote-Desktop mit WireGuard"
)]
struct Cli {
    /// Konfigurationsordner (Standard: Benutzer-Konfigurationsordner)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Gerätename (Standard: Rechnername)
    #[arg(long, global = true)]
    name: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Eigene Geräte-ID anzeigen
    Id,
    /// Dieses Gerät freigeben (Host)
    Host {
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Kopplungscode anzeigen, damit sich ein neues Gerät koppeln kann
        #[arg(long)]
        pair: bool,
        /// Synthetischen Videostream senden (Mbit/s), um das Netz zu messen
        #[arg(long)]
        bench: Option<f64>,
        #[arg(long, default_value_t = 60)]
        fps: u16,
    },
    /// Hosts im lokalen Netz suchen
    Discover {
        #[arg(long, default_value_t = 2)]
        seconds: u64,
    },
    /// Mit einem Host koppeln (Name aus `discover` oder IP:Port)
    Pair { host: String, code: String },
    /// Mit einem gekoppelten Host verbinden
    Connect {
        host: String,
        /// Messdauer in Sekunden (0 = bis Strg+C)
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },
    /// Gekoppelte Geräte anzeigen
    Devices,
    /// Kopplung entfernen
    Unpair { name: String },
}

struct Ctx {
    identity: Identity,
    trust: TrustStore,
    name: String,
}

fn load_ctx(cli: &Cli) -> Result<Ctx> {
    let dir = match &cli.config {
        Some(d) => d.clone(),
        None => directories::ProjectDirs::from("de", "pvnc", "pvnc")
            .context("kein Konfigurationsordner")?
            .config_dir()
            .to_path_buf(),
    };
    let identity = load_or_create_identity(&dir.join("identity.key"))?;
    let trust = TrustStore::open(dir.join("trusted.json"))?;
    let name = cli.name.clone().unwrap_or_else(|| {
        let h = gethostname::gethostname().to_string_lossy().into_owned();
        h.trim_end_matches(".local").to_owned()
    });
    Ok(Ctx {
        identity,
        trust,
        name,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let ctx = load_ctx(&cli)?;
    match cli.cmd {
        Cmd::Id => {
            println!("Name:        {}", ctx.name);
            println!("Fingerprint: {}", fingerprint(&ctx.identity.public_key()));
            Ok(())
        }
        Cmd::Host {
            port,
            pair,
            bench,
            fps,
        } => host(ctx, port, pair, bench, fps).await,
        Cmd::Discover { seconds } => {
            let hosts = discover(Duration::from_secs(seconds)).await?;
            if hosts.is_empty() {
                println!("Keine Hosts gefunden.");
            }
            for h in hosts {
                let paired = if ctx.trust.get(&h.key).is_some() {
                    "gekoppelt"
                } else {
                    "neu"
                };
                let pairing = if h.pairing_open {
                    ", Kopplung offen"
                } else {
                    ""
                };
                let addr = h.addrs.first().map(|a| a.to_string()).unwrap_or_default();
                println!(
                    "{:<24} {:<22} {} ({paired}{pairing})",
                    h.name,
                    addr,
                    fingerprint(&h.key)
                );
            }
            Ok(())
        }
        Cmd::Pair { host, code } => pair(ctx, &host, &code).await,
        Cmd::Connect { host, seconds } => connect(ctx, &host, seconds).await,
        Cmd::Devices => {
            for d in ctx.trust.list() {
                println!(
                    "{:<24} {}  {}",
                    d.name,
                    d.fingerprint,
                    d.last_addr.unwrap_or_default()
                );
            }
            Ok(())
        }
        Cmd::Unpair { name } => {
            let d = ctx
                .trust
                .find_by_name(&name)
                .context("Gerät nicht gefunden")?;
            ctx.trust
                .remove(&d.key().context("ungültiger Schlüssel")?)?;
            println!("Kopplung mit {} entfernt.", d.name);
            Ok(())
        }
    }
}

async fn discover(wait: Duration) -> Result<Vec<DiscoveredHost>> {
    tokio::task::spawn_blocking(move || pvnc_discovery::browse(wait)).await?
}

/// Resolve "name" (via mDNS) or "ip:port" / "ip" to an address.
async fn resolve(host: &str, expected_key: Option<PeerKey>) -> Result<SocketAddr> {
    if let Ok(a) = host.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let hosts = discover(Duration::from_secs(2)).await?;
    let found = hosts
        .iter()
        .find(|h| expected_key.is_some_and(|k| k == h.key))
        .or_else(|| hosts.iter().find(|h| h.name.eq_ignore_ascii_case(host)))
        .with_context(|| format!("Host „{host}“ nicht im Netz gefunden"))?;
    found.addrs.first().copied().context("Host ohne Adresse")
}

async fn host(ctx: Ctx, port: u16, pair: bool, bench: Option<f64>, fps: u16) -> Result<()> {
    let bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let bind = match std::net::UdpSocket::bind(bind) {
        Ok(_) => bind, // dual-stack available
        Err(_) => SocketAddr::from(([0, 0, 0, 0], port)),
    };
    let my_key = ctx.identity.public_key();
    let (endpoint, mut events) =
        Endpoint::bind(bind, ctx.identity.clone(), ctx.trust.clone()).await?;
    let _adv = Advertiser::start(&ctx.name, port, &my_key, pair)
        .map_err(|e| tracing::warn!("mDNS nicht verfügbar: {e:#}"))
        .ok();

    println!("PVNC-Host „{}“ läuft auf Port {port}", ctx.name);
    println!("Fingerprint: {}", fingerprint(&my_key));

    if pair {
        let code = PairingCode::generate();
        let listener = TcpListener::bind(SocketAddr::new(bind.ip(), port)).await?;
        println!("\nKopplungscode: {code}   (gültig 5 Minuten)\n");
        let trust = ctx.trust.clone();
        let name = ctx.name.clone();
        tokio::spawn(async move {
            let res = tokio::time::timeout(
                Duration::from_secs(300),
                pvnc_pair::serve_pairing(&listener, &code, &my_key, &name),
            )
            .await;
            match res {
                Ok(Ok(dev)) => {
                    let mut t = TrustedDevice::new(&dev.name, &dev.key);
                    t.last_addr = Some(dev.addr.ip().to_string());
                    match trust.add(t) {
                        Ok(()) => {
                            println!("Gekoppelt mit „{}“ ({})", dev.name, fingerprint(&dev.key))
                        }
                        Err(e) => eprintln!("Speichern fehlgeschlagen: {e:#}"),
                    }
                }
                Ok(Err(e)) => eprintln!("Kopplung fehlgeschlagen: {e:#}"),
                Err(_) => println!("Kopplungsfenster abgelaufen."),
            }
        });
    }

    let mut streamer: Option<tokio::task::JoinHandle<()>> = None;
    let keyframe = std::sync::Arc::new(tokio::sync::Notify::new());
    while let Some(ev) = events.recv().await {
        match ev {
            Event::PeerUp(k) => {
                let name = ctx.trust.get(&k).map(|d| d.name).unwrap_or_default();
                println!("Verbunden: {name} ({})", fingerprint(&k));
            }
            Event::PeerDown(k) => println!("Getrennt: {}", fingerprint(&k)),
            Event::Data { peer, payload } => match Datagram::decode(payload) {
                Ok(Datagram::Control(Control::Hello {
                    protocol,
                    viewer_name,
                    ..
                })) => {
                    if protocol != PROTOCOL_VERSION {
                        tracing::warn!(protocol, "viewer speaks another protocol version");
                    }
                    println!("Sitzung gestartet von {viewer_name}");
                    let info = Control::StreamInfo {
                        codec: Codec::H264,
                        width: 1920,
                        height: 1080,
                        fps,
                        display_id: 0,
                    };
                    endpoint
                        .send(&peer, &Datagram::Control(info).encode())
                        .await?;
                    if let Some(mbit) = bench {
                        if let Some(s) = streamer.take() {
                            s.abort();
                        }
                        streamer = Some(tokio::spawn(synthetic_stream(
                            endpoint.clone(),
                            peer,
                            mbit,
                            fps,
                            keyframe.clone(),
                        )));
                    }
                }
                Ok(Datagram::Control(Control::Ping { id, sent_us })) => {
                    endpoint
                        .send(
                            &peer,
                            &Datagram::Control(Control::Pong { id, sent_us }).encode(),
                        )
                        .await?;
                }
                Ok(Datagram::Control(Control::RequestKeyframe)) => keyframe.notify_one(),
                Ok(Datagram::Control(Control::Bye)) => {
                    println!("Sitzung beendet");
                    if let Some(s) = streamer.take() {
                        s.abort();
                    }
                }
                Ok(other) => tracing::debug!(?other, "unhandled"),
                Err(e) => tracing::debug!(?e, "bad datagram"),
            },
        }
    }
    Ok(())
}

/// Sends frames sized like a real low-latency H.264 stream at `mbit` Mbit/s.
async fn synthetic_stream(
    ep: Endpoint,
    peer: PeerKey,
    mbit: f64,
    fps: u16,
    keyframe: std::sync::Arc<tokio::sync::Notify>,
) {
    let mut frag = Fragmenter::new();
    let frame_bytes = (mbit * 1_000_000.0 / 8.0 / fps as f64) as usize;
    let p_frame = Bytes::from(vec![0x5Au8; frame_bytes.max(64)]);
    let i_frame = Bytes::from(vec![0xA5u8; (frame_bytes * 4).max(256)]);
    let start = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / fps as f64));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut send_key = true;
    loop {
        tick.tick().await;
        if !send_key {
            send_key = tokio::time::timeout(Duration::ZERO, keyframe.notified())
                .await
                .is_ok();
        }
        let data = if send_key { &i_frame } else { &p_frame };
        let pts = start.elapsed().as_micros() as u64;
        let (_, dgrams) = frag.fragment(data, send_key, pts);
        send_key = false;
        for d in dgrams {
            if ep.send(&peer, &d).await.is_err() {
                return;
            }
        }
    }
}

async fn pair(ctx: Ctx, host: &str, code: &str) -> Result<()> {
    let code = PairingCode::parse(code)?;
    let addr = resolve(host, None).await?;
    let dev = pvnc_pair::pair_with_host(addr, &code, &ctx.identity.public_key(), &ctx.name).await?;
    let mut t = TrustedDevice::new(&dev.name, &dev.key);
    t.last_addr = Some(addr.to_string());
    ctx.trust.add(t)?;
    println!(
        "Gekoppelt mit „{}“ ({}). Verbinden mit: pvnc connect \"{}\"",
        dev.name,
        fingerprint(&dev.key),
        dev.name
    );
    Ok(())
}

async fn connect(ctx: Ctx, host: &str, seconds: u64) -> Result<()> {
    let device = ctx.trust.find_by_name(host).or_else(|| {
        ctx.trust
            .list()
            .into_iter()
            .find(|d| d.last_addr.as_deref() == Some(host))
    });
    let Some(device) = device else {
        bail!("„{host}“ ist nicht gekoppelt. Erst `pvnc pair` ausführen.")
    };
    let key = device.key().context("ungültiger Schlüssel")?;
    let addr = match resolve(&device.name, Some(key)).await {
        Ok(a) => a,
        Err(_) => {
            resolve(
                device
                    .last_addr
                    .as_deref()
                    .context("keine bekannte Adresse")?,
                None,
            )
            .await?
        }
    };

    let bind: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    let trust = ctx.trust.clone();
    let (ep, mut events) = Endpoint::bind(bind, ctx.identity.clone(), move |k: &PeerKey| {
        trust.get(k).is_some()
    })
    .await?;
    let t0 = Instant::now();
    ep.connect(addr, key, Duration::from_secs(5)).await?;
    println!(
        "WireGuard-Verbindung zu „{}“ ({addr}) in {:.1} ms",
        device.name,
        t0.elapsed().as_secs_f64() * 1000.0
    );
    let _ = ctx.trust.set_last_addr(&key, &addr.to_string());

    let hello = Control::Hello {
        protocol: PROTOCOL_VERSION,
        viewer_name: ctx.name.clone(),
        max_width: 3840,
        max_height: 2160,
    };
    ep.send(&key, &Datagram::Control(hello).encode()).await?;

    let start = Instant::now();
    let mut reasm = Reassembler::default();
    let mut out = Vec::new();
    let mut ping_id = 0u32;
    let mut ping = tokio::time::interval(Duration::from_millis(250));
    let mut report = tokio::time::interval(Duration::from_secs(1));
    report.tick().await;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    let (mut frames, mut bytes, mut rtts) = (0u32, 0usize, Vec::<f64>::new());
    let mut last_rx = Instant::now();
    let deadline = (seconds > 0).then(|| start + Duration::from_secs(seconds));

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => break,
            _ = ping.tick() => {
                ping_id += 1;
                let p = Control::Ping { id: ping_id, sent_us: start.elapsed().as_micros() as u64 };
                ep.send(&key, &Datagram::Control(p).encode()).await?;
                if last_rx.elapsed() > Duration::from_secs(3) {
                    bail!("Verbindung verloren");
                }
            }
            _ = poll.tick() => {
                reasm.poll(Instant::now(), &mut out);
            }
            _ = report.tick() => {
                let rtt = if rtts.is_empty() { f64::NAN } else { rtts.iter().sum::<f64>() / rtts.len() as f64 };
                let s = reasm.stats;
                println!(
                    "{frames:>3} fps  {:>6.1} Mbit/s  RTT {rtt:>5.2} ms  verloren {}  übersprungen {}",
                    bytes as f64 * 8.0 / 1e6, s.lost, s.skipped
                );
                frames = 0; bytes = 0; rtts.clear();
            }
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                let Event::Data { payload, .. } = ev else { continue };
                last_rx = Instant::now();
                bytes += payload.len();
                match Datagram::decode(payload) {
                    Ok(Datagram::Video(f)) => reasm.push(f, Instant::now(), &mut out),
                    Ok(Datagram::Control(Control::Pong { sent_us, .. })) => {
                        rtts.push((start.elapsed().as_micros() as u64 - sent_us) as f64 / 1000.0);
                    }
                    Ok(Datagram::Control(Control::StreamInfo { width, height, fps, codec, .. })) => {
                        println!("Stream: {codec:?} {width}x{height} @ {fps} fps");
                    }
                    _ => {}
                }
            }
        }
        for e in out.drain(..) {
            match e {
                ReassemblyEvent::Frame(_) => frames += 1,
                ReassemblyEvent::NeedKeyframe => {
                    ep.send(&key, &Datagram::Control(Control::RequestKeyframe).encode())
                        .await?;
                }
            }
        }
    }
    let _ = ep
        .send(&key, &Datagram::Control(Control::Bye).encode())
        .await;
    let s = reasm.stats;
    println!(
        "Ende: {} Frames, {} verloren, {} übersprungen",
        s.frames, s.lost, s.skipped
    );
    Ok(())
}
