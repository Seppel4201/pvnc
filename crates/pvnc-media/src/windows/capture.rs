//! Screen capture with DXGI Desktop Duplication (primary monitor), including the
//! mouse pointer, which duplication delivers separately from the desktop image.

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::Interface;

use crate::soft::{Capturer, HostStream};
use crate::{EncodedFrame, StreamConfig};

impl HostStream {
    /// Start capturing and encoding. Encoded frames arrive on the returned channel.
    pub fn start(cfg: &StreamConfig) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        Self::start_with(Capture::open, cfg)
    }
}

const POINTER_MONOCHROME: u32 = 1;
const POINTER_COLOR: u32 = 2;
const POINTER_MASKED_COLOR: u32 = 4;

struct Pointer {
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    shape: Vec<u8>,
    x: i32,
    y: i32,
    visible: bool,
}

pub struct Capture {
    adapter: IDXGIAdapter1,
    output_index: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: usize,
    height: usize,
    /// Last desktop image without the pointer.
    desktop: Vec<u8>,
    /// Desktop with the pointer drawn in (what `grab` returns).
    frame: Vec<u8>,
    pointer: Pointer,
}

impl Capture {
    fn open() -> Result<Self> {
        // Desktop duplication delivers physical pixels; DPI awareness keeps the
        // process's view of the desktop consistent with that. Fails harmlessly if set.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let (adapter, output_index) = primary_output()?;
        let (device, context) = create_device(&adapter)?;
        let (dup, width, height) = duplicate(&adapter, output_index, &device)?;
        let staging = staging_texture(&device, width, height)?;
        let len = width * height * 4;
        Ok(Self {
            adapter,
            output_index,
            device,
            context,
            dup,
            staging,
            width,
            height,
            desktop: vec![0; len],
            frame: vec![0; len],
            pointer: Pointer {
                info: Default::default(),
                shape: Vec::new(),
                x: 0,
                y: 0,
                visible: false,
            },
        })
    }

    /// Pull the next update (desktop and/or pointer), if any.
    fn update(&mut self) -> Result<()> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { self.dup.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
            Err(e) => {
                // Access lost: mode change, UAC prompt, lock screen, fullscreen switch.
                tracing::debug!("Desktop Duplication neu anlegen: {e}");
                return self.reopen();
            }
        }
        let res = self.read_frame(&info, resource);
        unsafe {
            let _ = self.dup.ReleaseFrame();
        }
        res
    }

    fn read_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        res: Option<IDXGIResource>,
    ) -> Result<()> {
        if info.LastPresentTime != 0
            && let Some(res) = res
        {
            let tex: ID3D11Texture2D = res.cast()?;
            unsafe {
                self.context.CopyResource(&self.staging, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let pitch = mapped.RowPitch as usize;
                let src =
                    std::slice::from_raw_parts(mapped.pData as *const u8, pitch * self.height);
                let row = self.width * 4;
                for (y, dst) in self.desktop.chunks_exact_mut(row).enumerate() {
                    dst.copy_from_slice(&src[y * pitch..y * pitch + row]);
                }
                self.context.Unmap(&self.staging, 0);
            }
        }
        if info.LastMouseUpdateTime != 0 {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            self.pointer.x = info.PointerPosition.Position.x;
            self.pointer.y = info.PointerPosition.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            let mut shape = vec![0u8; info.PointerShapeBufferSize as usize];
            let mut needed = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            unsafe {
                self.dup.GetFramePointerShape(
                    shape.len() as u32,
                    shape.as_mut_ptr().cast(),
                    &mut needed,
                    &mut shape_info,
                )?;
            }
            self.pointer.info = shape_info;
            self.pointer.shape = shape;
        }
        Ok(())
    }

    fn reopen(&mut self) -> Result<()> {
        // The desktop may be unavailable for a moment (e.g. secure desktop); keep the
        // last image until duplication works again.
        let (dup, w, h) = match duplicate(&self.adapter, self.output_index, &self.device) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("Desktop Duplication noch nicht verfügbar: {e:#}");
                std::thread::sleep(std::time::Duration::from_millis(100));
                return Ok(());
            }
        };
        if (w, h) != (self.width, self.height) {
            bail!(
                "Bildschirmauflösung geändert ({}x{} -> {w}x{h}), Sitzung wird neu aufgebaut",
                self.width,
                self.height
            );
        }
        self.dup = dup;
        Ok(())
    }
}

