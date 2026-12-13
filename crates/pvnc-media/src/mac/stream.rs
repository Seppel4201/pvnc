//! Capture with ScreenCaptureKit, encode with VideoToolbox.
//!
//! ScreenCaptureKit delivers NV12 IOSurface-backed pixel buffers only when the screen
//! changes; they go straight into the hardware encoder without any copy. The encoder runs
//! in low-latency mode (no B-frames, no lookahead) and keyframes are produced on demand.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use bytes::Bytes;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_H264,
};
use objc2_core_video::{CVImageBuffer, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSession, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_High_AutoLevel,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::annexb::{avcc_to_annexb, push_nal};
use crate::{EncodedFrame, StreamConfig, fit_size};

/// A display that can be captured.
#[derive(Debug, Clone)]
pub struct DisplayInfo {
    pub id: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub is_main: bool,
}

/// State shared between the capture callback, the encoder callback and the handle.
struct Shared {
    session: Mutex<Option<CFRetained<VTCompressionSession>>>,
    /// Most recent captured frame, re-encoded when a keyframe is requested while the
    /// screen is static (ScreenCaptureKit sends nothing when nothing changes).
    last_frame: Mutex<Option<CFRetained<CVImageBuffer>>>,
    force_keyframe: AtomicBool,
    frames_tx: mpsc::Sender<EncodedFrame>,
    start: Instant,
    dropped: AtomicU32,
}

// SAFETY: VTCompressionSession may be used from any thread (calls are serialized by the
// mutex anyway) and CoreFoundation retain/release on CVPixelBuffer is thread safe.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn encode(&self, image: &CVImageBuffer, force_key: bool) {
        let guard = self.session.lock();
        let Some(session) = guard.as_ref() else {
            return;
        };
        let pts_us = self.start.elapsed().as_micros() as i64;
        let pts = unsafe { CMTime::new(pts_us, 1_000_000) };
        let duration = unsafe { CMTime::new(0, 0) }; // kCMTimeInvalid
        let props = force_key.then(|| {
            let key: &CFString = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            CFDictionary::<CFString, CFType>::from_slices(&[key], &[CFBoolean::new(true).as_ref()])
        });
        let status = unsafe {
            session.encode_frame(
                image,
                pts,
                duration,
                props.as_deref().map(|d| d.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            tracing::warn!(status, "VTCompressionSessionEncodeFrame failed");
        }
    }

    fn on_captured(&self, image: CFRetained<CVImageBuffer>) {
        let force = self.force_keyframe.swap(false, Ordering::AcqRel);
        self.encode(&image, force);
        *self.last_frame.lock() = Some(image);
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; we do not implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "PvncStreamOutput"]
    #[ivars = Arc<Shared>]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // Idle / blank status frames carry no image buffer.
            if let Some(image) = unsafe { sample.image_buffer() } {
                self.ivars().on_captured(image);
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            tracing::error!("screen capture stopped: {}", error.localizedDescription());
        }
    }
);

impl StreamOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

/// VideoToolbox output callback. `refcon` is a pointer to `Shared` kept alive by `HostStream`.
unsafe extern "C-unwind" fn vt_output(
    refcon: *mut c_void,
    _source_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    let shared = unsafe { &*(refcon as *const Shared) };
    if status != 0 || sample.is_null() {
        tracing::warn!(status, "encoder returned no frame");
        return;
    }
    let sample = unsafe { &*sample };
    match unsafe { annexb_from_sample(sample) } {
        Some(frame) => {
            if shared.frames_tx.try_send(frame).is_err() {
                // Network is slower than the encoder; dropping keeps latency bounded.
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                shared.force_keyframe.store(true, Ordering::Release);
            }
        }
        None => tracing::warn!("could not read encoded frame"),
    }
}

