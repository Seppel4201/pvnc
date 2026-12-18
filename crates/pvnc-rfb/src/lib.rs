//! VNC (RFB, RFC 6143) client for the screen sharing that an operating system already
//! has built in, so nothing of ours has to run on the target.
//!
//! The login uses the target's own account: Apple's security type 30 sends name and
//! password encrypted (see [`auth`]). The client asks for a 32-bit BGRX pixel format and
//! decodes Tight (with JPEG), ZRLE, CopyRect and Raw into a [`Framebuffer`]. The mouse
//! pointer comes as a separate picture ([`Cursor`]), so the viewer can draw it locally
//! without waiting for the network.

pub mod auth;
pub mod drag;
pub mod keysym;
mod tight;
mod zrle;

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::{Decompress, FlushDecompress};
use num_bigint::BigUint;

/// Port of a VNC server when none is given.
pub const DEFAULT_PORT: u16 = 5900;

const SEC_NONE: u8 = 1;
/// Classic VNC password (DES challenge, at most 8 characters). Only used when no user
/// name is given: an account password must never go out this weakly protected.
const SEC_VNC: u8 = 2;
const SEC_APPLE: u8 = 30;

const ENC_RAW: i32 = 0;
const ENC_COPYRECT: i32 = 1;
const ENC_TIGHT: i32 = 7;
const ENC_ZRLE: i32 = 16;
const ENC_DESKTOP_SIZE: i32 = -223;
/// The pointer's picture and hotspot, so the client draws it itself.
const ENC_CURSOR: i32 = -239;
/// -32 + level 0..=9: JPEG quality for Tight.
const ENC_QUALITY_0: i32 = -32;
/// -256 + level 0..=9: zlib effort for Tight. Low = less work on the target.
const ENC_COMPRESS_0: i32 = -256;
/// Largest pointer picture accepted, per side.
const MAX_CURSOR: u16 = 512;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("picture data ends early")]
    Truncated,
    #[error("colour index outside the palette")]
    BadPalette,
    #[error("unknown ZRLE tile type {0}")]
    BadSubencoding(u8),
    #[error("unknown picture encoding {0}")]
    BadEncoding(i32),
    #[error("picture area outside the screen")]
    OutOfBounds,
    #[error("unknown message {0} from the server")]
    BadMessage(u8),
    #[error("picture data cannot be unpacked")]
    Inflate,
    #[error("unknown Tight compression {0}")]
    BadTight(u8),
    #[error("JPEG picture cannot be decoded")]
    Jpeg,
    #[error("mouse pointer picture too large")]
    BadCursor,
}

/// How the picture should travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Ask for Tight first. Off: ZRLE only (lossless, more data, as before).
    pub tight: bool,
    /// JPEG quality 0..=9 for photo-like areas with Tight; `None`: lossless only.
    pub jpeg_quality: Option<u8>,
    /// Get the pointer as its own picture ([`Update::cursor`]) instead of drawn into
    /// the screen. The viewer must then show it.
    pub local_cursor: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            tight: true,
            jpeg_quality: Some(8),
            local_cursor: true,
        }
    }
}

impl Options {
    fn encodings(&self) -> Vec<i32> {
        let mut e = Vec::new();
        if self.tight {
            e.push(ENC_TIGHT);
        }
        e.extend([ENC_ZRLE, ENC_COPYRECT, ENC_RAW, ENC_DESKTOP_SIZE]);
        if self.local_cursor {
            e.push(ENC_CURSOR);
        }
        if self.tight {
            if let Some(q) = self.jpeg_quality {
                e.push(ENC_QUALITY_0 + q.min(9) as i32);
            }
            e.push(ENC_COMPRESS_0 + 2);
        }
        e
    }
}

