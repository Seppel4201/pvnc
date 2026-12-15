//! RDP client for the remote desktop built into the target's operating system: Windows
//! (Pro and up), GNOME (Ubuntu, Fedora) and xrdp. Nothing of ours runs on the target; the
//! login is the target's own account.
//!
//! Built on the IronRDP crates. The login goes through TLS with CredSSP (NLA) where the
//! server supports it; the whole session is encrypted.

pub mod keys;
pub mod tls;

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

use ironrdp_blocking::Framed;
use ironrdp_connector::sspi;
use ironrdp_connector::{
    BitmapConfig, ClientConnector, ConnectionOutcome, ConnectionResult, ConnectorErrorKind,
    Credentials, DesktopSize,
};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{Database, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};

pub use ironrdp_input::MouseButton;
pub use tls::{Fingerprint, Pin};

/// Standard RDP port.
pub const DEFAULT_PORT: u16 = 3389;

/// How long a read waits before input is looked at again.
const POLL: Duration = Duration::from_millis(4);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("Login refused: wrong user name or password")]
    Rejected,
    #[error(
        "The remote computer's certificate changed since the last connection. That is \
         expected after it was reinstalled; otherwise someone may be listening in."
    )]
    CertificateChanged(Fingerprint),
    #[error("The remote computer refused the connection: {0}")]
    Refused(String),
    #[error("RDP protocol error: {0}")]
    Protocol(String),
}

/// How to connect.
pub struct Options<'a> {
    pub addr: &'a str,
    pub user: &'a str,
    pub password: &'a str,
    /// Desktop size to ask for. The server may pick another.
    pub size: (u16, u16),
    pub timeout: Duration,
    pub pin: Pin,
}

/// Something that changed on the remote screen.
pub struct Update<'a> {
    /// BGRA pixels, 4 bytes each, `width * height`.
    pub data: &'a [u8],
    pub width: u16,
    pub height: u16,
    /// Changed area: x, y, width, height.
    pub damage: (u16, u16, u16, u16),
}

/// Input to send. Coordinates are screen pixels.
#[derive(Debug, Clone)]
enum Event {
    Key(keys::Scancode, bool),
    Text(String),
    Move(u16, u16),
    Button(MouseButton, bool),
    Wheel { vertical: bool, units: i16 },
    ReleaseAll,
    Close,
}

/// Sends input into a running session; cheap to clone.
#[derive(Clone)]
pub struct Input(Sender<Event>);

impl Input {
    /// A key by its USB HID usage. Unknown keys are ignored.
    pub fn key(&self, hid_usage: u16, down: bool) {
        if let Some(sc) = keys::from_hid(hid_usage) {
            let _ = self.0.send(Event::Key(sc, down));
        }
    }
    /// Characters as typed, independent of the keyboard layout on either side.
    pub fn text(&self, text: &str) {
        let _ = self.0.send(Event::Text(text.to_owned()));
    }
    pub fn mouse_move(&self, x: u16, y: u16) {
        let _ = self.0.send(Event::Move(x, y));
    }
    pub fn button(&self, button: MouseButton, down: bool) {
        let _ = self.0.send(Event::Button(button, down));
    }
    /// Wheel turn in 1/120 steps; positive is up (vertical) or right (horizontal).
    pub fn wheel(&self, vertical: bool, units: i16) {
        let _ = self.0.send(Event::Wheel { vertical, units });
    }
    pub fn release_all(&self) {
        let _ = self.0.send(Event::ReleaseAll);
    }
    /// End the session.
    pub fn close(&self) {
        let _ = self.0.send(Event::Close);
    }
}

/// A logged-in session.
pub struct Connection {
    framed: Framed<tls::TlsStream>,
    result: ConnectionResult,
    fingerprint: Fingerprint,
    input_tx: Sender<Event>,
    input_rx: Receiver<Event>,
    bytes: Arc<AtomicU64>,
}

/// `host` or `host:port`; IPv6 in brackets when a port is given.
pub fn target(addr: &str) -> (String, u16) {
    let addr = addr.trim();
    if let Some(rest) = addr.strip_prefix('[')
        && let Some((host, port)) = rest.split_once(']')
    {
        let port = port.strip_prefix(':').and_then(|p| p.parse().ok());
        return (host.to_owned(), port.unwrap_or(DEFAULT_PORT));
    }
    match addr.rsplit_once(':') {
        // One colon: host:port. More: a bare IPv6 address.
        Some((host, port)) if !host.contains(':') => match port.parse() {
            Ok(p) => (host.to_owned(), p),
            Err(_) => (addr.to_owned(), DEFAULT_PORT),
        },
        _ => (addr.to_owned(), DEFAULT_PORT),
    }
}

