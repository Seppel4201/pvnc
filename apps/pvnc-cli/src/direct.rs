//! Direct connection: control a computer through the screen sharing built into its
//! operating system. Nothing of ours runs there; the login is the target's own account.
//!
//! - Mac: Screen Sharing (VNC, port 5900), see `pvnc-rfb`.
//! - Windows Pro, GNOME Linux, xrdp: Remote Desktop (RDP, port 3389), see `pvnc-rdp`.

use std::collections::BTreeMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;
use pvnc_rfb::{Input, keysym};
use pvnc_viewer::{
    CursorImage, Damage, KeyboardMode, Pixels, Source, Stats, ViewerEvent, ViewerOptions,
};

/// How long connecting and logging in may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a port to answer when finding out what the target speaks.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long Remote Desktop may still answer once VNC has.
const RDP_GRACE: Duration = Duration::from_millis(300);
/// Desktop size asked of RDP servers; the window scales it.
const RDP_SIZE: (u16, u16) = (1920, 1080);

/// Which built-in screen sharing the target speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Protocol {
    /// Find out by trying the ports
    Auto,
    /// VNC (macOS Screen Sharing, VNC servers)
    Vnc,
    /// RDP (Windows Remote Desktop, GNOME Remote Desktop, xrdp)
    Rdp,
}

/// Connect, open the window and block until it is closed. Must run on the main thread.
pub fn view(
    dir: &Path,
    addr: &str,
    user: &str,
    password: &str,
    keyboard: KeyboardMode,
    protocol: Protocol,
) -> Result<()> {
    let protocol = match protocol {
        Protocol::Auto => detect(addr)?,
        p => p,
    };
    match protocol {
        Protocol::Rdp => view_rdp(dir, addr, user, password, keyboard),
        _ => view_vnc(addr, user, password, keyboard),
    }
}

/// The port given in `addr`, if any (IPv6 only in brackets).
fn explicit_port(addr: &str) -> Option<u16> {
    let addr = addr.trim();
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split_once("]:").and_then(|(_, p)| p.parse().ok());
    }
    match addr.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => port.parse().ok(),
        _ => None,
    }
}

fn host_only(addr: &str) -> &str {
    let addr = addr.trim();
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(h, _)| h);
    }
    match addr.rsplit_once(':') {
        Some((host, _)) if !host.contains(':') => host,
        _ => addr,
    }
}

type Probe = std::io::Result<()>;

/// Collect the answers of the two port probes (port, result). Once VNC (5900) has
/// answered, Remote Desktop gets only `grace` more: Windows takes about two seconds to
/// give up on a closed port (a Mac has 3389 closed), and that wait came with every
/// connection. A probe without an answer counts as timed out.
fn probe_results(
    rx: &std::sync::mpsc::Receiver<(u16, Probe)>,
    grace: Duration,
    timeout: Duration,
) -> (Probe, Probe) {
    let (mut rdp, mut vnc) = (None, None);
    while rdp.is_none() || vnc.is_none() {
        let wait = if matches!(vnc, Some(Ok(()))) {
            grace
        } else {
            timeout
        };
        match rx.recv_timeout(wait) {
            Ok((5900, r)) => vnc = Some(r),
            Ok((_, r)) => rdp = Some(r),
            Err(_) => break,
        }
    }
    let lost = || Err(std::io::ErrorKind::TimedOut.into());
    (rdp.unwrap_or_else(lost), vnc.unwrap_or_else(lost))
}

