//! Diagnostic: save a PNG of one of this process's own windows.
//!
//! A process may image its own windows without the Screen Recording
//! permission, which makes this a way to check what the compositor is really
//! showing for the video layer (`opensky --debug-capture-window out.png`).
#![cfg(target_os = "macos")]

use anyhow::{bail, Result};
use opensky_mac::cf::{kCFAllocatorDefault, CfOwned};
use opensky_mac::cg::{CGPoint, CGRect, CGSize};
use std::ffi::{c_void, CString};
use std::path::Path;

const WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
const WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
const STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCreateImage(bounds: CGRect, list_option: u32, window_id: u32, image_option: u32) -> *const c_void;
    fn CGImageGetWidth(image: *const c_void) -> usize;
    fn CGImageGetHeight(image: *const c_void) -> usize;
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageDestinationCreateWithURL(url: *const c_void, uti: *const c_void, count: usize, options: *const c_void) -> *const c_void;
    fn CGImageDestinationAddImage(dest: *const c_void, image: *const c_void, properties: *const c_void);
    fn CGImageDestinationFinalize(dest: *const c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(alloc: *const c_void, buffer: *const u8, len: isize, is_directory: u8) -> *const c_void;
    fn CFStringCreateWithCString(alloc: *const c_void, c_str: *const std::ffi::c_char, encoding: u32) -> *const c_void;
}

/// Writes a PNG of window `window_number` (an `NSWindow.windowNumber`) to `path`.
/// Returns the image size in pixels.
pub fn capture_own_window(window_number: isize, path: &Path) -> Result<(usize, usize)> {
    // CGRectNull: "the window's own bounds".
    let null_rect = CGRect { origin: CGPoint { x: f64::INFINITY, y: f64::INFINITY }, size: CGSize { width: 0.0, height: 0.0 } };
    let path_bytes = path.as_os_str().as_encoded_bytes();
    let png = CString::new("public.png").unwrap();
    // SAFETY: plain C calls with valid arguments; every created object is owned by a CfOwned.
    unsafe {
        let image = CfOwned::from_owned(CGWindowListCreateImage(
            null_rect,
            WINDOW_LIST_OPTION_INCLUDING_WINDOW,
            window_number as u32,
            WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING,
        ));
        let Some(image) = image else { bail!("the window could not be imaged") };
        let size = (CGImageGetWidth(image.as_ptr()), CGImageGetHeight(image.as_ptr()));
        let Some(url) = CfOwned::from_owned(CFURLCreateFromFileSystemRepresentation(kCFAllocatorDefault, path_bytes.as_ptr(), path_bytes.len() as isize, 0)) else {
            bail!("invalid output path");
        };
        let Some(uti) = CfOwned::from_owned(CFStringCreateWithCString(kCFAllocatorDefault, png.as_ptr(), STRING_ENCODING_UTF8)) else {
            bail!("could not create type identifier");
        };
        let Some(dest) = CfOwned::from_owned(CGImageDestinationCreateWithURL(url.as_ptr(), uti.as_ptr(), 1, std::ptr::null())) else {
            bail!("could not create {}", path.display());
        };
        CGImageDestinationAddImage(dest.as_ptr(), image.as_ptr(), std::ptr::null());
        if !CGImageDestinationFinalize(dest.as_ptr()) {
            bail!("could not write {}", path.display());
        }
        Ok(size)
    }
}
