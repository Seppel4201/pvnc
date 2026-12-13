//! H.264 decoding with the Media Foundation decoder MFT in low-latency mode.

use anyhow::{Context, Result, bail};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

use crate::Nv12Frame;

pub struct H264Decoder {
    mft: IMFTransform,
    out_width: u32,
    out_height: u32,
    display: (u32, u32),
    provides_samples: bool,
    out_size: u32,
    pts: i64,
}

// SAFETY: the decoder is created and used on one thread at a time (the presenter thread);
// the MFT is free-threaded and COM is initialized as MTA.
unsafe impl Send for H264Decoder {}

impl H264Decoder {
    /// `width`/`height`: visible size announced by the host (crops decoder padding).
    pub fn new(width: u32, height: u32) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("H.264-Decoder fehlt")?;
            if let Ok(attrs) = mft.GetAttributes() {
                // Output each frame as soon as it is decoded (no reorder buffering).
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            mft.SetInputType(0, &input, 0).context("SetInputType")?;

            let mut dec = Self {
                mft,
                out_width: width,
                out_height: height,
                display: (width, height),
                provides_samples: false,
                out_size: 0,
                pts: 0,
            };
            dec.negotiate_output()?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(dec)
        }
    }

    fn negotiate_output(&mut self) -> Result<()> {
        unsafe {
            let mut i = 0;
            loop {
                let ty = match self.mft.GetOutputAvailableType(0, i) {
                    Ok(t) => t,
                    Err(_) => bail!("Decoder bietet kein NV12 an"),
                };
                if ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &ty, 0).context("SetOutputType")?;
                    if let Ok(size) = ty.GetUINT64(&MF_MT_FRAME_SIZE) {
                        self.out_width = (size >> 32) as u32;
                        self.out_height = size as u32;
                    }
                    break;
                }
                i += 1;
            }
            let info = self.mft.GetOutputStreamInfo(0)?;
            self.provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;
            self.out_size = info.cbSize;
            Ok(())
        }
    }

    /// Decode one Annex-B access unit. Returns the decoded frames (usually 0 or 1).
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Vec<Nv12Frame>> {
        unsafe {
            let buf = MFCreateMemoryBuffer(annexb.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), p, annexb.len());
            buf.Unlock()?;
            buf.SetCurrentLength(annexb.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.pts)?;
            self.pts += 166_667; // 60 fps in 100 ns units; only used for ordering
            self.mft
                .ProcessInput(0, &sample, 0)
                .context("ProcessInput")?;

            let mut frames = Vec::new();
            loop {
                let out_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(self.out_size.max(1))?)?;
                    Some(s)
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(out_sample),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.mft.ProcessOutput(0, &mut out, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut out[0].pEvents));
                match res {
                    Ok(()) => {
                        if let Some(s) = sample {
                            frames.push(self.read_frame(&s)?);
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.negotiate_output()?;
                        continue;
                    }
                    Err(e) => return Err(e).context("ProcessOutput"),
                }
            }
            Ok(frames)
        }
    }

    unsafe fn read_frame(&self, sample: &IMFSample) -> Result<Nv12Frame> {
        unsafe {
            let buf = sample.ConvertToContiguousBuffer()?;
            let (w, h) = (self.out_width, self.out_height);
            // Prefer the 2D interface: it reports the real pitch.
            let (data, pitch) = if let Ok(b2) = windows::core::Interface::cast::<IMF2DBuffer>(&buf)
            {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut scan0, &mut pitch)?;
                let pitch = pitch.unsigned_abs();
                let len = (pitch * h + pitch * h.div_ceil(2)) as usize;
                let data = std::slice::from_raw_parts(scan0, len).to_vec();
                b2.Unlock2D()?;
                (data, pitch)
            } else {
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p, len as usize).to_vec();
                buf.Unlock()?;
                (data, w)
            };
            Ok(Nv12Frame {
                width: self.display.0.min(w),
                height: self.display.1.min(h),
                pitch,
                coded_height: h,
                data,
            })
        }
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = MFShutdown();
        }
    }
}
