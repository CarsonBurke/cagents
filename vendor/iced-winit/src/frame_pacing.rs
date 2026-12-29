//! Paces a window's frames to its display.
//!
//! The application's surfaces do not wait for the display (`vsync` is off,
//! so wgpu presents with `AutoNoVsync`), and winit delivers a redraw request
//! at once everywhere but Wayland and the web. A window that asked for a
//! frame whenever it had something new would present as often as it could
//! draw: an animation asking for every frame drew about 250 frames a second
//! on a 60 Hz Mac, and streamed content, timed redraws and input added
//! frames between the animation's, unevenly spaced, most of which the display
//! never showed.
//!
//! [`FramePacing`] chooses how a window's frames wait for the display:
//!
//! - Wayland's frame callbacks and the web's animation frames already hold a
//!   redraw until the display can show it, so there the redraw is asked for
//!   at once. On Wayland, a [`PlatformPacer`] has a frame for a key or a
//!   click go ahead of the callback.
//! - Everywhere else, including macOS, X11 and Windows, a [`Pacer`] admits
//!   at most one frame per display refresh, one more for input and one more
//!   again for its answer, on a grid of the display's refresh intervals.
//!   Any other frame is due at the next refresh on the grid.
//!
//! The grid is kept by the clock rather than by the display. On macOS a
//! `CADisplayLink` does not report the display's refreshes to a window whose
//! layer presents without display sync: WindowServer composites each present
//! as it arrives, and the link's callbacks follow those composites, 8 to
//! 25 ms apart on a 60 Hz display. Frames paced by it kept that uneven rate,
//! about 68 a second, while frames on a grid of the display's interval
//! present 60 times a second, evenly spaced.

use crate::graphics::Compositor;

use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use std::sync::Arc;
use std::time::{Duration, Instant};

/// The refresh interval assumed where the platform reports none: 60 Hz's.
const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_micros(16_667);

/// How one window's frames wait for its display.
pub(crate) enum FramePacing {
    /// The windowing system holds a redraw request until the display can
    /// show the frame.
    Platform {
        pacer: PlatformPacer,
        /// Whether a frame may go ahead of the ones held.
        goes_ahead: bool,
    },
    /// Frames keep a grid of the display's refresh intervals.
    Paced(Pacer),
}

/// When a frame that was asked for starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// At once.
    Now,
    /// When the platform, which was asked for it, can show it.
    Held,
    /// At this time, when the caller must ask the platform for it.
    At(Instant),
}

impl FramePacing {
    /// The pacing for a window whose frames `compositor` presents.
    pub(crate) fn new(
        window: &Arc<dyn winit::window::Window>,
        compositor: &impl Compositor,
    ) -> Self {
        match window.window_handle() {
            Ok(handle) if !paces_redraw_requests(handle.as_raw()) => {
                Self::Paced(Pacer::default())
            }
            _ => Self::Platform {
                pacer: PlatformPacer::default(),
                goes_ahead: presents_at_once(compositor),
            },
        }
    }

    /// Asks for a frame at `now` for `cause`, and returns when it starts.
    pub(crate) fn request_frame(
        &mut self,
        window: &dyn winit::window::Window,
        now: Instant,
        cause: Cause,
    ) -> Start {
        match self {
            Self::Platform { pacer, goes_ahead } => {
                let held = *goes_ahead && holds_redraws(window);
                let starts = pacer.request(held, cause);
                if held && starts {
                    redraw_ahead(window);
                } else {
                    window.request_redraw();
                }
                if starts { Start::Now } else { Start::Held }
            }
            Self::Paced(pacer) => {
                match pacer.request(now, cause, || refresh_interval(window)) {
                    None => {
                        window.request_redraw();
                        Start::Now
                    }
                    Some(due) => Start::At(due),
                }
            }
        }
    }

    /// Notes that a frame of `window` started at `now`, and returns why it
    /// was asked for. It satisfies every frame asked for until then,
    /// including one still due.
    pub(crate) fn frame_started(
        &mut self,
        window: &dyn winit::window::Window,
        now: Instant,
    ) -> Cause {
        match self {
            Self::Platform { pacer, goes_ahead } => {
                pacer.frame_started(*goes_ahead && holds_redraws(window))
            }
            Self::Paced(pacer) => pacer.frame_started(now),
        }
    }

