//! Viewer side: connect to a host we logged in to, receive video, send input.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use parking_lot::Mutex;
use pvnc_net::{Endpoint, Event, PeerKey};
use pvnc_proto::{Control, Datagram, PROTOCOL_VERSION, Reassembler, ReassemblyEvent};
use pvnc_viewer::{Stats, ViewerEvent, ViewerOptions};
use tokio::sync::mpsc;

use crate::{Ctx, discover, resolve};

struct Connected {
    ep: Endpoint,
    events: mpsc::Receiver<Event>,
    key: PeerKey,
    name: String,
    width: u32,
    height: u32,
}

/// Addresses to try, best first: the last address that worked, then what mDNS finds.
async fn candidates(device: &pvnc_pair::TrustedDevice, key: PeerKey) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Some(last) = device.last_addr.as_deref()
        && let Ok(a) = resolve(last, None).await
    {
        out.push(a);
    }
    if let Ok(hosts) = discover(Duration::from_secs(2)).await
        && let Some(h) = hosts.iter().find(|h| h.key == key)
    {
        for a in &h.addrs {
            if !out.contains(a) {
                out.push(*a);
            }
        }
    }
    out
}

async fn connect(ctx: &Ctx, host: &str, max: (u32, u32)) -> Result<Connected> {
    let Some(device) = crate::known_device(ctx, host) else {
        bail!("Bei „{host}“ noch nicht angemeldet. Erst `pvnc login` ausführen.")
    };
    let key = device.key().context("ungültiger Schlüssel")?;
    let addrs = candidates(&device, key).await;
    if addrs.is_empty() {
        bail!("„{}“ wurde im Netz nicht gefunden", device.name);
    }

    let mut connected = None;
    for addr in &addrs {
        let bind: SocketAddr = if addr.is_ipv4() {
            "0.0.0.0:0".parse()?
        } else {
            "[::]:0".parse()?
        };
        let trust = ctx.trust.clone();
        let (ep, events) = Endpoint::bind(bind, ctx.identity.clone(), move |k: &PeerKey| {
            trust.get(k).is_some()
        })
        .await?;
        let t0 = Instant::now();
        match ep.connect(*addr, key, Duration::from_millis(1500)).await {
            Ok(()) => {
                println!(
                    "WireGuard-Verbindung zu „{}“ ({addr}) in {:.1} ms",
                    device.name,
                    t0.elapsed().as_secs_f64() * 1000.0
                );
                connected = Some((ep, events, *addr));
                break;
            }
            Err(e) => tracing::debug!(%addr, ?e, "address not reachable"),
        }
    }
    let Some((ep, mut events, addr)) = connected else {
        bail!(
            "„{}“ antwortet nicht (versucht: {addrs:?}). Läuft dort die Freigabe? Falls ja, \
             bitte neu anmelden.",
            device.name
        )
    };
    let _ = ctx.trust.set_last_addr(&key, &addr.to_string());

    let hello = Control::Hello {
        protocol: PROTOCOL_VERSION,
        viewer_name: ctx.name.clone(),
        max_width: max.0,
        max_height: max.1,
    };
    // The hello may get lost like any datagram: repeat until the host answers.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut retry = Duration::from_millis(300);
    loop {
        ep.send(&key, &Datagram::Control(hello.clone()).encode())
            .await?;
        let wait = tokio::time::timeout(retry, async {
            while let Some(ev) = events.recv().await {
                let Event::Data { payload, .. } = ev else {
                    continue;
                };
                match Datagram::decode(payload) {
                    Ok(Datagram::Control(Control::StreamInfo { width, height, .. })) => {
                        return Ok((width, height));
                    }
                    Ok(Datagram::Control(Control::SessionError { message })) => {
                        return Err(message);
                    }
                    _ => {}
                }
            }
            Err("Verbindung geschlossen".to_owned())
        })
        .await;
        match wait {
            Ok(Ok((width, height))) => {
                return Ok(Connected {
                    ep,
                    events,
                    key,
                    name: device.name,
                    width,
                    height,
                });
            }
            Ok(Err(message)) => bail!("Der Host konnte die Sitzung nicht starten: {message}"),
            Err(_) if Instant::now() > deadline => {
                bail!("Der Host antwortet nicht auf die Sitzungsanfrage")
            }
            Err(_) => retry = (retry * 2).min(Duration::from_secs(2)),
        }
    }
}

/// Open the viewer window. Blocks the main thread until the window closes.
pub fn view(rt: tokio::runtime::Runtime, ctx: Ctx, host: &str) -> Result<()> {
    let conn = rt.block_on(connect(&ctx, host, (3840, 2160)))?;
    println!("Stream {}x{}", conn.width, conn.height);
    // Room for a short hiccup of the presenter; it drains the queue and shows the newest.
    let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<Bytes>(8);
    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<ViewerEvent>();
    let stats = Arc::new(Mutex::new(Stats::default()));
    let opts = ViewerOptions {
        title: format!("PVNC – {}", conn.name),
        video_width: conn.width,
        video_height: conn.height,
        frames: frame_rx,
        events: Box::new(move |e| {
            let _ = ui_tx.send(e);
        }),
        stats: stats.clone(),
        keyboard: crate::settings::Settings::load(&ctx.dir).keyboard.mode(),
    };
    let session = rt.spawn(async move {
        let res = run_session(conn, Some(frame_tx), Some(ui_rx), stats.clone(), None).await;
        // Closes the window if the session ends on its own (error, host gone).
        stats.lock().ended = true;
        res
    });
    let res = pvnc_viewer::run(opts);
    // Give the session a moment to send "Bye".
    let session_res =
        rt.block_on(async { tokio::time::timeout(Duration::from_millis(300), session).await });
    res?;
    match session_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Ok(()),
    }
}

