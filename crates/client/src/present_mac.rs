//! Zero-copy presentation on macOS.
//!
//! The decoder's output is an IOSurface in GPU memory. Setting that surface as
//! a `CALayer`'s contents hands it straight to the WindowServer, which scans
//! it out (converting YCbCr → RGB in the compositor): no readback, no upload,
//! no intermediate texture, and no draw call of our own.

use crate::session::Presenter;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSColor, NSView};
use objc2_quartz_core::{kCAGravityResizeAspect, CAAutoresizingMask, CALayer, CATransaction};
use opensky_mac::PixelBuffer;

pub struct LayerPresenter {
    layer: Retained<CALayer>,
    /// The two most recently submitted frames.
    ///
    /// What actually keeps a surface from being recycled while it is on screen
    /// is not this: it is the IOSurface *use count*. The layer (and through it
    /// the WindowServer) marks the surface in use for as long as it may be
    /// scanned out, and `CVPixelBufferPool` will not hand out a buffer whose
    /// surface is in use — the same mechanism every IOSurface-based video
    /// path relies on. Holding the pixel buffers here as well is belt and
    /// braces for the short window between `setContents` and the render
    /// server picking the surface up; it is not a completion fence.
    held: [Option<PixelBuffer>; 2],
}

// SAFETY: this is narrowly about the one video sublayer created in `attach`,
// which nothing else holds a reference to. After `attach` it is touched only
// from the decode thread, and only to assign `contents` inside an explicit
// CATransaction — the documented way to mutate a layer off the main thread.
// The main thread never reads or writes this layer again (its geometry follows
// the superlayer through the autoresizing mask, inside Core Animation).
unsafe impl Send for LayerPresenter {}

impl LayerPresenter {
    /// Adds a video layer filling `view`. Must be called on the main thread
    /// (which holding a `&NSView` guarantees).
    pub fn attach(view: &NSView) -> Option<Self> {
        view.setWantsLayer(true);
        let root = view.layer()?;
        let layer = CALayer::new();
        layer.setFrame(root.bounds());
        layer.setAutoresizingMask(CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable);
        // Aspect-fit: the remote display is never stretched; bars are black.
        layer.setContentsGravity(unsafe { kCAGravityResizeAspect });
        layer.setOpaque(true);
        root.addSublayer(&layer);
        if let Some(window) = view.window() {
            window.setBackgroundColor(Some(&NSColor::blackColor()));
        }
        Some(Self { layer, held: [None, None] })
    }
}

impl Presenter for LayerPresenter {
    fn present(&mut self, frame: &PixelBuffer) -> bool {
        let surface = frame.io_surface();
        if surface.is_null() {
            // Not IOSurface-backed: nothing we can hand the compositor. Say so
            // rather than let it be counted as shown.
            return false;
        }
        CATransaction::begin();
        // No implicit cross-fade between frames.
        CATransaction::setDisableActions(true);
        // SAFETY: an IOSurfaceRef is a valid CALayer `contents` object, and the
        // layer retains it for as long as it is displayed.
        unsafe { self.layer.setContents(Some(&*(surface as *const AnyObject))) };
        CATransaction::commit();
        // Send it to the render server now, not at the next run-loop turn.
        CATransaction::flush();
        self.held[1] = self.held[0].take();
        self.held[0] = Some(frame.clone());
        true
    }
}