/// The remote mouse pointer: RGBA pixels, row by row, and the hotspot (the pixel that
/// points). An empty picture means the pointer is hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("The target is not a VNC server (answer: {0:?})")]
    NotRfb(String),
    #[error("Login refused: wrong user name or password ({0})")]
    Rejected(String),
    #[error(
        "The target offers no login with user name and password (offered: {0:?}). \
         On a Mac: System Settings > General > Sharing > turn on Screen Sharing. For a VNC \
         server with only a VNC password (e.g. KDE, x11vnc), leave the user name empty."
    )]
    NoSupportedSecurity(Vec<u8>),
    #[error("The target refuses the connection: {0}")]
    Refused(String),
    #[error(transparent)]
    Credentials(#[from] auth::CredentialError),
    #[error("Protocol error: {0}")]
    Protocol(#[from] ProtocolError),
}

/// A rectangle in framebuffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// The smallest rectangle containing both.
    pub fn union(self, o: Rect) -> Rect {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }
}

/// The remote screen, 4 bytes per pixel: blue, green, red, 255.
pub struct Framebuffer {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Self {
        let (width, height) = (width as usize, height as usize);
        Self {
            width,
            height,
            data: [0, 0, 0, 255].repeat(width * height),
        }
    }

    pub fn width(&self) -> u16 {
        self.width as u16
    }

    pub fn height(&self) -> u16 {
        self.height as u16
    }

    /// All pixels, row by row, `width * 4` bytes per row.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let i = (y * self.width + x) * 4;
        self.data[i..i + 4].try_into().unwrap()
    }

    fn put(&mut self, x: usize, y: usize, p: [u8; 4]) {
        let i = (y * self.width + x) * 4;
        self.data[i..i + 4].copy_from_slice(&p);
    }

    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, p: [u8; 4]) {
        for row in y..y + h {
            let start = (row * self.width + x) * 4;
            for px in self.data[start..start + w * 4].as_chunks_mut::<4>().0 {
                *px = p;
            }
        }
    }

    fn contains(&self, r: Rect) -> bool {
        r.x as usize + r.w as usize <= self.width && r.y as usize + r.h as usize <= self.height
    }

    fn copy_rect(&mut self, src_x: usize, src_y: usize, r: Rect) {
        let (w, h) = (r.w as usize, r.h as usize);
        let mut tmp = Vec::with_capacity(w * h * 4);
        for row in src_y..src_y + h {
            let s = (row * self.width + src_x) * 4;
            tmp.extend_from_slice(&self.data[s..s + w * 4]);
        }
        for (i, row) in (r.y as usize..r.y as usize + h).enumerate() {
            let d = (row * self.width + r.x as usize) * 4;
            self.data[d..d + w * 4].copy_from_slice(&tmp[i * w * 4..(i + 1) * w * 4]);
        }
    }

    /// Copy `h` rows of `w` finished pixels (4 bytes each).
    fn put_rows(&mut self, x: usize, y: usize, w: usize, h: usize, src: &[u8]) {
        for row in 0..h {
            let d = ((y + row) * self.width + x) * 4;
            self.data[d..d + w * 4].copy_from_slice(&src[row * w * 4..(row + 1) * w * 4]);
        }
    }

    fn resize(&mut self, width: u16, height: u16) {
        *self = Framebuffer::new(width, height);
    }
}

/// Sends keyboard and mouse input to the server. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct Input {
    stream: Arc<Mutex<TcpStream>>,
    closed: Arc<AtomicBool>,
    drag: Arc<Mutex<drag::Tracker>>,
}

impl Input {
    pub fn key(&self, keysym: u32, down: bool) -> io::Result<()> {
        let mut m = [4, down as u8, 0, 0, 0, 0, 0, 0];
        m[4..].copy_from_slice(&keysym.to_be_bytes());
        self.send(&m)
    }

    /// Pointer position in framebuffer pixels; `buttons` bit 0 = left, 1 = middle,
    /// 2 = right, 3/4 = wheel up/down, 5/6 = wheel left/right.
    pub fn pointer(&self, buttons: u8, x: u16, y: u16) -> io::Result<()> {
        let mut m = [5, buttons, 0, 0, 0, 0];
        m[2..4].copy_from_slice(&x.to_be_bytes());
        m[4..6].copy_from_slice(&y.to_be_bytes());
        self.send(&m)?;
        // Wheel "buttons" (bits 3 and up) are clicks, not a drag.
        let refresh = self
            .drag
            .lock()
            .unwrap()
            .buttons(std::time::Instant::now(), buttons & 0b111 != 0);
        match refresh {
            Some(r) => self.request(false, r),
            None => Ok(()),
        }
    }

