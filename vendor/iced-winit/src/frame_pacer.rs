//! Paces a window's animation frames to its display on macOS.
//!
//! An animation that asks for every display frame (`AnimationRequest::
//! EveryFrame`) requests the next redraw as soon as a frame is presented, and
//! relies on the platform to hold that redraw until the display can show it.
//! Wayland does, through frame callbacks, and a FIFO swapchain does on X11
//! and Windows by blocking the next acquire. A windowed `CAMetalLayer` does
//! not: Core Animation lets the app present faster than the display
//! refreshes and shows only the latest drawable, so a spinner presented about
//! 240 frames a second on a 60 Hz display, costing the UI and WindowServer
//! about half a core each.
//!
//! [`FramePacer`] holds a `CADisplayLink` from the window's content view,
//! which follows the display the view is on, including ProMotion's variable
//! rate. It stays paused until an animation asks for a frame, then requests
//! one redraw at the next display refresh and pauses again, so an idle window
//! takes no display callbacks.

use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::NSView;
use objc2_foundation::{NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::CADisplayLink;

use std::sync::{Arc, Weak};

/// What a display callback redraws.
struct TickIvars {
    window: Weak<dyn winit::window::Window>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Tick` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IcedWinitFramePacerTick"]
    #[ivars = TickIvars]
    struct Tick;

    unsafe impl NSObjectProtocol for Tick {}

    impl Tick {
        /// One display refresh after an animation asked for a frame.
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            link.setPaused(true);
            if let Some(window) = self.ivars().window.upgrade() {
                window.request_redraw();
            }
        }
    }
);

impl Tick {
    fn new(
        mtm: MainThreadMarker,
        window: Weak<dyn winit::window::Window>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TickIvars { window });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// A display link that redraws one window at its display's next refresh.
pub struct FramePacer {
    link: Retained<CADisplayLink>,
}

impl FramePacer {
    /// The window's display link, where AppKit provides one per view (macOS
    /// 14 and later). Must be called on the main thread, as iced-winit
    /// creates its windows.
    pub fn new(window: &Arc<dyn winit::window::Window>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: the handle names the window's live content view, which
        // `window` keeps alive for this call, on the main thread.
        let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
        if !view.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
            return None;
        }

        let tick = Tick::new(mtm, Arc::downgrade(window));
        // SAFETY: `tick` is a `Tick`, which implements `tick:` taking the
        // link. The link retains its target until it is invalidated.
        let link =
            unsafe { view.displayLinkWithTarget_selector(&tick, sel!(tick:)) };
        link.setPaused(true);
        // SAFETY: the main run loop, on the main thread. The common modes
        // keep animations running while a menu is open or the window is
        // resized.
        unsafe {
            link.addToRunLoop_forMode(
                &NSRunLoop::mainRunLoop(),
                NSRunLoopCommonModes,
            );
        }

        Some(Self { link })
    }

    /// Redraws the window at the display's next refresh.
    pub fn request_frame(&self) {
        self.link.setPaused(false);
    }

    /// Drops a frame requested but not yet due.
    pub fn cancel(&self) {
        self.link.setPaused(true);
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        // Removes the link from the run loop and releases its target.
        self.link.invalidate();
    }
}
