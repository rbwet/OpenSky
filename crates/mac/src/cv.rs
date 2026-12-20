//! CoreVideo pixel buffers. A `PixelBuffer` is a retained `CVPixelBufferRef`; for
//! every buffer OpenSky handles it is IOSurface-backed, so passing one between
//! capture, encoder, decoder and the compositor never copies pixels.

use crate::cf::*;
use std::ffi::c_void;
use std::ptr::NonNull;

pub type CVPixelBufferRef = *mut c_void;
pub type CVPixelBufferPoolRef = *mut c_void;
pub type IOSurfaceRef = *mut c_void;
pub type CVReturn = i32;

/// NV12, video range ('420v'). What ScreenCaptureKit and VideoToolbox prefer.
pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: u32 = u32::from_be_bytes(*b"420v");
/// NV12, full range ('420f').
pub const kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: u32 = u32::from_be_bytes(*b"420f");
pub const kCVPixelFormatType_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");

pub const kCVPixelBufferLock_ReadOnly: u64 = 1;

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    pub static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    pub static kCVPixelBufferWidthKey: CFStringRef;
    pub static kCVPixelBufferHeightKey: CFStringRef;
    pub static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    pub static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    pub static kCVPixelBufferPoolMinimumBufferCountKey: CFStringRef;

    pub static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    pub static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    pub static kCVImageBufferColorPrimariesKey: CFStringRef;
    pub static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    pub static kCVImageBufferTransferFunctionKey: CFStringRef;
    pub static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;

    pub fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferGetPixelFormatType(pb: CVPixelBufferRef) -> u32;
    pub fn CVPixelBufferGetIOSurface(pb: CVPixelBufferRef) -> IOSurfaceRef;
    pub fn CVPixelBufferGetPlaneCount(pb: CVPixelBufferRef) -> usize;
    pub fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> CVReturn;
    pub fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> CVReturn;
    pub fn CVPixelBufferGetBaseAddressOfPlane(pb: CVPixelBufferRef, plane: usize) -> *mut c_void;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
    pub fn CVPixelBufferGetWidthOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
    pub fn CVPixelBufferGetHeightOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;

    pub fn CVPixelBufferPoolCreate(
        allocator: CFAllocatorRef,
        pool_attributes: CFDictionaryRef,
        pixel_buffer_attributes: CFDictionaryRef,
        pool_out: *mut CVPixelBufferPoolRef,
    ) -> CVReturn;
    pub fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: CFAllocatorRef,
        pool: CVPixelBufferPoolRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> CVReturn;

    pub fn CVBufferSetAttachment(buffer: *mut c_void, key: CFStringRef, value: CFTypeRef, attachment_mode: u32);
}

pub const kCVAttachmentMode_ShouldPropagate: u32 = 1;

/// Attributes for an IOSurface-backed, Metal-compatible buffer of the given format.
pub fn iosurface_buffer_attributes(width: usize, height: usize, pixel_format: u32) -> CfDict {
    let mut attrs = CfDict::new();
    let empty = CfDict::new();
    unsafe {
        attrs
            .set_i32(kCVPixelBufferPixelFormatTypeKey, pixel_format as i32)
            .set_i32(kCVPixelBufferWidthKey, width as i32)
            .set_i32(kCVPixelBufferHeightKey, height as i32)
            .set_dict(kCVPixelBufferIOSurfacePropertiesKey, &empty)
            .set_bool(kCVPixelBufferMetalCompatibilityKey, true);
    }
    attrs
}

/// A retained `CVPixelBuffer`.
pub struct PixelBuffer(NonNull<c_void>);