    /// Notes that the window may now be on another display, or its display
    /// may refresh at another rate.
    pub(crate) fn display_may_have_changed(&mut self) {
        if let Self::Paced(pacer) = self {
            pacer.display_may_have_changed();
        }
    }
}

/// Why a window asks for a frame, which decides how many frames may start in
/// one display refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Cause {
    /// An animation, a timed redraw or new content.
    #[default]
    Content,
    /// Input that goes on for many frames, each showing how far it has come:
    /// a scroll, a drag, a gesture or a resize.
    Motion,
    /// Input the user waits to see answered: a key, IME text, a click or a
    /// drop.
    Input,
    /// Shortly after a key, IME text or a click: input or its answer, which
    /// may come after the input's own frame has drawn. A terminal's echo of
    /// a key comes back from the daemon, and a key the application handles
    /// in its update reaches it a moment later.
    Answer,
}

impl Cause {
    /// How many frames for this cause may start in one display refresh on
    /// top of its paced frame: one for input, and one more for an answer.
    fn extra_frames(self) -> u8 {
        match self {
            Self::Content => 0,
            Self::Motion | Self::Input => 1,
            Self::Answer => 2,
        }
    }
}

/// Lets a frame for a key, IME text or a click, and one more for its answer,
/// go ahead of the redraws the platform holds until the display's next
/// refresh.
///
/// A Wayland compositor calls back once it has shown the last frame it was
/// given, and winit holds a redraw until then. While a spinner turns there is
/// nearly always a frame yet to be shown, so a key's own started at the next
/// refresh and was shown at the one after. The compositor shows the last frame
/// it has, so one that starts at once takes that frame's place.
///
/// As many go ahead in a refresh as a [`Pacer`] admits on top of its paced
/// frame. A scroll, a drag or a resize waits, unlike there: its events come
/// about as often as the display refreshes, so every refresh would draw a
/// second frame, at an uneven pace, to show a position a few milliseconds
/// newer.
#[derive(Debug, Default)]
pub struct PlatformPacer {
    /// The frames that started since the platform last asked for one.
    refresh: Refresh,
    /// Why the frame asked for since the last one started is wanted.
    requested: Cause,
}

impl PlatformPacer {
    /// Asks for a frame for `cause`, and returns whether it starts at once,
    /// though the platform holds redraws if `held`. Otherwise it starts when
    /// the platform lets one.
    pub fn request(&mut self, held: bool, cause: Cause) -> bool {
        let starts =
            !held || cause >= Cause::Input && self.refresh.admits(cause);
        if starts {
            self.requested = self.requested.max(cause);
        }
        starts
    }

    /// Notes that a frame started, ahead of the platform's if it still holds
    /// redraws, and returns why it was asked for. It satisfies every frame
    /// asked for until then.
    pub fn frame_started(&mut self, held: bool) -> Cause {
        let cause = std::mem::take(&mut self.requested);
        if !held {
            self.refresh = Refresh::default();
        }
        self.refresh.count(cause);
        cause
    }
}

/// Admits at most one frame per display refresh, one more for input and one
/// more again for its answer, on a grid of the display's refresh intervals.
///
/// The first frame in each refresh on the grid may start at once, for any
/// cause. Input may also start one more, so that it presents at the next
/// refresh even after an animation or content frame drew earlier in the same
/// one, and input or its answer shortly after a key or a click one more
/// again. Any other frame is due at the next refresh on the grid.
///
/// Frames due on the grid keep its phase, so the time each wake-up and draw
/// takes neither accumulates nor lowers the rate below the display's. A
/// frame asked for an interval or more after the last one started, the
/// first after a pause or after a frame slower than the display, starts at
/// once and a new grid with it.
#[derive(Debug, Default)]
pub struct Pacer {
    /// The display's refresh interval, looked up once until the display may
    /// have changed.
    interval: Option<Duration>,
    /// A refresh on the grid: where the current run of frames began.
    grid: Option<Instant>,
    /// When the last frame started.
    last_frame: Option<Instant>,
    /// The frames that started in the latest refresh with any.
    refresh: Refresh,
    /// Why the frame asked for since the last one started is wanted.
    requested: Cause,
}

/// The frames that started in one refresh on the grid.
#[derive(Debug, Default, Clone, Copy)]
struct Refresh {
    at: Option<Instant>,
    paced: bool,
    extra_frames: u8,
}

