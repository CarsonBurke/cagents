//! Paces a window's frames to its display.
//!
//! An animation that asks for every display frame (`AnimationRequest::
//! EveryFrame`) requests its next redraw as soon as a frame is presented.
//! Only Wayland's frame callbacks and the web's animation frames hold that
//! redraw until the display can show it. The application's surfaces do not
//! synchronize with the display either (`vsync` is off, so wgpu presents
//! with `AutoNoVsync`), so elsewhere the animation runs as fast as the window
//! can draw: on macOS a spinner presented about 250 frames a second to a
//! 60 Hz display, costing the UI and WindowServer about half a core each.
//!
//! [`FramePacing`] chooses how a window's next animation frame waits for the
//! display:
//!
//! - Wayland and the web keep asking for the redraw at once.
//! - macOS 14 and later use the window's display link, which requests the
//!   redraw at the display's next refresh.
//! - Every other platform, including X11, Windows and earlier macOS,
//!   schedules the redraw on a grid of the display's refresh intervals.
//!
//! On macOS 14 and later the display link paces every other redraw too:
//! timed widget redraws, application updates such as streamed content, and
//! input. A window whose surface does not wait for the display would
//! otherwise present several frames in one refresh, unevenly spaced, of which
//! the display shows only the last. [`RefreshGate`] admits at most one frame
//! per refresh, and one more for input, so that the first input in each
//! refresh still presents at the next one.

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
    /// The redraw is due at the next refresh interval.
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
                let _ = link.request_redraw(now, false);
                None
            }
            Self::Deadline(deadline) => {
                Some(deadline.next_frame(now, || refresh_interval(window)))
            }
        }
    }

    /// Asks for a frame that redraws the window, for input when
    /// `for_input`. Returns whether the platform was asked for it at once;
    /// otherwise the display link asks at the display's next refresh.
    pub(crate) fn request_redraw(
        &mut self,
        window: &dyn winit::window::Window,
        now: Instant,
        for_input: bool,
    ) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::DisplayLink(link) => link.request_redraw(now, for_input),
            Self::Platform | Self::Deadline(_) => {
                window.request_redraw();
                true
            }
        }
    }

    /// Notes that a frame started at `now`, which satisfies a frame still
    /// waiting for the display.
    pub(crate) fn frame_started(&mut self, now: Instant) {
        match self {
            Self::Platform => {}
            #[cfg(target_os = "macos")]
            Self::DisplayLink(link) => link.frame_started(now),
            Self::Deadline(deadline) => deadline.frame_started(now),
        }
    }

    /// Notes that the frame that started last presented at `now`.
    pub(crate) fn frame_presented(&mut self, now: Instant) {
        #[cfg(target_os = "macos")]
        if let Self::DisplayLink(link) = self {
            link.frame_presented(now);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = now;
    }

    /// Notes that the window may now be on another display, or its display
    /// may refresh at another rate.
    pub(crate) fn display_may_have_changed(&mut self) {
        if let Self::Deadline(deadline) = self {
            deadline.display_may_have_changed();
        }
    }
}

/// Animation frames due at whole refresh intervals, so they keep the
/// display's rate instead of drifting by each frame's wake-up latency.
#[derive(Debug, Default)]
pub struct Deadline {
    /// When the last frame started.
    started: Option<Instant>,
    /// When the last requested frame was due.
    due: Option<Instant>,
    /// The refresh interval of the window's display, looked up once until
    /// the display may have changed.
    interval: Option<Duration>,
}

impl Deadline {
    /// Notes that a frame started at `now`.
    pub fn frame_started(&mut self, now: Instant) {
        self.started = Some(now);
    }

    /// When the next frame is due, after one presented at `now`.
    ///
    /// A frame still pending stays due: another frame drawn early in its
    /// interval, for input, does not move it, while one drawn in the last
    /// half of the interval takes its place. Otherwise the next frame is due
    /// one interval after the last one was due. A frame slower than the display, or the
    /// first after a pause, starts a new grid: one interval after the last
    /// frame started (or `now`), or at once if that has passed. `refresh_interval`
    /// looks up the display's interval when it is not known.
    pub fn next_frame(
        &mut self,
        now: Instant,
        refresh_interval: impl FnOnce() -> Duration,
    ) -> Instant {
        let interval = *self.interval.get_or_insert_with(refresh_interval);
        let next = match self.due {
            Some(due)
                if due > now
                    && self
                        .started
                        .is_none_or(|started| started + interval / 2 < due) =>
            {
                due
            }
            Some(due) if due + interval > now => due + interval,
            _ => (self.started.unwrap_or(now) + interval).max(now),
        };
        self.due = Some(next);
        next
    }