    fn request(&self, incremental: bool, r: Rect) -> io::Result<()> {
        let mut m = [3, incremental as u8, 0, 0, 0, 0, 0, 0, 0, 0];
        m[2..4].copy_from_slice(&r.x.to_be_bytes());
        m[4..6].copy_from_slice(&r.y.to_be_bytes());
        m[6..8].copy_from_slice(&r.w.to_be_bytes());
        m[8..10].copy_from_slice(&r.h.to_be_bytes());
        self.send(&m)
    }

    fn request_all(&self, incremental: bool, w: u16, h: u16) -> io::Result<()> {
        self.request(incremental, Rect { x: 0, y: 0, w, h })
    }

    fn send(&self, m: &[u8]) -> io::Result<()> {
        self.stream.lock().unwrap().write_all(m)
    }

    /// End the session: the reading side returns without an error.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.stream.lock().unwrap().shutdown(Shutdown::Both);
    }
}

/// What changed with one framebuffer update.
pub struct Update<'a> {
    pub fb: &'a Framebuffer,
    pub damage: Rect,
    /// The screen size changed; `fb` has the new size and is completely new.
    pub resized: bool,
    /// The pointer got a new picture.
    pub cursor: Option<Cursor>,
    /// Every rectangle of this update with its encoding, in the order received.
    pub rects: &'a [(Rect, i32)],
    /// Probably only a piece of a moved window (see [`drag`]): best shown together with
    /// the next update, at the latest [`drag::HOLD_MAX`] after it arrived.
    pub hold: bool,
}

/// Counts the bytes read, for the bandwidth display.
struct Counting<R> {
    inner: R,
    count: Arc<std::sync::atomic::AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// A logged-in session.
pub struct Connection {
    reader: Counting<BufReader<TcpStream>>,
    input: Input,
    name: String,
    fb: Framebuffer,
    inflate: Decompress,
    zbuf: Vec<u8>,
    tight: tight::Tight,
    /// Encodings the server has used so far, for the log.
    seen: Vec<i32>,
    /// The rectangles of the current update.
    rects: Vec<(Rect, i32)>,
}

/// Connect to `addr` ("host" or "host:port") and log in with the target's account.
pub fn connect(
    addr: &str,
    username: &str,
    password: &str,
    timeout: Duration,
) -> Result<Connection, Error> {
    connect_with(addr, username, password, timeout, Options::default())
}

/// [`connect`] with a choice of how the picture travels.
pub fn connect_with(
    addr: &str,
    username: &str,
    password: &str,
    timeout: Duration,
    options: Options,
) -> Result<Connection, Error> {
    let stream = open(addr, timeout)?;
    handshake(stream, username, password, timeout, options)
}

fn open(addr: &str, timeout: Duration) -> Result<TcpStream, Error> {
    let targets: Vec<std::net::SocketAddr> = target(addr).to_socket_addrs()?.collect();
    let mut last = None;
    for sa in targets {
        match TcpStream::connect_timeout(&sa, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "address not found"))
        .into())
}

/// "192.168.1.5", "mac.local:5901", "[fe80::1]:5900", "fe80::1" -> "host:port".
fn target(addr: &str) -> String {
    let addr = addr.trim();
    if addr.parse::<std::net::SocketAddr>().is_ok() {
        return addr.to_string();
    }
    if let Ok(ip) = addr.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return std::net::SocketAddr::new(ip, DEFAULT_PORT).to_string();
    }
    match addr.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => addr.to_string(),
        _ => format!("{addr}:{DEFAULT_PORT}"),
    }
}

