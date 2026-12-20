//! VideoToolbox hardware decoder.
//!
//! Decoding is synchronous: [`Decoder::decode`] returns the decoded frame. There
//! is nothing to gain from asynchronous decode here — frames arrive one at a
//! time, there is no reordering, and the caller wants to present the result the
//! instant it exists.

use opensky_mac::cf::*;
use opensky_mac::cm::*;
use opensky_mac::cv::*;
use opensky_mac::vt::*;
use opensky_protocol::msg::Codec;
use parking_lot::Mutex;
use std::ffi::c_void;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// No decoder session exists yet (or it was torn down); a keyframe with
    /// parameter sets is required before anything can be decoded.
    #[error("a keyframe is required")]
    NeedKeyframe,
    #[error("invalid parameter sets (OSStatus {0})")]
    BadParameterSets(OSStatus),
    #[error("could not create a decompression session (OSStatus {0})")]
    CreateSession(OSStatus),
    #[error("decode failed (OSStatus {0})")]
    Decode(OSStatus),
    #[error("malformed access unit")]
    Malformed,
}

struct Slot {
    frame: Option<PixelBuffer>,
    status: OSStatus,
}

/// A decompression session that is invalidated when dropped.
struct Session(CfOwned);

impl Session {
    fn as_mut_ptr(&self) -> VTDecompressionSessionRef {
        self.0.as_mut_ptr()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            VTDecompressionSessionWaitForAsynchronousFrames(self.0.as_mut_ptr());
            VTDecompressionSessionInvalidate(self.0.as_mut_ptr());
        }
    }
}

pub struct Decoder {
    codec: Option<Codec>,
    param_sets: Vec<Vec<u8>>,
    format: Option<CfOwned>,
    session: Option<Session>,
    // Boxed so VideoToolbox can hold a stable pointer to it.
    slot: Box<Mutex<Slot>>,
    hardware: Option<bool>,
    output_format: u32,
}

