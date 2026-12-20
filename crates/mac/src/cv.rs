//! CoreVideo pixel buffers. A `PixelBuffer` is a retained, **immutable**
//! `CVPixelBufferRef`; for every buffer OpenSky handles it is IOSurface-backed,
//! so passing one between capture, encoder, decoder and the compositor never
//! copies pixels. Pixels can only be written through [`WritablePixelBuffer`].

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

    /// Locks the buffer read-only and hands its planes to `f`. Intended for
    /// tests and diagnostics — the real pipeline never touches pixels on the CPU.
    pub fn with_planes<R>(&self, f: impl FnOnce(&[Plane<'_>]) -> R) -> Option<R> {
        let lock = BaseAddressLock::acquire(self.as_ptr(), kCVPixelBufferLock_ReadOnly)?;
        let mut planes = Vec::new();
        for i in 0..lock.plane_count() {
            let (base, stride, width, height) = lock.plane(i)?;
            // SAFETY: the plane is `stride * height` readable bytes while locked.
            // No `&mut` to this memory can exist in-process: mutable access is
            // only available through `WritablePixelBuffer`, which is unique and
            // consumed before a shared `PixelBuffer` is created.
            planes.push(Plane { data: unsafe { std::slice::from_raw_parts(base, stride * height) }, stride, width, height });
        }
        Some(f(&planes))
    }
}

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// RAII base-address lock: unlocks on drop, including during unwinding.
struct BaseAddressLock {
    pb: CVPixelBufferRef,
    flags: u64,
}

impl BaseAddressLock {
    fn acquire(pb: CVPixelBufferRef, flags: u64) -> Option<Self> {
        // SAFETY: `pb` is a valid pixel buffer for the lifetime of the guard.
        if unsafe { CVPixelBufferLockBaseAddress(pb, flags) } != 0 {
            // No guard is constructed on failure: constructing one (even to
            // discard it) would run `Drop` and unlock a buffer we never locked.
            return None;
        }
        Some(Self { pb, flags })
    }

    fn plane_count(&self) -> usize {
        unsafe { CVPixelBufferGetPlaneCount(self.pb) }
    }

    /// `(base, bytes_per_row, width, height)` of plane `i`.
    fn plane(&self, i: usize) -> Option<(*mut u8, usize, usize, usize)> {
        unsafe {
            let base = CVPixelBufferGetBaseAddressOfPlane(self.pb, i) as *mut u8;
            if base.is_null() {
                return None;
            }
            Some((
                base,
                CVPixelBufferGetBytesPerRowOfPlane(self.pb, i),
                CVPixelBufferGetWidthOfPlane(self.pb, i),
                CVPixelBufferGetHeightOfPlane(self.pb, i),
            ))
        }
    }
}

impl Drop for BaseAddressLock {
    fn drop(&mut self) {
        unsafe { CVPixelBufferUnlockBaseAddress(self.pb, self.flags) };
    }
}

/// A pixel buffer nobody else holds yet, whose pixels may therefore be written.
///
/// Deliberately not `Clone`: the only way to share it is [`freeze`], which gives
/// up write access for good. That is what makes handing `&mut [u8]` planes out
/// sound, and it matches VideoToolbox's contract that a submitted frame is not
/// modified afterwards.
///
/// [`freeze`]: WritablePixelBuffer::freeze
pub struct WritablePixelBuffer(PixelBuffer);

impl WritablePixelBuffer {
    pub fn width(&self) -> usize {
        self.0.width()
    }

    pub fn height(&self) -> usize {
        self.0.height()
    }

    pub fn tag_bt709(&self) {
        self.0.tag_bt709()
    }

    /// Locks the buffer for writing and hands its planes to `f`.
    pub fn with_planes_mut<R>(&mut self, f: impl FnOnce(&mut [PlaneMut<'_>]) -> R) -> Option<R> {
        let lock = BaseAddressLock::acquire(self.0.as_ptr(), 0)?;
        let mut planes = Vec::new();
        for i in 0..lock.plane_count() {
            let (base, stride, width, height) = lock.plane(i)?;
            // SAFETY: planes are disjoint `stride * height` byte regions, and
            // `&mut self` on a non-clonable owner makes this the only access.
            planes.push(PlaneMut { data: unsafe { std::slice::from_raw_parts_mut(base, stride * height) }, stride, width, height });
        }
        Some(f(&mut planes))
    }

    /// Read access, e.g. to verify what was just drawn.
    pub fn with_planes<R>(&self, f: impl FnOnce(&[Plane<'_>]) -> R) -> Option<R> {
        self.0.with_planes(f)
    }

    /// Gives up write access, yielding a shareable, immutable buffer.
    pub fn freeze(self) -> PixelBuffer {
        self.0
    }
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

    /// Takes a buffer from the pool. The pool never hands out a buffer that is
    /// still referenced elsewhere, so the caller has exclusive access to it.
    pub fn get(&self) -> Option<WritablePixelBuffer> {
        unsafe {
            let mut pb: CVPixelBufferRef = std::ptr::null_mut();
            let rc = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, self.0.as_mut_ptr(), &mut pb);
            if rc != 0 {
                return None;
            }
            PixelBuffer::from_owned(pb).map(WritablePixelBuffer)
        }
    }
}