/// `DOMAIN\user` or `user@domain` split into user and domain. A plain name has no domain;
/// an e-mail address (Microsoft account) is kept whole.
pub fn split_user(user: &str) -> (String, Option<String>) {
    if let Some((domain, name)) = user.split_once('\\') {
        return (name.to_owned(), Some(domain.to_owned()));
    }
    (user.to_owned(), None)
}

/// Connect and log in.
pub fn connect(opts: Options<'_>) -> Result<Connection, Error> {
    let (host, port) = target(opts.addr);
    let sock = resolve(&host, port)?;
    let tcp = TcpStream::connect_timeout(&sock, opts.timeout)?;
    tcp.set_nodelay(true)?;
    // The login has to finish in time; the session loop sets a short timeout later.
    tcp.set_read_timeout(Some(opts.timeout))?;
    tcp.set_write_timeout(Some(opts.timeout))?;
    let local = tcp.local_addr()?;

    let (user, domain) = split_user(opts.user);
    let mut connector = ClientConnector::new(config(user, opts.password, domain, opts.size), local);

    let mut framed = Framed::new(tcp);
    let should_upgrade =
        ironrdp_blocking::connect_begin(&mut framed, &mut connector).map_err(connector_err)?;
    let tcp = framed.into_inner_no_leftover();
    let up = tls::upgrade(tcp, &host, opts.pin)?;
    let upgraded = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = Framed::new(up.stream);
    let outcome = ironrdp_blocking::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut NoKerberos,
        host.clone().into(),
        up.public_key,
        None,
    )
    .map_err(connector_err)?;
    let result = match outcome {
        ConnectionOutcome::Connected(r) => r,
        ConnectionOutcome::Redirected(_) => {
            return Err(Error::Refused(
                "the server redirected to another computer, which is not supported".into(),
            ));
        }
    };
    tracing::info!(
        "RDP connected to {host}:{port}, {}x{}",
        result.desktop_size.width,
        result.desktop_size.height
    );
    let (input_tx, input_rx) = mpsc::channel();
    Ok(Connection {
        framed,
        result,
        fingerprint: up.fingerprint,
        input_tx,
        input_rx,
        bytes: Arc::new(AtomicU64::new(0)),
    })
}

fn resolve(host: &str, port: u16) -> Result<SocketAddr, Error> {
    (host, port).to_socket_addrs()?.next().ok_or_else(|| {
        Error::Io(std::io::Error::new(
            ErrorKind::NotFound,
            "address not found",
        ))
    })
}

