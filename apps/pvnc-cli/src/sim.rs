//! `pvnc sim`: a practice target for the direct connection. A small VNC server on this
//! computer plays a Mac with screen sharing: a window to drag, text to scroll, a
//! corner with moving video. How often it makes a new picture and how the network
//! behaves (round trip, jitter, bandwidth) can be set, so viewer settings can be
//! compared under the same conditions, by eye or with `--measure`.
//!
//! The viewer side is the real one: the same VNC client and window as `pvnc direct`.

use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use flate2::{Compress, Compression, FlushCompress};
use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use rand::Rng;

#[derive(Debug, Clone, clap::Args)]
pub struct SimArgs {
    /// Pictures per second the simulated target makes (Mac screen sharing: about 25-40)
    #[arg(long, default_value_t = 30.0)]
    pub fps: f64,
    /// How uneven that is: 0 = like clockwork, 0.5 = each interval 50 % longer or shorter
    #[arg(long, default_value_t = 0.3)]
    pub jitter: f64,
    /// Network round trip in milliseconds (wired: 1, Wi-Fi: 3-10, internet: 20+)
    #[arg(long, default_value_t = 4.0)]
    pub ping: f64,
    /// Random extra delay per message in milliseconds (Wi-Fi: 2-10)
    #[arg(long, default_value_t = 2.0)]
    pub net_jitter: f64,
    /// Bandwidth in Mbit/s, 0 = unlimited (Wi-Fi in practice: 50-300)
    #[arg(long, default_value_t = 0.0)]
    pub mbit: f64,
    /// Screen size of the simulated target
    #[arg(long, default_value = "1920x1080", value_parser = parse_size)]
    pub size: (u16, u16),
    /// The window moves and the text scrolls by themselves
    #[arg(long)]
    pub auto: bool,
    /// No window: measure for this many seconds how evenly pictures arrive
    #[arg(long)]
    pub measure: Option<u64>,
    /// Only run the simulated target, at this address (e.g. 0.0.0.0:5999), and connect
    /// from another computer with `pvnc direct <address>:5999` (any user and password)
    #[arg(long)]
    pub listen: Option<String>,
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WIDTHxHEIGHT")?;
    let w: u16 = w.trim().parse().map_err(|_| "bad width")?;
    let h: u16 = h.trim().parse().map_err(|_| "bad height")?;
    if !(320..=7680).contains(&w) || !(240..=4320).contains(&h) {
        return Err("size between 320x240 and 7680x4320".into());
    }
    Ok((w, h))
}

#[derive(Debug, Clone, Copy)]
struct Config {
    fps: f64,
    jitter: f64,
    one_way: Duration,
    net_jitter: Duration,
    mbit: f64,
    size: (u16, u16),
    auto: bool,
}

impl From<&SimArgs> for Config {
    fn from(a: &SimArgs) -> Self {
        let ms = |v: f64| Duration::from_secs_f64(v.max(0.0) / 1000.0);
        Config {
            fps: a.fps.clamp(1.0, 240.0),
            jitter: a.jitter.clamp(0.0, 0.95),
            one_way: ms(a.ping / 2.0),
            net_jitter: ms(a.net_jitter),
            mbit: a.mbit.max(0.0),
            size: a.size,
            auto: a.auto || a.measure.is_some(),
        }
    }
}

