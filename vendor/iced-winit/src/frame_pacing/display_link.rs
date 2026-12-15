//! A window's display link on macOS 14 and later.
//!
//! [`DisplayLink`] holds a `CADisplayLink` from the window's content view,
//! which follows the display the view is on. A redraw the window's
//! [`RefreshGate`] holds back unpauses it, and the next refresh requests the
//! redraw. Each frame also unpauses it for one refresh, so that the gate
//! learns when the display refreshes. It pauses again at a refresh with
//! nothing to draw, so an idle window takes no display callbacks.

use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::NSView;
use objc2_foundation::{NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink};

use super::RefreshGate;

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// What a display callback redraws, and when the display refreshes.
struct TickIvars {
    window: Weak<dyn winit::window::Window>,
    gate: RefCell<RefreshGate>,
    /// Whether a redraw waits for the next refresh.
    pending: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Tick` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IcedWinitDisplayLinkTick"]
    #[ivars = TickIvars]
    struct Tick;

    unsafe impl NSObjectProtocol for Tick {}

    impl Tick {
        /// A display refresh while the window draws.
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            let ivars = self.ivars();
            // The link's timestamps are in media time; the refresh it
            // reports has passed.
            let since = (CACurrentMediaTime() - link.timestamp()).max(0.0);
            let refreshed = Instant::now()
                .checked_sub(Duration::from_secs_f64(since))
                .unwrap_or_else(Instant::now);
            let interval = link.targetTimestamp() - link.timestamp();
            let interval = if interval > 0.0 {
                interval
            } else {
                link.duration()
            };
            ivars.gate.borrow_mut().refreshed(
                refreshed,
                Duration::try_from_secs_f64(interval).unwrap_or_default(),
            );

            if !ivars.pending.replace(false) {
                link.setPaused(true);
            } else if let Some(window) = ivars.window.upgrade() {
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
        let this = Self::alloc(mtm).set_ivars(TickIvars {
            window,
            gate: RefCell::default(),
            pending: Cell::new(false),
        });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// A display link that paces one window's frames to its display.
pub struct DisplayLink {
    link: Retained<CADisplayLink>,
    tick: Retained<Tick>,
}

impl DisplayLink {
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

        Some(Self { link, tick })
    }

    /// Asks for a frame that redraws the window, for input when
    /// `for_input`: at once if the gate admits it, otherwise at the
    /// display's next refresh. Returns whether it was asked for at once.
    pub fn request_redraw(&self, now: Instant, for_input: bool) -> bool {
        let ivars = self.tick.ivars();
        if ivars.gate.borrow_mut().admit(now, for_input) {
            if let Some(window) = ivars.window.upgrade() {
                window.request_redraw();
            }
            true
        } else {
            ivars.pending.set(true);
            self.link.setPaused(false);
            false
        }
    }

    /// Notes that the frame drawing presented at `now`.
    pub fn frame_presented(&self, now: Instant) {
        self.tick.ivars().gate.borrow_mut().frame_presented(now);
    }

    /// Notes that a frame started at `now`, which satisfies a redraw still
    /// waiting for the display. The link runs until the next refresh, which
    /// tells the gate when this frame can have been shown.
    pub fn frame_started(&self, now: Instant) {
        let ivars = self.tick.ivars();
        ivars.gate.borrow_mut().frame_started(now);
        ivars.pending.set(false);
        self.link.setPaused(false);
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        // Removes the link from the run loop and releases its target.
        self.link.invalidate();
    }
}
