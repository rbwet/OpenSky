//! CoreFoundation basics.

use std::ffi::c_void;
use std::ptr::NonNull;

pub type CFTypeRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFMutableDictionaryRef = *mut c_void;
pub type CFNumberRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFIndex = isize;
pub type OSStatus = i32;
pub type Boolean = u8;

/// Opaque: we only ever take the address of the system-provided instances.
#[repr(C)]
pub struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
pub struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
pub struct CFArrayCallBacks {
    _private: [u8; 0],
}

pub const kCFNumberSInt32Type: CFIndex = 3;
pub const kCFNumberSInt64Type: CFIndex = 4;
pub const kCFNumberFloat64Type: CFIndex = 6;
pub const kCFStringEncodingUTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFAllocatorDefault: CFAllocatorRef;
    pub static kCFAllocatorNull: CFAllocatorRef;
    pub static kCFBooleanTrue: CFBooleanRef;
    pub static kCFBooleanFalse: CFBooleanRef;
    pub static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    pub static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;

    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFRelease(cf: CFTypeRef);

    pub fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        key_callbacks: *const CFDictionaryKeyCallBacks,
        value_callbacks: *const CFDictionaryValueCallBacks,
    ) -> CFMutableDictionaryRef;
    pub fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: *const c_void, value: *const c_void);
    pub fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;

    pub fn CFNumberCreate(allocator: CFAllocatorRef, the_type: CFIndex, value_ptr: *const c_void) -> CFNumberRef;
    pub fn CFNumberGetValue(number: CFNumberRef, the_type: CFIndex, value_ptr: *mut c_void) -> Boolean;

    pub fn CFArrayGetCount(array: CFArrayRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: CFIndex) -> *const c_void;
    pub fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    pub static kCFTypeArrayCallBacks: CFArrayCallBacks;

    pub fn CFBooleanGetValue(boolean: CFBooleanRef) -> Boolean;
    pub fn CFGetTypeID(cf: CFTypeRef) -> usize;
    pub fn CFBooleanGetTypeID() -> usize;
}

/// An owned (+1 retained) CoreFoundation object, released on drop.
pub struct CfOwned(NonNull<c_void>);

// CF objects we wrap (dictionaries, numbers, sessions, buffers) are safe to move
// between threads and to release from any thread.
unsafe impl Send for CfOwned {}
unsafe impl Sync for CfOwned {}

impl CfOwned {
    /// Takes ownership of a +1 reference. Returns `None` for null.
    ///
    /// # Safety
    /// `ptr` must be null or a valid CF object the caller owns one reference to.
    pub unsafe fn from_owned(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr as *mut c_void).map(Self)
    }

    /// Retains a borrowed reference.
    ///
    /// # Safety
    /// `ptr` must be null or a valid CF object.
    pub unsafe fn from_borrowed(ptr: *const c_void) -> Option<Self> {
        let nn = NonNull::new(ptr as *mut c_void)?;
        CFRetain(nn.as_ptr());
        Some(Self(nn))
    }

    #[inline]
    pub fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Clone for CfOwned {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) }
    }
}

pub fn cf_i32(v: i32) -> CfOwned {
    unsafe {
        CfOwned::from_owned(CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &v as *const i32 as *const c_void))
            .expect("CFNumberCreate")
    }
}

pub fn cf_i64(v: i64) -> CfOwned {
    unsafe {
        CfOwned::from_owned(CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &v as *const i64 as *const c_void))
            .expect("CFNumberCreate")
    }
}

pub fn cf_f64(v: f64) -> CfOwned {
    unsafe {
        CfOwned::from_owned(CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &v as *const f64 as *const c_void))
            .expect("CFNumberCreate")
    }
}

pub fn cf_bool(v: bool) -> CFBooleanRef {
    unsafe {
        if v {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    }
}

/// Builds a CFArray of CF objects (retained by the array).
pub fn cf_array(values: &[&CfOwned]) -> CfOwned {
    let ptrs: Vec<*const c_void> = values.iter().map(|v| v.as_ptr()).collect();
    // SAFETY: every element is a live CF object (guaranteed by `CfOwned`), and
    // the type callbacks make the array retain them.
    unsafe {
        CfOwned::from_owned(CFArrayCreate(
            kCFAllocatorDefault,
            ptrs.as_ptr(),
            ptrs.len() as CFIndex,
            &kCFTypeArrayCallBacks,
        ))
        .expect("CFArrayCreate")
    }
}

/// A small mutable CFDictionary builder with CF-type keys and values.
pub struct CfDict(CfOwned);

impl Default for CfDict {
    fn default() -> Self {
        Self::new()
    }
}

impl CfDict {
    pub fn new() -> Self {
        unsafe {
            let d = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            Self(CfOwned::from_owned(d).expect("CFDictionaryCreateMutable"))
        }
    }

    /// Sets `key` to `value`. The dictionary retains both.
    ///
    /// # Safety
    /// `key` and `value` must be valid CF objects.
    pub unsafe fn set(&mut self, key: CFStringRef, value: *const c_void) -> &mut Self {
        CFDictionarySetValue(self.0.as_mut_ptr(), key, value);
        self
    }

    /// # Safety
    /// `key` must be a valid CFString.
    pub unsafe fn set_i32(&mut self, key: CFStringRef, v: i32) -> &mut Self {
        let n = cf_i32(v);
        self.set(key, n.as_ptr())
    }

    /// # Safety
    /// `key` must be a valid CFString.
    pub unsafe fn set_bool(&mut self, key: CFStringRef, v: bool) -> &mut Self {
        self.set(key, cf_bool(v))
    }

    /// # Safety
    /// `key` must be a valid CFString.
    pub unsafe fn set_dict(&mut self, key: CFStringRef, v: &CfDict) -> &mut Self {
        self.set(key, v.as_ptr())
    }

    #[inline]
    pub fn as_ptr(&self) -> CFDictionaryRef {
        self.0.as_ptr()
    }
}