pub fn run(args: SimArgs, keyboard: pvnc_viewer::KeyboardMode) -> Result<()> {
    let cfg = Config::from(&args);
    eprintln!(
        "Simulated target: {}x{}, {} fps ±{:.0} %, ping {} ms ±{} ms, {}",
        cfg.size.0,
        cfg.size.1,
        cfg.fps,
        cfg.jitter * 100.0,
        args.ping,
        args.net_jitter,
        if cfg.mbit > 0.0 {
            format!("{} Mbit/s", cfg.mbit)
        } else {
            "unlimited bandwidth".into()
        }
    );
    if let Some(addr) = &args.listen {
        let listener = TcpListener::bind(addr).with_context(|| format!("listen on {addr}"))?;
        eprintln!(
            "Waiting at {}: connect with `pvnc direct <this computer's address>:{}`.",
            listener.local_addr()?,
            listener.local_addr()?.port()
        );
        return serve(listener, cfg);
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?.to_string();
    std::thread::spawn(move || serve(listener, cfg));
    match args.measure {
        Some(secs) => measure(&addr, Duration::from_secs(secs.max(1))),
        None => crate::direct::view_vnc(&addr, "sim", "", keyboard),
    }
}

/// Accept connections until the process ends, each in its own thread.
fn serve(listener: TcpListener, cfg: Config) -> Result<()> {
    for stream in listener.incoming() {
        let stream = stream?;
        std::thread::spawn(move || {
            if let Err(e) = session(stream, cfg) {
                tracing::debug!("simulated session ended: {e:#}");
            }
        });
    }
    Ok(())
}

/// Connect without a window and report how evenly the pictures arrive.
fn measure(addr: &str, duration: Duration) -> Result<()> {
    let conn = pvnc_rfb::connect_with(
        addr,
        "sim",
        "",
        Duration::from_secs(5),
        crate::direct::vnc_options(),
    )?;
    let bytes = conn.bytes_counter();
    let start = Instant::now();
    let mut arrivals = Vec::new();
    conn.run(|_| {
        arrivals.push(Instant::now());
        start.elapsed() < duration
    })?;
    let bytes = bytes.load(std::sync::atomic::Ordering::Relaxed);
    let rel = |t: &[Instant]| t.iter().map(|&a| a - start).collect::<Vec<_>>();
    println!("arriving: {}", Report::new(&rel(&arrivals), bytes));
    // As the window does (PVNC_PACING); PVNC_PACER=keep,max_hold_ms tries others.
    let mut pacer = pvnc_viewer::Pacer::from_setting(std::env::var("PVNC_PACING").ok().as_deref())
        .unwrap_or_else(|| pvnc_viewer::Pacer::new(0.0, Duration::ZERO));
    if let Ok(v) = std::env::var("PVNC_PACER")
        && let Some((k, h)) = v.split_once(',')
        && let (Ok(k), Ok(h)) = (k.parse::<f64>(), h.parse::<u64>())
    {
        pacer = pvnc_viewer::Pacer::new(k, Duration::from_millis(h));
    }
    let shown = pacer.simulate(&arrivals);
    let held: Vec<f64> = shown
        .iter()
        .zip(&arrivals)
        .map(|(s, a)| (*s - *a).as_secs_f64() * 1000.0)
        .collect();
    println!(
        "shown with pacing: {} · held back on average {:.1} ms, at most {:.1} ms",
        Report::new(&rel(&shown), bytes),
        held.iter().sum::<f64>() / held.len().max(1) as f64,
        held.iter().copied().fold(0.0, f64::max)
    );
    Ok(())
}

/// Picture timing as the viewer sees it.
#[derive(Debug)]
struct Report {
    fps: f64,
    mean: f64,
    p50: f64,
    p95: f64,
    max: f64,
    stddev: f64,
    mbit: f64,
}

impl Report {
    fn new(arrivals: &[Duration], bytes: u64) -> Self {
        let mut gaps: Vec<f64> = arrivals
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
            .collect();
        let secs = arrivals.last().map_or(0.0, |d| d.as_secs_f64()).max(1e-9);
        if gaps.is_empty() {
            gaps.push(0.0);
        }
        let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
        let var = gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gaps.len() as f64;
        gaps.sort_by(f64::total_cmp);
        let at = |q: f64| gaps[((gaps.len() - 1) as f64 * q).round() as usize];
        Report {
            fps: arrivals.len().saturating_sub(1) as f64 / secs,
            mean,
            p50: at(0.5),
            p95: at(0.95),
            max: at(1.0),
            stddev: var.sqrt(),
            mbit: bytes as f64 * 8.0 / secs / 1e6,
        }
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{:.1} pictures/s · gap between pictures: mean {:.1} ms, median {:.1} ms, \
             95 % under {:.1} ms, longest {:.1} ms, spread ±{:.1} ms · {:.1} Mbit/s",
            self.fps, self.mean, self.p50, self.p95, self.max, self.stddev, self.mbit
        )
    }
}

// --- The simulated server --------------------------------------------------------

const SEC_NONE: u8 = 1;
const ENC_RAW: i32 = 0;
const ENC_TIGHT: i32 = 7;
const ENC_CURSOR: i32 = -239;
const TILE: usize = 64;
/// Widest rectangle sent at once.
const MAX_RUN: usize = 256;
/// TigerVNC's JPEG quality for the levels 0..=9.
const JPEG_QUALITY: [u8; 10] = [15, 29, 41, 42, 62, 77, 79, 86, 92, 100];

