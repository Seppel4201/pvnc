//! Screen capture on X11 (MIT-SHM) and H.264 encoding with OpenH264.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType, VuiConfig,
};
use tokio::sync::mpsc;
use x11rb::connection::Connection;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use super::convert::{I420, bgrx_to_i420, blend_cursor};
use crate::{EncodedFrame, StreamConfig, fit_size};

struct Shared {
    stop: AtomicBool,
    force_keyframe: AtomicBool,
    bitrate: AtomicU32,
}

/// A running capture + encode pipeline. Dropping it stops capture.
pub struct HostStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    pub width: u32,
    pub height: u32,
    pub display_id: u32,
}

impl HostStream {
    /// Start capturing and encoding. Encoded frames arrive on the returned channel.
    pub fn start(cfg: &StreamConfig) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
            bail!(
                "Diese Sitzung läuft unter Wayland. Bildschirmfreigabe geht unter Linux bisher nur \
                 in einer X11-Sitzung (beim Anmelden „Xorg“ bzw. „X11“ wählen)."
            );
        }
        let (conn, screen_num) = x11rb::connect(None).context(
            "keine X11-Anzeige gefunden (Variable DISPLAY fehlt oder der X-Server ist nicht erreichbar)",
        )?;
        let screen = &conn.setup().roots[screen_num];
        let (root, sw, sh) = (
            screen.root,
            screen.width_in_pixels as usize,
            screen.height_in_pixels as usize,
        );
        let bpp = conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == screen.root_depth)
            .map(|f| f.bits_per_pixel);
        if bpp != Some(32) {
            bail!("nicht unterstützte Farbtiefe ({} bit)", screen.root_depth);
        }
        let capture = Capture::new(conn, root, sw, sh)?;
        let (width, height) = fit_size(sw as u32, sh as u32, cfg.max_width, cfg.max_height);

        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            force_keyframe: AtomicBool::new(true),
            bitrate: AtomicU32::new(cfg.bitrate_bps),
        });
        let encoder = new_encoder(cfg.bitrate_bps, cfg.fps)?;
        let (tx, rx) = mpsc::channel(4);
        let thread = {
            let shared = shared.clone();
            let (fps, cursor) = (cfg.fps.max(1), cfg.show_cursor);
            std::thread::Builder::new()
                .name("pvnc-capture".into())
                .spawn(move || {
                    let size = (width as usize, height as usize);
                    if let Err(e) = run(capture, encoder, size, fps, cursor, &shared, tx) {
                        tracing::error!("Bildschirmaufnahme beendet: {e:#}");
                    }
                })?
        };
        tracing::info!(sw, sh, width, height, "X11-Aufnahme gestartet");
        Ok((
            Self {
                shared,
                thread: Some(thread),
                width,
                height,
                display_id: 0,
            },
            rx,
        ))
    }

    pub fn request_keyframe(&self) {
        self.shared.force_keyframe.store(true, Ordering::Release);
    }

    pub fn set_bitrate(&self, bps: u32) {
        self.shared.bitrate.store(bps, Ordering::Release);
    }
}

impl Drop for HostStream {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn new_encoder(bitrate: u32, fps: u32) -> Result<Encoder> {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8)) as u16;
    let config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bitrate))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .complexity(Complexity::Low)
        .adaptive_quantization(false)
        .background_detection(false)
        // Rate control may drop a frame under load rather than build up latency.
        .skip_frames(true)
        // Keyframes on request; a periodic one heals rare losses the viewer misses.
        .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 10))
        .num_threads(threads)
        .vui(VuiConfig::bt709());
    Encoder::with_api_config(OpenH264API::from_source(), config).context("OpenH264-Encoder")
}

/// Two-stage pipeline: this thread captures and converts frame N+1 while a second
/// thread encodes frame N. Buffers circulate between the two, so nothing is allocated
/// per frame.
fn run(
    mut capture: Capture,
    encoder: Encoder,
    (w, h): (usize, usize),
    fps: u32,
    cursor: bool,
    shared: &Arc<Shared>,
    tx: mpsc::Sender<EncodedFrame>,
) -> Result<()> {
    let (to_enc, from_cap) = std::sync::mpsc::sync_channel::<(I420, u64, Duration)>(1);
    let (to_cap, free) = std::sync::mpsc::channel::<I420>();
    to_cap.send(I420::new(w, h))?;
    to_cap.send(I420::new(w, h))?;
    let enc_thread = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("pvnc-encode".into())
            .spawn(move || encode_loop(encoder, fps, &shared, from_cap, to_cap, tx))?
    };

    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let start = Instant::now();
    let mut next = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        next = (next + interval).max(Instant::now());

        let Ok(mut yuv) = free.recv() else { break }; // encoder gone
        let pts_us = start.elapsed().as_micros() as u64;
        let (sw, sh) = (capture.width, capture.height);
        let t0 = Instant::now();
        let frame = capture.grab(cursor)?;
        bgrx_to_i420(frame, sw, sh, sw * 4, &mut yuv);
        if to_enc.send((yuv, pts_us, t0.elapsed())).is_err() {
            break;
        }
    }
    drop(to_enc);
    enc_thread
        .join()
        .map_err(|_| anyhow::anyhow!("Encoder-Thread abgestürzt"))?
}

