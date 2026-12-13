//! Wayland: one xdg-desktop-portal RemoteDesktop session (with a ScreenCast source)
//! per process. It delivers the PipeWire stream for capture and accepts input events.
//!
//! The session lives on its own thread with a small Tokio runtime. It is created once
//! (the desktop asks the user for permission, remembered through a restore token) and
//! reused by every viewer connection.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
pub(crate) use ashpd::desktop::remote_desktop::Axis;
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};

pub(crate) fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
        || (std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_none())
}

pub(crate) enum Cmd {
    /// Absolute position in the stream's logical coordinates.
    Motion(f64, f64),
    /// evdev button code.
    Button(i32, bool),
    Scroll(Axis, i32),
    /// evdev key code.
    Key(i32, bool),
    Keysym(i32, bool),
    OpenRemote(oneshot::Sender<Result<OwnedFd>>),
}

#[derive(Clone)]
pub(crate) struct Portal {
    tx: mpsc::UnboundedSender<Cmd>,
    pub node: u32,
    /// Logical size of the shared monitor, if the portal reports it.
    pub logical_size: Option<(i32, i32)>,
}

static PORTAL: Mutex<Option<Portal>> = Mutex::new(None);

impl Portal {
    /// The running session, or a new one (which may show a permission dialog).
    pub fn get() -> Result<Portal> {
        let mut slot = PORTAL.lock().unwrap();
        if let Some(p) = slot.as_ref().filter(|p| !p.tx.is_closed()) {
            return Ok(p.clone());
        }
        let p = start()?;
        *slot = Some(p.clone());
        Ok(p)
    }

    /// The running session for input, without ever opening a dialog.
    pub fn current() -> Option<Portal> {
        PORTAL
            .lock()
            .unwrap()
            .as_ref()
            .filter(|p| !p.tx.is_closed())
            .cloned()
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// A fresh PipeWire connection for the shared stream.
    pub fn open_remote(&self) -> Result<OwnedFd> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::OpenRemote(tx));
        rx.blocking_recv().context("Portal-Sitzung beendet")?
    }
}

fn token_path(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("pvnc").join(name))
}

fn start() -> Result<Portal> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("pvnc-portal".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow!(e)));
                    return;
                }
            };
            rt.block_on(run(ready_tx));
        })?;
    println!(
        "Wayland: Bitte die Bildschirmfreigabe im Dialog des Desktops erlauben \
         (wird danach gespeichert)."
    );
    ready_rx
        .recv_timeout(Duration::from_secs(300))
        .context("keine Antwort vom Freigabe-Dialog")?
}

struct Active {
    cast: Screencast,
    /// Full remote control (screen + input). `None` on desktops whose portal offers
    /// only ScreenCast (some wlroots compositors): then the host is view-only.
    remote: Option<(RemoteDesktop, Session<RemoteDesktop>)>,
    cast_only: Option<Session<Screencast>>,
    node: u32,
    logical_size: Option<(i32, i32)>,
}

fn save_token(name: &str, token: Option<&str>) {
    if let (Some(t), Some(p)) = (token, token_path(name)) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, t);
    }
}

fn load_token(name: &str) -> Option<String> {
    token_path(name)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_owned())
}

async fn open_remote_desktop(cast: &Screencast) -> Result<Active> {
    let remote = RemoteDesktop::new().await?;
    let session = remote.create_session(Default::default()).await?;
    let token = load_token("portal-token");
    remote
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?
        .response()
        .context("Freigabe von Maus/Tastatur abgelehnt")?;
    cast.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::MONITOR)
            .set_multiple(false),
    )
    .await?
    .response()
    .context("Bildschirmauswahl abgelehnt")?;
    let started = remote
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("Bildschirmfreigabe abgelehnt")?;
    save_token("portal-token", started.restore_token());
    let stream = started
        .streams()
        .first()
        .context("Portal hat keinen Bildschirm geliefert")?;
    if !started.devices().contains(DeviceType::POINTER) {
        tracing::warn!("Portal hat keine Maus freigegeben, Eingaben werden ignoriert");
    }
    let (node, logical_size) = (stream.pipe_wire_node_id(), stream.size());
    Ok(Active {
        cast: Screencast::new().await?,
        remote: Some((remote, session)),
        cast_only: None,
        node,
        logical_size,
    })
}