enum ClientMsg {
    Encodings(Vec<i32>),
    Request { incremental: bool },
    Pointer { buttons: u8, x: u16, y: u16 },
}

fn session(stream: TcpStream, cfg: Config) -> Result<()> {
    stream.set_nodelay(true)?;
    let mut r = BufReader::new(stream.try_clone()?);
    let mut w = stream.try_clone()?;
    w.write_all(b"RFB 003.008\n")?;
    let mut version = [0u8; 12];
    r.read_exact(&mut version)?;
    w.write_all(&[1, SEC_NONE])?;
    if read_u8(&mut r)? != SEC_NONE {
        bail!("client chose another login");
    }
    w.write_all(&0u32.to_be_bytes())?;
    read_u8(&mut r)?; // shared flag
    let (width, height) = cfg.size;
    let mut init = Vec::new();
    init.extend_from_slice(&width.to_be_bytes());
    init.extend_from_slice(&height.to_be_bytes());
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    let name = b"PVNC simulator";
    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    init.extend_from_slice(name);
    w.write_all(&init)?;

    let link = Link::start(w, cfg);
    let (input_tx, input) = mpsc::channel();
    std::thread::spawn(move || read_client(r, input_tx, cfg));

    let mut scene = Scene::new(cfg);
    let mut queue: VecDeque<(Instant, ClientMsg)> = VecDeque::new();
    let mut encodings = Vec::new();
    let mut z = Compress::new(Compression::new(1), true);
    let mut pending: Option<bool> = None;
    let mut next_tick = Instant::now();
    let mut rng = rand::thread_rng();
    loop {
        let wake = queue.front().map_or(next_tick, |q| q.0.min(next_tick));
        match input.recv_timeout(wake.saturating_duration_since(Instant::now())) {
            Ok(m) => queue.push_back(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let now = Instant::now();
        while queue.front().is_some_and(|(t, _)| *t <= now) {
            match queue.pop_front().unwrap().1 {
                ClientMsg::Encodings(e) => encodings = e,
                ClientMsg::Request { incremental } => {
                    pending = Some(pending.unwrap_or(true) && incremental)
                }
                ClientMsg::Pointer { buttons, x, y } => scene.pointer(buttons, x, y),
            }
        }
        if now >= next_tick {
            scene.tick(!encodings.contains(&ENC_CURSOR));
            let spread = if cfg.jitter > 0.0 {
                rng.gen_range(-cfg.jitter..=cfg.jitter)
            } else {
                0.0
            };
            next_tick = (next_tick + Duration::from_secs_f64((1.0 + spread) / cfg.fps)).max(now);
        }
        if let Some(incremental) = pending
            && let Some(msg) = scene.update(!incremental, &encodings, &mut z)?
        {
            link.send(msg)?;
            pending = None;
        }
    }
}

/// The network between the simulated target and the viewer: one-way delay, jitter,
/// bandwidth. Order is kept, like TCP.
struct Link {
    tx: Sender<(Instant, Vec<u8>)>,
    last: Instant,
    cfg: Config,
}

impl Link {
    fn start(mut w: TcpStream, cfg: Config) -> Self {
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        std::thread::spawn(move || {
            let mut free_at = Instant::now();
            for (at, msg) in rx {
                sleep_until(at);
                for chunk in msg.chunks(16 * 1024) {
                    if cfg.mbit > 0.0 {
                        free_at = free_at.max(Instant::now());
                        sleep_until(free_at);
                        free_at +=
                            Duration::from_secs_f64(chunk.len() as f64 * 8.0 / (cfg.mbit * 1e6));
                    }
                    if w.write_all(chunk).is_err() {
                        return;
                    }
                }
            }
        });
        Self {
            tx,
            last: Instant::now(),
            cfg,
        }
    }

    fn send(&self, msg: Vec<u8>) -> Result<()> {
        let at = delivery(self.last, self.cfg);
        self.tx.send((at, msg)).context("connection closed")?;
        Ok(())
    }
}

/// When a message sent now arrives on the other side; never before the previous one.
fn delivery(previous: Instant, cfg: Config) -> Instant {
    let extra = if cfg.net_jitter.is_zero() {
        Duration::ZERO
    } else {
        cfg.net_jitter.mul_f64(rand::thread_rng().r#gen::<f64>())
    };
    (Instant::now() + cfg.one_way + extra).max(previous)
}

fn sleep_until(t: Instant) {
    let now = Instant::now();
    if t > now {
        std::thread::sleep(t - now);
    }
}

/// Read the viewer's messages; each takes effect after the one-way delay.
fn read_client(mut r: impl Read, tx: Sender<(Instant, ClientMsg)>, cfg: Config) {
    let mut last = Instant::now();
    loop {
        let msg = match read_message(&mut r) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(_) => return,
        };
        last = delivery(last, cfg);
        if tx.send((last, msg)).is_err() {
            return;
        }
    }
}

fn read_message(r: &mut impl Read) -> Result<Option<ClientMsg>> {
    Ok(match read_u8(r)? {
        0 => {
            let mut b = [0u8; 19];
            r.read_exact(&mut b)?;
            // Only the format the PVNC client asks for: 32 bit, red at bit 16.
            if b[3] != 32 || b[6] == 0 || b[13] != 16 || b[14] != 8 || b[15] != 0 {
                bail!("the simulator only speaks 32-bit BGRX");
            }
            None
        }
        2 => {
            let mut b = [0u8; 3];
            r.read_exact(&mut b)?;
            let n = u16::from_be_bytes([b[1], b[2]]);
            let mut e = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let mut v = [0u8; 4];
                r.read_exact(&mut v)?;
                e.push(i32::from_be_bytes(v));
            }
            Some(ClientMsg::Encodings(e))
        }
        3 => {
            let mut b = [0u8; 9];
            r.read_exact(&mut b)?;
            Some(ClientMsg::Request {
                incremental: b[0] != 0,
            })
        }
        4 => {
            let mut b = [0u8; 7];
            r.read_exact(&mut b)?;
            None
        }
        5 => {
            let mut b = [0u8; 5];
            r.read_exact(&mut b)?;
            Some(ClientMsg::Pointer {
                buttons: b[0],
                x: u16::from_be_bytes([b[1], b[2]]),
                y: u16::from_be_bytes([b[3], b[4]]),
            })
        }
        6 => {
            let mut b = [0u8; 7];
            r.read_exact(&mut b)?;
            let n = u32::from_be_bytes([b[3], b[4], b[5], b[6]]) as u64;
            std::io::copy(&mut r.take(n), &mut std::io::sink())?;
            None
        }
        t => bail!("unknown message {t}"),
    })
}

fn read_u8(r: &mut impl Read) -> std::io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

// --- What the simulated target shows ----------------------------------------------

const WIN_W: i32 = 720;
const WIN_H: i32 = 480;
const TITLE_H: i32 = 28;
const LINE_H: i32 = 18;
const VIDEO_W: i32 = 384;
const VIDEO_H: i32 = 216;

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Arrow,
    Text,
}

