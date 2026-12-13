//! Viewer-side presentation on macOS.
//!
//! `AVSampleBufferDisplayLayer` decodes H.264 in hardware and composites the result
//! directly into the window. Every frame is marked "display immediately", so there is no
//! jitter buffer and no extra copy between decoder and screen.

#![allow(deprecated)] // enqueue/flush on the layer itself keeps macOS 12/13 support.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use anyhow::{Result, bail};
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRenderingStatus,
    AVSampleBufferDisplayLayer,
};
use objc2_core_foundation::{
    CFBoolean, CFDictionarySetValue, CFMutableDictionary, CFRetained, CFString,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMSampleAttachmentKey_DisplayImmediately,
};
use objc2_quartz_core::{CAAutoresizingMask, CALayer};

use crate::annexb::{h264_nal_type, split_annexb};

pub struct VideoLayer {
    layer: Retained<AVSampleBufferDisplayLayer>,
    format: Option<CFRetained<CMFormatDescription>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

// SAFETY: AVSampleBufferDisplayLayer's enqueue/flush may be called from a background
// thread; layout changes happen on the main thread in `attach`.
unsafe impl Send for VideoLayer {}

impl VideoLayer {
    /// Create the layer and add it to `view` (an `NSView*`). Call on the main thread.
    ///
    /// # Safety
    /// `view` must be a valid `NSView` pointer that outlives the layer.
    pub unsafe fn attach(view: *mut c_void) -> Result<Self> {
        let Some(view) = (unsafe { (view as *mut NSView).as_ref() }) else {
            bail!("no NSView")
        };
        view.setWantsLayer(true);
        let Some(root) = view.layer() else {
            bail!("view has no layer")
        };
        let layer = unsafe { AVSampleBufferDisplayLayer::new() };
        unsafe {
            if let Some(g) = AVLayerVideoGravityResizeAspect {
                layer.setVideoGravity(g);
            }
            let as_layer: &CALayer = &layer;
            as_layer.setFrame(root.bounds());
            as_layer.setAutoresizingMask(
                CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
            );
            root.addSublayer(as_layer);
        }
        Ok(Self {
            layer,
            format: None,
            sps: Vec::new(),
            pps: Vec::new(),
        })
    }

    /// Show one Annex-B access unit. Returns `false` if the decoder failed and a
    /// keyframe is needed.
    pub fn enqueue(&mut self, annexb: &[u8]) -> bool {
        let nals = split_annexb(annexb);
        let mut sps = None;
        let mut pps = None;
        let mut avcc = Vec::with_capacity(annexb.len() + 16);
        for nal in &nals {
            match h264_nal_type(nal) {
                7 => sps = Some(*nal),
                8 => pps = Some(*nal),
                9 => {} // access unit delimiter
                _ => {
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        if let (Some(s), Some(p)) = (sps, pps)
            && (s != self.sps.as_slice() || p != self.pps.as_slice() || self.format.is_none())
        {
            match unsafe { format_from_params(s, p) } {
                Some(f) => {
                    self.format = Some(f);
                    self.sps = s.to_vec();
                    self.pps = p.to_vec();
                    unsafe { self.layer.flush() };
                }
                None => return false,
            }
        }
        let Some(format) = &self.format else {
            return false;
        };
        if avcc.is_empty() {
            return true;
        }
        unsafe {
            if self.layer.status() == AVQueuedSampleBufferRenderingStatus::Failed
                || self.layer.requiresFlushToResumeDecoding()
            {
                tracing::warn!("decoder failed, flushing");
                self.layer.flush();
                return false;
            }
            match sample_from_avcc(&avcc, format) {
                Some(sample) => {
                    self.layer.enqueueSampleBuffer(&sample);
                    true
                }
                None => false,
            }
        }
    }
}

unsafe fn format_from_params(sps: &[u8], pps: &[u8]) -> Option<CFRetained<CMFormatDescription>> {
    unsafe {
        let ptrs = [NonNull::from(&sps[0]), NonNull::from(&pps[0])];
        let sizes = [sps.len(), pps.len()];
        let mut out: *const CMFormatDescription = ptr::null();
        let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            2,
            NonNull::new_unchecked(ptrs.as_ptr().cast_mut()),
            NonNull::new_unchecked(sizes.as_ptr().cast_mut()),
            4,
            NonNull::from(&mut out),
        );
        if status != 0 || out.is_null() {
            tracing::warn!(status, "bad SPS/PPS");
            return None;
        }
        Some(CFRetained::from_raw(NonNull::new_unchecked(out.cast_mut())))
    }
}

unsafe fn sample_from_avcc(
    avcc: &[u8],
    format: &CMFormatDescription,
) -> Option<CFRetained<CMSampleBuffer>> {
    unsafe {
        let mut block: *mut CMBlockBuffer = ptr::null_mut();
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            avcc.len(),
            None,
            ptr::null(),
            0,
            avcc.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        if status != 0 || block.is_null() {
            return None;
        }
        let block = CFRetained::from_raw(NonNull::new_unchecked(block));
        if CMBlockBuffer::replace_data_bytes(
            NonNull::new_unchecked(avcc.as_ptr() as *mut c_void),
            &block,
            0,
            avcc.len(),
        ) != 0
        {
            return None;
        }
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        let size = avcc.len();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            ptr::null(),
            1,
            &size,
            NonNull::from(&mut sample),
        );
        if status != 0 || sample.is_null() {
            return None;
        }
        let sample = CFRetained::from_raw(NonNull::new_unchecked(sample));
        if let Some(arr) = sample.sample_attachments_array(true)
            && arr.count() > 0
        {
            let dict = arr.value_at_index(0) as *mut CFMutableDictionary;
            let key: &CFString = kCMSampleAttachmentKey_DisplayImmediately;
            CFDictionarySetValue(
                Some(&*dict),
                (key as *const CFString).cast(),
                (CFBoolean::new(true) as *const CFBoolean).cast(),
            );
        }
        Some(sample)
    }
}
