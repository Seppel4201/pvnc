//! The viewer window.
//!
//! Runs the platform event loop on the main thread. Video frames arrive on a channel
//! and are handed to the platform presenter on a dedicated thread, so a busy UI never
//! delays a frame. Input events go back to the session through [`ViewerEvent`]s.

#[cfg(not(target_os = "macos"))]
mod gpu;
mod keys;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use parking_lot::Mutex;
use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::{Window, WindowId};

/// Events from the window to the session.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewerEvent {
    Input(InputEvent),
    /// The decoder lost sync; the host should send a keyframe.
    RequestKeyframe,
    /// The window was closed.
    Closed,
}

/// Live numbers shown in the title bar.
#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub fps: u32,
    pub mbit: f64,
    pub rtt_ms: f64,
    pub lost: u32,
    /// Set by the session when it ends; the window then closes.
    pub ended: bool,
}

pub struct ViewerOptions {
    pub title: String,
    pub video_width: u32,
    pub video_height: u32,
    pub frames: Receiver<Bytes>,
    pub events: Box<dyn Fn(ViewerEvent) + Send + Sync>,
    pub stats: Arc<Mutex<Stats>>,
}

/// Open the window and block until it is closed. Must run on the main thread.
pub fn run(opts: ViewerOptions) -> Result<()> {
    let mut builder = EventLoop::builder();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        // No default menu: Cmd+Q, Cmd+W etc. must reach the remote machine.
        builder.with_default_menu(false);
    }
    let event_loop = builder.build()?;
    let mut app = App {
        opts: Some(opts),
        state: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct App {
    opts: Option<ViewerOptions>,
    state: Option<State>,
}

struct State {
    window: Arc<Window>,
    redraw: Arc<AtomicBool>,
    video: (u32, u32),
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    stats: Arc<Mutex<Stats>>,
    title: String,
    last_title: Instant,
}

impl State {
    /// Map a window position to normalized 0..=65535 coordinates on the remote display,
    /// accounting for letterboxing.
    fn normalize(&self, p: PhysicalPosition<f64>) -> (u16, u16) {
        let PhysicalSize { width, height } = self.window.inner_size();
        let (vw, vh) = (self.video.0 as f64, self.video.1 as f64);
        let scale = (width as f64 / vw).min(height as f64 / vh);
        let (ox, oy) = (
            (width as f64 - vw * scale) / 2.0,
            (height as f64 - vh * scale) / 2.0,
        );
        let nx = ((p.x - ox) / (vw * scale)).clamp(0.0, 1.0);
        let ny = ((p.y - oy) / (vh * scale)).clamp(0.0, 1.0);
        ((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16)
    }

    fn update_title(&self) {
        let s = self.stats.lock().clone();
        let lost = if s.lost > 0 {
            format!(" · {} verloren", s.lost)
        } else {
            String::new()
        };
        self.window.set_title(&format!(
            "{} · {} fps · {:.1} Mbit/s · {:.1} ms{lost}",
            self.title, s.fps, s.mbit, s.rtt_ms
        ));
    }

    fn send(&self, ev: InputEvent) {
        (self.events)(ViewerEvent::Input(ev));
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        let Some(opts) = self.opts.take() else { return };
        // Open at the video's size, limited to 85 % of the screen.
        let (mut w, mut h) = (opts.video_width as f64, opts.video_height as f64);
        if let Some(m) = el.primary_monitor() {
            let s = m.size().to_logical::<f64>(m.scale_factor());
            let f = (s.width * 0.85 / w).min(s.height * 0.85 / h).min(1.0);
            w *= f;
            h *= f;
        }
        let attrs = Window::default_attributes()
            .with_title(&opts.title)
            .with_inner_size(LogicalSize::new(w, h));
        let window = match el.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                tracing::error!("Fenster konnte nicht geöffnet werden: {e}");
                el.exit();
                return;
            }
        };
        let events: Arc<dyn Fn(ViewerEvent) + Send + Sync> = Arc::from(opts.events);
        let redraw = Arc::new(AtomicBool::new(false));
        let video = (opts.video_width, opts.video_height);
        if let Err(e) = start_presenter(&window, video, opts.frames, events.clone(), redraw.clone())
        {
            tracing::error!("Videoausgabe nicht verfügbar: {e:#}");
            el.exit();
            return;
        }
        self.state = Some(State {
            window,
            redraw,
            video: (opts.video_width, opts.video_height),
            events,
            stats: opts.stats,
            title: opts.title,
            last_title: Instant::now(),
        });
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(st) = &mut self.state else { return };
        match event {
            WindowEvent::CloseRequested => {
                (st.events)(ViewerEvent::Closed);
                el.exit();
            }
            WindowEvent::Focused(false) => st.send(InputEvent::ReleaseAll),
            WindowEvent::Resized(_) => st.redraw.store(true, Ordering::Release),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = st.normalize(position);
                st.send(InputEvent::MouseMove { x, y });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Back,
                    winit::event::MouseButton::Forward => MouseButton::Forward,
                    winit::event::MouseButton::Other(_) => return,
                };
                st.send(InputEvent::MouseButton {
                    button,
                    down: state == ElementState::Pressed,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0),
                    // Host maps 120 units to 16 px.
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 * 7.5, p.y as f32 * 7.5),
                };
                let c = |v: f32| v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                if c(dx) != 0 || c(dy) != 0 {
                    st.send(InputEvent::Scroll {
                        dx: c(dx),
                        dy: c(dy),
                    });
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // Repeats are forwarded as further key-downs: injected events do not
                // auto-repeat on the host.
                if let PhysicalKey::Code(code) = event.physical_key
                    && let Some(hid_usage) = keys::to_hid(code)
                {
                    st.send(InputEvent::Key {
                        hid_usage,
                        down: event.state == ElementState::Pressed,
                    });
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let Some(st) = &mut self.state else { return };
        if st.stats.lock().ended {
            el.exit();
            return;
        }
        if st.last_title.elapsed() >= Duration::from_secs(1) {
            st.last_title = Instant::now();
            st.update_title();
        }
        // Wake up once a second to refresh the stats even without input.
        el.set_control_flow(ControlFlow::WaitUntil(
            st.last_title + Duration::from_secs(1),
        ));
    }
}

#[cfg(target_os = "macos")]
fn start_presenter(
    window: &Arc<Window>,
    _video: (u32, u32),
    frames: Receiver<Bytes>,
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    _redraw: Arc<AtomicBool>,
) -> Result<()> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle()?;
    let RawWindowHandle::AppKit(h) = handle.as_raw() else {
        anyhow::bail!("not an AppKit window")
    };
    // SAFETY: the view belongs to `window`, which outlives the presenter thread's use
    // because the process exits when the window closes.
    let mut layer = unsafe { pvnc_media::mac::VideoLayer::attach(h.ns_view.as_ptr())? };
    std::thread::Builder::new()
        .name("pvnc-present".into())
        .spawn(move || {
            let mut ok = true;
            while let Ok(frame) = frames.recv() {
                let shown = layer.enqueue(&frame);
                if !shown && ok {
                    events(ViewerEvent::RequestKeyframe);
                }
                ok = shown;
            }
        })?;
    Ok(())
}