struct Scene {
    w: usize,
    h: usize,
    background: Vec<u8>,
    frame: Vec<u8>,
    /// What the viewer has.
    sent: Vec<u8>,
    /// Pointer shape the viewer has, if it draws the pointer itself.
    sent_shape: Option<Shape>,
    win: (i32, i32),
    drag: Option<(i32, i32)>,
    scroll: i32,
    pointer: (i32, i32),
    buttons: u8,
    started: Instant,
    frames: u64,
    auto: bool,
}

impl Scene {
    fn new(cfg: Config) -> Self {
        let (w, h) = (cfg.size.0 as usize, cfg.size.1 as usize);
        let mut background = vec![0u8; w * h * 4];
        for y in 0..h {
            let t = y as f32 / h as f32;
            let c = [
                (150.0 - 60.0 * t) as u8,
                (90.0 - 40.0 * t) as u8,
                (40.0 + 20.0 * t) as u8,
                255,
            ];
            for px in background[y * w * 4..(y + 1) * w * 4]
                .as_chunks_mut::<4>()
                .0
            {
                px.copy_from_slice(&c);
            }
        }
        // Desktop icons.
        for i in 0..6 {
            fill(
                &mut background,
                w,
                Clip::all(w, h),
                w as i32 - 90,
                30 + i * 90,
                56,
                56,
                [230, 200, 170],
            );
        }
        let frame = background.clone();
        Self {
            w,
            h,
            sent: vec![1; w * h * 4],
            background,
            frame,
            sent_shape: None,
            win: (w as i32 / 2 - WIN_W / 2, h as i32 / 2 - WIN_H / 2),
            drag: None,
            scroll: 0,
            pointer: (0, 0),
            buttons: 0,
            started: Instant::now(),
            frames: 0,
            auto: cfg.auto,
        }
    }