impl Capturer for Capture {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn grab(&mut self, cursor: bool) -> Result<&[u8]> {
        self.update()?;
        self.frame.copy_from_slice(&self.desktop);
        if cursor && self.pointer.visible && !self.pointer.shape.is_empty() {
            draw_pointer(&mut self.frame, self.width, self.height, &self.pointer);
        }
        Ok(&self.frame)
    }
}

/// The adapter output showing the primary monitor (desktop origin at 0,0), so that
/// absolute mouse coordinates from SendInput line up with the captured image.
fn primary_output() -> Result<(IDXGIAdapter1, u32)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut first = None;
    for a in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(a) }) else {
            break;
        };
        for o in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else {
                break;
            };
            let desc = unsafe { output.GetDesc()? };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            if (r.left, r.top) == (0, 0) {
                return Ok((adapter, o));
            }
            first.get_or_insert((adapter.clone(), o));
        }
    }
    first.context("kein Bildschirm gefunden")
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("Direct3D 11 nicht verfügbar")?;
    }
    Ok((
        device.context("kein D3D11-Gerät")?,
        context.context("kein D3D11-Kontext")?,
    ))
}

fn duplicate(
    adapter: &IDXGIAdapter1,
    output_index: u32,
    device: &ID3D11Device,
) -> Result<(IDXGIOutputDuplication, usize, usize)> {
    let output: IDXGIOutput1 = unsafe { adapter.EnumOutputs(output_index)?.cast()? };
    let dup = unsafe { output.DuplicateOutput(device) }.context(
        "Bildschirmaufnahme nicht möglich (Desktop Duplication). Läuft pvnc in einer \
         Remote-Desktop-Sitzung oder ist der Bildschirm gesperrt?",
    )?;
    let desc = unsafe { dup.GetDesc() };
    if desc.ModeDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        bail!(
            "nicht unterstütztes Bildformat {:?} (HDR aktiv?)",
            desc.ModeDesc.Format
        );
    }
    Ok((
        dup,
        desc.ModeDesc.Width as usize,
        desc.ModeDesc.Height as usize,
    ))
}

fn staging_texture(device: &ID3D11Device, w: usize, h: usize) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w as u32,
        Height: h as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.context("Staging-Textur")
}

/// Draw the pointer shape into a BGRX frame (all three DXGI pointer types).
fn draw_pointer(frame: &mut [u8], fw: usize, fh: usize, p: &Pointer) {
    let info = &p.info;
    let (w, pitch) = (info.Width as usize, info.Pitch as usize);
    let h = if info.Type == POINTER_MONOCHROME {
        info.Height as usize / 2 // AND mask on top, XOR mask below
    } else {
        info.Height as usize
    };
    for y in 0..h {
        let fy = p.y + y as i32;
        if fy < 0 || fy as usize >= fh {
            continue;
        }
        for x in 0..w {
            let fx = p.x + x as i32;
            if fx < 0 || fx as usize >= fw {
                continue;
            }
            let o = (fy as usize * fw + fx as usize) * 4;
            let px = &mut frame[o..o + 3];
            match info.Type {
                POINTER_MONOCHROME => {
                    let bit = |row: usize| (p.shape[row * pitch + x / 8] >> (7 - x % 8)) & 1;
                    let (and, xor) = (bit(y), bit(y + h));
                    match (and, xor) {
                        (0, 0) => px.fill(0),
                        (0, _) => px.fill(255),
                        (_, 0) => {}
                        _ => px.iter_mut().for_each(|c| *c = !*c),
                    }
                }
                POINTER_COLOR => {
                    let s = &p.shape[y * pitch + x * 4..][..4];
                    let a = s[3] as u32;
                    for i in 0..3 {
                        px[i] = ((s[i] as u32 * a + px[i] as u32 * (255 - a)) / 255) as u8;
                    }
                }
                POINTER_MASKED_COLOR => {
                    let s = &p.shape[y * pitch + x * 4..][..4];
                    if s[3] == 0 {
                        px.copy_from_slice(&s[..3]);
                    } else {
                        for i in 0..3 {
                            px[i] ^= s[i];
                        }
                    }
                }
                _ => {}
            }
        }
    }
}