fn handshake(
    stream: TcpStream,
    username: &str,
    password: &str,
    timeout: Duration,
    options: Options,
) -> Result<Connection, Error> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    let writer = stream.try_clone()?;
    // Large updates arrive in big pieces: fewer, larger reads.
    let mut r = BufReader::with_capacity(256 * 1024, stream);
    let mut w = writer.try_clone()?;

    let mut version = [0u8; 12];
    r.read_exact(&mut version)?;
    let minor = parse_version(&version)
        .ok_or_else(|| Error::NotRfb(String::from_utf8_lossy(&version).into_owned()))?;
    if minor < 7 {
        // 3.3 lets the server pick the login; it never picks Apple's.
        return Err(Error::NoSupportedSecurity(vec![]));
    }
    w.write_all(b"RFB 003.008\n")?;

    let n = read_u8(&mut r)?;
    if n == 0 {
        return Err(Error::Refused(read_string(&mut r)?));
    }
    let mut offered = vec![0u8; n as usize];
    r.read_exact(&mut offered)?;
    let vnc_password_only = username.is_empty();
    let chosen = if offered.contains(&SEC_APPLE) && !vnc_password_only {
        SEC_APPLE
    } else if offered.contains(&SEC_VNC) && vnc_password_only && !password.is_empty() {
        SEC_VNC
    } else if offered.contains(&SEC_NONE) {
        SEC_NONE
    } else {
        return Err(Error::NoSupportedSecurity(offered));
    };
    tracing::debug!(?offered, chosen, "VNC security types");
    w.write_all(&[chosen])?;

    if chosen == SEC_APPLE {
        let generator = read_u16(&mut r)?;
        let key_len = read_u16(&mut r)? as usize;
        if !(16..=1024).contains(&key_len) {
            return Err(ProtocolError::Truncated.into());
        }
        let mut prime = vec![0u8; key_len];
        r.read_exact(&mut prime)?;
        let mut public = vec![0u8; key_len];
        r.read_exact(&mut public)?;
        let params = auth::DhParams {
            generator: BigUint::from(generator),
            prime: BigUint::from_bytes_be(&prime),
            server_public: BigUint::from_bytes_be(&public),
            key_len,
        };
        let answer = auth::respond(&params, username, password, &mut rand::thread_rng())?;
        w.write_all(&answer)?;
    } else if chosen == SEC_VNC {
        let mut challenge = [0u8; 16];
        r.read_exact(&mut challenge)?;
        w.write_all(&auth::vnc_response(&challenge, password))?;
    }

    if read_u32(&mut r)? != 0 {
        let reason = read_string(&mut r).unwrap_or_default();
        return Err(Error::Rejected(reason));
    }

    // Shared: other viewers (and the person at the Mac) stay connected.
    w.write_all(&[1])?;
    let width = read_u16(&mut r)?;
    let height = read_u16(&mut r)?;
    let mut server_format = [0u8; 16];
    r.read_exact(&mut server_format)?;
    let name = read_string(&mut r)?;
    tracing::info!(name, width, height, "VNC connected");

    // 32 bit, depth 24, little endian, true colour, red at bit 16: B, G, R, X in memory.
    w.write_all(&[
        0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0,
    ])?;
    let encodings = options.encodings();
    tracing::debug!(?encodings, "VNC encodings asked for");
    let mut m = vec![2, 0];
    m.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for e in encodings {
        m.extend_from_slice(&e.to_be_bytes());
    }
    w.write_all(&m)?;

    // From now on the screen may stay still for a long time.
    r.get_ref().set_read_timeout(None)?;
    let input = Input {
        stream: Arc::new(Mutex::new(writer)),
        closed: Arc::new(AtomicBool::new(false)),
        drag: Arc::new(Mutex::new(drag::Tracker::new(drag::DragFix::from_env()))),
    };
    input.request_all(false, width, height)?;
    Ok(Connection {
        reader: Counting {
            inner: r,
            count: Arc::default(),
        },
        input,
        name,
        fb: Framebuffer::new(width, height),
        inflate: Decompress::new(true),
        zbuf: Vec::new(),
        tight: tight::Tight::new(),
        seen: Vec::new(),
        rects: Vec::new(),
    })
}