/// Find out whether the target runs RDP or VNC. RDP wins when both answer: it encrypts
/// the whole session.
pub fn detect(addr: &str) -> Result<Protocol> {
    if let Some(port) = explicit_port(addr) {
        return Ok(if (3389..=3399).contains(&port) {
            Protocol::Rdp
        } else {
            Protocol::Vnc
        });
    }
    let host = host_only(addr).to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    for port in [pvnc_rdp::DEFAULT_PORT, 5900] {
        let (host, tx) = (host.clone(), tx.clone());
        std::thread::spawn(move || {
            let r = (host.as_str(), port)
                .to_socket_addrs()
                .and_then(|mut a| {
                    a.next()
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
                })
                .and_then(|sock| TcpStream::connect_timeout(&sock, PROBE_TIMEOUT).map(drop));
            let _ = tx.send((port, r));
        });
    }
    drop(tx);
    let (rdp, vnc) = probe_results(&rx, RDP_GRACE, PROBE_TIMEOUT + Duration::from_secs(1));
    tracing::debug!("probe {host}: rdp {rdp:?}, vnc {vnc:?}");
    match (rdp, vnc) {
        (Ok(()), _) => Ok(Protocol::Rdp),
        (_, Ok(())) => Ok(Protocol::Vnc),
        (Err(r), Err(v)) => {
            use std::io::ErrorKind::*;
            if r.kind() == NotFound || v.kind() == NotFound {
                anyhow::bail!("{host}: address not found");
            }
            let silent = [r.kind(), v.kind()]
                .iter()
                .all(|k| matches!(k, TimedOut | WouldBlock));
            if silent {
                anyhow::bail!(
                    "{host} does not answer. Check the address, that the computer is on, and \
                     that screen sharing is turned on there (Mac: Screen Sharing; Windows Pro: \
                     Settings > System > Remote Desktop; Ubuntu: Settings > System > Remote \
                     Desktop)."
                );
            }
            let timed_out = |k: std::io::ErrorKind| matches!(k, TimedOut | WouldBlock);
            // One port answers, the other stays silent: the computer is there, but
            // something drops the silent port on the way.
            for (silent, other, port, what) in [
                (v.kind(), r.kind(), 5900, "VNC (Mac Screen Sharing)"),
                (r.kind(), v.kind(), 3389, "Remote Desktop"),
            ] {
                if timed_out(silent) && !timed_out(other) {
                    anyhow::bail!(
                        "{host} is reachable, but port {port} for {what} does not answer: \
                         a firewall drops it, on {host}, in the network or on this \
                         computer. If {host} only allows screen sharing through a VPN \
                         (e.g. WireGuard), turn the VPN on and use its VPN address."
                    );
                }
            }
            anyhow::bail!(
                "{host} has no screen sharing turned on, or something blocks it (VNC port \
                 5900: {v}; RDP port 3389: {r}). Mac: System Settings > General > Sharing > \
                 Screen Sharing. Windows Pro: Settings > System > Remote Desktop. Ubuntu: \
                 Settings > System > Remote Desktop."
            );
        }
    }
}

/// Certificates of RDP targets seen before (trust on first use).
fn cert_file(dir: &Path) -> std::path::PathBuf {
    dir.join("rdp_certificates.json")
}