// CVPixelBuffers are reference counted with atomic refcounts and may be retained,
// released and read from any thread.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    /// Takes ownership of a +1 reference.
    ///
    /// # Safety
    /// `ptr` must be null or a valid `CVPixelBufferRef` the caller owns a reference to.
    pub unsafe fn from_owned(ptr: CVPixelBufferRef) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    /// Retains a borrowed reference.
    ///
    /// # Safety
    /// `ptr` must be null or a valid `CVPixelBufferRef`.
    pub unsafe fn from_borrowed(ptr: CVPixelBufferRef) -> Option<Self> {
        let nn = NonNull::new(ptr)?;
        CFRetain(nn.as_ptr());
        Some(Self(nn))
    }

    #[inline]
    pub fn as_ptr(&self) -> CVPixelBufferRef {
        self.0.as_ptr()
    }

    pub fn width(&self) -> usize {
        unsafe { CVPixelBufferGetWidth(self.as_ptr()) }
    }

    pub fn height(&self) -> usize {
        unsafe { CVPixelBufferGetHeight(self.as_ptr()) }
    }

    pub fn pixel_format(&self) -> u32 {
        unsafe { CVPixelBufferGetPixelFormatType(self.as_ptr()) }
    }

    /// The backing IOSurface, or null if this buffer is not IOSurface-backed.
    /// The surface is owned by the pixel buffer; retain it to outlive `self`.
    pub fn io_surface(&self) -> IOSurfaceRef {
        unsafe { CVPixelBufferGetIOSurface(self.as_ptr()) }
    }

    /// Tags the buffer as BT.709 so the encoder and compositor agree on colour.
    pub fn tag_bt709(&self) {
        unsafe {
            let p = self.as_ptr();
            let m = kCVAttachmentMode_ShouldPropagate;
            CVBufferSetAttachment(p, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, m);
            CVBufferSetAttachment(p, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, m);
            CVBufferSetAttachment(p, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, m);
        }
    }

    /// Locks the buffer and hands each plane to `f` as `(plane_index, bytes, stride,
    /// width, height)`. Intended for tests and the synthetic source only — the
    /// real pipeline never touches pixels on the CPU.
    pub fn with_planes_mut<R>(&self, f: impl FnOnce(&mut [PlaneMut<'_>]) -> R) -> Option<R> {
        unsafe {
            let pb = self.as_ptr();
            if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
                return None;
            }
            let count = CVPixelBufferGetPlaneCount(pb);
            let mut planes = Vec::with_capacity(count);
            for i in 0..count {
                let base = CVPixelBufferGetBaseAddressOfPlane(pb, i) as *mut u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, i);
                let height = CVPixelBufferGetHeightOfPlane(pb, i);
                let width = CVPixelBufferGetWidthOfPlane(pb, i);
                if base.is_null() {
                    CVPixelBufferUnlockBaseAddress(pb, 0);
                    return None;
                }
                planes.push(PlaneMut { data: std::slice::from_raw_parts_mut(base, stride * height), stride, width, height });
            }
            let r = f(&mut planes);
            drop(planes);
            CVPixelBufferUnlockBaseAddress(pb, 0);
            Some(r)
        }
    }
}

pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) }
    }
}

/// A pool of IOSurface-backed pixel buffers of one size and format.
pub struct PixelBufferPool(CfOwned);

impl PixelBufferPool {
    pub fn new(width: usize, height: usize, pixel_format: u32) -> Option<Self> {
        let attrs = iosurface_buffer_attributes(width, height, pixel_format);
        let mut pool_attrs = CfDict::new();
        unsafe {
            pool_attrs.set_i32(kCVPixelBufferPoolMinimumBufferCountKey, 3);
            let mut pool: CVPixelBufferPoolRef = std::ptr::null_mut();
            let rc = CVPixelBufferPoolCreate(kCFAllocatorDefault, pool_attrs.as_ptr(), attrs.as_ptr(), &mut pool);
            if rc != 0 {
                return None;
            }
            CfOwned::from_owned(pool).map(Self)
        }
    }

    pub fn get(&self) -> Option<PixelBuffer> {
        unsafe {
            let mut pb: CVPixelBufferRef = std::ptr::null_mut();
            let rc = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, self.0.as_mut_ptr(), &mut pb);
            if rc != 0 {
                return None;
            }
            PixelBuffer::from_owned(pb)
        }
    }
}