unsafe impl Send for Decoder {}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// Decoder producing NV12 (`420v`) IOSurface-backed buffers.
    pub fn new() -> Self {
        Self::with_output_format(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    }

    /// Decoder producing buffers of the given CoreVideo pixel format.
    pub fn with_output_format(output_format: u32) -> Self {
        Self {
            codec: None,
            param_sets: Vec::new(),
            format: None,
            session: None,
            slot: Box::new(Mutex::new(Slot { frame: None, status: 0 })),
            hardware: None,
            output_format,
        }
    }

    /// Whether a hardware decoder is in use, once a session exists.
    pub fn is_hardware(&self) -> Option<bool> {
        self.hardware
    }

    /// Decodes one access unit (AVCC framing). `param_sets` must be supplied on
    /// keyframes and may be empty otherwise.
    ///
    /// Returns `Ok(None)` if the decoder dropped the frame without error.
    /// On any error the caller should request a keyframe.
    pub fn decode(&mut self, codec: Codec, param_sets: &[&[u8]], avcc: &[u8]) -> Result<Option<PixelBuffer>, DecodeError> {
        if avcc.len() < 5 || !avcc_is_well_formed(avcc) {
            return Err(DecodeError::Malformed);
        }
        if !param_sets.is_empty() {
            self.update_format(codec, param_sets)?;
        }
        if self.codec != Some(codec) {
            return Err(DecodeError::NeedKeyframe);
        }
        let (session, format) = match (&self.session, &self.format) {
            (Some(s), Some(f)) => (s.as_mut_ptr(), f.as_ptr()),
            _ => return Err(DecodeError::NeedKeyframe),
        };

        unsafe {
            // Wrap the caller's bytes without copying; decode is synchronous so
            // the borrow outlives every use of the block buffer.
            let mut block: CMBlockBufferRef = std::ptr::null_mut();
            let rc = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                avcc.as_ptr() as *mut c_void,
                avcc.len(),
                kCFAllocatorNull,
                std::ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block,
            );
            let block = CfOwned::from_owned(block).ok_or(DecodeError::Decode(rc))?;

            let mut sample: CMSampleBufferRef = std::ptr::null_mut();
            let size = avcc.len();
            let rc = CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block.as_mut_ptr(),
                format,
                1,
                0,
                std::ptr::null(),
                1,
                &size,
                &mut sample,
            );
            let sample = CfOwned::from_owned(sample).ok_or(DecodeError::Decode(rc))?;

            *self.slot.lock() = Slot { frame: None, status: 0 };
            let mut info = 0u32;
            // flags = 0: synchronous, the output callback runs before this returns.
            let rc = VTDecompressionSessionDecodeFrame(session, sample.as_mut_ptr(), 0, std::ptr::null_mut(), &mut info);
            let mut slot = self.slot.lock();
            let status = if rc != 0 { rc } else { slot.status };
            if status != 0 {
                drop(slot);
                // A dead session (GPU reset, sleep/wake) or corrupt reference
                // state: start over from the next keyframe.
                self.session = None;
                return Err(DecodeError::Decode(status));
            }
            Ok(slot.frame.take())
        }
    }

    fn update_format(&mut self, codec: Codec, param_sets: &[&[u8]]) -> Result<(), DecodeError> {
        let unchanged = self.codec == Some(codec)
            && self.session.is_some()
            && self.param_sets.len() == param_sets.len()
            && self.param_sets.iter().zip(param_sets).all(|(a, b)| a.as_slice() == *b);
        if unchanged {
            return Ok(());
        }
        if param_sets.iter().any(|p| p.is_empty()) {
            return Err(DecodeError::BadParameterSets(0));
        }

        let ptrs: Vec<*const u8> = param_sets.iter().map(|p| p.as_ptr()).collect();
        let sizes: Vec<usize> = param_sets.iter().map(|p| p.len()).collect();
        let mut format: CMFormatDescriptionRef = std::ptr::null();
        let rc = unsafe {
            match codec {
                Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    kCFAllocatorDefault,
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut format,
                ),
                Codec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    kCFAllocatorDefault,
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    std::ptr::null(),
                    &mut format,
                ),
            }
        };
        let format = unsafe { CfOwned::from_owned(format) }.ok_or(DecodeError::BadParameterSets(rc))?;
        if rc != 0 {
            return Err(DecodeError::BadParameterSets(rc));
        }

        let reusable = self.codec == Some(codec)
            && self.session.as_ref().is_some_and(|s| unsafe {
                VTDecompressionSessionCanAcceptFormatDescription(s.as_mut_ptr(), format.as_ptr()) != 0
            });
        if !reusable {
            self.session = None; // tear the old session down before building its replacement
            self.session = Some(self.create_session(&format)?);
        }
        self.format = Some(format);
        self.codec = Some(codec);
        self.param_sets = param_sets.iter().map(|p| p.to_vec()).collect();
        Ok(())
    }

    fn create_session(&mut self, format: &CfOwned) -> Result<Session, DecodeError> {
        let dims = unsafe { CMVideoFormatDescriptionGetDimensions(format.as_ptr()) };
        // IOSurface-backed + Metal-compatible output: the compositor (or a Metal
        // renderer) can use the decoder's surface directly.
        let dest = iosurface_buffer_attributes(dims.width.max(0) as usize, dims.height.max(0) as usize, self.output_format);
        let mut spec = CfDict::new();
        unsafe { spec.set_bool(kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder, true) };

        let record = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: output_callback,
            decompression_output_ref_con: &*self.slot as *const Mutex<Slot> as *mut c_void,
        };
        let mut session: VTDecompressionSessionRef = std::ptr::null_mut();
        let rc = unsafe {
            VTDecompressionSessionCreate(kCFAllocatorDefault, format.as_ptr(), spec.as_ptr(), dest.as_ptr(), &record, &mut session)
        };
        let session = Session(unsafe { CfOwned::from_owned(session) }.ok_or(DecodeError::CreateSession(rc))?);
        if rc != 0 {
            return Err(DecodeError::CreateSession(rc));
        }
        unsafe {
            VTSessionSetProperty(session.as_mut_ptr(), kVTDecompressionPropertyKey_RealTime, cf_bool(true));
            self.hardware = copy_bool_property(session.as_mut_ptr(), kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder);
        }
        Ok(session)
    }
}

/// Checks that the buffer is a sequence of `u32 BE length + NAL` with no slack.
fn avcc_is_well_formed(mut data: &[u8]) -> bool {
    while !data.is_empty() {
        if data.len() < 4 {
            return false;
        }
        let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if len == 0 || len > data.len() - 4 {
            return false;
        }
        data = &data[4 + len..];
    }
    true
}

extern "C" fn output_callback(
    refcon: *mut c_void,
    _frame_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image: CVImageBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    // SAFETY: `refcon` points at the Decoder's boxed slot, which outlives the session.
    let slot = unsafe { &*(refcon as *const Mutex<Slot>) };
    let mut slot = slot.lock();
    slot.status = status;
    slot.frame = if status == 0 && !image.is_null() { unsafe { PixelBuffer::from_borrowed(image) } } else { None };
}

#[cfg(test)]
mod tests {
    use super::avcc_is_well_formed;

    #[test]
    fn avcc_validation() {
        assert!(avcc_is_well_formed(&[0, 0, 0, 1, 0x65]));
        assert!(avcc_is_well_formed(&[0, 0, 0, 1, 0x65, 0, 0, 0, 2, 1, 2]));
        assert!(!avcc_is_well_formed(&[0, 0, 0, 2, 0x65]));
        assert!(!avcc_is_well_formed(&[0, 0, 0, 0]));
        assert!(!avcc_is_well_formed(&[0, 0, 0, 1, 0x65, 9]));
        assert!(!avcc_is_well_formed(&[0xff, 0xff, 0xff, 0xff, 1]));
    }
}