fn config(
    user: String,
    password: &str,
    domain: Option<String>,
    (width, height): (u16, u16),
) -> ironrdp_connector::Config {
    let codecs =
        ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities(&[]).expect("default codecs");
    ironrdp_connector::Config {
        desktop_size: DesktopSize { width, height },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        // Standard RDP security has no real encryption; never offer it.
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: user,
            password: password.to_owned(),
        },
        domain,
        client_build: 0,
        client_name: client_name(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        // 0: the target keeps its own keyboard layout.
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs,
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: platform(),
        hardware_id: None,
        request_data: None,
        // Log straight in with the given account (needed for servers without NLA, e.g. xrdp).
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::default(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        // The server draws the mouse pointer into the picture.
        enable_server_pointer: false,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
    }
}

fn client_name() -> String {
    // At most 15 characters; the server shows it in its session list.
    "PVNC".to_owned()
}

fn platform() -> MajorPlatformType {
    if cfg!(windows) {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    }
}

/// Kerberos would need a domain controller; local accounts use NTLM inside CredSSP.
struct NoKerberos;

impl sspi::network_client::NetworkClient for NoKerberos {
    fn send(&self, _request: &sspi::NetworkRequest) -> sspi::Result<Vec<u8>> {
        Err(sspi::Error::new(
            sspi::ErrorKind::NoAuthenticatingAuthority,
            "Kerberos is not supported",
        ))
    }
}

fn connector_err(e: ironrdp_connector::ConnectorError) -> Error {
    tracing::debug!("RDP connect failed: {e:?}");
    match e.kind() {
        ConnectorErrorKind::Credssp(err) => match err.error_type {
            sspi::ErrorKind::LogonDenied
            | sspi::ErrorKind::InvalidToken
            | sspi::ErrorKind::MessageAltered
            | sspi::ErrorKind::WrongPrincipalName
            | sspi::ErrorKind::NoCredentials => Error::Rejected,
            _ => Error::Protocol(format!("login: {err}")),
        },
        ConnectorErrorKind::AccessDenied => Error::Rejected,
        ConnectorErrorKind::Negotiation(f) => Error::Refused(f.to_string()),
        _ => {
            // I/O problems come wrapped; surface them as such for friendly messages.
            let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
            while let Some(s) = src {
                if let Some(io) = s.downcast_ref::<std::io::Error>() {
                    return Error::Io(std::io::Error::new(io.kind(), io.to_string()));
                }
                src = s.source();
            }
            Error::Protocol(e.to_string())
        }
    }
}

impl Connection {
    pub fn width(&self) -> u16 {
        self.result.desktop_size.width
    }
    pub fn height(&self) -> u16 {
        self.result.desktop_size.height
    }
    /// The server certificate's fingerprint, to pin for the next connection.
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }
    pub fn input(&self) -> Input {
        Input(self.input_tx.clone())
    }
    /// Bytes received so far, for the data rate shown to the user.
    pub fn bytes_counter(&self) -> Arc<AtomicU64> {
        self.bytes.clone()
    }

    /// Run the session until it ends, the server hangs up or `on_update` returns false.
    pub fn run(self, mut on_update: impl FnMut(Update<'_>) -> bool) -> Result<(), Error> {
        let Connection {
            mut framed,
            result,
            input_rx,
            bytes,
            ..
        } = self;
        let (mut w, mut h) = (result.desktop_size.width, result.desktop_size.height);
        let mut image = DecodedImage::new(PixelFormat::BgrA32, w, h);
        let activation = result.activation_factory;
        let mut stage = ActiveStageBuilder {
            static_channels: result.static_channels,
            user_channel_id: result.user_channel_id,
            io_channel_id: result.io_channel_id,
            message_channel_id: result.message_channel_id,
            share_id: result.share_id,
            compression_type: result.compression_type,
            enable_server_pointer: result.enable_server_pointer,
            pointer_software_rendering: result.pointer_software_rendering,
        }
        .build();
        let mut db = Database::new();
        framed.get_inner_mut().0.sock.set_read_timeout(Some(POLL))?;

        loop {
            // Input first, so typing never waits behind a big picture.
            let mut events = Vec::new();
            loop {
                match input_rx.try_recv() {
                    Ok(Event::Close) | Err(TryRecvError::Disconnected) => {
                        let _ = stage
                            .graceful_shutdown()
                            .map(|out| send_frames(&mut framed, out));
                        return Ok(());
                    }
                    Ok(ev) => events.extend(to_operations(&mut db, ev)),
                    Err(TryRecvError::Empty) => break,
                }
            }
            if !events.is_empty() {
                let out = stage
                    .process_fastpath_input(&mut image, &events)
                    .map_err(session_err)?;
                send_frames(&mut framed, out)?;
            }

            let (action, frame) = match framed.read_pdu() {
                Ok(f) => f,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(Error::Io(e)),
            };
            bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
            let out = stage
                .process(&mut image, action, &frame, framed.last_read_at())
                .map_err(session_err)?;
            let mut damage: Option<(u16, u16, u16, u16)> = None;
            for o in out {
                match o {
                    ActiveStageOutput::ResponseFrame(f) if !f.is_empty() => write(&mut framed, &f)?,
                    ActiveStageOutput::GraphicsUpdate(r) => {
                        let rect = (
                            r.left.min(w.saturating_sub(1)),
                            r.top.min(h.saturating_sub(1)),
                            r.right.min(w.saturating_sub(1)),
                            r.bottom.min(h.saturating_sub(1)),
                        );
                        damage = Some(match damage {
                            None => rect,
                            Some(d) => (
                                d.0.min(rect.0),
                                d.1.min(rect.1),
                                d.2.max(rect.2),
                                d.3.max(rect.3),
                            ),
                        });
                    }
                    ActiveStageOutput::Terminate(reason) => {
                        tracing::info!("RDP session ended by the server: {reason}");
                        return Ok(());
                    }
                    ActiveStageOutput::DeactivateAll => {
                        // E.g. after the login screen or a resolution change: the server
                        // sets the session up again, possibly with a new size.
                        let size = reactivate(&mut framed, &mut stage, &activation)?;
                        (w, h) = size;
                        image = DecodedImage::new(PixelFormat::BgrA32, w, h);
                        damage = None;
                        tracing::info!("RDP display reactivated, {w}x{h}");
                    }
                    _ => {}
                }
            }
            if let Some((l, t, r, b)) = damage {
                let keep_going = on_update(Update {
                    data: image.data(),
                    width: w,
                    height: h,
                    damage: (l, t, r - l + 1, b - t + 1),
                });
                if !keep_going {
                    return Ok(());
                }
            }
        }
    }
}

/// Deactivation-Reactivation Sequence: run the capability exchange and finalization again.
fn reactivate(
    framed: &mut Framed<tls::TlsStream>,
    stage: &mut ironrdp_session::ActiveStage,
    factory: &ironrdp_connector::connection_activation::ConnectionActivationFactory,
) -> Result<(u16, u16), Error> {
    use ironrdp_connector::Sequence as _;
    use ironrdp_connector::connection_activation::ConnectionActivationState;

    let mut seq = factory.create();
    let mut buf = ironrdp_core::WriteBuf::new();
    // The exchange is short; wait for it instead of polling for input.
    framed
        .get_inner_mut()
        .0
        .sock
        .set_read_timeout(Some(Duration::from_secs(15)))?;
    loop {
        buf.clear();
        let written = match seq.next_pdu_hint() {
            Some(hint) => {
                let pdu = framed.read_by_hint(hint)?;
                seq.step(&pdu, framed.last_read_at(), &mut buf)
            }
            None => seq.step_no_input(&mut buf),
        }
        .map_err(|e| Error::Protocol(format!("reactivation: {e}")))?;
        if let Some(n) = written.size() {
            write(framed, &buf[..n])?;
        }
        match seq.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                ..
            } => {
                if !stage.reactivate(
                    factory.io_channel_id(),
                    factory.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                ) {
                    return Err(Error::Protocol(
                        "reactivation: bad channel chunk size".into(),
                    ));
                }
                framed.get_inner_mut().0.sock.set_read_timeout(Some(POLL))?;
                return Ok((desktop_size.width, desktop_size.height));
            }
            ConnectionActivationState::Redirected { .. } => {
                return Err(Error::Refused(
                    "the server redirected to another computer, which is not supported".into(),
                ));
            }
            _ => {}
        }
    }
}

