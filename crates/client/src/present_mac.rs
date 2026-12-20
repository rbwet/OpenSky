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
    /// The frames currently (and previously) on screen. Holding them keeps
    /// their surfaces out of the decoder's pool until they are off screen.
    held: [Option<PixelBuffer>; 2],
}

// SAFETY: the layer is only touched inside explicit CATransactions, which is
// the supported way to mutate a layer tree from a background thread; the
// presenter is owned by the decode thread alone.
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
    fn present(&mut self, frame: &PixelBuffer) {
        let surface = frame.io_surface();
        if surface.is_null() {
            return;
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
    }
}
