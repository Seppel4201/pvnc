//! Software video pipeline shared by Linux and Windows: capture BGRX frames from a
//! [`Capturer`], convert to I420 and encode with OpenH264 (compiled in).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType, VuiConfig,
};
use tokio::sync::mpsc;

use super::convert::{I420, bgrx_to_i420};
use crate::{EncodedFrame, StreamConfig, fit_size};

/// A screen source producing BGRX frames (4 bytes per pixel, rows of `width * 4` bytes).
pub trait Capturer {
    /// Size of the captured screen in pixels.
    fn size(&self) -> (usize, usize);
    /// Capture the current screen, optionally with the mouse cursor drawn in.
    fn grab(&mut self, cursor: bool) -> Result<&[u8]>;
}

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
    /// Start the pipeline. `open` runs on the capture thread (some capture APIs are
    /// bound to the thread that created them); its error is returned from here.
    pub(crate) fn start_with<C, F>(
        open: F,
        cfg: &StreamConfig,
    ) -> Result<(Self, mpsc::Receiver<EncodedFrame>)>
    where
        C: Capturer,
        F: FnOnce() -> Result<C> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            force_keyframe: AtomicBool::new(true),
            bitrate: AtomicU32::new(cfg.bitrate_bps),
        });
        let (tx, rx) = mpsc::channel(4);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(u32, u32)>>(1);
        let thread = {
            let shared = shared.clone();
            let cfg = cfg.clone();
            std::thread::Builder::new()
                .name("pvnc-capture".into())
                .spawn(move || {
                    let setup = open().and_then(|cap| {
                        let (sw, sh) = cap.size();
                        let size = fit_size(sw as u32, sh as u32, cfg.max_width, cfg.max_height);
                        let enc = new_encoder(cfg.bitrate_bps, cfg.fps.max(1))?;
                        tracing::info!(sw, sh, w = size.0, h = size.1, "Aufnahme gestartet");
                        Ok((cap, enc, size))
                    });
                    let (cap, enc, size) = match setup {
                        Ok(v) => {
                            let _ = ready_tx.send(Ok(v.2));
                            v
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let size = (size.0 as usize, size.1 as usize);
                    let (fps, cursor) = (cfg.fps.max(1), cfg.show_cursor);
                    if let Err(e) = run(cap, enc, size, fps, cursor, &shared, tx) {
                        tracing::error!("Bildschirmaufnahme beendet: {e:#}");
                    }
                })?
        };
        let (width, height) = ready_rx.recv().context("Aufnahme-Thread beendet")??;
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
    mut capture: impl Capturer,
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
        let (sw, sh) = capture.size();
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
