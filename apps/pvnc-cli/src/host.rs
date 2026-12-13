//! Host side: share this machine's screen with paired viewers.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use pvnc_discovery::Advertiser;
use pvnc_net::{Endpoint, Event, PeerKey, fingerprint};
use pvnc_pair::{PairingCode, TrustedDevice};
use pvnc_proto::message::Codec;
use pvnc_proto::{Control, Datagram, Fragmenter, InputEvent, PROTOCOL_VERSION};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::Ctx;

pub struct Options {
    pub port: u16,
    pub pair: bool,
    pub bench_mbit: Option<f64>,
    pub fps: u32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub bitrate_bps: u32,
}

/// Viewer is considered gone after this long without any datagram (it pings every 250 ms).
const VIEWER_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(ctx: Ctx, opts: Options) -> Result<()> {
    let port = opts.port;
    let bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let bind = match std::net::UdpSocket::bind(bind) {
        Ok(_) => bind, // dual-stack available
        Err(_) => SocketAddr::from(([0, 0, 0, 0], port)),
    };
    let my_key = ctx.identity.public_key();
    let (endpoint, mut events) =
        pvnc_net::Endpoint::bind(bind, ctx.identity.clone(), ctx.trust.clone()).await?;
    let _adv = Advertiser::start(&ctx.name, port, &my_key, opts.pair)
        .map_err(|e| tracing::warn!("mDNS nicht verfügbar: {e:#}"))
        .ok();
    // Answers the "scan" of viewers on networks without multicast (and other VLANs).
    let _probe = pvnc_discovery::Responder::start(&ctx.name, port, &my_key)
        .map_err(|e| tracing::warn!("Netzwerk-Scan-Antwort nicht verfügbar: {e:#}"))
        .ok();

    println!("PVNC-Host „{}“ läuft auf Port {port}", ctx.name);
    println!("Fingerprint: {}", fingerprint(&my_key));
    if opts.bench_mbit.is_none() {
        check_permissions();
    }
    start_pairing(&ctx, bind.ip(), port, my_key, opts.pair).await?;

    let mut session: Option<Session> = None;
    let mut last_failure: Option<(PeerKey, Instant, String)> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        let ev = tokio::select! {
            ev = events.recv() => match ev { Some(e) => e, None => return Ok(()) },
            _ = tick.tick() => {
                if session.as_ref().is_some_and(|s| s.last_seen.elapsed() > VIEWER_TIMEOUT) {
                    println!("Viewer antwortet nicht mehr, Sitzung beendet");
                    session = None;
                }
                continue;
            }
        };
        match ev {
            Event::PeerUp(k) => {
                let name = ctx.trust.get(&k).map(|d| d.name).unwrap_or_default();
                println!("Verbunden: {name} ({})", fingerprint(&k));
            }
            Event::PeerDown(k) => {
                if session.as_ref().is_some_and(|s| s.peer == k) {
                    session = None;
                }
            }
            Event::Data { peer, payload } => {
                if let Some(s) = session.as_mut().filter(|s| s.peer == peer) {
                    s.last_seen = Instant::now();
                }
                let msg = match Datagram::decode(payload) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::debug!(?e, "bad datagram");
                        continue;
                    }
                };
                match msg {
                    Datagram::Control(Control::Hello {
                        protocol,
                        viewer_name,
                        max_width,
                        max_height,
                    }) => {
                        if protocol != PROTOCOL_VERSION {
                            tracing::warn!(protocol, "viewer speaks another protocol version");
                        }
                        // The viewer repeats its hello until it sees StreamInfo. Answer a repeat
                        // from the viewer we already serve instead of restarting the capture.
                        if let Some(s) = session.as_ref().filter(|s| s.peer == peer) {
                            endpoint
                                .send(&peer, &Datagram::Control(s.stream_info()).encode())
                                .await?;
                            s.request_keyframe();
                            continue;
                        }
                        // Don't hammer a failing capture setup (e.g. missing permission).
                        if let Some((p, t, msg)) = &last_failure
                            && *p == peer
                            && t.elapsed() < Duration::from_secs(3)
                        {
                            let err = Control::SessionError {
                                message: msg.clone(),
                            };
                            endpoint
                                .send(&peer, &Datagram::Control(err).encode())
                                .await?;
                            continue;
                        }
                        session = None; // stop a session of another viewer first
                        match Session::start(&endpoint, peer, &opts, max_width, max_height).await {
                            Ok(s) => {
                                println!(
                                    "Sitzung gestartet von {viewer_name}: {}x{} @ {} fps",
                                    s.width, s.height, opts.fps
                                );
                                endpoint
                                    .send(&peer, &Datagram::Control(s.stream_info()).encode())
                                    .await?;
                                session = Some(s);
                                last_failure = None;
                            }
                            Err(e) => {
                                let msg = format!("{e:#}");
                                eprintln!("Sitzung konnte nicht gestartet werden: {msg}");
                                let err = Control::SessionError {
                                    message: msg.clone(),
                                };
                                endpoint
                                    .send(&peer, &Datagram::Control(err).encode())
                                    .await?;
                                last_failure = Some((peer, Instant::now(), msg));
                            }
                        }
                    }
                    Datagram::Control(Control::Ping { id, sent_us }) => {
                        endpoint
                            .send(
                                &peer,
                                &Datagram::Control(Control::Pong { id, sent_us }).encode(),
                            )
                            .await?;
                    }
                    Datagram::Control(Control::RequestKeyframe) => {
                        if let Some(s) = session.as_ref().filter(|s| s.peer == peer) {
                            s.request_keyframe();
                        }
                    }
                    Datagram::Control(Control::Bye) => {
                        if session.as_ref().is_some_and(|s| s.peer == peer) {
                            println!("Sitzung beendet");
                            session = None;
                        }
                    }
                    Datagram::Input(ev) => {
                        if let Some(s) = session.as_mut().filter(|s| s.peer == peer) {
                            s.inject(&ev);
                        }
                    }
                    other => tracing::debug!(?other, "unhandled"),
                }
            }
        }
    }
}