    fn pointer(&mut self, buttons: u8, x: u16, y: u16) {
        let (x, y) = (x as i32, y as i32);
        let pressed = buttons & 1 != 0 && self.buttons & 1 == 0;
        if pressed && self.in_title(x, y) {
            self.drag = Some((x - self.win.0, y - self.win.1));
        }
        if buttons & 1 == 0 {
            self.drag = None;
        }
        if let Some((dx, dy)) = self.drag {
            self.win = self.clamp_window(x - dx, y - dy);
        }
        // Wheel: one click is a press of button 4 (up) or 5 (down).
        let clicked = buttons & !self.buttons;
        if clicked & 8 != 0 {
            self.scroll = (self.scroll - 3 * LINE_H).max(0);
        }
        if clicked & 16 != 0 {
            self.scroll += 3 * LINE_H;
        }
        self.buttons = buttons;
        self.pointer = (x, y);
    }

    fn in_title(&self, x: i32, y: i32) -> bool {
        (self.win.0..self.win.0 + WIN_W).contains(&x)
            && (self.win.1..self.win.1 + TITLE_H).contains(&y)
    }

    fn in_text(&self, x: i32, y: i32) -> bool {
        (self.win.0..self.win.0 + WIN_W).contains(&x)
            && (self.win.1 + TITLE_H..self.win.1 + WIN_H).contains(&y)
    }

