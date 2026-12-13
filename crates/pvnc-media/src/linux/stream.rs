//! Screen capture on X11 (MIT-SHM, cursor via XFixes).

use std::os::fd::{FromRawFd, OwnedFd};

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;
use x11rb::connection::Connection;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use crate::soft::convert::blend_cursor;
use crate::soft::{Capturer, HostStream};
use crate::{EncodedFrame, StreamConfig};

impl HostStream {
    /// Start capturing and encoding. Encoded frames arrive on the returned channel.
    pub fn start(cfg: &StreamConfig) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
            bail!(
                "Diese Sitzung läuft unter Wayland. Bildschirmfreigabe geht unter Linux bisher nur \
                 in einer X11-Sitzung (beim Anmelden „Xorg“ bzw. „X11“ wählen)."
            );
        }
        Self::start_with(Capture::open, cfg)
    }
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
    fn open() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None).context(
            "keine X11-Anzeige gefunden (Variable DISPLAY fehlt oder der X-Server ist nicht erreichbar)",
        )?;
        let screen = &conn.setup().roots[screen_num];
        let (root, width, height) = (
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
}

impl Capturer for Capture {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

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