/// Headless connection that prints stats once per second.
pub async fn measure(ctx: Ctx, host: &str, seconds: u64) -> Result<()> {
    let conn = connect(&ctx, host, (3840, 2160)).await?;
    println!("Stream {}x{}", conn.width, conn.height);
    let stats = Arc::new(Mutex::new(Stats::default()));
    let deadline = (seconds > 0).then(|| Instant::now() + Duration::from_secs(seconds));
    run_session(conn, None, None, stats, deadline).await
}

async fn run_session(
    conn: Connected,
    frames: Option<SyncSender<Bytes>>,
    mut ui: Option<mpsc::UnboundedReceiver<ViewerEvent>>,
    stats: Arc<Mutex<Stats>>,
    deadline: Option<Instant>,
) -> Result<()> {
    let Connected {
        ep,
        mut events,
        key,
        ..
    } = conn;
    let headless = frames.is_none();
    let send = |d: Datagram| {
        let ep = ep.clone();
        async move { ep.send(&key, &d.encode()).await }
    };

    let start = Instant::now();
    let mut reasm = Reassembler::default();
    let mut out = Vec::new();
    let mut ping_id = 0u32;
    let mut ping = tokio::time::interval(Duration::from_millis(250));
    let mut report = tokio::time::interval(Duration::from_secs(1));
    report.tick().await;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    let (mut n_frames, mut bytes, mut rtts) = (0u32, 0usize, Vec::<f64>::new());
    let mut last_rx = Instant::now();
    let mut last_key_request = Instant::now() - Duration::from_secs(1);
    // Request a keyframe, at most every 200 ms.
    macro_rules! request_keyframe {
        () => {
            if last_key_request.elapsed() > Duration::from_millis(200) {
                last_key_request = Instant::now();
                send(Datagram::Control(Control::RequestKeyframe)).await?;
            }
        };
    }

    // Tell the host our version: a host with auto-update follows a newer viewer.
    let version = Datagram::Control(Control::Version {
        version: pvnc_update::current_version().to_owned(),
    });
    send(version.clone()).await?;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c(), if headless => break,
            _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => break,
            ev = async { ui.as_mut().unwrap().recv().await }, if ui.is_some() => {
                match ev {
                    Some(ViewerEvent::Input(i)) => send(Datagram::Input(i)).await?,
                    Some(ViewerEvent::RequestKeyframe) => request_keyframe!(),
                    Some(ViewerEvent::Closed) | None => break,
                }
            }
            _ = ping.tick() => {
                ping_id += 1;
                if ping_id == 4 {
                    send(version.clone()).await?; // in case the first one got lost
                }
                send(Datagram::Control(Control::Ping { id: ping_id, sent_us: start.elapsed().as_micros() as u64 })).await?;
                if last_rx.elapsed() > Duration::from_secs(3) {
                    bail!("Verbindung verloren");
                }
                // While the decoder waits for a keyframe, keep asking.
                if reasm.awaiting_keyframe() && start.elapsed() > Duration::from_millis(500) {
                    request_keyframe!();
                }
            }
            _ = poll.tick() => reasm.poll(Instant::now(), &mut out),
            _ = report.tick() => {
                let rtt = if rtts.is_empty() { f64::NAN } else { rtts.iter().sum::<f64>() / rtts.len() as f64 };
                let s = reasm.stats;
                let mbit = bytes as f64 * 8.0 / 1e6;
                if headless {
                    println!(
                        "{n_frames:>3} fps  {mbit:>6.1} Mbit/s  RTT {rtt:>5.2} ms  verloren {}  übersprungen {}",
                        s.lost, s.skipped
                    );
                }
                *stats.lock() = Stats { fps: n_frames, mbit, rtt_ms: rtt, lost: s.lost, ended: false };
                n_frames = 0;
                bytes = 0;
                rtts.clear();
            }
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                let Event::Data { payload, .. } = ev else { continue };
                last_rx = Instant::now();
                bytes += payload.len();
                match Datagram::decode(payload) {
                    Ok(Datagram::Video(f)) => reasm.push(f, Instant::now(), &mut out),
                    Ok(Datagram::Control(Control::Pong { sent_us, .. })) => {
                        rtts.push((start.elapsed().as_micros() as u64).saturating_sub(sent_us) as f64 / 1000.0);
                    }
                    Ok(Datagram::Control(Control::Clipboard { .. })) => {} // later
                    Ok(Datagram::Control(Control::Updating { version })) => {
                        bail!(
                            "Der Host aktualisiert sich auf Version {version} und startet neu. \
                             Bitte in einer Minute neu verbinden."
                        );
                    }
                    _ => {}
                }
            }
        }
        for e in out.drain(..) {
            match e {
                ReassemblyEvent::Frame(f) => {
                    n_frames += 1;
                    if let Some(tx) = &frames {
                        match tx.try_send(f.data) {
                            Ok(()) => {}
                            // Presenter is behind: drop this frame and resync with a keyframe.
                            Err(TrySendError::Full(_)) => request_keyframe!(),
                            Err(TrySendError::Disconnected(_)) => return Ok(()),
                        }
                    }
                }
                ReassemblyEvent::NeedKeyframe => request_keyframe!(),
            }
        }
    }
    let _ = send(Datagram::Control(Control::Bye)).await;
    if headless {
        let s = reasm.stats;
        println!(
            "Ende: {} Frames, {} verloren, {} übersprungen",
            s.frames, s.lost, s.skipped
        );
    }
    Ok(())
}