/// Line the start window recognises as a pairing request (fields separated by tabs).
pub const REQUEST_TAG: &str = "@@PVNC-ANFRAGE@@";
/// Line that tells the start window the request is over (answered or timed out).
pub const REQUEST_DONE_TAG: &str = "@@PVNC-ANFRAGE-ENDE@@";

/// Pairing is always possible by confirmation at this computer; with `--pair` also by
/// a 6-digit code for 5 minutes (when nobody is at the host to confirm).
async fn start_pairing(
    ctx: &Ctx,
    ip: IpAddr,
    port: u16,
    my_key: PeerKey,
    with_code: bool,
) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await?;
    let window = with_code.then(|| {
        let code = PairingCode::generate();
        println!("\nKopplungscode: {code}   (gültig 5 Minuten)\n");
        pvnc_pair::CodeWindow {
            code,
            until: std::time::Instant::now() + Duration::from_secs(300),
        }
    });
    println!("Neue Geräte können sich verbinden, sobald du die Anfrage hier bestätigst.");
    let answers = stdin_lines();
    let trust = ctx.trust.clone();
    let name = ctx.name.clone();
    tokio::spawn(async move {
        let decide = |req: pvnc_pair::Request| {
            let answers = answers.clone();
            async move { ask_user(&req, &answers).await }
        };
        let paired = |dev: pvnc_pair::PairingOutcome| {
            let mut t = TrustedDevice::new(&dev.name, &dev.key);
            t.last_addr = Some(dev.addr.ip().to_string());
            match trust.add(t) {
                Ok(()) => println!("Gekoppelt mit „{}“ ({})", dev.name, fingerprint(&dev.key)),
                Err(e) => eprintln!("Speichern fehlgeschlagen: {e:#}"),
            }
        };
        if let Err(e) = pvnc_pair::serve_host(listener, my_key, name, window, decide, paired).await
        {
            eprintln!("Kopplung nicht mehr möglich: {e:#}");
        }
    });
    Ok(())
}

type Answers = Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>>;

/// Lines typed at the host (or sent by the start window), read on a plain thread.
fn stdin_lines() -> Answers {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Arc::new(tokio::sync::Mutex::new(rx))
}

async fn ask_user(req: &pvnc_pair::Request, answers: &Answers) -> bool {
    let mut rx = answers.lock().await;
    while rx.try_recv().is_ok() {} // drop anything typed before the question
    println!(
        "{REQUEST_TAG}\t{}\t{}\t{}\t{}",
        req.name,
        req.code,
        fingerprint(&req.key),
        req.addr.ip()
    );
    println!(
        "\nVerbindungsanfrage von „{}“ ({}, {}).\nAuf dem anderen Gerät muss der Code {} stehen.\nErlauben? [j/N]",
        req.name,
        req.addr.ip(),
        fingerprint(&req.key),
        req.code
    );
    let answer = tokio::time::timeout(pvnc_pair::DECISION_TIMEOUT, rx.recv()).await;
    println!("{REQUEST_DONE_TAG}");
    let yes = matches!(
        answer,
        Ok(Some(ref a)) if matches!(a.trim().to_lowercase().as_str(), "j" | "ja" | "y" | "yes")
    );
    if !yes {
        println!("Anfrage abgelehnt.");
    }
    yes
}

