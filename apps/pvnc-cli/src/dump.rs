//! `PVNC_VNC_DUMP=<folder>`: keep what a VNC target sends, for finding picture errors.
//! The first picture is saved whole, then the changed area of each update as PNG,
//! named with its number, time and position, plus `updates.txt` listing every
//! rectangle and its encoding. Stops after [`MAX`] updates.

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Instant;

use pvnc_rfb::{Framebuffer, Rect};

const MAX: usize = 600;

pub struct Dumper {
    tx: Option<SyncSender<Job>>,
    start: Instant,
    count: usize,
    list: std::fs::File,
    dir: Option<PathBuf>,
}

struct Job {
    path: PathBuf,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Dumper {
    pub fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("PVNC_VNC_DUMP")?);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("PVNC_VNC_DUMP: {}: {e}", dir.display());
            return None;
        }
        let list = std::fs::File::create(dir.join("updates.txt")).ok()?;
        // Writing PNGs is slow: a separate thread, and the session waits for it
        // rather than losing pictures.
        let (tx, rx) = sync_channel::<Job>(16);
        std::thread::spawn(move || {
            for j in rx {
                if let Err(e) = image::save_buffer(
                    &j.path,
                    &j.rgba,
                    j.width,
                    j.height,
                    image::ExtendedColorType::Rgba8,
                ) {
                    tracing::warn!("{}: {e}", j.path.display());
                }
            }
        });
        tracing::info!(
            "Saving the first {MAX} picture updates in {}",
            dir.display()
        );
        let mut d = Self {
            tx: Some(tx),
            start: Instant::now(),
            count: 0,
            list,
            dir: Some(dir),
        };
        let _ = writeln!(d.list, "# number  ms  bytes  rectangles (x,y wxh encoding)");
        Some(d)
    }

    /// One update arrived: note its rectangles and save the changed area.
    pub fn update(&mut self, fb: &Framebuffer, damage: Rect, rects: &[(Rect, i32)], bytes: u64) {
        let (Some(tx), Some(dir)) = (&self.tx, &self.dir) else {
            return;
        };
        let ms = self.start.elapsed().as_millis();
        let n = self.count;
        let list: Vec<String> = rects
            .iter()
            .map(|(r, e)| format!("{},{} {}x{} {e}", r.x, r.y, r.w, r.h))
            .collect();
        let _ = writeln!(self.list, "{n:04}  {ms:6}  {bytes:10}  {}", list.join("; "));
        let area = if n == 0 {
            Rect {
                x: 0,
                y: 0,
                w: fb.width(),
                h: fb.height(),
            }
        } else {
            damage
        };
        if !area.is_empty() {
            let mut rgba = Vec::with_capacity(area.w as usize * area.h as usize * 4);
            let row = fb.width() as usize * 4;
            for y in area.y as usize..(area.y + area.h) as usize {
                let line = &fb.data()[y * row + area.x as usize * 4..][..area.w as usize * 4];
                for p in line.as_chunks::<4>().0 {
                    rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
                }
            }
            let name = format!(
                "{n:04}_{ms:06}ms_x{}_y{}_{}x{}.png",
                area.x, area.y, area.w, area.h
            );
            let _ = tx.send(Job {
                path: dir.join(name),
                width: area.w as u32,
                height: area.h as u32,
                rgba,
            });
        }
        self.count += 1;
        if self.count >= MAX {
            self.tx = None;
            tracing::info!("PVNC_VNC_DUMP: {MAX} updates saved, no more");
        }
    }
}
