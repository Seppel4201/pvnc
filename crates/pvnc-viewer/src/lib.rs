//! The viewer window.
//!
//! Runs the platform event loop on the main thread. Video frames arrive on a channel
//! and are handed to the platform presenter on a dedicated thread, so a busy UI never
//! delays a frame. Input events go back to the session through [`ViewerEvent`]s.

mod gpu;
mod keys;
pub mod pacing;
pub mod pixels;

pub use pacing::Pacer;
pub use pixels::{CursorImage, Damage, Pixels};

use std::collections::HashSet;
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
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CustomCursor, Window, WindowId};

/// How key presses reach the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyboardMode {
    /// Typed characters are sent as text: the layout of this computer counts
    /// (e.g. QWERTZ), whatever layout the host uses. Shortcuts and special keys
    /// still go as key positions.
    #[default]
    Text,
    /// Only key positions are sent; the host's own layout decides the character.
    /// Best for games and when both sides use the same layout.
    Scancode,
}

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

/// Where the pictures come from.
pub enum Source {
    /// H.264 access units (Annex B) from a PVNC host.
    Video(Receiver<Bytes>),
    /// Finished pixels, e.g. from a VNC server.
    Pixels(Arc<Pixels>),
}

pub struct ViewerOptions {
    pub title: String,
    pub video_width: u32,
    pub video_height: u32,
    pub source: Source,
    pub events: Box<dyn Fn(ViewerEvent) + Send + Sync>,
    pub stats: Arc<Mutex<Stats>>,
    pub keyboard: KeyboardMode,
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
        proxy: event_loop.create_proxy(),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct App {
    opts: Option<ViewerOptions>,
    state: Option<State>,
    /// Wakes the event loop from other threads (a new remote pointer picture).
    proxy: EventLoopProxy<()>,
}

/// The video thread. It owns the renderer (and with it a handle to the window), so it
/// must be stopped and joined before the event loop and the window go away; otherwise
/// the window is left behind without a message loop ("not responding" on Windows).
struct Presenter {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Presenter {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct State {
    presenter: Presenter,
    window: Arc<Window>,
    redraw: Arc<AtomicBool>,
    video: (u32, u32),
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    stats: Arc<Mutex<Stats>>,
    title: String,
    last_title: Instant,
    keyboard: KeyboardMode,
    modifiers: ModifiersState,
    /// Keys whose press went out as text (or was a dead key): their release is not sent.
    swallowed: HashSet<KeyCode>,
    /// Picture source whose size can change during the session (VNC).
    pixels: Option<Arc<Pixels>>,
    /// The remote pointer's picture, shown as this window's mouse pointer.
    remote_cursor: Option<CursorImage>,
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
            format!(" · {} lost", s.lost)
        } else {
            String::new()
        };
        let rtt = if s.rtt_ms > 0.0 {
            format!(" · {:.1} ms", s.rtt_ms)
        } else {
            String::new()
        };
        self.window.set_title(&format!(
            "{} · {} fps · {:.1} Mbit/s{rtt}{lost}",
            self.title, s.fps, s.mbit
        ));
    }

    fn send(&self, ev: InputEvent) {
        (self.events)(ViewerEvent::Input(ev));
    }

