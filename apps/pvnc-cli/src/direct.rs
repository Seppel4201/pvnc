//! Direct connection: control a computer through the screen sharing built into its
//! operating system (macOS Screen Sharing over VNC). Nothing of ours runs there; the
//! login is the target's own account.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use pvnc_proto::InputEvent;
use pvnc_proto::input::MouseButton;
use pvnc_rfb::{Input, keysym};
use pvnc_viewer::{Damage, KeyboardMode, Pixels, Source, Stats, ViewerEvent, ViewerOptions};

/// How long connecting and logging in may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Connect, open the window and block until it is closed. Must run on the main thread.
pub fn view(addr: &str, user: &str, password: &str, keyboard: KeyboardMode) -> Result<()> {
    let conn =
        pvnc_rfb::connect(addr, user, password, CONNECT_TIMEOUT).map_err(|e| explain(addr, e))?;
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
        std::thread::Builder::new()
            .name("pvnc-vnc".into())
            .spawn(move || {
                let r = conn.run(|u| {
                    let d = u.damage;
                    pixels.update(
                        u.fb.width() as u32,
                        u.fb.height() as u32,
                        u.fb.data(),
                        Damage {
                            x: d.x as u32,
                            y: d.y as u32,
                            w: d.w as u32,
                            h: d.h as u32,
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
