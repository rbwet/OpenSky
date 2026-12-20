//! VideoToolbox hardware encoder tuned for interactive latency.
//!
//! * Low-latency rate control (`EnableLowLatencyRateControl`): one frame in, one
//!   frame out, no lookahead.
//! * No frame reordering, so there are no B-frames and decode order == display order.
//! * Infinite GOP by default: keyframes are 10-50x larger than P-frames and
//!   every one is a latency spike on the wire, so they are produced only on
//!   demand (first frame, or when the receiver reports a broken chain).

use opensky_mac::cf::*;
use opensky_mac::cm::*;
use opensky_mac::cv::*;
use opensky_mac::vt::*;
use opensky_protocol::clock::now_us;
use opensky_protocol::msg::Codec;
use parking_lot::Mutex;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("could not create a {0:?} compression session (OSStatus {1})")]
    CreateSession(Codec, OSStatus),
    #[error("encoder rejected the frame (OSStatus {0})")]
    Encode(OSStatus),
    #[error("invalid encoder configuration: {0}")]
    Config(&'static str),
}

/// Which VideoToolbox rate controller to use. Both run with frame reordering
/// off and emit exactly one access unit per input frame; they differ in how
/// they spend time and bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateControl {
    /// `EnableLowLatencyRateControl`. Holds every frame close to its bit budget
    /// (it will drop a frame rather than overshoot), which keeps frames small
    /// and evenly sized on the wire. Costs a steady ~5.5 ms per 1080p frame on
    /// Apple Silicon regardless of content.
    #[default]
    LowLatency,
    /// The standard real-time controller, clamped with `DataRateLimits`. Encodes
    /// ~1.5-2.5 ms faster per frame when frames arrive at a steady cadence, but
    /// lets individual frames overshoot and slows down when the source is bursty.
    Classic,
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// Periodic keyframe interval in seconds. `None` (the default) means keyframes
    /// only on demand, which is what you want over a lossy low-latency link.
    pub keyframe_interval_s: Option<u32>,
    pub rate_control: RateControl,
}

/// Host-clock timestamps that ride along with a frame through the encoder.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameTimes {
    /// When the frame's content was composited (ScreenCaptureKit PTS).
    pub display_us: u64,
    /// When the capture callback handed us the frame.
    pub captured_us: u64,
    /// When the frame was submitted to the encoder (filled in by [`Encoder::encode`]).
    pub encode_start_us: u64,
}

/// One encoded access unit, borrowed for the duration of the output callback.
pub struct EncodedFrame<'a> {
    pub codec: Codec,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    /// SPS/PPS (H.264) or VPS/SPS/PPS (HEVC); populated on keyframes only.
    pub param_sets: &'a [&'a [u8]],
    /// AVCC: NAL units each prefixed with a 4-byte big-endian length.
    pub data: &'a [u8],
    pub times: FrameTimes,
    pub encode_end_us: u64,
}