fn load_pins(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read(cert_file(dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn hex(fp: &pvnc_rdp::Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<pvnc_rdp::Fingerprint> {
    let mut out = [0u8; 32];
    if s.len() != 64 {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Forget the pinned certificate of `addr`, so the next connection accepts a new one.
pub fn forget_certificate(dir: &Path, addr: &str) -> Result<bool> {
    let mut pins = load_pins(dir);
    let removed = pins.remove(&pin_key(addr)).is_some();
    if removed {
        std::fs::write(cert_file(dir), serde_json::to_vec_pretty(&pins)?)?;
    }
    Ok(removed)
}

fn pin_key(addr: &str) -> String {
    let (host, port) = pvnc_rdp::target(addr);
    format!("{}:{port}", host.to_lowercase())
}

fn view_rdp(
    dir: &Path,
    addr: &str,
    user: &str,
    password: &str,
    keyboard: KeyboardMode,
) -> Result<()> {
    let key = pin_key(addr);
    let mut pins = load_pins(dir);
    let pin = match pins.get(&key).and_then(|h| unhex(h)) {
        Some(fp) => pvnc_rdp::Pin::Expect(fp),
        None => pvnc_rdp::Pin::FirstUse,
    };
    let conn = pvnc_rdp::connect(pvnc_rdp::Options {
        addr,
        user,
        password,
        size: RDP_SIZE,
        timeout: CONNECT_TIMEOUT,
        pin,
    })
    .map_err(|e| explain_rdp(addr, e))?;
    if pin == pvnc_rdp::Pin::FirstUse {
        pins.insert(key, hex(&conn.fingerprint()));
        if let Err(e) = std::fs::write(cert_file(dir), serde_json::to_vec_pretty(&pins)?) {
            tracing::warn!("could not save the certificate of {addr}: {e}");
        }
    }
    let (w, h) = (u32::from(conn.width()), u32::from(conn.height()));
    let title = format!("{} (Remote Desktop)", host_only(addr));
    tracing::info!("Connected to {title}, {w}x{h}");

    let pixels = Arc::new(Pixels::new(w, h));
    let stats = Arc::new(Mutex::new(Stats::default()));
    let input = conn.input();
    let bytes = conn.bytes_counter();
    let updates = Arc::new(AtomicU64::new(0));
    let session = {
        let pixels = pixels.clone();
        let stats = stats.clone();
        let updates = updates.clone();
        std::thread::Builder::new()
            .name("pvnc-rdp".into())
            .spawn(move || {
                let r = conn.run(|u| {
                    let (x, y, dw, dh) = u.damage;
                    pixels.update(
                        u32::from(u.width),
                        u32::from(u.height),
                        u.data,
                        Damage {
                            x: u32::from(x),
                            y: u32::from(y),
                            w: u32::from(dw),
                            h: u32::from(dh),
                        },
                    );
                    updates.fetch_add(1, Ordering::Relaxed);
                    true
                });
                stats.lock().ended = true;
                r
            })?
    };
    spawn_stats(stats.clone(), updates, bytes);

    let mapper = Mutex::new(RdpMapper {
        input: input.clone(),
        pixels: pixels.clone(),
    });
    let closer = input.clone();
    let result = pvnc_viewer::run(ViewerOptions {
        title,
        video_width: w,
        video_height: h,
        source: Source::Pixels(pixels),
        events: Box::new(move |ev| match ev {
            ViewerEvent::Input(i) => mapper.lock().handle(i),
            ViewerEvent::Closed => closer.close(),
            ViewerEvent::RequestKeyframe => {}
        }),
        stats,
        keyboard,
    });
    input.close();
    match session.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(anyhow::anyhow!("{e}")).context("Connection lost"),
        Err(_) => anyhow::bail!("session thread crashed"),
    }
    result
}

fn explain_rdp(addr: &str, e: pvnc_rdp::Error) -> anyhow::Error {
    use std::io::ErrorKind;
    let host = host_only(addr);
    match &e {
        pvnc_rdp::Error::Io(io) => match io.kind() {
            ErrorKind::ConnectionRefused => anyhow::anyhow!(
                "{host} does not accept Remote Desktop connections. Turn it on there \
                 (Windows Pro: Settings > System > Remote Desktop; Ubuntu: Settings > System > \
                 Remote Desktop)."
            ),
            ErrorKind::TimedOut | ErrorKind::WouldBlock => anyhow::anyhow!(
                "{host} does not answer. Check the address and that the computer is on."
            ),
            ErrorKind::NotFound => anyhow::anyhow!("{host}: address not found"),
            _ => anyhow::anyhow!("{host}: {io}"),
        },
        pvnc_rdp::Error::CertificateChanged(_) => anyhow::anyhow!(
            "{host}: {e} To accept the new certificate: pvnc direct {addr} --new-certificate"
        ),
        _ => anyhow::anyhow!("{host}: {e}"),
    }
}

/// Turns the window's input events into RDP input.
struct RdpMapper {
    input: pvnc_rdp::Input,
    pixels: Arc<Pixels>,
}

impl RdpMapper {
    fn handle(&mut self, ev: InputEvent) {
        use pvnc_rdp::MouseButton as B;
        match ev {
            InputEvent::MouseMove { x, y } => {
                let (w, h) = self.pixels.size();
                let scale =
                    |v: u16, size: u32| (v as u64 * size.saturating_sub(1) as u64 / 65535) as u16;
                self.input.mouse_move(scale(x, w), scale(y, h));
            }
            InputEvent::MouseButton { button, down } => {
                let b = match button {
                    MouseButton::Left => B::Left,
                    MouseButton::Middle => B::Middle,
                    MouseButton::Right => B::Right,
                    MouseButton::Back => B::X1,
                    MouseButton::Forward => B::X2,
                };
                self.input.button(b, down);
            }
            InputEvent::Scroll { dx, dy } => {
                if dy != 0 {
                    self.input.wheel(true, dy);
                }
                if dx != 0 {
                    self.input.wheel(false, dx);
                }
            }
            InputEvent::Key { hid_usage, down } => self.input.key(hid_usage, down),
            InputEvent::Text(text) => self.input.text(&text),
            InputEvent::ReleaseAll => self.input.release_all(),
        }
    }
}

pub(crate) fn view_vnc(
    addr: &str,
    user: &str,
    password: &str,
    keyboard: KeyboardMode,
) -> Result<()> {
    let conn = pvnc_rfb::connect_with(addr, user, password, CONNECT_TIMEOUT, vnc_options())
        .map_err(|e| explain(addr, e))?;
    let (w, h) = (conn.width() as u32, conn.height() as u32);
    let title = format!("{} ({addr})", conn.name());
    tracing::info!("Connected to {title}, {w}x{h}");

    let pixels = Arc::new(Pixels::new(w, h));
    let stats = Arc::new(Mutex::new(Stats::default()));
    let input = conn.input();
    let bytes = conn.bytes_counter();
    let updates = Arc::new(AtomicU64::new(0));

    let session = {
        let pixels = pixels.clone();
        let stats = stats.clone();
        let updates = updates.clone();
        let bytes = bytes.clone();
        let mut dump = crate::dump::Dumper::from_env();
        std::thread::Builder::new()
            .name("pvnc-vnc".into())
            .spawn(move || {
                let r = conn.run(|u| {
                    if let Some(d) = &mut dump {
                        d.update(u.fb, u.damage, u.rects, bytes.load(Ordering::Relaxed));
                    }
                    if let Some(c) = u.cursor {
                        pixels.set_cursor(CursorImage {
                            width: c.width,
                            height: c.height,
                            hot_x: c.hot_x,
                            hot_y: c.hot_y,
                            rgba: c.rgba,
                        });
                    }
                    let d = u.damage;
                    let damage = Damage {
                        x: d.x as u32,
                        y: d.y as u32,
                        w: d.w as u32,
                        h: d.h as u32,
                    };
                    let (w, h) = (u.fb.width() as u32, u.fb.height() as u32);
                    if u.hold {
                        // A piece of a dragged window: show it with the rest.
                        pixels.hold(w, h, u.fb.data(), damage, pvnc_rfb::drag::HOLD_MAX);
                    } else {
                        pixels.update(w, h, u.fb.data(), damage);
                    }
                    updates.fetch_add(1, Ordering::Relaxed);
                    true
                });
                stats.lock().ended = true;
                r
            })?
    };
    spawn_stats(stats.clone(), updates, bytes);

    let mapper = Mutex::new(Mapper::new(input.clone(), pixels.clone()));
    let closer = input.clone();
    let result = pvnc_viewer::run(ViewerOptions {
        title,
        video_width: w,
        video_height: h,
        source: Source::Pixels(pixels),
        events: Box::new(move |ev| match ev {
            ViewerEvent::Input(i) => mapper.lock().handle(i),
            ViewerEvent::Closed => closer.close(),
            ViewerEvent::RequestKeyframe => {}
        }),
        stats,
        keyboard,
    });
    input.close();
    match session.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e).context("Connection lost"),
        Err(_) => anyhow::bail!("session thread crashed"),
    }
    result
}

/// How the VNC picture travels. Default: Tight with JPEG quality 8 and the pointer
/// drawn locally. For comparisons: `PVNC_VNC_QUALITY=0..9` or `lossless`,
/// `PVNC_VNC_ENCODING=zrle` (the earlier lossless way), `PVNC_VNC_CURSOR=remote`.
pub(crate) fn vnc_options() -> pvnc_rfb::Options {
    vnc_options_from(|k| std::env::var(k).ok())
}

fn vnc_options_from(var: impl Fn(&str) -> Option<String>) -> pvnc_rfb::Options {
    let mut o = pvnc_rfb::Options::default();
    if let Some(q) = var("PVNC_VNC_QUALITY") {
        match q.trim() {
            "lossless" => o.jpeg_quality = None,
            n => match n.parse::<u8>() {
                Ok(n) if n <= 9 => o.jpeg_quality = Some(n),
                _ => tracing::warn!("PVNC_VNC_QUALITY={q}: expected 0..9 or lossless"),
            },
        }
    }
    if var("PVNC_VNC_ENCODING").is_some_and(|e| e.trim().eq_ignore_ascii_case("zrle")) {
        o.tight = false;
    }
    if var("PVNC_VNC_CURSOR").is_some_and(|c| c.trim().eq_ignore_ascii_case("remote")) {
        o.local_cursor = false;
    }
    o
}

/// Turn connection errors into something a person can act on.
fn explain(addr: &str, e: pvnc_rfb::Error) -> anyhow::Error {
    use std::io::ErrorKind;
    match &e {
        pvnc_rfb::Error::Io(io) => match io.kind() {
            ErrorKind::ConnectionRefused => anyhow::anyhow!(
                "{addr} does not accept screen sharing connections. Is screen sharing turned \
                 on there? (Mac: System Settings > General > Sharing > Screen Sharing)"
            ),
            ErrorKind::TimedOut | ErrorKind::WouldBlock => anyhow::anyhow!(
                "{addr} does not answer. Check the address and that the computer is on."
            ),
            ErrorKind::NotFound => anyhow::anyhow!("{addr}: address not found"),
            _ => anyhow::anyhow!("{addr}: {io}"),
        },
        _ => anyhow::anyhow!("{addr}: {e}"),
    }
}

/// Pictures per second and data rate for the title bar.
fn spawn_stats(stats: Arc<Mutex<Stats>>, updates: Arc<AtomicU64>, bytes: Arc<AtomicU64>) {
    std::thread::spawn(move || {
        let (mut last_u, mut last_b) = (0, 0);
        let mut t = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let (u, b) = (
                updates.load(Ordering::Relaxed),
                bytes.load(Ordering::Relaxed),
            );
            let secs = t.elapsed().as_secs_f64();
            t = Instant::now();
            let mut s = stats.lock();
            if s.ended {
                return;
            }
            s.fps = ((u - last_u) as f64 / secs).round() as u32;
            s.mbit = (b - last_b) as f64 * 8.0 / secs / 1e6;
            (last_u, last_b) = (u, b);
        }
    });
}

/// Turns the window's input events into VNC pointer and key events.
struct Mapper {
    out: Sink,
    pixels: Arc<Pixels>,
    buttons: u8,
    pos: (u16, u16),
    /// Scroll not yet sent, in 1/120 of a wheel step.
    scroll: (i32, i32),
    /// Modifier keys currently held, as keysyms.
    held: Vec<u32>,
}

const LEFT: u8 = 1;
const MIDDLE: u8 = 2;
const RIGHT: u8 = 4;
const WHEEL_UP: u8 = 8;
const WHEEL_DOWN: u8 = 16;
const WHEEL_LEFT: u8 = 32;
const WHEEL_RIGHT: u8 = 64;

/// Where events go: the connection, or a list in tests.
trait Out: Send {
    fn key(&mut self, keysym: u32, down: bool);
    fn pointer(&mut self, buttons: u8, x: u16, y: u16);
}

type Sink = Box<dyn Out>;

impl Out for Input {
    fn key(&mut self, keysym: u32, down: bool) {
        // A failed send ends the session; the reading side reports it.
        let _ = Input::key(self, keysym, down);
    }
    fn pointer(&mut self, buttons: u8, x: u16, y: u16) {
        let _ = Input::pointer(self, buttons, x, y);
    }
}

impl Mapper {
    fn new(input: Input, pixels: Arc<Pixels>) -> Self {
        Self::with_sink(Box::new(input), pixels)
    }

    fn with_sink(out: Sink, pixels: Arc<Pixels>) -> Self {
        Self {
            out,
            pixels,
            buttons: 0,
            pos: (0, 0),
            scroll: (0, 0),
            held: Vec::new(),
        }
    }

    fn handle(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::MouseMove { x, y } => {
                let (w, h) = self.pixels.size();
                let scale =
                    |v: u16, size: u32| (v as u64 * size.saturating_sub(1) as u64 / 65535) as u16;
                self.pos = (scale(x, w), scale(y, h));
                self.pointer();
            }
            InputEvent::MouseButton { button, down } => {
                let bit = match button {
                    MouseButton::Left => LEFT,
                    MouseButton::Middle => MIDDLE,
                    MouseButton::Right => RIGHT,
                    // VNC has no back/forward buttons.
                    MouseButton::Back | MouseButton::Forward => return,
                };
                if down {
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
                self.pointer();
            }
            InputEvent::Scroll { dx, dy } => {
                self.scroll.0 += dx as i32;
                self.scroll.1 += dy as i32;
                while self.scroll.1 >= 120 {
                    self.scroll.1 -= 120;
                    self.click(WHEEL_UP);
                }
                while self.scroll.1 <= -120 {
                    self.scroll.1 += 120;
                    self.click(WHEEL_DOWN);
                }
                while self.scroll.0 >= 120 {
                    self.scroll.0 -= 120;
                    self.click(WHEEL_RIGHT);
                }
                while self.scroll.0 <= -120 {
                    self.scroll.0 += 120;
                    self.click(WHEEL_LEFT);
                }
            }
            InputEvent::Key { hid_usage, down } => {
                let Some(ks) = keysym::from_hid(hid_usage) else {
                    return;
                };
                if keysym::is_modifier(ks) {
                    self.held.retain(|&k| k != ks);
                    if down {
                        self.held.push(ks);
                    }
                }
                self.out.key(ks, down);
            }
            InputEvent::Text(text) => {
                // The character already includes Shift/AltGr: send it without them, so
                // e.g. AltGr+Q (Ctrl+Alt on Windows) arrives as "@", not Ctrl+Option+@.
                for &m in &self.held {
                    self.out.key(m, false);
                }
                for c in text.chars() {
                    let ks = keysym::from_char(c);
                    self.out.key(ks, true);
                    self.out.key(ks, false);
                }
                for &m in &self.held {
                    self.out.key(m, true);
                }
            }
            InputEvent::ReleaseAll => {
                for m in std::mem::take(&mut self.held) {
                    self.out.key(m, false);
                }
                if self.buttons != 0 {
                    self.buttons = 0;
                    self.pointer();
                }
            }
        }
    }

    fn pointer(&mut self) {
        self.out.pointer(self.buttons, self.pos.0, self.pos.1);
    }

    fn click(&mut self, wheel: u8) {
        self.out
            .pointer(self.buttons | wheel, self.pos.0, self.pos.1);
        self.pointer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_remote_desktop_port_does_not_slow_down_vnc() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((5900, Ok(()))).unwrap();
        // Remote Desktop never answers (Windows still retrying a closed port).
        let start = Instant::now();
        let (rdp, vnc) = probe_results(&rx, Duration::from_millis(50), Duration::from_secs(5));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert!(vnc.is_ok());
        assert_eq!(rdp.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        drop(tx);
    }

    #[test]
    fn remote_desktop_still_wins_when_it_answers_in_time() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((5900, Ok(()))).unwrap();
        tx.send((3389, Ok(()))).unwrap();
        let (rdp, vnc) = probe_results(&rx, Duration::from_millis(50), Duration::from_secs(5));
        assert!(rdp.is_ok() && vnc.is_ok());
        // A refused VNC port waits for Remote Desktop's answer in full.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((5900, Err(std::io::ErrorKind::ConnectionRefused.into())))
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            tx.send((3389, Ok(()))).unwrap();
        });
        let (rdp, vnc) = probe_results(&rx, Duration::from_millis(50), Duration::from_secs(5));
        assert!(rdp.is_ok() && vnc.is_err());
    }

    #[derive(Debug, PartialEq)]
    enum Sent {
        Key(u32, bool),
        Ptr(u8, u16, u16),
    }

    struct Rec(Arc<Mutex<Vec<Sent>>>);

    impl Out for Rec {
        fn key(&mut self, keysym: u32, down: bool) {
            self.0.lock().push(Sent::Key(keysym, down));
        }
        fn pointer(&mut self, buttons: u8, x: u16, y: u16) {
            self.0.lock().push(Sent::Ptr(buttons, x, y));
        }
    }

    fn mapper() -> (Mapper, Arc<Mutex<Vec<Sent>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let m = Mapper::with_sink(
            Box::new(Rec(log.clone())),
            Arc::new(Pixels::new(1920, 1080)),
        );
        (m, log)
    }

    #[test]
    fn vnc_options_from_the_environment() {
        let none = vnc_options_from(|_| None);
        assert_eq!(none, pvnc_rfb::Options::default());
        let o = vnc_options_from(|k| match k {
            "PVNC_VNC_QUALITY" => Some("lossless".into()),
            "PVNC_VNC_ENCODING" => Some("ZRLE".into()),
            "PVNC_VNC_CURSOR" => Some("remote".into()),
            _ => None,
        });
        assert_eq!(
            o,
            pvnc_rfb::Options {
                tight: false,
                jpeg_quality: None,
                local_cursor: false
            }
        );
        let o = vnc_options_from(|k| (k == "PVNC_VNC_QUALITY").then(|| "5".into()));
        assert_eq!(o.jpeg_quality, Some(5));
        let o = vnc_options_from(|k| (k == "PVNC_VNC_QUALITY").then(|| "42".into()));
        assert_eq!(o.jpeg_quality, Some(8), "nonsense keeps the default");
    }

    #[test]
    fn pointer_is_scaled_to_screen_pixels() {
        let (mut m, log) = mapper();
        m.handle(InputEvent::MouseMove { x: 65535, y: 0 });
        m.handle(InputEvent::MouseButton {
            button: MouseButton::Right,
            down: true,
        });
        assert_eq!(
            *log.lock(),
            vec![Sent::Ptr(0, 1919, 0), Sent::Ptr(RIGHT, 1919, 0)]
        );
    }

    #[test]
    fn wheel_steps_are_clicks() {
        let (mut m, log) = mapper();
        m.handle(InputEvent::Scroll { dx: 0, dy: 60 });
        assert!(log.lock().is_empty(), "half a step waits");
        m.handle(InputEvent::Scroll { dx: 0, dy: 60 });
        m.handle(InputEvent::Scroll { dx: 0, dy: -120 });
        assert_eq!(
            *log.lock(),
            vec![
                Sent::Ptr(WHEEL_UP, 0, 0),
                Sent::Ptr(0, 0, 0),
                Sent::Ptr(WHEEL_DOWN, 0, 0),
                Sent::Ptr(0, 0, 0)
            ]
        );
    }

    #[test]
    fn text_is_sent_without_the_modifiers_that_produced_it() {
        let (mut m, log) = mapper();
        // AltGr on Windows = Ctrl + Alt, then the "@" it produced.
        m.handle(InputEvent::Key {
            hid_usage: 0xe0,
            down: true,
        });
        m.handle(InputEvent::Key {
            hid_usage: 0xe6,
            down: true,
        });
        m.handle(InputEvent::Text("@".into()));
        assert_eq!(
            log.lock()[2..],
            [
                Sent::Key(keysym::CONTROL_L, false),
                Sent::Key(keysym::ALT_R, false),
                Sent::Key(0x40, true),
                Sent::Key(0x40, false),
                Sent::Key(keysym::CONTROL_L, true),
                Sent::Key(keysym::ALT_R, true),
            ]
        );
        log.lock().clear();
        m.handle(InputEvent::ReleaseAll);
        assert_eq!(
            *log.lock(),
            vec![
                Sent::Key(keysym::CONTROL_L, false),
                Sent::Key(keysym::ALT_R, false)
            ]
        );
    }

    #[test]
    fn shortcuts_go_as_keys() {
        let (mut m, log) = mapper();
        // Windows key + C: Command+C on the Mac.
        m.handle(InputEvent::Key {
            hid_usage: 0xe3,
            down: true,
        });
        m.handle(InputEvent::Key {
            hid_usage: 0x06,
            down: true,
        });
        assert_eq!(
            *log.lock(),
            vec![Sent::Key(keysym::SUPER_L, true), Sent::Key(0x63, true)]
        );
    }
}
