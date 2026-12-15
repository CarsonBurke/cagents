//! Paces a window's every-frame animations to its display.
//!
//! An animation that asks for every display frame (`AnimationRequest::
//! EveryFrame`) requests its next redraw as soon as a frame is presented.
//! Only Wayland holds that redraw until the display can show it, through
//! frame callbacks. The application's surfaces do not synchronize with the
//! display either (`vsync` is off, so wgpu presents with `AutoNoVsync`), so
//! elsewhere the animation runs as fast as the window can draw: on macOS a
//! spinner presented about 240 frames a second to a 60 Hz display, costing
//! the UI and WindowServer about half a core each.
//!
//! [`FramePacing`] chooses how a window's next animation frame waits for the
//! display:
//!
//! - Wayland, and the other platforms whose windowing system paces a redraw
//!   request, keep asking for the redraw at once.
//! - macOS 14 and later use the window's display link, which requests the
//!   redraw at the display's next refresh.
//! - X11, Windows and earlier macOS schedule the redraw one refresh interval
//!   of the window's display after the current frame started.

#[cfg(target_os = "macos")]
mod display_link;

use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use std::sync::Arc;
use std::time::{Duration, Instant};

/// The refresh interval assumed where the platform reports none: 60 Hz's.
const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_micros(16_667);

/// How one window's next animation frame waits for its display.
pub(crate) enum FramePacing {
    /// The windowing system holds a redraw request until the display can
    /// show the frame.
    Platform,
    /// The window's display link requests the redraw at the next refresh.
    #[cfg(target_os = "macos")]
    DisplayLink(display_link::DisplayLink),
    /// The redraw is due one refresh interval after the frame started.
    Deadline(Deadline),
}

impl FramePacing {
    /// The pacing for a window. Must be called on the thread that created
    /// the window, as iced-winit does.
    pub(crate) fn new(window: &Arc<dyn winit::window::Window>) -> Self {
        let Ok(handle) = window.window_handle() else {
            return Self::Platform;
        };
        if paces_redraw_requests(handle.as_raw()) {
            return Self::Platform;
        }
        #[cfg(target_os = "macos")]
        if let Some(link) = display_link::DisplayLink::new(window) {
            return Self::DisplayLink(link);
        }
        Self::Deadline(Deadline::default())
    }

    /// Asks for the window's next animation frame after a frame presented
    /// at `now`. Returns when the frame is due, where the caller must
    /// schedule it.
    pub(crate) fn request_frame(
        &mut self,
        window: &dyn winit::window::Window,
        now: Instant,
    ) -> Option<Instant> {
        match self {
            Self::Platform => {
                window.request_redraw();
                None
            }
            #[cfg(target_os = "macos")]
            Self::DisplayLink(link) => {
                link.request_frame();
                None
            }
            Self::Deadline(deadline) => {
                Some(deadline.next_frame(now, || refresh_interval(window)))
            }
        }
    }

    /// Notes that a frame started at `now`, which satisfies an animation
    /// frame still waiting for the display.
    pub(crate) fn frame_started(&mut self, now: Instant) {
        match self {
            Self::Platform => {}
            #[cfg(target_os = "macos")]
            Self::DisplayLink(link) => link.cancel(),
            Self::Deadline(deadline) => deadline.frame_started(now),
        }
    }

    /// Notes that the window may now be on another display.
    pub(crate) fn display_may_have_changed(&mut self) {
        if let Self::Deadline(deadline) = self {
            deadline.display_may_have_changed();
        }
    }
}

/// Animation frames due one refresh interval after the previous one started.
#[derive(Debug, Default)]
pub struct Deadline {
    started: Option<Instant>,
    /// The refresh interval of the window's display, looked up once until
    /// the window moves or changes scale.
    interval: Option<Duration>,
}

impl Deadline {
    /// Notes that a frame started at `now`.
    pub fn frame_started(&mut self, now: Instant) {
        self.started = Some(now);
    }

    /// When the next frame is due, after one presented at `now`: one refresh
    /// interval after the frame started, or after `now` if none has.
    /// `refresh_interval` looks up the display's interval when it is not
    /// known.
    pub fn next_frame(
        &mut self,
        now: Instant,
        refresh_interval: impl FnOnce() -> Duration,
    ) -> Instant {
        self.started.unwrap_or(now)
            + *self.interval.get_or_insert_with(refresh_interval)
    }

    /// Forgets the refresh interval, because the window may now be on
    /// another display.
    pub fn display_may_have_changed(&mut self) {
        self.interval = None;
    }
}

/// Whether the windowing system holds a window's redraw requests until the
/// display can show the frame: Wayland's frame callbacks and the web's
/// animation frames do. On X11, Windows and macOS winit delivers the redraw
/// at once.
pub fn paces_redraw_requests(handle: RawWindowHandle) -> bool {
    !matches!(
        handle,
        RawWindowHandle::Xlib(_)
            | RawWindowHandle::Xcb(_)
            | RawWindowHandle::Win32(_)
            | RawWindowHandle::WinRt(_)
            | RawWindowHandle::AppKit(_)
    )
}

/// The refresh interval of the display the window is on.
fn refresh_interval(window: &dyn winit::window::Window) -> Duration {
    window
        .current_monitor()
        .and_then(|monitor| monitor.current_video_mode())
        .and_then(|mode| mode.refresh_rate_millihertz())
        .map_or(DEFAULT_REFRESH_INTERVAL, |millihertz| {
            Duration::from_secs_f64(1_000.0 / f64::from(millihertz.get()))
        })
}