    fn clamp_window(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(-WIN_W + 80, self.w as i32 - 80),
            y.clamp(0, self.h as i32 - TITLE_H),
        )
    }

    fn shape(&self) -> Shape {
        if self.in_text(self.pointer.0, self.pointer.1) && self.drag.is_none() {
            Shape::Text
        } else {
            Shape::Arrow
        }
    }

    /// Make the next picture, like the target capturing its screen.
    fn tick(&mut self, draw_pointer: bool) {
        self.frames += 1;
        let t = self.started.elapsed().as_secs_f64();
        if self.auto {
            let (cx, cy) = (self.w as f64 / 2.0, self.h as f64 / 2.0);
            let x = cx + (t * 0.9).cos() * cx * 0.45 - WIN_W as f64 / 2.0;
            let y = cy + (t * 1.3).sin() * cy * 0.35 - WIN_H as f64 / 2.0;
            self.win = self.clamp_window(x as i32, y as i32);
            self.scroll = (t * 60.0) as i32;
        }
        let (w, h) = (self.w, self.h);
        self.frame.copy_from_slice(&self.background);
        let all = Clip::all(w, h);
        // The video window, bottom left: changes every picture.
        let (vx, vy) = (40, h as i32 - VIDEO_H - TITLE_H - 40);
        window_frame(&mut self.frame, w, all, vx, vy, VIDEO_W, VIDEO_H + TITLE_H);
        let phase = (t * 120.0) as i32;
        for row in 0..VIDEO_H {
            for col in (0..VIDEO_W).step_by(4) {
                let v = ((col + phase) ^ (row * 2 + phase / 2)) as u8;
                let c = [v, v.wrapping_mul(3), 255 - v, 255];
                let y = vy + TITLE_H + row;
                fill(
                    &mut self.frame,
                    w,
                    all,
                    vx + col,
                    y,
                    4,
                    1,
                    [c[0], c[1], c[2]],
                );
            }
        }
        // The document window.
        let (wx, wy) = self.win;
        window_frame(&mut self.frame, w, all, wx, wy, WIN_W, WIN_H);
        let body = all.and(Clip {
            x0: wx + 1,
            y0: wy + TITLE_H,
            x1: wx + WIN_W - 1,
            y1: wy + WIN_H - 1,
        });
        let first = self.scroll / LINE_H;
        let offset = self.scroll % LINE_H;
        for i in 0..WIN_H / LINE_H + 2 {
            let line = (first + i) as u32;
            let y = wy + TITLE_H + 10 + i * LINE_H - offset;
            let mut x = wx + 16;
            let mut seed = line.wrapping_mul(2_654_435_761) | 1;
            while x < wx + WIN_W - 40 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let word = 6 + (seed % 48) as i32;
                let colour = if seed.is_multiple_of(11) {
                    [200, 80, 20]
                } else {
                    [40, 40, 40]
                };
                fill(&mut self.frame, w, body, x, y, word, 9, colour);
                x += word + 7;
            }
        }
        if draw_pointer {
            let (px, py) = self.pointer;
            let (pic, pw, ph, hx, hy) = pointer_picture(self.shape());
            for row in 0..ph {
                for col in 0..pw {
                    let p = &pic[(row * pw + col) * 4..][..4];
                    if p[3] != 0 {
                        let (x, y) = (px - hx as i32 + col as i32, py - hy as i32 + row as i32);
                        fill(&mut self.frame, w, all, x, y, 1, 1, [p[2], p[1], p[0]]);
                    }
                }
            }
        }
    }

    /// One framebuffer update with what changed since the last one, or `None` when
    /// nothing changed.
    fn update(
        &mut self,
        full: bool,
        encodings: &[i32],
        z: &mut Compress,
    ) -> Result<Option<Vec<u8>>> {
        let tight = encodings.contains(&ENC_TIGHT);
        let quality = encodings
            .iter()
            .find(|e| (-32..=-23).contains(*e))
            .map(|e| (e + 32) as usize);
        let mut rects: Vec<(usize, usize, usize, usize)> = Vec::new();
        for ty in (0..self.h).step_by(TILE) {
            let th = TILE.min(self.h - ty);
            let mut run: Option<(usize, usize)> = None;
            for tx in (0..self.w).step_by(TILE) {
                let tw = TILE.min(self.w - tx);
                let changed = full || self.differs(tx, ty, tw, th);
                match (&mut run, changed) {
                    (Some((_, rw)), true) if *rw + tw <= MAX_RUN => *rw += tw,
                    (_, true) => {
                        if let Some((x0, rw)) = run.take() {
                            rects.push((x0, ty, rw, th));
                        }
                        run = Some((tx, tw));
                    }
                    (_, false) => {
                        if let Some((x0, rw)) = run.take() {
                            rects.push((x0, ty, rw, th));
                        }
                    }
                }
            }
            if let Some((x0, rw)) = run {
                rects.push((x0, ty, rw, th));
            }
        }
        let shape = self.shape();
        let new_shape = encodings.contains(&ENC_CURSOR) && self.sent_shape != Some(shape);
        if rects.is_empty() && !new_shape {
            return Ok(None);
        }
        let n = rects.len() + new_shape as usize;
        let mut out = vec![0, 0];
        out.extend_from_slice(&(n as u16).to_be_bytes());
        for &(x, y, w, h) in &rects {
            let rgb = self.take_rect(x, y, w, h);
            header(
                &mut out,
                x,
                y,
                w,
                h,
                if tight { ENC_TIGHT } else { ENC_RAW },
            );
            if !tight {
                for p in rgb.as_chunks::<3>().0 {
                    out.extend_from_slice(&[p[2], p[1], p[0], 0]);
                }
            } else if rgb.as_chunks::<3>().0.iter().all(|p| p[..] == rgb[..3]) {
                out.push(0x80);
                out.extend_from_slice(&rgb[..3]);
            } else if let Some(q) = quality {
                let mut jpeg = Vec::new();
                JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY[q.min(9)]).encode(
                    &rgb,
                    w as u32,
                    h as u32,
                    ExtendedColorType::Rgb8,
                )?;
                out.push(0x90);
                compact_len(&mut out, jpeg.len());
                out.extend_from_slice(&jpeg);
            } else {
                out.push(0x00);
                let mut packed = Vec::with_capacity(rgb.len() / 2 + 64);
                z.compress_vec(&rgb, &mut packed, FlushCompress::Sync)?;
                compact_len(&mut out, packed.len());
                out.extend_from_slice(&packed);
            }
        }
        if new_shape {
            let (pic, pw, ph, hx, hy) = pointer_picture(shape);
            header(&mut out, hx, hy, pw, ph, ENC_CURSOR);
            let stride = pw.div_ceil(8);
            let mut mask = vec![0u8; stride * ph];
            for (i, p) in pic.as_chunks::<4>().0.iter().enumerate() {
                out.extend_from_slice(&[p[2], p[1], p[0], 0]);
                if p[3] != 0 {
                    mask[(i / pw) * stride + (i % pw) / 8] |= 0x80 >> (i % pw % 8);
                }
            }
            out.extend_from_slice(&mask);
            self.sent_shape = Some(shape);
        }
        Ok(Some(out))
    }

    fn differs(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        (y..y + h).any(|row| {
            let o = (row * self.w + x) * 4;
            self.frame[o..o + w * 4] != self.sent[o..o + w * 4]
        })
    }

    /// The rectangle as RGB, marked as sent.
    fn take_rect(&mut self, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(w * h * 3);
        for row in y..y + h {
            let o = (row * self.w + x) * 4;
            let src = &self.frame[o..o + w * 4];
            for p in src.as_chunks::<4>().0 {
                rgb.extend_from_slice(&[p[2], p[1], p[0]]);
            }
            self.sent[o..o + w * 4].copy_from_slice(src);
        }
        rgb
    }
}