async fn open_screencast(cast: Screencast) -> Result<Active> {
    let session = cast.create_session(Default::default()).await?;
    let token = load_token("portal-token-view");
    cast.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::MONITOR)
            .set_multiple(false)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token.as_deref()),
    )
    .await?
    .response()
    .context("Bildschirmauswahl abgelehnt")?;
    let started = cast
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("Bildschirmfreigabe abgelehnt")?;
    save_token("portal-token-view", started.restore_token());
    let stream = started
        .streams()
        .first()
        .context("Portal hat keinen Bildschirm geliefert")?;
    let (node, logical_size) = (stream.pipe_wire_node_id(), stream.size());
    Ok(Active {
        cast,
        remote: None,
        cast_only: Some(session),
        node,
        logical_size,
    })
}

async fn setup() -> Result<Active> {
    let cast = Screencast::new().await.context(
        "xdg-desktop-portal nicht erreichbar (ist xdg-desktop-portal mit einem Backend für \
         GNOME, KDE oder wlroots installiert?)",
    )?;
    match open_remote_desktop(&cast).await {
        Ok(a) => Ok(a),
        // Only fall back when the desktop lacks the RemoteDesktop portal, not when the
        // user declined the dialog.
        Err(e) if is_missing_interface(&e) => {
            tracing::warn!("Kein RemoteDesktop-Portal ({e:#}), nur Bildübertragung ohne Eingaben");
            println!(
                "Hinweis: Dieser Desktop erlaubt über das Portal keine Fernsteuerung. Das Bild \
                 wird übertragen, Maus und Tastatur des Viewers werden ignoriert."
            );
            open_screencast(cast).await
        }
        Err(e) => Err(e),
    }
}

fn is_missing_interface(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("UnknownInterface")
        || s.contains("UnknownMethod")
        || s.contains("No such interface")
        || s.contains("not found")
}

async fn run(ready: std::sync::mpsc::SyncSender<Result<Portal>>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let a = match setup().await {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let (node, logical_size) = (a.node, a.logical_size);
    tracing::info!(
        node,
        ?logical_size,
        input = a.remote.is_some(),
        "Wayland-Freigabe aktiv"
    );
    let _ = ready.send(Ok(Portal {
        tx,
        node,
        logical_size,
    }));

    let closed = match (&a.remote, &a.cast_only) {
        (Some((_, s)), _) => s.receive_closed().await.ok().map(|c| c.boxed()),
        (None, Some(s)) => s.receive_closed().await.ok().map(|c| c.boxed()),
        (None, None) => None,
    };
    let mut closed = closed;
    loop {
        let cmd = tokio::select! {
            cmd = rx.recv() => cmd,
            _ = async {
                match closed.as_mut() {
                    Some(s) => { s.next().await; }
                    None => std::future::pending::<()>().await,
                }
            } => None,
        };
        let Some(cmd) = cmd else {
            tracing::info!("Wayland-Freigabe beendet");
            break;
        };
        if let Cmd::OpenRemote(reply) = cmd {
            let fd = match (&a.remote, &a.cast_only) {
                (Some((_, s)), _) => a.cast.open_pipe_wire_remote(s, Default::default()).await,
                (None, Some(s)) => a.cast.open_pipe_wire_remote(s, Default::default()).await,
                (None, None) => unreachable!(),
            }
            .context("PipeWire-Verbindung vom Portal fehlgeschlagen");
            let failed = fd.is_err();
            let _ = reply.send(fd);
            if failed {
                break; // session revoked; the next viewer starts a new one
            }
            continue;
        }
        let Some((remote, session)) = &a.remote else {
            continue; // view-only
        };
        let res = match cmd {
            Cmd::Motion(x, y) => {
                remote
                    .notify_pointer_motion_absolute(session, node, x, y, Default::default())
                    .await
            }
            Cmd::Button(b, down) => {
                remote
                    .notify_pointer_button(session, b, state(down), Default::default())
                    .await
            }
            Cmd::Scroll(axis, steps) => {
                remote
                    .notify_pointer_axis_discrete(session, axis, steps, Default::default())
                    .await
            }
            Cmd::Key(code, down) => {
                remote
                    .notify_keyboard_keycode(session, code, state(down), Default::default())
                    .await
            }
            Cmd::Keysym(sym, down) => {
                remote
                    .notify_keyboard_keysym(session, sym, state(down), Default::default())
                    .await
            }
            Cmd::OpenRemote(_) => unreachable!(),
        };
        if let Err(e) = res {
            tracing::debug!("Portal-Eingabe fehlgeschlagen: {e}");
        }
    }
    match (&a.remote, &a.cast_only) {
        (Some((_, s)), _) => drop(s.close().await),
        (None, Some(s)) => drop(s.close().await),
        (None, None) => {}
    }
}

fn state(down: bool) -> KeyState {
    if down {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}
