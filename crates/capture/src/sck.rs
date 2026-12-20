//! ScreenCaptureKit display capture.
//!
//! Latency-relevant choices:
//!
//! * **Pixel format `420v` (NV12)** — the hardware encoder's native input, so the
//!   capture surface goes to VideoToolbox untouched (no colour conversion pass).
//! * **GPU scaling** — the stream is configured at the encode resolution, so
//!   Retina displays are downscaled by the WindowServer, not by us.
//! * **Shallow queue** — `queueDepth` bounds how many frames ScreenCaptureKit
//!   will hold for us. A deep queue only hides a slow consumer by adding delay.
//! * **Change-driven** — frames are delivered only when the screen changes (up
//!   to the configured rate); idle frames carry no surface and are skipped.

use crate::{fit_size, CapturedFrame, FrameSink};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use opensky_mac::cf::{kCFNumberSInt64Type, CFArrayGetCount, CFArrayGetValueAtIndex, CFDictionaryGetValue, CFNumberGetValue};
use opensky_mac::cm::{
    CMSampleBufferGetImageBuffer, CMSampleBufferGetPresentationTimeStamp, CMSampleBufferGetSampleAttachmentsArray,
    CMSampleBufferIsValid,
};
use opensky_mac::cv::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use opensky_mac::{cg, PixelBuffer};
use opensky_protocol::clock::now_us;
use std::ffi::c_void;
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error(
        "Screen Recording permission has not been granted. Enable it for this app (or your terminal) in \
         System Settings → Privacy & Security → Screen & System Audio Recording, then restart it."
    )]
    PermissionDenied,
    #[error("ScreenCaptureKit did not respond: {0}")]
    Timeout(&'static str),
    #[error("ScreenCaptureKit error: {0}")]
    Framework(String),
    #[error("display index {0} does not exist ({1} display(s) available)")]
    NoSuchDisplay(u32, usize),
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Index into [`list_displays`]; `None` selects the main display.
    pub display_index: Option<u32>,
    /// The captured image is scaled (on the GPU) to fit within this size.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub show_cursor: bool,
    /// Frames ScreenCaptureKit may queue for us. Lower is fresher.
    pub queue_depth: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { display_index: None, max_width: 1920, max_height: 1200, fps: 60, show_cursor: true, queue_depth: 2 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub index: u32,
    pub display_id: u32,
    /// Size in points.
    pub width: u32,
    pub height: u32,
    /// Size in physical pixels.
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub is_main: bool,
}

struct SendRetained<T: objc2::Message>(Retained<T>);
// SAFETY: used only to move ScreenCaptureKit model objects out of a completion
// handler; they are immutable snapshots.
unsafe impl<T: objc2::Message> Send for SendRetained<T> {}

struct Ivars {
    sink: FrameSink,
    on_stop: Box<dyn Fn(String) + Send + Sync>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class has no Drop impl.
    #[unsafe(super(NSObject))]
    #[name = "OpenSkyStreamOutput"]
    #[ivars = Ivars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let captured_us = now_us();
            let sbuf = sample as *const CMSampleBuffer as *mut c_void;
            // SAFETY: `sbuf` is a valid CMSampleBuffer for the duration of this call.
            unsafe {
                if CMSampleBufferIsValid(sbuf) == 0 || frame_status(sbuf) != Some(SCFrameStatus::Complete.0 as i64) {
                    return; // idle / blank / suspended: nothing new on screen
                }
                let Some(pixel_buffer) = PixelBuffer::from_borrowed(CMSampleBufferGetImageBuffer(sbuf)) else {
                    return;
                };
                // The PTS is on the host clock (same timeline as now_us()).
                let display_us = CMSampleBufferGetPresentationTimeStamp(sbuf)
                    .as_micros()
                    .map(|t| t.max(0) as u64)
                    .filter(|t| *t <= captured_us && captured_us - *t < 1_000_000)
                    .unwrap_or(captured_us);
                (self.ivars().sink)(CapturedFrame { pixel_buffer, display_us, captured_us });
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            (self.ivars().on_stop)(error.localizedDescription().to_string());
        }
    }
);

/// Reads `SCStreamFrameInfoStatus` from the sample's attachments.
unsafe fn frame_status(sbuf: *mut c_void) -> Option<i64> {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sbuf, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
        return None;
    }
    let dict = CFArrayGetValueAtIndex(attachments, 0);
    let key = SCStreamFrameInfoStatus as *const _ as *const c_void;
    let number = CFDictionaryGetValue(dict, key);
    if number.is_null() {
        return None;
    }
    let mut value = 0i64;
    (CFNumberGetValue(number, kCFNumberSInt64Type, &mut value as *mut i64 as *mut c_void) != 0).then_some(value)
}

fn shareable_content() -> Result<Retained<SCShareableContent>, CaptureError> {
    // Touch CoreGraphics first: command-line processes have no WindowServer
    // connection until something asks for one, and ScreenCaptureKit needs it.
    unsafe { cg::CGMainDisplayID() };
    if !cg::has_screen_capture_access() {
        cg::request_screen_capture_access();
        return Err(CaptureError::PermissionDenied);
    }
    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(SendRetained(c)),
            None => Err(describe(error)),
        };
        let _ = tx.send(result);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(c)) => Ok(c.0),
        Ok(Err(e)) => Err(CaptureError::Framework(e)),
        Err(_) => Err(CaptureError::Timeout("enumerating displays")),
    }
}