/// Map one input event to RDP input events, keeping key and button state in `db`.
fn to_operations(
    db: &mut Database,
    ev: Event,
) -> Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent> {
    let sc = |s: keys::Scancode| Scancode::from_u8(s.0, s.1);
    match ev {
        Event::Key(s, true) => db.apply([Operation::KeyPressed(sc(s))]).into_vec(),
        Event::Key(s, false) => db.apply([Operation::KeyReleased(sc(s))]).into_vec(),
        Event::Text(text) => {
            // The characters already include Shift/AltGr: lift the held modifiers so they
            // don't turn "@" into Ctrl+Alt+@.
            let held: Vec<Scancode> = MODIFIERS
                .iter()
                .map(|&m| sc(m))
                .filter(|&m| db.is_key_pressed(m))
                .collect();
            let mut ops: Vec<Operation> = held.iter().map(|&m| Operation::KeyReleased(m)).collect();
            for c in text.chars() {
                ops.push(Operation::UnicodeKeyPressed(c));
                ops.push(Operation::UnicodeKeyReleased(c));
            }
            ops.extend(held.iter().map(|&m| Operation::KeyPressed(m)));
            db.apply(ops).into_vec()
        }
        Event::Move(x, y) => db
            .apply([Operation::MouseMove(MousePosition { x, y })])
            .into_vec(),
        Event::Button(b, true) => db.apply([Operation::MouseButtonPressed(b)]).into_vec(),
        Event::Button(b, false) => db.apply([Operation::MouseButtonReleased(b)]).into_vec(),
        Event::Wheel { vertical, units } => db
            .apply([Operation::WheelRotations(WheelRotations {
                is_vertical: vertical,
                rotation_units: units,
            })])
            .into_vec(),
        Event::ReleaseAll => db.release_all().into_vec(),
        Event::Close => Vec::new(),
    }
}

const MODIFIERS: [keys::Scancode; 8] = [
    (false, 0x1d),
    (false, 0x2a),
    (false, 0x38),
    (false, 0x36),
    (true, 0x1d),
    (true, 0x38),
    (true, 0x5b),
    (true, 0x5c),
];

fn send_frames(
    framed: &mut Framed<tls::TlsStream>,
    out: Vec<ActiveStageOutput>,
) -> Result<(), Error> {
    for o in out {
        if let ActiveStageOutput::ResponseFrame(f) = o
            && !f.is_empty()
        {
            write(framed, &f)?;
        }
    }
    Ok(())
}

fn write(framed: &mut Framed<tls::TlsStream>, data: &[u8]) -> Result<(), Error> {
    use std::io::Write as _;
    framed.write_all(data)?;
    framed.get_inner_mut().0.flush()?;
    Ok(())
}

fn session_err(e: ironrdp_session::SessionError) -> Error {
    Error::Protocol(e.to_string())
}

#[cfg(test)]
mod tests;