#[cfg(target_os = "macos")]
fn check_permissions() {
    use pvnc_media::mac::permissions as p;
    if !p::has_screen_recording() {
        p::request_screen_recording();
        println!(
            "Hinweis: Bitte unter Systemeinstellungen > Datenschutz & Sicherheit > Bildschirmaufnahme \
             das Terminal bzw. pvnc erlauben und pvnc neu starten."
        );
    }
    if !p::has_accessibility() {
        p::request_accessibility();
        println!(
            "Hinweis: Für Maus und Tastatur unter Systemeinstellungen > Datenschutz & Sicherheit > \
             Bedienungshilfen das Terminal bzw. pvnc erlauben."
        );
    }
}

#[cfg(target_os = "linux")]
fn check_permissions() {
    // Wayland: the desktop asks for screen sharing now rather than at the first connection.
    if let Err(e) = pvnc_media::linux::prepare_host() {
        eprintln!("Bildschirmfreigabe nicht möglich: {e:#}");
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn check_permissions() {}

enum Source {
    Synthetic(Arc<Notify>),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Screen(Arc<pvnc_media::HostStream>),
}

struct Session {
    peer: PeerKey,
    source: Source,
    forward: JoinHandle<()>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    injector: Option<pvnc_media::Injector>,
    width: u32,
    height: u32,
    fps: u32,
    last_seen: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.forward.abort();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(inj) = self.injector.as_mut() {
            inj.inject(&InputEvent::ReleaseAll);
        }
    }
}

impl Session {
    async fn start(
        ep: &Endpoint,
        peer: PeerKey,
        opts: &Options,
        max_w: u32,
        max_h: u32,
    ) -> Result<Self> {
        if let Some(mbit) = opts.bench_mbit {
            let notify = Arc::new(Notify::new());
            let forward = tokio::spawn(synthetic_stream(
                ep.clone(),
                peer,
                mbit,
                opts.fps,
                notify.clone(),
            ));
            return Ok(Self {
                peer,
                source: Source::Synthetic(notify),
                forward,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                injector: None,
                width: 1920,
                height: 1080,
                fps: opts.fps,
                last_seen: Instant::now(),
            });
        }
        Self::start_screen(ep, peer, opts, max_w, max_h).await
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn start_screen(
        ep: &Endpoint,
        peer: PeerKey,
        opts: &Options,
        max_w: u32,
        max_h: u32,
    ) -> Result<Self> {
        use pvnc_media::StreamConfig;
        use pvnc_media::{HostStream, Injector};
        let cfg = StreamConfig {
            display_id: None,
            max_width: max_w.clamp(320, 7680),
            max_height: max_h.clamp(240, 4320),
            fps: opts.fps,
            bitrate_bps: opts.bitrate_bps,
            show_cursor: true,
        };
        let (stream, mut frames) =
            tokio::task::spawn_blocking(move || HostStream::start(&cfg)).await??;
        let stream = Arc::new(stream);
        let (width, height, display) = (stream.width, stream.height, stream.display_id);
        let ep = ep.clone();
        let forward = tokio::spawn(async move {
            let mut frag = Fragmenter::new();
            while let Some(f) = frames.recv().await {
                if send_frame(&ep, &peer, &mut frag, &f.data, f.keyframe, f.pts_us)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(Self {
            peer,
            source: Source::Screen(stream),
            forward,
            injector: Some(Injector::new(Some(display))),
            width,
            height,
            fps: opts.fps,
            last_seen: Instant::now(),
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    async fn start_screen(_: &Endpoint, _: PeerKey, _: &Options, _: u32, _: u32) -> Result<Self> {
        anyhow::bail!(
            "Bildschirmfreigabe ist auf diesem Betriebssystem noch nicht umgesetzt (nur --bench)"
        )
    }

    fn stream_info(&self) -> Control {
        Control::StreamInfo {
            codec: Codec::H264,
            width: self.width,
            height: self.height,
            fps: self.fps as u16,
            display_id: 0,
        }
    }

    fn request_keyframe(&self) {
        match &self.source {
            Source::Synthetic(n) => n.notify_one(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Source::Screen(s) => s.request_keyframe(),
        }
    }

    fn inject(&mut self, _ev: &InputEvent) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(inj) = self.injector.as_mut() {
            inj.inject(_ev);
        }
    }
}

async fn send_frame(
    ep: &Endpoint,
    peer: &PeerKey,
    frag: &mut Fragmenter,
    data: &Bytes,
    keyframe: bool,
    pts_us: u64,
) -> Result<()> {
    let (_, dgrams) = frag.fragment(data, keyframe, pts_us);
    for d in dgrams {
        ep.send(peer, &d).await?;
    }
    Ok(())
}

/// Sends frames sized like a real low-latency H.264 stream at `mbit` Mbit/s.
async fn synthetic_stream(ep: Endpoint, peer: PeerKey, mbit: f64, fps: u32, keyframe: Arc<Notify>) {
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
        if send_frame(&ep, &peer, &mut frag, data, send_key, pts)
            .await
            .is_err()
        {
            return;
        }
        send_key = false;
    }
}