#[cfg(windows)]
use pvnc_media::windows::H264Decoder as Decoder;

/// No hardware decoder on this platform yet: every received frame is shown as a
/// moving test pattern. This exercises the whole transport and GPU path (development aid).
#[cfg(not(any(windows, target_os = "macos")))]
struct Decoder {
    size: (u32, u32),
    n: u32,
}

#[cfg(not(any(windows, target_os = "macos")))]
impl Decoder {
    fn new(width: u32, height: u32) -> Result<Self> {
        tracing::warn!("kein Video-Decoder auf diesem System: zeige Testbild");
        Ok(Self {
            size: (width, height),
            n: 0,
        })
    }

    fn decode(&mut self, _: &[u8]) -> Result<Vec<pvnc_media::Nv12Frame>> {
        let (w, h) = self.size;
        self.n = self.n.wrapping_add(4);
        let mut data = vec![0u8; (w * h + w * h.div_ceil(2)) as usize];
        let (y, uv) = data.split_at_mut((w * h) as usize);
        for row in 0..h {
            for col in 0..w {
                y[(row * w + col) as usize] = (16 + (col + self.n) * 219 / w.max(1) % 220) as u8;
            }
        }
        for (i, px) in uv.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let band = (i as u32 % (w / 2).max(1)) * 8 / (w / 2).max(1);
            px[0] = (64 + band * 16) as u8;
            px[1] = (192 - band * 16) as u8;
        }
        Ok(vec![pvnc_media::Nv12Frame {
            width: w,
            height: h,
            pitch: w,
            coded_height: h,
            data,
        }])
    }
}

#[cfg(not(target_os = "macos"))]
fn start_presenter(
    window: &Arc<Window>,
    video: (u32, u32),
    frames: Receiver<Bytes>,
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    redraw: Arc<AtomicBool>,
) -> Result<()> {
    use anyhow::Context;
    use std::sync::mpsc::RecvTimeoutError;
    // The surface must be created on the main thread: Windows (winit) refuses to hand out
    // the window handle anywhere else. The finished renderer then moves to its own thread.
    let mut renderer = gpu::Renderer::new(window.clone()).context("Grafikausgabe")?;
    // The decoder is created on the presenter thread so that it gets its own COM (MTA)
    // apartment; the main thread is an STA on Windows. Its result is reported back.
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    std::thread::Builder::new()
        .name("pvnc-present".into())
        .spawn(move || {
            let mut decoder = match Decoder::new(video.0, video.1) {
                Ok(d) => {
                    let _ = ready_tx.send(Ok(()));
                    d
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.context("Video-Decoder")));
                    return;
                }
            };
            let mut ok = true;
            loop {
                match frames.recv_timeout(Duration::from_millis(30)) {
                    Ok(data) => match decoder.decode(&data) {
                        Ok(decoded) => {
                            if let Some(f) = decoded.last() {
                                renderer.upload(f);
                                renderer.render();
                            }
                            ok = true;
                        }
                        Err(e) => {
                            tracing::warn!("Dekodierfehler: {e:#}");
                            if ok {
                                events(ViewerEvent::RequestKeyframe);
                            }
                            ok = false;
                            if let Ok(d) = Decoder::new(video.0, video.1) {
                                decoder = d;
                            }
                        }
                    },
                    Err(RecvTimeoutError::Timeout) => {
                        if redraw.swap(false, Ordering::AcqRel) {
                            renderer.render();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
    ready_rx.recv().context("Videoausgabe-Thread beendet")?
}