fn header(out: &mut Vec<u8>, x: usize, y: usize, w: usize, h: usize, enc: i32) {
    for v in [x, y, w, h] {
        out.extend_from_slice(&(v as u16).to_be_bytes());
    }
    out.extend_from_slice(&enc.to_be_bytes());
}

fn compact_len(out: &mut Vec<u8>, n: usize) {
    out.push((n & 0x7f) as u8 | if n > 0x7f { 0x80 } else { 0 });
    if n > 0x7f {
        out.push(((n >> 7) & 0x7f) as u8 | if n > 0x3fff { 0x80 } else { 0 });
        if n > 0x3fff {
            out.push((n >> 14) as u8);
        }
    }
}

#[derive(Clone, Copy)]
struct Clip {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Clip {
    fn all(w: usize, h: usize) -> Self {
        Clip {
            x0: 0,
            y0: 0,
            x1: w as i32,
            y1: h as i32,
        }
    }

    fn and(self, o: Clip) -> Clip {
        Clip {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        }
    }
}

/// Fill a rectangle with a colour given as blue, green, red.
#[allow(clippy::too_many_arguments)]
fn fill(buf: &mut [u8], stride: usize, clip: Clip, x: i32, y: i32, w: i32, h: i32, c: [u8; 3]) {
    let (x0, x1) = (x.max(clip.x0), (x + w).min(clip.x1));
    let (y0, y1) = (y.max(clip.y0), (y + h).min(clip.y1));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let px = [c[0], c[1], c[2], 255];
    for row in y0..y1 {
        let o = (row as usize * stride + x0 as usize) * 4;
        for p in buf[o..o + (x1 - x0) as usize * 4].as_chunks_mut::<4>().0 {
            p.copy_from_slice(&px);
        }
    }
}

/// A window: grey border, light title bar with three buttons, white inside.
#[allow(clippy::too_many_arguments)]
fn window_frame(buf: &mut [u8], stride: usize, clip: Clip, x: i32, y: i32, w: i32, h: i32) {
    fill(
        buf,
        stride,
        clip,
        x - 1,
        y - 1,
        w + 2,
        h + 2,
        [120, 120, 120],
    );
    fill(buf, stride, clip, x, y, w, h, [255, 255, 255]);
    fill(buf, stride, clip, x, y, w, TITLE_H, [232, 232, 232]);
    for (i, c) in [[90, 95, 255], [60, 190, 255], [80, 200, 40]]
        .iter()
        .enumerate()
    {
        fill(buf, stride, clip, x + 12 + i as i32 * 20, y + 8, 12, 12, *c);
    }
}

/// Pointer pictures as RGBA, with size and hotspot.
fn pointer_picture(shape: Shape) -> (Vec<u8>, usize, usize, usize, usize) {
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const NONE: [u8; 4] = [0, 0, 0, 0];
    match shape {
        Shape::Arrow => {
            let (w, h) = (12, 19);
            let mut pic = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                let width = if y < 12 { y + 1 } else { 0 };
                for x in 0..w {
                    let p = if y < 12 && (x == 0 || x + 1 == width || y == 11) {
                        BLACK
                    } else if x < width {
                        WHITE
                    } else if (12..19).contains(&y) && (3..6).contains(&x) {
                        if x == 3 || x == 5 { BLACK } else { WHITE }
                    } else {
                        NONE
                    };
                    pic.extend_from_slice(&p);
                }
            }
            (pic, w, h, 0, 0)
        }
        Shape::Text => {
            let (w, h) = (7, 16);
            let mut pic = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                for x in 0..w {
                    let bar = (y == 0 || y + 1 == h) && x != 3 || x == 3;
                    pic.extend_from_slice(if bar { &BLACK } else { &NONE });
                }
            }
            (pic, w, h, 3, 8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast() -> Config {
        Config {
            fps: 60.0,
            jitter: 0.0,
            one_way: Duration::ZERO,
            net_jitter: Duration::ZERO,
            mbit: 0.0,
            size: (640, 480),
            auto: false,
        }
    }

    fn start(cfg: Config) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || serve(listener, cfg));
        addr
    }