unsafe fn annexb_from_sample(sample: &CMSampleBuffer) -> Option<EncodedFrame> {
    unsafe {
        let keyframe = match sample.sample_attachments_array(false) {
            Some(arr) if arr.count() > 0 => {
                let dict = arr.value_at_index(0) as *const CFDictionary;
                let not_sync: &CFString = kCMSampleAttachmentKey_NotSync;
                !(*dict).contains_ptr_key((not_sync as *const CFString).cast())
            }
            _ => true,
        };
        let block = sample.data_buffer()?;
        let len = block.data_length();
        let mut avcc = vec![0u8; len];
        if block.copy_data_bytes(0, len, NonNull::new(avcc.as_mut_ptr().cast())?) != 0 {
            return None;
        }

        let mut out = Vec::with_capacity(len + 64);
        let mut nal_len_size: i32 = 4;
        if keyframe {
            let desc = sample.format_description()?;
            let mut count = 0usize;
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_len_size,
            );
            for i in 0..count {
                let mut p: *const u8 = ptr::null();
                let mut size = 0usize;
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &desc,
                    i,
                    &mut p,
                    &mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) == 0
                {
                    push_nal(std::slice::from_raw_parts(p, size), &mut out);
                }
            }
        }
        if !avcc_to_annexb(&avcc, nal_len_size as usize, &mut out) {
            return None;
        }
        let pts = sample.presentation_time_stamp();
        Some(EncodedFrame {
            data: Bytes::from(out),
            keyframe,
            pts_us: pts.value.max(0) as u64,
        })
    }
}

fn set_prop(session: &VTCompressionSession, key: &CFString, value: &CFType) {
    let vt: &VTSession = session.as_ref();
    let status = unsafe { VTSessionSetProperty(vt, key, Some(value)) };
    if status != 0 {
        tracing::debug!(status, key = %key, "VTSessionSetProperty not supported");
    }
}

fn create_encoder(
    shared: &Arc<Shared>,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<CFRetained<VTCompressionSession>> {
    unsafe {
        let low_latency: &CFString = kVTVideoEncoderSpecification_EnableLowLatencyRateControl;
        let spec = CFDictionary::<CFString, CFType>::from_slices(
            &[low_latency],
            &[CFBoolean::new(true).as_ref()],
        );
        let mut session: *mut VTCompressionSession = ptr::null_mut();
        let status = VTCompressionSession::create(
            None,
            width as i32,
            height as i32,
            kCMVideoCodecType_H264,
            Some(spec.as_opaque()),
            None,
            None,
            Some(vt_output),
            Arc::as_ptr(shared) as *mut c_void,
            NonNull::from(&mut session),
        );
        if status != 0 || session.is_null() {
            bail!("VTCompressionSessionCreate failed ({status})");
        }
        let session = CFRetained::from_raw(NonNull::new_unchecked(session));
        let t = CFBoolean::new(true);
        let f = CFBoolean::new(false);
        set_prop(&session, kVTCompressionPropertyKey_RealTime, t.as_ref());
        set_prop(
            &session,
            kVTCompressionPropertyKey_AllowFrameReordering,
            f.as_ref(),
        );
        set_prop(
            &session,
            kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            t.as_ref(),
        );
        set_prop(
            &session,
            kVTCompressionPropertyKey_ProfileLevel,
            kVTProfileLevel_H264_High_AutoLevel.as_ref(),
        );
        set_prop(
            &session,
            kVTCompressionPropertyKey_AverageBitRate,
            CFNumber::new_i32(bitrate as i32).as_ref(),
        );
        set_prop(
            &session,
            kVTCompressionPropertyKey_ExpectedFrameRate,
            CFNumber::new_i32(fps as i32).as_ref(),
        );
        // Periodic refresh every 10 s as a safety net; losses trigger keyframes immediately.
        set_prop(
            &session,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            CFNumber::new_i32((fps * 10) as i32).as_ref(),
        );
        session.prepare_to_encode_frames();
        Ok(session)
    }
}

/// Fetch shareable content synchronously (ScreenCaptureKit only has a callback API).
fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let res = if let Some(c) = unsafe { Retained::retain(content) } {
                Ok(c)
            } else if let Some(e) = unsafe { error.as_ref() } {
                Err(anyhow!(
                    "{} (Bildschirmaufnahme-Berechtigung erteilt?)",
                    e.localizedDescription()
                ))
            } else {
                Err(anyhow!("no shareable content"))
            };
            let _ = tx.send(res);
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    rx.recv_timeout(Duration::from_secs(10))
        .context("ScreenCaptureKit timeout")?
}

fn pixel_size(display_id: u32) -> Option<(u32, u32)> {
    let mode = CGDisplayCopyDisplayMode(display_id)?;
    Some((
        CGDisplayMode::pixel_width(Some(&mode)) as u32,
        CGDisplayMode::pixel_height(Some(&mode)) as u32,
    ))
}

pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    let content = shareable_content()?;
    let main = CGMainDisplayID();
    let displays = unsafe { content.displays() };
    Ok(displays
        .iter()
        .map(|d| {
            let id = unsafe { d.displayID() };
            let (w, h) = pixel_size(id)
                .unwrap_or((unsafe { d.width() } as u32, unsafe { d.height() } as u32));
            DisplayInfo {
                id,
                width_px: w,
                height_px: h,
                is_main: id == main,
            }
        })
        .collect())
}

/// A running capture + encode pipeline. Dropping it stops capture.
pub struct HostStream {
    shared: Arc<Shared>,
    stream: Retained<SCStream>,
    _output: Retained<StreamOutput>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
    pub width: u32,
    pub height: u32,
    pub display_id: u32,
}

// SAFETY: SCStream is thread safe for start/stop; all mutable state is behind locks.
unsafe impl Send for HostStream {}
unsafe impl Sync for HostStream {}

impl HostStream {
    /// Start capturing and encoding. Encoded frames arrive on the returned channel.
    pub fn start(cfg: &StreamConfig) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        let content = shareable_content()?;
        let displays = unsafe { content.displays() };
        let wanted = cfg.display_id.unwrap_or_else(|| CGMainDisplayID());
        let display: Retained<SCDisplay> = displays
            .iter()
            .find(|d| unsafe { d.displayID() } == wanted)
            .or_else(|| displays.firstObject())
            .context("kein Bildschirm gefunden")?;
        let display_id = unsafe { display.displayID() };
        let (pw, ph) =
            pixel_size(display_id).unwrap_or((unsafe { display.width() } as u32, unsafe {
                display.height()
            }
                as u32));
        let (width, height) = fit_size(pw, ph, cfg.max_width, cfg.max_height);

        let (frames_tx, frames_rx) = mpsc::channel(4);
        let shared = Arc::new(Shared {
            session: Mutex::new(None),
            last_frame: Mutex::new(None),
            force_keyframe: AtomicBool::new(true),
            frames_tx,
            start: Instant::now(),
            dropped: AtomicU32::new(0),
        });
        *shared.session.lock() = Some(create_encoder(
            &shared,
            width,
            height,
            cfg.fps,
            cfg.bitrate_bps,
        )?);

        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            );
            let config = SCStreamConfiguration::new();
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            config.setMinimumFrameInterval(CMTime::new(1, cfg.fps as i32));
            config.setShowsCursor(cfg.show_cursor);
            config.setQueueDepth(3);

            let output = StreamOutput::new(shared.clone());
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            );
            let queue = DispatchQueue::new("de.pvnc.capture", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("addStreamOutput: {}", e.localizedDescription()))?;

            let (tx, rx) = std::sync::mpsc::channel();
            let done = RcBlock::new(move |error: *mut NSError| {
                let _ = tx.send(error.as_ref().map(|e| e.localizedDescription().to_string()));
            });
            stream.startCaptureWithCompletionHandler(Some(&done));
            if let Some(err) = rx
                .recv_timeout(Duration::from_secs(10))
                .context("startCapture timeout")?
            {
                bail!("Bildschirmaufnahme fehlgeschlagen: {err}");
            }

            tracing::info!(display_id, width, height, fps = cfg.fps, "capture started");
            Ok((
                Self {
                    shared,
                    stream,
                    _output: output,
                    _queue: queue,
                    width,
                    height,
                    display_id,
                },
                frames_rx,
            ))
        }
    }

    /// Produce a keyframe as soon as possible (next captured frame, or now if the screen is static).
    pub fn request_keyframe(&self) {
        let last = self.shared.last_frame.lock().clone();
        match last {
            Some(img) => self.shared.encode(&img, true),
            None => self.shared.force_keyframe.store(true, Ordering::Release),
        }
    }

    pub fn set_bitrate(&self, bps: u32) {
        if let Some(s) = self.shared.session.lock().as_ref() {
            set_prop(
                s,
                unsafe { kVTCompressionPropertyKey_AverageBitRate },
                CFNumber::new_i32(bps as i32).as_ref(),
            );
        }
    }

    /// Frames dropped because the consumer was too slow.
    pub fn dropped_frames(&self) -> u32 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for HostStream {
    fn drop(&mut self) {
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
        if let Some(s) = self.shared.session.lock().take() {
            unsafe { s.invalidate() };
        }
    }
}
