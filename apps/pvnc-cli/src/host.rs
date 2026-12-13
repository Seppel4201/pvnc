//! Host side: share this machine's screen with viewers that logged in.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use pvnc_discovery::Advertiser;
use pvnc_net::{Endpoint, Event, PeerKey, fingerprint};
use pvnc_pair::TrustedDevice;
use pvnc_proto::message::Codec;
use pvnc_proto::{Control, Datagram, Fragmenter, InputEvent, PROTOCOL_VERSION};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::Ctx;

pub struct Options {
    pub port: u16,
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
    let _adv = Advertiser::start(&ctx.name, port, &my_key)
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
    let (temp_tx, mut temp_rx) = tokio::sync::mpsc::unbounded_channel();
    start_logins(&ctx, bind.ip(), port, temp_tx).await?;
    // Temporary logins not yet used for a session, with the time they were granted.
    let mut unused: Vec<(PeerKey, Instant)> = Vec::new();

    let auto_update = !crate::settings::Settings::load(&ctx.dir).no_auto_update;
    // Versions this host tried to install; tried once per run.
    let mut update_tried: Vec<String> = Vec::new();
    let (updated_tx, mut updated_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let mut session: Option<Session> = None;
    let mut last_failure: Option<(PeerKey, Instant, String)> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        let ev = tokio::select! {
            ev = events.recv() => match ev { Some(e) => e, None => return Ok(()) },
            Some(version) = updated_rx.recv() => {
                println!("Update auf Version {version} installiert, starte neu …");
                end_session(&ctx, &endpoint, &mut session);
                restart_after_update();
            }
            Some(k) = temp_rx.recv() => {
                unused.retain(|(p, _)| *p != k);
                unused.push((k, Instant::now()));
                continue;
            }
            _ = tick.tick() => {
                if session.as_ref().is_some_and(|s| s.last_seen.elapsed() > VIEWER_TIMEOUT) {
                    println!("Viewer antwortet nicht mehr, Sitzung beendet");
                    end_session(&ctx, &endpoint, &mut session);
                }
                unused.retain(|(p, at)| {
                    let expired = at.elapsed() > UNUSED_LOGIN_TTL
                        && session.as_ref().is_none_or(|s| s.peer != *p);
                    if expired {
                        forget_if_temporary(&ctx, &endpoint, p);
                    }
                    !expired
                });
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
                    end_session(&ctx, &endpoint, &mut session);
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
                        end_session(&ctx, &endpoint, &mut session); // stop another viewer's session first
                        match Session::start(&endpoint, peer, &opts, max_width, max_height).await {
                            Ok(s) => {
                                unused.retain(|(p, _)| *p != peer);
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
                            end_session(&ctx, &endpoint, &mut session);
                        }
                    }
                    Datagram::Control(Control::Version { version }) => {
                        if !session.as_ref().is_some_and(|s| s.peer == peer)
                            || !auto_update
                            || !pvnc_update::is_newer(&version, pvnc_update::current_version())
                            || update_tried.contains(&version)
                        {
                            continue;
                        }
                        update_tried.push(version.clone());
                        println!(
                            "Der Viewer hat Version {version} (hier {}), aktualisiere …",
                            pvnc_update::current_version()
                        );
                        let notice = Control::Updating {
                            version: version.clone(),
                        };
                        endpoint
                            .send(&peer, &Datagram::Control(notice).encode())
                            .await?;
                        let tx = updated_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            match pvnc_update::download(&version)
                                .and_then(|f| pvnc_update::install(&f))
                            {
                                Ok(_) => {
                                    let _ = tx.send(version);
                                }
                                Err(e) => eprintln!("Update auf {version} fehlgeschlagen: {e:#}"),
                            }
                        });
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

/// A login without "stay logged in" that was never used for a session expires after this.
const UNUSED_LOGIN_TTL: Duration = Duration::from_secs(120);

/// Viewers log in with a user name and password of this computer. With "stay logged in"
/// the viewer is trusted permanently, otherwise only for the next session; the keys of
/// such temporary logins are sent to `temporary` so the main loop can forget them.
async fn start_logins(
    ctx: &Ctx,
    ip: IpAddr,
    port: u16,
    temporary: tokio::sync::mpsc::UnboundedSender<PeerKey>,
) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await?;
    match pvnc_auth::current_user() {
        Some(user) => {
            println!("Anmeldung mit Benutzername und Passwort dieses Rechners (z. B. „{user}“).")
        }
        None => println!("Anmeldung mit Benutzername und Passwort dieses Rechners."),
    }
    let trust = ctx.trust.clone();
    let identity = ctx.identity.clone();
    let name = ctx.name.clone();
    tokio::spawn(async move {
        let check = |req: &pvnc_pair::LoginRequest| {
            let (user, password) = (req.user.clone(), req.password.clone());
            async move {
                tokio::task::spawn_blocking(move || {
                    let mut password = password;
                    let r = pvnc_auth::verify(&user, &password);
                    // SAFETY: zero bytes are valid UTF-8.
                    unsafe { password.as_bytes_mut().fill(0) };
                    match r {
                        Ok(ok) => ok,
                        Err(e) => {
                            eprintln!("Passwortprüfung fehlgeschlagen: {e:#}");
                            false
                        }
                    }
                })
                .await
                .unwrap_or(false)
            }
        };
        let granted = |req: &pvnc_pair::LoginRequest| {
            let mut t = TrustedDevice::new(&req.name, &req.key);
            t.last_addr = Some(req.addr.ip().to_string());
            t.temporary = !req.keep;
            match trust.add(t) {
                Ok(()) => {
                    let how = if req.keep {
                        "angemeldet bleiben"
                    } else {
                        "einmalig"
                    };
                    println!(
                        "Angemeldet: „{}“ als {} ({how}, {})",
                        req.name,
                        req.user,
                        fingerprint(&req.key)
                    );
                    if !req.keep {
                        let _ = temporary.send(req.key);
                    }
                }
                Err(e) => eprintln!("Speichern fehlgeschlagen: {e:#}"),
            }
        };
        if let Err(e) = pvnc_pair::serve_logins(listener, identity, name, check, granted).await {
            eprintln!("Anmeldung nicht mehr möglich: {e:#}");
        }
    });
    Ok(())
}

/// Start the freshly installed program with the same arguments. Under the start
/// window, its parent does that (and updates itself too).
fn restart_after_update() -> ! {
    if std::env::var_os(GUI_CHILD_ENV).is_some() {
        std::process::exit(pvnc_update::EXIT_UPDATED);
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match std::env::current_exe().map(|exe| std::process::Command::new(exe).args(&args).spawn()) {
        Ok(Ok(_)) => std::process::exit(0),
        Ok(Err(e)) | Err(e) => {
            eprintln!("Neustart fehlgeschlagen, bitte pvnc neu starten: {e}");
            std::process::exit(1)
        }
    }
}

/// Set by the start window for its host process.
pub const GUI_CHILD_ENV: &str = "PVNC_GUI_CHILD";

/// Forget a viewer that logged in without "stay logged in".
fn forget_if_temporary(ctx: &Ctx, endpoint: &Endpoint, peer: &PeerKey) {
    if ctx.trust.get(peer).is_some_and(|d| d.temporary) {
        let _ = ctx.trust.remove(peer);
        endpoint.remove_peer(peer);
    }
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

/// Stop the running session; a viewer without "stay logged in" must log in again.
fn end_session(ctx: &Ctx, endpoint: &Endpoint, session: &mut Option<Session>) {
    if let Some(s) = session.take() {
        let peer = s.peer;
        drop(s);
        forget_if_temporary(ctx, endpoint, &peer);
    }
}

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