type OutputFn = dyn FnMut(EncodedFrame<'_>) + Send;

struct CallbackCtx {
    codec: Codec,
    on_frame: Mutex<Box<OutputFn>>,
    dropped: AtomicU64,
    failed: AtomicU64,
    last_error: AtomicU32,
}

pub struct Encoder {
    session: CfOwned,
    // Boxed so its address is stable; VideoToolbox holds a raw pointer to it.
    ctx: *mut CallbackCtx,
    config: EncoderConfig,
    low_latency_rc: bool,
    hardware: Option<bool>,
}

// The session is thread-safe for the calls we make (encode from one thread,
// property changes from another), and `ctx` is only touched via atomics / a mutex.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

impl Encoder {
    /// Creates the session. `on_frame` runs on a VideoToolbox thread, once per
    /// encoded frame, in order; it should hand the bytes to the network and return.
    pub fn new(
        config: EncoderConfig,
        on_frame: impl FnMut(EncodedFrame<'_>) + Send + 'static,
    ) -> Result<Self, EncodeError> {
        if config.width == 0 || config.height == 0 || !config.width.is_multiple_of(2) || !config.height.is_multiple_of(2) {
            return Err(EncodeError::Config("width and height must be non-zero and even"));
        }
        if config.fps == 0 || config.bitrate_bps == 0 {
            return Err(EncodeError::Config("fps and bitrate must be non-zero"));
        }

        let ctx = Box::into_raw(Box::new(CallbackCtx {
            codec: config.codec,
            on_frame: Mutex::new(Box::new(on_frame)),
            dropped: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            last_error: AtomicU32::new(0),
        }));

        let codec_type = match config.codec {
            Codec::H264 => kCMVideoCodecType_H264,
            Codec::Hevc => kCMVideoCodecType_HEVC,
        };

        // Preference order: hardware + low-latency RC, then hardware without it
        // (older OS / HEVC on some machines), then whatever VideoToolbox offers.
        let attempts: &[(bool, bool)] = match config.rate_control {
            RateControl::LowLatency => &[(true, true), (true, false), (false, false)],
            RateControl::Classic => &[(true, false), (false, false)],
        };
        let mut session: VTCompressionSessionRef = std::ptr::null_mut();
        let mut status: OSStatus = 0;
        let mut low_latency_rc = false;
        let mut required_hw = false;
        for &(require_hw, low_latency) in attempts {
            let mut spec = CfDict::new();
            unsafe {
                spec.set_bool(kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, true);
                if require_hw {
                    spec.set_bool(kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, true);
                }
                if low_latency {
                    spec.set_bool(kVTVideoEncoderSpecification_EnableLowLatencyRateControl, true);
                }
                status = VTCompressionSessionCreate(
                    kCFAllocatorDefault,
                    config.width as i32,
                    config.height as i32,
                    codec_type,
                    spec.as_ptr(),
                    std::ptr::null(),
                    kCFAllocatorDefault,
                    Some(output_callback),
                    ctx as *mut c_void,
                    &mut session,
                );
            }
            if status == 0 && !session.is_null() {
                low_latency_rc = low_latency;
                required_hw = require_hw;
                break;
            }
            session = std::ptr::null_mut();
        }
        let session = match unsafe { CfOwned::from_owned(session) } {
            Some(s) => s,
            None => {
                drop(unsafe { Box::from_raw(ctx) });
                return Err(EncodeError::CreateSession(config.codec, status));
            }
        };

        // A session created with RequireHardwareAcceleratedVideoEncoder is
        // hardware by construction, even where the property below is unreadable.
        let hardware = required_hw.then_some(true);
        let mut enc = Encoder { session, ctx, config, low_latency_rc, hardware };
        enc.configure();
        unsafe { VTCompressionSessionPrepareToEncodeFrames(enc.session.as_mut_ptr()) };
        Ok(enc)
    }

    fn set(&self, name: &str, key: CFStringRef, value: CFTypeRef) -> bool {
        let rc = unsafe { VTSessionSetProperty(self.session.as_mut_ptr(), key, value) };
        if rc != 0 {
            tracing::debug!(property = name, status = rc, "encoder property not applied");
        }
        rc == 0
    }

    fn configure(&mut self) {
        let s = self.session.as_mut_ptr();
        unsafe {
            self.set("RealTime", kVTCompressionPropertyKey_RealTime, cf_bool(true));
            self.set("AllowFrameReordering", kVTCompressionPropertyKey_AllowFrameReordering, cf_bool(false));
            match self.config.codec {
                Codec::H264 => {
                    if !self.set("ProfileLevel", kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel) {
                        self.set("ProfileLevel", kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel);
                    }
                }
                Codec::Hevc => {
                    self.set("ProfileLevel", kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel);
                }
            }
            let fps = cf_i32(self.config.fps as i32);
            self.set("ExpectedFrameRate", kVTCompressionPropertyKey_ExpectedFrameRate, fps.as_ptr());
            // Zero frames of encoder-side delay: emit each frame as soon as it is coded.
            let zero = cf_i32(0);
            self.set("MaxFrameDelayCount", kVTCompressionPropertyKey_MaxFrameDelayCount, zero.as_ptr());
            self.set(
                "PrioritizeEncodingSpeedOverQuality",
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                cf_bool(true),
            );
            match self.config.keyframe_interval_s {
                Some(secs) if secs > 0 => {
                    let frames = cf_i32((secs * self.config.fps).min(i32::MAX as u32) as i32);
                    let dur = cf_f64(secs as f64);
                    self.set("MaxKeyFrameInterval", kVTCompressionPropertyKey_MaxKeyFrameInterval, frames.as_ptr());
                    self.set("MaxKeyFrameIntervalDuration", kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, dur.as_ptr());
                }
                _ => {
                    let never = cf_i32(i32::MAX);
                    self.set("MaxKeyFrameInterval", kVTCompressionPropertyKey_MaxKeyFrameInterval, never.as_ptr());
                }
            }
            // Screen content is sRGB/BT.709; say so, so the decoder side matches.
            self.set("ColorPrimaries", kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
            self.set("TransferFunction", kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
            self.set("YCbCrMatrix", kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

            if let Some(hw) = copy_bool_property(s, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder) {
                self.hardware = Some(hw);
            }
        }
        self.set_bitrate(self.config.bitrate_bps);
    }

    /// Changes the target bitrate on the fly (takes effect within a frame or two).
    pub fn set_bitrate(&self, bps: u32) {
        let bps = bps.max(50_000);
        let avg = cf_i32(bps.min(i32::MAX as u32) as i32);
        unsafe {
            self.set("AverageBitRate", kVTCompressionPropertyKey_AverageBitRate, avg.as_ptr());
        }
        if !self.low_latency_rc {
            // The classic rate controller is allowed to overshoot wildly; clamp it
            // to 1.5x over any 1-second window. (The low-latency controller
            // already holds the rate tightly and rejects this property.)
            let bytes = cf_i64((bps as i64) * 3 / 2 / 8);
            let secs = cf_f64(1.0);
            let limits = cf_array(&[bytes.as_ptr(), secs.as_ptr()]);
            unsafe {
                self.set("DataRateLimits", kVTCompressionPropertyKey_DataRateLimits, limits.as_ptr());
            }
        }
    }

    /// Tells the rate controller the frame rate it should budget bits for.
    pub fn set_expected_fps(&self, fps: u32) {
        let v = cf_i32(fps.max(1) as i32);
        unsafe {
            self.set("ExpectedFrameRate", kVTCompressionPropertyKey_ExpectedFrameRate, v.as_ptr());
        }
    }

    /// Submits a frame. Returns as soon as the hardware has accepted it; the
    /// result arrives through the output callback. Never copies pixels.
    pub fn encode(&self, frame: &PixelBuffer, mut times: FrameTimes, force_keyframe: bool) -> Result<(), EncodeError> {
        times.encode_start_us = now_us();
        let refcon = Box::into_raw(Box::new(times));
        let props = if force_keyframe {
            let mut d = CfDict::new();
            unsafe { d.set_bool(kVTEncodeFrameOptionKey_ForceKeyFrame, true) };
            Some(d)
        } else {
            None
        };
        let rc = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session.as_mut_ptr(),
                frame.as_ptr(),
                CMTime::from_micros(times.display_us as i64),
                CMTime::INVALID,
                props.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                refcon as *mut c_void,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            // The callback will not fire for a rejected frame; reclaim the refcon.
            drop(unsafe { Box::from_raw(refcon) });
            return Err(EncodeError::Encode(rc));
        }
        Ok(())
    }

    /// Blocks until every submitted frame has been emitted.
    pub fn flush(&self) {
        unsafe { VTCompressionSessionCompleteFrames(self.session.as_mut_ptr(), CMTime::INVALID) };
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.config
    }

    /// Whether the low-latency rate controller is active.
    pub fn low_latency_rate_control(&self) -> bool {
        self.low_latency_rc
    }

    /// Whether a hardware encoder is in use, if VideoToolbox reports it.
    pub fn is_hardware(&self) -> Option<bool> {
        self.hardware
    }

    /// Frames the encoder chose to drop (rate control), since creation.
    pub fn frames_dropped(&self) -> u64 {
        unsafe { (*self.ctx).dropped.load(Ordering::Relaxed) }
    }

    /// Frames that failed to encode, and the most recent OSStatus.
    pub fn failures(&self) -> (u64, OSStatus) {
        unsafe { ((*self.ctx).failed.load(Ordering::Relaxed), (*self.ctx).last_error.load(Ordering::Relaxed) as i32) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            // Drain in-flight frames so no callback can run after `ctx` is freed.
            VTCompressionSessionCompleteFrames(self.session.as_mut_ptr(), CMTime::INVALID);
            VTCompressionSessionInvalidate(self.session.as_mut_ptr());
            drop(Box::from_raw(self.ctx));
        }
    }
}

extern "C" fn output_callback(
    ctx: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample: CMSampleBufferRef,
) {
    let encode_end_us = now_us();
    // SAFETY: `ctx` is the Box<CallbackCtx> owned by the Encoder, which drains
    // the session before freeing it. `frame_refcon` is the Box<FrameTimes> we
    // leaked in `encode`, delivered exactly once.
    let ctx = unsafe { &*(ctx as *const CallbackCtx) };
    let times = if frame_refcon.is_null() {
        FrameTimes::default()
    } else {
        *unsafe { Box::from_raw(frame_refcon as *mut FrameTimes) }
    };

    if status != 0 {
        ctx.failed.fetch_add(1, Ordering::Relaxed);
        ctx.last_error.store(status as u32, Ordering::Relaxed);
        return;
    }
    if sample.is_null() || info_flags & kVTEncodeInfo_FrameDropped != 0 {
        ctx.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }

    unsafe {
        if CMSampleBufferDataIsReady(sample) == 0 {
            ctx.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // A sample is a sync (key) frame unless its attachments say NotSync.
        let mut keyframe = true;
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
        if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
            let dict = CFArrayGetValueAtIndex(attachments, 0);
            let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
            if !not_sync.is_null() && CFBooleanGetValue(not_sync) != 0 {
                keyframe = false;
            }
        }

        let desc = CMSampleBufferGetFormatDescription(sample);
        let dims = if desc.is_null() { CMVideoDimensions { width: 0, height: 0 } } else { CMVideoFormatDescriptionGetDimensions(desc) };

        let mut param_sets: Vec<&[u8]> = Vec::new();
        if keyframe && !desc.is_null() {
            let get = match ctx.codec {
                Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
                Codec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
            };
            let mut count = 0usize;
            let mut nal_len: c_int = 0;
            let rc = get(desc, 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut count, &mut nal_len);
            if rc != 0 || nal_len != 4 {
                ctx.failed.fetch_add(1, Ordering::Relaxed);
                ctx.last_error.store(rc as u32, Ordering::Relaxed);
                return;
            }
            for i in 0..count {
                let mut ptr: *const u8 = std::ptr::null();
                let mut size = 0usize;
                if get(desc, i, &mut ptr, &mut size, std::ptr::null_mut(), std::ptr::null_mut()) != 0 || ptr.is_null() {
                    ctx.failed.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                // Borrowed from the format description, which the sample retains.
                param_sets.push(std::slice::from_raw_parts(ptr, size));
            }
        }

        let block = CMSampleBufferGetDataBuffer(sample);
        if block.is_null() {
            ctx.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let total = CMBlockBufferGetDataLength(block);
        let mut contiguous = 0usize;
        let mut ptr: *mut std::ffi::c_char = std::ptr::null_mut();
        let rc = CMBlockBufferGetDataPointer(block, 0, &mut contiguous, std::ptr::null_mut(), &mut ptr);
        let owned: Vec<u8>;
        let data: &[u8] = if rc == 0 && !ptr.is_null() && contiguous >= total {
            std::slice::from_raw_parts(ptr as *const u8, total)
        } else {
            // Rare: the encoder handed back a non-contiguous block buffer.
            let mut v = vec![0u8; total];
            if CMBlockBufferCopyDataBytes(block, 0, total, v.as_mut_ptr() as *mut c_void) != 0 {
                ctx.failed.fetch_add(1, Ordering::Relaxed);
                return;
            }
            owned = v;
            &owned
        };
        if data.is_empty() {
            ctx.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let frame = EncodedFrame {
            codec: ctx.codec,
            keyframe,
            width: dims.width.max(0) as u32,
            height: dims.height.max(0) as u32,
            param_sets: &param_sets,
            data,
            times,
            encode_end_us,
        };
        (ctx.on_frame.lock())(frame);
    }
}