impl Refresh {
    /// Whether a frame for `cause` may still start in this refresh.
    fn admits(&self, cause: Cause) -> bool {
        !self.paced || self.extra_frames < cause.extra_frames()
    }

    /// Counts a frame for `cause`: the first in the refresh is its paced
    /// frame, whatever asked for it.
    fn count(&mut self, cause: Cause) {
        if !self.paced {
            self.paced = true;
        } else if cause != Cause::Content {
            self.extra_frames += 1;
        }
    }
}

impl Pacer {
    /// Asks for a frame at `now` for `cause`. Returns `None` if it may start
    /// at once, otherwise when it is due. `refresh_interval` looks up the
    /// display's interval when it is not known.
    pub fn request(
        &mut self,
        now: Instant,
        cause: Cause,
        refresh_interval: impl FnOnce() -> Duration,
    ) -> Option<Instant> {
        let interval = *self.interval.get_or_insert_with(refresh_interval);
        let refresh = match (self.grid, self.last_frame) {
            (Some(grid), Some(last)) if now < last + interval => {
                latest_refresh(grid, interval, now)
            }
            _ => {
                self.grid = Some(now);
                now
            }
        };
        if self.frames_in(refresh).admits(cause) {
            self.requested = self.requested.max(cause);
            None
        } else {
            Some(refresh + interval)
        }
    }

    /// Notes that a frame started at `now`, and returns why it was asked
    /// for. It satisfies every frame asked for until then.
    pub fn frame_started(&mut self, now: Instant) -> Cause {
        let interval = self.interval.unwrap_or(DEFAULT_REFRESH_INTERVAL);
        let grid = *self.grid.get_or_insert(now);
        let refresh = latest_refresh(grid, interval, now);
        let cause = std::mem::take(&mut self.requested);
        let mut frames = self.frames_in(refresh);
        frames.count(cause);
        self.refresh = frames;
        self.last_frame = Some(now);
        cause
    }

    /// Forgets the refresh interval, because the window may now be on
    /// another display or its display may refresh at another rate.
    pub fn display_may_have_changed(&mut self) {
        self.interval = None;
    }

    /// The frames that started in the refresh at `at`.
    fn frames_in(&self, at: Instant) -> Refresh {
        if self.refresh.at == Some(at) {
            self.refresh
        } else {
            Refresh {
                at: Some(at),
                ..Refresh::default()
            }
        }
    }
}

/// The last refresh on the grid through `grid` at or before `now`.
fn latest_refresh(grid: Instant, interval: Duration, now: Instant) -> Instant {
    let interval_ns = interval.as_nanos().max(1);
    if let Some(elapsed) = now.checked_duration_since(grid) {
        let refreshes = elapsed.as_nanos() / interval_ns;
        grid + interval.saturating_mul(refreshes.try_into().unwrap_or(u32::MAX))
    } else {
        let refreshes = (grid - now).as_nanos().div_ceil(interval_ns);
        grid.checked_sub(
            interval.saturating_mul(refreshes.try_into().unwrap_or(u32::MAX)),
        )
        .unwrap_or(now)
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

/// Whether a frame can be presented without waiting for the display to show
/// the last one, so that one that goes ahead doesn't hold up the application.
///
/// Vulkan has a present mode for that on every Wayland compositor. OpenGL waits
/// in `eglSwapBuffers`, and drawing in software may wait for a buffer.
fn presents_at_once(compositor: &impl Compositor) -> bool {
    compositor.information().backend == "Vulkan"
}

/// Whether the platform now holds the redraws `window` asks for.
fn holds_redraws(window: &dyn winit::window::Window) -> bool {
    #[cfg(wayland_platform)]
    {
        use winit_wayland::WindowExtWayland;

        window.awaits_frame_callback()
    }
    #[cfg(not(wayland_platform))]
    {
        let _ = window;
        false
    }
}

/// Asks for a redraw of `window` that starts though its platform holds them.
fn redraw_ahead(window: &dyn winit::window::Window) {
    #[cfg(wayland_platform)]
    {
        use winit_wayland::WindowExtWayland;

        window.request_redraw_ahead();
    }
    #[cfg(not(wayland_platform))]
    window.request_redraw();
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
