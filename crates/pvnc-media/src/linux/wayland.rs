//! Screen capture on Wayland: frames from the portal's PipeWire stream (shared
//! memory, pointer already drawn in by the compositor).

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::Pod;

use super::portal::Portal;
use crate::soft::Capturer;

#[derive(Default)]
struct Slot {
    /// Latest frame as tightly packed BGRX.
    data: Vec<u8>,
    size: (usize, usize),
    seq: u64,
    error: Option<String>,
}

struct Shared {
    slot: Mutex<Slot>,
    cond: Condvar,
    stop: AtomicBool,
}

pub struct Capture {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    frame: Vec<u8>,
    size: (usize, usize),
    seq: u64,
}

impl Capture {
    pub fn open() -> Result<Self> {
        // PVNC_PIPEWIRE_NODE: read a node of the local PipeWire daemon directly, without
        // the portal (for testing without a desktop).
        let test_node = std::env::var("PVNC_PIPEWIRE_NODE")
            .ok()
            .and_then(|n| n.parse().ok());
        let (fd, node, hint) = match test_node {
            Some(node) => (None, node, None),
            None => {
                let portal = Portal::get()?;
                (
                    Some(portal.open_remote()?),
                    portal.node,
                    portal.logical_size,
                )
            }
        };
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::default()),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("pvnc-pipewire".into())
                .spawn(move || {
                    if let Err(e) = pipewire_loop(fd, node, hint, &shared) {
                        shared.slot.lock().unwrap().error = Some(format!("{e:#}"));
                    }
                    shared.cond.notify_all();
                })?
        };
        let mut cap = Self {
            shared,
            thread: Some(thread),
            frame: Vec::new(),
            size: (0, 0),
            seq: 0,
        };
        // The size is only known once the first frame has arrived.
        let slot = cap.shared.slot.lock().unwrap();
        let (slot, timeout) = cap
            .shared
            .cond
            .wait_timeout_while(slot, Duration::from_secs(10), |s| {
                s.seq == 0 && s.error.is_none()
            })
            .unwrap();
        if let Some(e) = &slot.error {
            bail!("PipeWire: {e}");
        }
        if timeout.timed_out() {
            bail!("PipeWire liefert keine Bilder");
        }
        cap.size = slot.size;
        super::wayland_input::set_stream_size(slot.size.0, slot.size.1);
        cap.frame = slot.data.clone();
        cap.seq = slot.seq;
        drop(slot);
        Ok(cap)
    }
}

impl Capturer for Capture {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn grab(&mut self, _cursor: bool) -> Result<&[u8]> {
        let mut slot = self.shared.slot.lock().unwrap();
        if let Some(e) = &slot.error {
            bail!("PipeWire: {e}");
        }
        if slot.seq != self.seq {
            if slot.size != self.size {
                bail!(
                    "Bildschirmauflösung geändert ({}x{} -> {}x{}), Sitzung wird neu aufgebaut",
                    self.size.0,
                    self.size.1,
                    slot.size.0,
                    slot.size.1
                );
            }
            std::mem::swap(&mut slot.data, &mut self.frame);
            self.seq = slot.seq;
        }
        Ok(&self.frame)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct UserData {
    format: VideoInfoRaw,
}

fn pipewire_loop(
    fd: Option<OwnedFd>,
    node: u32,
    hint: Option<(i32, i32)>,
    shared: &Arc<Shared>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = match fd {
        Some(fd) => context.connect_fd_rc(fd, None)?,
        None => context.connect_rc(None)?,
    };
    let stream = pw::stream::StreamBox::new(
        &core,
        "pvnc",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let on_error = shared.clone();
    let on_frame = shared.clone();
    let quit = mainloop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(UserData {
            format: VideoInfoRaw::default(),
        })
        .state_changed(move |_, _, old, new| {
            tracing::debug!("PipeWire-Stream: {old:?} -> {new:?}");
            if let pw::stream::StreamState::Error(e) = new {
                on_error.slot.lock().unwrap().error = Some(e);
                on_error.cond.notify_all();
                quit.quit();
            }
        })
        .param_changed(|_, ud, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if ud.format.parse(param).is_ok() {
                tracing::debug!(
                    format = ?ud.format.format(),
                    w = ud.format.size().width,
                    h = ud.format.size().height,
                    "PipeWire-Format"
                );
            }
        })
        .process(move |stream, ud| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (w, h) = (
                ud.format.size().width as usize,
                ud.format.size().height as usize,
            );
            let chunk = d.chunk();
            let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
            let stride = match chunk.stride() {
                s if s > 0 => s as usize,
                _ => w * 4,
            };
            if size == 0 || w == 0 || h == 0 {
                return; // no new content (cursor-only update or empty buffer)
            }
            let swap_rb = matches!(ud.format.format(), VideoFormat::RGBx | VideoFormat::RGBA);
            let Some(src) = d.data() else { return };
            if src.len() < offset + stride * (h - 1) + w * 4 {
                return;
            }
            let src = &src[offset..];
            let mut slot = on_frame.slot.lock().unwrap();
            slot.data.resize(w * h * 4, 0);
            for (y, dst) in slot.data.chunks_exact_mut(w * 4).enumerate() {
                let row = &src[y * stride..y * stride + w * 4];
                dst.copy_from_slice(row);
                if swap_rb {
                    for px in dst.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                }
            }
            slot.size = (w, h);
            slot.seq += 1;
            drop(slot);
            on_frame.cond.notify_all();
        })
        .register()?;

    let (w, h) = hint.map_or((1920, 1080), |(w, h)| (w.max(1) as u32, h.max(1) as u32));
    let pod = format_pod(w, h)?;
    let mut params = [Pod::from_bytes(&pod).context("Format-Pod")?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // Stop when the capture side is dropped.
    let stopper = shared.clone();
    let quit = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if stopper.stop.load(Ordering::Relaxed) {
            quit.quit();
        }
    });
    timer
        .update_timer(
            Some(Duration::from_millis(100)),
            Some(Duration::from_millis(100)),
        )
        .into_result()
        .map_err(|e| anyhow!("PipeWire-Timer: {e}"))?;

    mainloop.run();
    Ok(())
}

/// Raw video in 32-bit RGB orders that need no conversion beyond an R/B swap. No
/// DMA-BUF modifiers are offered, so the compositor sends shared memory.
fn format_pod(w: u32, h: u32) -> Result<Vec<u8>> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::utils::{Fraction, Rectangle};
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: w,
                height: h
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 240, denom: 1 }
        ),
    );
    Ok(spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("Format-Pod: {e:?}"))?
    .0
    .into_inner())
}