/// "RFB 003.008\n" -> 8. Apple answers 3.889.
fn parse_version(v: &[u8; 12]) -> Option<u32> {
    let s = std::str::from_utf8(v).ok()?;
    let rest = s.strip_prefix("RFB ")?.strip_suffix('\n')?;
    let (major, minor) = rest.split_once('.')?;
    (major.parse::<u32>().ok()? == 3).then_some(())?;
    minor.parse().ok()
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn width(&self) -> u16 {
        self.fb.width()
    }

    pub fn height(&self) -> u16 {
        self.fb.height()
    }

    pub fn input(&self) -> Input {
        self.input.clone()
    }

    /// Total bytes received so far.
    pub fn bytes_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.reader.count.clone()
    }

    /// Receive screen updates until the server or [`Input::close`] ends the session, or
    /// `on_update` returns false.
    pub fn run(mut self, mut on_update: impl FnMut(Update) -> bool) -> Result<(), Error> {
        let closed = self.input.closed.clone();
        match self.run_inner(&mut on_update) {
            Err(Error::Io(_)) if closed.load(Ordering::Acquire) => Ok(()),
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
            other => other,
        }
    }

    fn run_inner(&mut self, on_update: &mut impl FnMut(Update) -> bool) -> Result<(), Error> {
        loop {
            match read_u8(&mut self.reader)? {
                0 => {
                    let (damage, resized, cursor) = self.framebuffer_update()?;
                    let decision = self
                        .input
                        .drag
                        .lock()
                        .unwrap()
                        .update(std::time::Instant::now(), damage);
                    if decision != drag::Decision::default() {
                        tracing::debug!(?decision, ?damage, "drag fix");
                    }
                    if let Some(r) = decision.refresh {
                        self.input.request(false, r)?;
                    }
                    let go_on = on_update(Update {
                        hold: decision.hold && !resized,
                        fb: &self.fb,
                        damage,
                        resized,
                        cursor,
                        rects: &self.rects,
                    });
                    if !go_on {
                        self.input.close();
                        return Ok(());
                    }
                }
                1 => {
                    // Colour map: not used with true colour.
                    let mut h = [0u8; 5];
                    self.reader.read_exact(&mut h)?;
                    let n = u16::from_be_bytes([h[3], h[4]]) as usize;
                    skip(&mut self.reader, n * 6)?;
                }
                2 => {} // Bell
                3 => {
                    // Clipboard text from the server (not used yet).
                    skip(&mut self.reader, 3)?;
                    let n = read_u32(&mut self.reader)? as usize;
                    skip(&mut self.reader, n)?;
                }
                t => return Err(ProtocolError::BadMessage(t).into()),
            }
        }
    }

    fn framebuffer_update(&mut self) -> Result<(Rect, bool, Option<Cursor>), Error> {
        skip(&mut self.reader, 1)?;
        let n = read_u16(&mut self.reader)?;
        // Ask for the next update right away, so the server can prepare it while this
        // one is decoded and shown.
        self.input
            .request_all(true, self.fb.width(), self.fb.height())?;
        let mut damage = Rect::default();
        let mut resized = false;
        let mut cursor = None;
        self.rects.clear();
        for _ in 0..n {
            let r = Rect {
                x: read_u16(&mut self.reader)?,
                y: read_u16(&mut self.reader)?,
                w: read_u16(&mut self.reader)?,
                h: read_u16(&mut self.reader)?,
            };
            let enc = read_u32(&mut self.reader)? as i32;
            self.rects.push((r, enc));
            if !self.seen.contains(&enc) {
                self.seen.push(enc);
                tracing::info!(encoding = enc, "VNC server uses encoding");
            }
            if enc == ENC_CURSOR {
                cursor = Some(self.cursor(r)?);
                continue;
            }
            if enc == ENC_DESKTOP_SIZE {
                self.fb.resize(r.w, r.h);
                resized = true;
                damage = Rect {
                    x: 0,
                    y: 0,
                    w: r.w,
                    h: r.h,
                };
                self.input.request_all(false, r.w, r.h)?;
                continue;
            }
            if !self.fb.contains(r) {
                return Err(ProtocolError::OutOfBounds.into());
            }
            self.rect(r, enc)?;
            damage = damage.union(r);
        }
        Ok((damage, resized, cursor))
    }

    /// Pointer picture in the client's pixel format, then a bit mask (1 = visible,
    /// rows padded to whole bytes). The rectangle's position is the hotspot.
    fn cursor(&mut self, r: Rect) -> Result<Cursor, Error> {
        if r.w > MAX_CURSOR || r.h > MAX_CURSOR {
            return Err(ProtocolError::BadCursor.into());
        }
        let (w, h) = (r.w as usize, r.h as usize);
        let mut pixels = vec![0u8; w * h * 4];
        self.reader.read_exact(&mut pixels)?;
        let stride = w.div_ceil(8);
        let mut mask = vec![0u8; stride * h];
        self.reader.read_exact(&mut mask)?;
        let mut rgba = Vec::with_capacity(w * h * 4);
        for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let (col, row) = (i % w, i / w);
            let visible = mask[row * stride + col / 8] >> (7 - col % 8) & 1 == 1;
            rgba.extend_from_slice(&[p[2], p[1], p[0], if visible { 255 } else { 0 }]);
        }
        Ok(Cursor {
            width: r.w,
            height: r.h,
            hot_x: r.x,
            hot_y: r.y,
            rgba,
        })
    }

    fn rect(&mut self, r: Rect, enc: i32) -> Result<(), Error> {
        let (x, y, w, h) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
        match enc {
            ENC_RAW => {
                let mut row = vec![0u8; w * 4];
                for line in y..y + h {
                    self.reader.read_exact(&mut row)?;
                    for (i, px) in row.as_chunks::<4>().0.iter().enumerate() {
                        self.fb.put(x + i, line, [px[0], px[1], px[2], 255]);
                    }
                }
            }
            ENC_COPYRECT => {
                let sx = read_u16(&mut self.reader)?;
                let sy = read_u16(&mut self.reader)?;
                let src = Rect { x: sx, y: sy, ..r };
                if !self.fb.contains(src) {
                    return Err(ProtocolError::OutOfBounds.into());
                }
                self.fb.copy_rect(sx as usize, sy as usize, r);
            }
            ENC_ZRLE => {
                let len = read_u32(&mut self.reader)? as usize;
                let mut compressed = vec![0u8; len];
                self.reader.read_exact(&mut compressed)?;
                self.zbuf.clear();
                inflate_into(&mut self.inflate, &compressed, &mut self.zbuf)?;
                zrle::decode(&self.zbuf, &mut self.fb, x, y, w, h)?;
            }
            ENC_TIGHT => self
                .tight
                .rect(&mut self.reader, &mut self.fb, x, y, w, h)?,
            other => return Err(ProtocolError::BadEncoding(other).into()),
        }
        Ok(())
    }
}

/// Unpack `input` from a zlib stream that continues across rectangles, appending to
/// `out`.
fn inflate_into(
    z: &mut Decompress,
    mut input: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), ProtocolError> {
    loop {
        if out.capacity() - out.len() < 64 * 1024 {
            out.reserve(256 * 1024);
        }
        let (in0, out0) = (z.total_in(), out.len());
        z.decompress_vec(input, out, FlushDecompress::Sync)
            .map_err(|_| ProtocolError::Inflate)?;
        let used = (z.total_in() - in0) as usize;
        input = &input[used..];
        let full = out.len() == out.capacity();
        if input.is_empty() && !full {
            return Ok(());
        }
        if used == 0 && out.len() == out0 {
            return Err(ProtocolError::Inflate);
        }
    }
}

fn read_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16(r: &mut impl Read) -> io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_string(r: &mut impl Read) -> io::Result<String> {
    let n = read_u32(r)? as usize;
    if n > 1 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "text too long"));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn skip(r: &mut impl Read, n: usize) -> io::Result<()> {
    io::copy(&mut r.take(n as u64), &mut io::sink()).and_then(|got| {
        if got as usize == n {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    })
}

#[cfg(test)]
mod tests;