fn describe(error: *mut NSError) -> String {
    match unsafe { error.as_ref() } {
        Some(e) => format!("{} (code {})", e.localizedDescription(), e.code()),
        None => "unknown error".into(),
    }
}

fn display_infos(displays: &NSArray<SCDisplay>) -> Vec<DisplayInfo> {
    let main = unsafe { cg::CGMainDisplayID() };
    displays
        .iter()
        .enumerate()
        .map(|(i, d)| unsafe {
            let id = d.displayID();
            let (pw, ph) = native_pixels(id, d.width().max(0) as u32, d.height().max(0) as u32);
            DisplayInfo {
                index: i as u32,
                display_id: id,
                width: d.width().max(0) as u32,
                height: d.height().max(0) as u32,
                pixel_width: pw,
                pixel_height: ph,
                is_main: id == main,
            }
        })
        .collect()
}

/// Physical pixel size of a display's current mode (points × backing scale).
fn native_pixels(display_id: u32, point_w: u32, point_h: u32) -> (u32, u32) {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
        fn CGDisplayModeRelease(mode: *mut c_void);
    }
    unsafe {
        let mode = CGDisplayCopyDisplayMode(display_id);
        if mode.is_null() {
            return (point_w, point_h);
        }
        let (w, h) = (CGDisplayModeGetPixelWidth(mode) as u32, CGDisplayModeGetPixelHeight(mode) as u32);
        CGDisplayModeRelease(mode);
        if w == 0 || h == 0 {
            (point_w, point_h)
        } else {
            (w, h)
        }
    }
}

/// Lists capturable displays. Requires Screen Recording permission.
pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    let content = shareable_content()?;
    let displays = unsafe { content.displays() };
    Ok(display_infos(&displays))
}

/// A running display capture. Capture stops when this is dropped.
pub struct ScreenCapture {
    stream: Retained<SCStream>,
    _output: Retained<StreamOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    display: DisplayInfo,
    width: u32,
    height: u32,
}

// SAFETY: SCStream's start/stop/update methods are documented as callable from
// any thread; the output object is only invoked on its dispatch queue.
unsafe impl Send for ScreenCapture {}
unsafe impl Sync for ScreenCapture {}

impl ScreenCapture {
    /// Starts capturing. `sink` receives frames on a dedicated serial queue;
    /// `on_stop` fires if the system ends the stream (display removed,
    /// permission revoked, user stopped sharing from the menu bar).
    pub fn start(
        config: CaptureConfig,
        sink: FrameSink,
        on_stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, CaptureError> {
        let content = shareable_content()?;
        let displays = unsafe { content.displays() };
        let infos = display_infos(&displays);
        let chosen = match config.display_index {
            Some(i) => infos.get(i as usize).ok_or(CaptureError::NoSuchDisplay(i, infos.len()))?,
            None => infos.iter().find(|d| d.is_main).or(infos.first()).ok_or(CaptureError::NoSuchDisplay(0, 0))?,
        }
        .clone();
        let display = displays.objectAtIndex(chosen.index as usize);

        let (width, height) =
            fit_size((chosen.pixel_width, chosen.pixel_height), (config.max_width, config.max_height));

        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::<SCWindow>::new(),
            );

            let sc = SCStreamConfiguration::new();
            sc.setWidth(width as usize);
            sc.setHeight(height as usize);
            sc.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            sc.setMinimumFrameInterval(objc2_core_media::CMTime::new(1, config.fps.max(1) as i32));
            sc.setQueueDepth(config.queue_depth.clamp(1, 8) as isize);
            sc.setShowsCursor(config.show_cursor);
            sc.setScalesToFit(true);
            sc.setCapturesAudio(false);
            sc.setColorSpaceName(objc2_core_graphics::kCGColorSpaceSRGB);
            sc.setColorMatrix(objc2_core_graphics::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);

            let output: Retained<StreamOutput> = {
                let this = StreamOutput::alloc().set_ivars(Ivars { sink, on_stop: Box::new(on_stop) });
                msg_send![super(this), init]
            };
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &sc,
                Some(ProtocolObject::from_ref(&*output)),
            );

            let queue = DispatchQueue::new("opensky.capture", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| CaptureError::Framework(e.localizedDescription().to_string()))?;

            let (tx, rx) = mpsc::channel();
            let started = RcBlock::new(move |error: *mut NSError| {
                let _ = tx.send(if error.is_null() { Ok(()) } else { Err(describe(error)) });
            });
            stream.startCaptureWithCompletionHandler(Some(&started));
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(CaptureError::Framework(e)),
                Err(_) => return Err(CaptureError::Timeout("starting the stream")),
            }

            Ok(Self { stream, _output: output, _queue: queue, display: chosen, width, height })
        }
    }

    /// The display being captured.
    pub fn display(&self) -> &DisplayInfo {
        &self.display
    }

    /// Size of delivered frames, in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}