    /// Show the remote pointer as this window's mouse pointer, at the size the remote
    /// screen is shown at.
    fn apply_cursor(&self, el: &ActiveEventLoop) {
        let Some(c) = &self.remote_cursor else { return };
        let PhysicalSize { width, height } = self.window.inner_size();
        let (vw, vh) = (self.video.0.max(1) as f64, self.video.1.max(1) as f64);
        #[allow(unused_mut)]
        let mut scale = (width as f64 / vw).min(height as f64 / vh);
        // macOS sizes pointer pictures in points, not pixels.
        #[cfg(target_os = "macos")]
        {
            scale /= self.window.scale_factor();
        }
        let img = scale_cursor(c, scale);
        match CustomCursor::from_rgba(img.rgba, img.width, img.height, img.hot_x, img.hot_y) {
            Ok(source) => self.window.set_cursor(el.create_custom_cursor(source)),
            Err(e) => tracing::debug!("pointer picture not usable: {e}"),
        }
    }
}

/// Resize a pointer picture by `scale`, averaging (premultiplied) over the source
/// pixels each new pixel covers. Empty pictures become one transparent pixel.
fn scale_cursor(c: &CursorImage, scale: f64) -> CursorImage {
    let (w, h) = (c.width as usize, c.height as usize);
    if w == 0 || h == 0 || c.rgba.len() < w * h * 4 {
        return CursorImage {
            width: 1,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![0; 4],
        };
    }
    let size = |v: usize| ((v as f64 * scale).round() as usize).clamp(1, 256);
    let (tw, th) = (size(w), size(h));
    if (tw, th) == (w, h) {
        return c.clone();
    }
    let (fx, fy) = (w as f64 / tw as f64, h as f64 / th as f64);
    let span = |t: usize, f: f64, max: usize| {
        let a = ((t as f64 * f).floor() as usize).min(max - 1);
        let b = (((t + 1) as f64 * f).ceil() as usize).clamp(a + 1, max);
        a..b
    };
    let mut rgba = Vec::with_capacity(tw * th * 4);
    for ty in 0..th {
        let ys = span(ty, fy, h);
        for tx in 0..tw {
            let mut sum = [0u32; 4];
            let mut n = 0;
            for y in ys.clone() {
                for x in span(tx, fx, w) {
                    let p = &c.rgba[(y * w + x) * 4..][..4];
                    let a = p[3] as u32;
                    for k in 0..3 {
                        sum[k] += p[k] as u32 * a;
                    }
                    sum[3] += a;
                    n += 1;
                }
            }
            let alpha = sum[3] / n;
            let colour = |k: usize| sum[k].checked_div(sum[3]).unwrap_or(0) as u8;
            rgba.extend_from_slice(&[colour(0), colour(1), colour(2), alpha as u8]);
        }
    }
    let hot = |v: u16, from: usize, to: usize| ((v as usize * to / from).min(to - 1)) as u16;
    CursorImage {
        width: tw as u16,
        height: th as u16,
        hot_x: hot(c.hot_x, w, tw),
        hot_y: hot(c.hot_y, h, th),
        rgba,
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
                tracing::error!("Could not open the window: {e}");
                el.exit();
                return;
            }
        };
        let events: Arc<dyn Fn(ViewerEvent) + Send + Sync> = Arc::from(opts.events);
        let redraw = Arc::new(AtomicBool::new(false));
        let video = (opts.video_width, opts.video_height);
        let pixels = match &opts.source {
            Source::Pixels(p) => Some(p.clone()),
            Source::Video(_) => None,
        };
        let started = match opts.source {
            Source::Video(frames) => {
                start_presenter(&window, video, frames, events.clone(), redraw.clone())
            }
            Source::Pixels(p) => {
                let proxy = self.proxy.clone();
                p.on_cursor(Box::new(move || {
                    let _ = proxy.send_event(());
                }));
                start_pixel_presenter(&window, p, redraw.clone())
            }
        };
        let presenter = match started {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("Picture output not available: {e:#}");
                el.exit();
                return;
            }
        };
        self.state = Some(State {
            presenter,
            window,
            redraw,
            video: (opts.video_width, opts.video_height),
            events,
            stats: opts.stats,
            title: opts.title,
            last_title: Instant::now(),
            keyboard: opts.keyboard,
            modifiers: ModifiersState::empty(),
            swallowed: HashSet::new(),
            pixels,
            remote_cursor: None,
        });
        // A pointer picture may have arrived before the window was ready.
        self.user_event(el, ());
    }

    /// A new remote pointer picture.
    fn user_event(&mut self, el: &ActiveEventLoop, _: ()) {
        let Some(st) = &mut self.state else { return };
        let Some(c) = st.pixels.as_ref().and_then(|p| p.take_cursor()) else {
            return;
        };
        if let Some(p) = &st.pixels {
            st.video = p.size();
        }
        st.remote_cursor = Some(c);
        st.apply_cursor(el);
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(st) = &mut self.state else { return };
        match event {
            WindowEvent::CloseRequested => {
                (st.events)(ViewerEvent::Closed);
                el.exit();
            }
            WindowEvent::Focused(false) => {
                st.swallowed.clear();
                st.send(InputEvent::ReleaseAll);
            }
            WindowEvent::Resized(_) => {
                st.redraw.store(true, Ordering::Release);
                // The pointer keeps the size of the remote screen as shown.
                if let Some(p) = &st.pixels {
                    st.video = p.size();
                }
                st.apply_cursor(el);
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(p) = &st.pixels {
                    st.video = p.size();
                }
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
            WindowEvent::ModifiersChanged(m) => st.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                let down = event.state == ElementState::Pressed;
                tracing::trace!(?code, down, text = ?event.text, logical = ?event.logical_key, mods = ?st.modifiers, "Taste");
                if !down && st.swallowed.remove(&code) {
                    return;
                }
                if down && st.keyboard == KeyboardMode::Text {
                    match as_text(&event.logical_key, event.text.as_deref(), st.modifiers) {
                        TextKey::Text(text) => {
                            st.swallowed.insert(code);
                            st.send(InputEvent::Text(text));
                            return;
                        }
                        TextKey::Dead => {
                            // The next key press brings the composed character.
                            st.swallowed.insert(code);
                            return;
                        }
                        TextKey::Key => {}
                    }
                }
                // Repeats are forwarded as further key-downs: injected events do not
                // auto-repeat on the host.
                if let Some(hid_usage) = keys::to_hid(code) {
                    st.send(InputEvent::Key { hid_usage, down });
                }
            }
            _ => {}
        }
    }

    /// Tear down the video thread and the window while the event loop still runs, so
    /// the window is really destroyed when the viewer closes.
    fn exiting(&mut self, _el: &ActiveEventLoop) {
        if let Some(mut st) = self.state.take() {
            st.presenter.shutdown();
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

#[derive(Debug, PartialEq)]
enum TextKey {
    Text(String),
    Dead,
    Key,
}

/// Decide whether a key press goes out as text (text mode).
///
/// Printable characters go as text, including those typed with Shift or AltGr
/// (Windows reports AltGr as Ctrl+Alt) or Option on macOS. Shortcuts with Ctrl, Cmd/Win,
/// and non-printable keys (Enter, Tab, arrows, F keys) go as key positions.
fn as_text(logical: &Key, text: Option<&str>, mods: ModifiersState) -> TextKey {
    if matches!(logical, Key::Dead(_)) && !mods.super_key() {
        return TextKey::Dead;
    }
    let Some(text) = text else {
        return TextKey::Key;
    };
    let printable = !text.is_empty() && !text.chars().any(char::is_control);
    // AltGr on Windows/Linux arrives as Ctrl+Alt; on macOS, Option types characters.
    let altgr = (mods.control_key() && mods.alt_key())
        || (cfg!(target_os = "macos") && mods.alt_key() && !mods.control_key());
    let shortcut = mods.super_key() || (!altgr && (mods.control_key() || mods.alt_key()));
    // Space stays a key so that it behaves like one (e.g. held in games, Quick Look).
    if printable && !shortcut && text != " " {
        TextKey::Text(text.to_owned())
    } else {
        TextKey::Key
    }
}

#[cfg(target_os = "macos")]
fn start_presenter(
    window: &Arc<Window>,
    _video: (u32, u32),
    frames: Receiver<Bytes>,
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    _redraw: Arc<AtomicBool>,
) -> Result<Presenter> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle()?;
    let RawWindowHandle::AppKit(h) = handle.as_raw() else {
        anyhow::bail!("not an AppKit window")
    };
    // SAFETY: the view belongs to `window`, which outlives the presenter thread's use
    // because the process exits when the window closes.
    let mut layer = unsafe { pvnc_media::mac::VideoLayer::attach(h.ns_view.as_ptr())? };
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::Builder::new()
        .name("pvnc-present".into())
        .spawn(move || {
            use std::sync::mpsc::RecvTimeoutError;
            let mut ok = true;
            while !stopped.load(Ordering::Acquire) {
                let frame = match frames.recv_timeout(Duration::from_millis(30)) {
                    Ok(f) => f,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let shown = layer.enqueue(&frame);
                if !shown && ok {
                    events(ViewerEvent::RequestKeyframe);
                }
                ok = shown;
            }
        })?;
    Ok(Presenter {
        stop,
        thread: Some(thread),
    })
}

#[cfg(windows)]
use pvnc_media::windows::H264Decoder as Decoder;

#[cfg(target_os = "linux")]
use pvnc_media::linux::H264Decoder as Decoder;

#[cfg(not(target_os = "macos"))]
fn start_presenter(
    window: &Arc<Window>,
    video: (u32, u32),
    frames: Receiver<Bytes>,
    events: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
    redraw: Arc<AtomicBool>,
) -> Result<Presenter> {
    use anyhow::Context;
    use std::sync::mpsc::RecvTimeoutError;
    // The surface must be created on the main thread: Windows (winit) refuses to hand out
    // the window handle anywhere else. The finished renderer then moves to its own thread.
    let mut renderer = gpu::Renderer::new(window.clone()).context("Grafikausgabe")?;
    // The decoder is created on the presenter thread so that it gets its own COM (MTA)
    // apartment; the main thread is an STA on Windows. Its result is reported back.
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::Builder::new()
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
            // After a decode error, wait for the next keyframe instead of feeding the
            // decoder P-frames whose references are gone.
            let mut synced = true;
            while !stopped.load(Ordering::Acquire) {
                let first = match frames.recv_timeout(Duration::from_millis(30)) {
                    Ok(data) => data,
                    Err(RecvTimeoutError::Timeout) => {
                        if redraw.swap(false, Ordering::AcqRel) {
                            renderer.render();
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                // Every frame must be decoded (P-frames build on each other), but when the
                // display falls behind only the newest picture is shown.
                let mut latest = None;
                for data in std::iter::once(first).chain(frames.try_iter()) {
                    if !synced && !is_keyframe(&data) {
                        continue;
                    }
                    match decoder.decode(&data) {
                        Ok(decoded) => {
                            synced = true;
                            if let Some(f) = decoded.into_iter().last() {
                                latest = Some(f);
                            }
                        }
                        Err(e) => {
                            if synced {
                                tracing::warn!("Decoding error, waiting for a keyframe: {e:#}");
                                events(ViewerEvent::RequestKeyframe);
                            }
                            synced = false;
                            // A fresh decoder starts cleanly at the next keyframe.
                            if let Ok(d) = Decoder::new(video.0, video.1) {
                                decoder = d;
                            }
                        }
                    }
                }
                if let Some(f) = latest {
                    renderer.upload(&f);
                    renderer.render();
                }
            }
        })?;
    let mut presenter = Presenter {
        stop,
        thread: Some(thread),
    };
    if let Err(e) = ready_rx.recv().context("video output thread ended")? {
        presenter.shutdown();
        return Err(e);
    }
    Ok(presenter)
}

/// Show finished pixels: upload only what changed, then present.
fn start_pixel_presenter(
    window: &Arc<Window>,
    pixels: Arc<Pixels>,
    redraw: Arc<AtomicBool>,
) -> Result<Presenter> {
    use anyhow::Context;
    // Created on the main thread, like the video renderer (see start_presenter).
    let mut renderer = gpu::Renderer::new(window.clone()).context("Grafikausgabe")?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::Builder::new()
        .name("pvnc-present".into())
        .spawn(move || {
            // Even timing for uneven sources; PVNC_PACING=off or smooth to compare.
            let mut pacer = Pacer::from_setting(std::env::var("PVNC_PACING").ok().as_deref());
            while !stopped.load(Ordering::Acquire) {
                if let (Some(p), Some(arrived)) =
                    (&mut pacer, pixels.wait(Duration::from_millis(30)))
                {
                    // Newer changes arriving meanwhile are merged in.
                    let due = p.arrived(arrived);
                    while Instant::now() < due && !stopped.load(Ordering::Acquire) {
                        std::thread::sleep(due - Instant::now());
                    }
                }
                let changed = pixels.take(Duration::from_millis(30), |s, d| {
                    renderer.upload_bgra(s.width, s.height, &s.data, [d.x, d.y, d.w, d.h]);
                });
                if changed || redraw.swap(false, Ordering::AcqRel) {
                    renderer.render();
                    if changed && let Some(p) = &mut pacer {
                        p.shown(Instant::now());
                    }
                }
            }
        })?;
    Ok(Presenter {
        stop,
        thread: Some(thread),
    })
}

/// Whether an Annex-B access unit starts a new GOP (IDR slice or SPS present).
#[cfg(not(target_os = "macos"))]
fn is_keyframe(annexb: &[u8]) -> bool {
    use pvnc_media::annexb::{h264_nal_type, split_annexb};
    split_annexb(annexb)
        .iter()
        .any(|n| matches!(h264_nal_type(n), 5 | 7))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_pictures_follow_the_shown_size() {
        // 2x2: opaque red left column, transparent right column, hotspot (1, 1).
        let c = CursorImage {
            width: 2,
            height: 2,
            hot_x: 1,
            hot_y: 1,
            rgba: [[255, 0, 0, 255], [0, 0, 0, 0]].concat().repeat(2),
        };
        assert_eq!(scale_cursor(&c, 1.0), c);
        let big = scale_cursor(&c, 2.0);
        assert_eq!((big.width, big.height, big.hot_x, big.hot_y), (4, 4, 2, 2));
        assert_eq!(&big.rgba[4..8], &[255, 0, 0, 255]);
        assert_eq!(big.rgba[8 + 3], 0, "transparent stays transparent");
        let small = scale_cursor(&c, 0.5);
        assert_eq!((small.width, small.height, small.hot_x), (1, 1, 0));
        assert_eq!(small.rgba, [255, 0, 0, 127], "colour kept, half covered");
        let hidden = CursorImage {
            width: 0,
            height: 0,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![],
        };
        assert_eq!(scale_cursor(&hidden, 1.3).rgba, [0, 0, 0, 0]);
    }
    use winit::keyboard::NamedKey;

    fn ch(c: &str) -> Key {
        Key::Character(c.into())
    }

    #[test]
    fn printable_characters_go_as_text() {
        let none = ModifiersState::empty();
        assert_eq!(
            as_text(&ch("z"), Some("z"), none),
            TextKey::Text("z".into())
        );
        assert_eq!(
            as_text(&ch("Ä"), Some("Ä"), ModifiersState::SHIFT),
            TextKey::Text("Ä".into())
        );
        // AltGr+Q on a German Windows keyboard.
        let altgr = ModifiersState::CONTROL | ModifiersState::ALT;
        assert_eq!(
            as_text(&ch("@"), Some("@"), altgr),
            TextKey::Text("@".into())
        );
    }

    #[test]
    fn shortcuts_and_special_keys_go_as_keys() {
        let none = ModifiersState::empty();
        assert_eq!(
            as_text(&ch("c"), Some("\u{3}"), ModifiersState::CONTROL),
            TextKey::Key
        );
        assert_eq!(
            as_text(&ch("c"), Some("c"), ModifiersState::SUPER),
            TextKey::Key
        );
        if !cfg!(target_os = "macos") {
            assert_eq!(
                as_text(&ch("c"), Some("c"), ModifiersState::ALT),
                TextKey::Key
            );
        }
        assert_eq!(
            as_text(&Key::Named(NamedKey::Enter), Some("\r"), none),
            TextKey::Key
        );
        assert_eq!(
            as_text(&Key::Named(NamedKey::Backspace), Some("\u{8}"), none),
            TextKey::Key
        );
        assert_eq!(
            as_text(&Key::Named(NamedKey::ArrowLeft), None, none),
            TextKey::Key
        );
        assert_eq!(
            as_text(&Key::Named(NamedKey::Space), Some(" "), none),
            TextKey::Key
        );
    }

    #[test]
    fn dead_keys_wait_for_the_composed_character() {
        let none = ModifiersState::empty();
        assert_eq!(as_text(&Key::Dead(Some('^')), None, none), TextKey::Dead);
        assert_eq!(
            as_text(&ch("ê"), Some("ê"), none),
            TextKey::Text("ê".into())
        );
    }
}