    fn colour_at(fb: &pvnc_rfb::Framebuffer, x: i32, y: i32) -> [u8; 4] {
        fb.pixel(x as usize, y as usize)
    }

    #[test]
    fn the_window_can_be_dragged_and_the_pointer_is_local() {
        for options in [
            pvnc_rfb::Options::default(),
            pvnc_rfb::Options {
                jpeg_quality: None,
                ..Default::default()
            },
            pvnc_rfb::Options {
                tight: false,
                local_cursor: false,
                ..Default::default()
            },
        ] {
            let addr = start(fast());
            let conn =
                pvnc_rfb::connect_with(&addr, "sim", "", Duration::from_secs(5), options).unwrap();
            let input = conn.input();
            // Window starts centred: title bar at (320 - 360 .., 240 - 240) -> clamped.
            let scene = Scene::new(fast());
            let (wx, wy) = scene.win;
            let title = (wx + 300, wy + 10);
            let mut step = 0;
            let mut got_pointer = false;
            let start = Instant::now();
            conn.run(|u| {
                got_pointer |= u.cursor.is_some();
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "window never moved"
                );
                match step {
                    0 if colour_at(u.fb, title.0, title.1) == [232, 232, 232, 255] => {
                        // Grab the title bar and move the window 100 px down.
                        input.pointer(0, title.0 as u16, title.1 as u16).unwrap();
                        input.pointer(1, title.0 as u16, title.1 as u16).unwrap();
                        input
                            .pointer(1, title.0 as u16, title.1 as u16 + 100)
                            .unwrap();
                        input
                            .pointer(0, title.0 as u16, title.1 as u16 + 100)
                            .unwrap();
                        step = 1;
                    }
                    1 if colour_at(u.fb, title.0 - 200, title.1 + 100) == [232, 232, 232, 255] => {
                        step = 2;
                    }
                    _ => {}
                }
                step < 2
            })
            .unwrap();
            assert_eq!(
                got_pointer, options.local_cursor,
                "pointer picture only when asked for: {options:?}"
            );
        }
    }

    #[test]
    fn the_network_delay_is_applied() {
        let cfg = Config {
            one_way: Duration::from_millis(40),
            ..fast()
        };
        let addr = start(cfg);
        let t = Instant::now();
        let conn =
            pvnc_rfb::connect_with(&addr, "sim", "", Duration::from_secs(5), Default::default())
                .unwrap();
        conn.run(|_| false).unwrap();
        // Request there (40 ms) and picture back (40 ms).
        assert!(
            t.elapsed() >= Duration::from_millis(80),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn report_numbers() {
        let arrivals: Vec<Duration> = [0, 30, 50, 90, 100]
            .iter()
            .map(|&ms| Duration::from_millis(ms))
            .collect();
        let r = Report::new(&arrivals, 125_000);
        assert!((r.fps - 40.0).abs() < 0.01);
        assert!((r.mean - 25.0).abs() < 0.01);
        assert_eq!(r.max, 40.0);
        assert!((r.mbit - 10.0).abs() < 0.01);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1920x1080"), Ok((1920, 1080)));
        assert!(parse_size("10x10").is_err());
        assert!(parse_size("wide").is_err());
    }
}