    /// Forgets the refresh interval, because the window may now be on
    /// another display or its display may refresh at another rate.
    pub fn display_may_have_changed(&mut self) {
        self.interval = None;
    }
}

/// Admits at most one frame per display refresh, and one more for input.
///
/// A frame may start at once if the display has refreshed since the last
/// frame presented, so that its present has been shown. A frame for input may
/// also start if the display has refreshed since the last frame for input
/// presented, so that the first input in each refresh shows at the next one
/// even after an animation or content frame presented earlier in the same
/// refresh. Any other frame waits for the next refresh. While a frame draws,
/// its start stands in for its present.
///
/// The refreshes are those the display link reported, extrapolated by their
/// interval. Until it reports one, or if it stops, frames are admitted one
/// refresh interval apart.
#[derive(Debug, Default)]
pub struct RefreshGate {
    /// When the display last refreshed, as reported, and its interval.
    refresh: Option<(Instant, Duration)>,
    /// When the last frame presented, or started if it has not presented.
    last_frame: Option<Instant>,
    /// When the last frame for input presented, or started if it has not.
    last_input_frame: Option<Instant>,
    /// Whether the frame asked of the platform is for input.
    requested_for_input: bool,
    /// Whether the frame drawing now is for input.
    drawing_input: bool,
}

impl RefreshGate {
    /// Notes that the display refreshed at `at`, and refreshes every
    /// `interval`.
    pub fn refreshed(&mut self, at: Instant, interval: Duration) {
        if !interval.is_zero() {
            self.refresh = Some((at, interval));
        }
    }

    /// Notes that a frame started at `now`.
    pub fn frame_started(&mut self, now: Instant) {
        self.last_frame = Some(now);
        self.drawing_input = std::mem::take(&mut self.requested_for_input);
        if self.drawing_input {
            self.last_input_frame = Some(now);
        }
    }

    /// Notes that the frame drawing presented at `now`. A frame that
    /// started before a refresh and presented after it shows at the next
    /// refresh, so no other frame may start until that one.
    pub fn frame_presented(&mut self, now: Instant) {
        self.last_frame = Some(now);
        if std::mem::take(&mut self.drawing_input) {
            self.last_input_frame = Some(now);
        }
    }

    /// Whether a frame asked for at `now`, for input when `for_input`, may
    /// start at once rather than at the next refresh.
    pub fn admit(&mut self, now: Instant, for_input: bool) -> bool {
        let interval = self
            .refresh
            .map_or(DEFAULT_REFRESH_INTERVAL, |(_, interval)| interval);
        let latest = self.latest_refresh(now);
        // Whether the display has refreshed since a frame presented then.
        let refreshed_since = |frame: Option<Instant>| {
            frame.is_none_or(|frame| {
                latest.is_some_and(|refresh| frame < refresh)
                    || now >= frame + interval
            })
        };
        if refreshed_since(self.last_frame) {
            self.requested_for_input |= for_input;
            true
        } else if for_input && refreshed_since(self.last_input_frame) {
            self.requested_for_input = true;
            true
        } else {
            false
        }
    }

    /// The last refresh at or before `now`.
    fn latest_refresh(&self, now: Instant) -> Option<Instant> {
        let (at, interval) = self.refresh?;
        let elapsed = now.checked_duration_since(at)?;
        let refreshes = elapsed.as_nanos() / interval.as_nanos();
        Some(at + interval.saturating_mul(refreshes.try_into().ok()?))
    }
}

/// Whether the windowing system holds a window's redraw requests until the
/// display can show the frame: Wayland's frame callbacks and the web's
/// animation frames do. Elsewhere winit delivers the redraw at once.
pub fn paces_redraw_requests(handle: RawWindowHandle) -> bool {
    matches!(
        handle,
        RawWindowHandle::Wayland(_)
            | RawWindowHandle::Web(_)
            | RawWindowHandle::WebCanvas(_)
            | RawWindowHandle::WebOffscreenCanvas(_)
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