fn encode_loop(
    mut encoder: Encoder,
    fps: u32,
    shared: &Shared,
    frames: std::sync::mpsc::Receiver<(I420, u64, Duration)>,
    free: std::sync::mpsc::Sender<I420>,
    tx: mpsc::Sender<EncodedFrame>,
) -> Result<()> {
    let mut bitrate = shared.bitrate.load(Ordering::Acquire);
    // Stage timings (capture+convert, encode), logged every 5 s at debug level.
    let mut timing = [Duration::ZERO; 2];
    let (mut timed, mut last_log) = (0u32, Instant::now());
    while let Ok((yuv, pts_us, capture_time)) = frames.recv() {
        let wanted = shared.bitrate.load(Ordering::Acquire);
        if wanted != bitrate {
            bitrate = wanted;
            encoder = new_encoder(bitrate, fps)?;
            shared.force_keyframe.store(true, Ordering::Release);
        }
        if shared.force_keyframe.swap(false, Ordering::AcqRel) {
            encoder.force_intra_frame();
        }
        let t0 = Instant::now();
        let bits = encoder
            .encode_at(&yuv, openh264::Timestamp::from_millis(pts_us / 1000))
            .context("kodieren")?;
        let keyframe = matches!(bits.frame_type(), FrameType::IDR | FrameType::I);
        let data = bits.to_vec();
        let _ = free.send(yuv);

        timing[0] += capture_time;
        timing[1] += t0.elapsed();
        timed += 1;
        if last_log.elapsed() > Duration::from_secs(5) {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0 / timed as f64;
            tracing::debug!(
                "pro Frame: Aufnahme+Umrechnung {:.1} ms, Kodierung {:.1} ms",
                ms(timing[0]),
                ms(timing[1]),
            );
            (timing, timed, last_log) = ([Duration::ZERO; 2], 0, Instant::now());
        }
        if data.is_empty() {
            continue; // skipped by rate control
        }
        let frame = EncodedFrame {
            data: Bytes::from(data),
            keyframe,
            pts_us,
        };
        if tx.blocking_send(frame).is_err() {
            shared.stop.store(true, Ordering::Release); // session ended
            break;
        }
    }
    Ok(())
}

/// Grabs the root window via MIT-SHM (fast path) or GetImage (fallback).
struct Capture {
    conn: RustConnection,
    root: Window,
    width: usize,
    height: usize,
    shm: Option<ShmSegment>,
    buf: Vec<u8>,
    has_xfixes: bool,
}

struct ShmSegment {
    seg: u32,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is owned by the capture thread alone.
unsafe impl Send for ShmSegment {}

impl Drop for ShmSegment {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

impl Capture {
    fn new(conn: RustConnection, root: Window, width: usize, height: usize) -> Result<Self> {
        let shm = match Self::attach_shm(&conn, width * height * 4) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("MIT-SHM nicht verfügbar, nutze langsamere Aufnahme: {e:#}");
                None
            }
        };
        let has_xfixes = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Ok(Self {
            conn,
            root,
            width,
            height,
            shm,
            buf: Vec::new(),
            has_xfixes,
        })
    }

    fn attach_shm(conn: &RustConnection, len: usize) -> Result<ShmSegment> {
        let v = conn.shm_query_version()?.reply()?;
        if (v.major_version, v.minor_version) < (1, 2) {
            bail!(
                "MIT-SHM {}.{} ohne fd-Übergabe",
                v.major_version,
                v.minor_version
            );
        }
        unsafe {
            let fd = libc::memfd_create(c"pvnc-capture".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                bail!("memfd_create: {}", std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            use std::os::fd::AsRawFd;
            if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) != 0 {
                bail!("ftruncate: {}", std::io::Error::last_os_error());
            }
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if ptr == libc::MAP_FAILED {
                bail!("mmap: {}", std::io::Error::last_os_error());
            }
            let seg = ShmSegment {
                seg: conn.generate_id()?,
                ptr: ptr.cast(),
                len,
            };
            conn.shm_attach_fd(seg.seg, fd, false)?.check()?;
            Ok(seg)
        }
    }

    /// Capture the screen (BGRX, width*4 bytes per row), optionally with the cursor.
    fn grab(&mut self, cursor: bool) -> Result<&[u8]> {
        let (w, h) = (self.width as u16, self.height as u16);
        let frame: &mut [u8] = match &self.shm {
            Some(seg) => {
                self.conn
                    .shm_get_image(
                        self.root,
                        0,
                        0,
                        w,
                        h,
                        !0,
                        ImageFormat::Z_PIXMAP.into(),
                        seg.seg,
                        0,
                    )?
                    .reply()?;
                // SAFETY: the server has written the image; nothing else uses the mapping.
                unsafe { std::slice::from_raw_parts_mut(seg.ptr, seg.len) }
            }
            None => {
                self.buf = self
                    .conn
                    .get_image(ImageFormat::Z_PIXMAP, self.root, 0, 0, w, h, !0)?
                    .reply()?
                    .data;
                &mut self.buf
            }
        };
        if cursor
            && self.has_xfixes
            && let Ok(c) = self.conn.xfixes_get_cursor_image()?.reply()
        {
            blend_cursor(
                frame,
                (self.width, self.height, self.width * 4),
                &c.cursor_image,
                (c.width as usize, c.height as usize),
                (c.x as i32 - c.xhot as i32, c.y as i32 - c.yhot as i32),
            );
        }
        Ok(frame)
    }
}
