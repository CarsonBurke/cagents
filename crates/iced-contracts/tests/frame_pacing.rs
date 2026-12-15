use std::num::{NonZeroIsize, NonZeroU32};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use iced_winit::frame_pacing::{Deadline, RefreshGate, paces_redraw_requests};
use iced_winit::winit::raw_window_handle::{
    AndroidNdkWindowHandle, AppKitWindowHandle, DrmWindowHandle, RawWindowHandle,
    WaylandWindowHandle, WebCanvasWindowHandle, Win32WindowHandle, XcbWindowHandle,
    XlibWindowHandle,
};

const HZ_60: Duration = Duration::from_micros(16_667);

// An animation that asks for every frame requests its next redraw right
// after a present. Only Wayland's frame callbacks and the web's animation
// frames hold it for the display; with vsync off, X11, Windows and macOS
// delivered it at once, so a spinner drew hundreds of frames a second. Any
// other platform gets a deadline rather than being assumed to pace.
#[test]
fn only_wayland_and_the_web_pace_redraw_requests() {
    let view = NonNull::<u8>::dangling().cast();

    assert!(paces_redraw_requests(RawWindowHandle::Wayland(
        WaylandWindowHandle::new(view)
    )));
    // winit's web backend reports its canvas.
    assert!(paces_redraw_requests(RawWindowHandle::WebCanvas(
        WebCanvasWindowHandle::new(view)
    )));

    for handle in [
        RawWindowHandle::Xlib(XlibWindowHandle::new(1)),
        RawWindowHandle::Xcb(XcbWindowHandle::new(NonZeroU32::MIN)),
        RawWindowHandle::Win32(Win32WindowHandle::new(NonZeroIsize::MIN)),
        RawWindowHandle::AppKit(AppKitWindowHandle::new(view)),
        RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(view)),
        RawWindowHandle::Drm(DrmWindowHandle::new(1)),
    ] {
        assert!(!paces_redraw_requests(handle), "{handle:?}");
    }
}

// Frames are due on the display's refresh grid, so the time each wake-up
// and draw takes does not accumulate and lower the rate below the display's.
#[test]
fn deadline_frames_stay_on_the_refresh_grid() {
    let mut deadline = Deadline::default();
    let start = Instant::now();
    let ms = Duration::from_millis;

    deadline.frame_started(start);
    assert_eq!(deadline.next_frame(start + ms(5), || HZ_60), start + HZ_60);

    // The frame starts and presents a little late; the next is still due
    // one interval after the last was due, not after it started.
    deadline.frame_started(start + HZ_60 + ms(2));
    assert_eq!(
        deadline.next_frame(start + HZ_60 + ms(6), || HZ_60),
        start + HZ_60 * 2
    );

    // A frame drawn for input early in the interval leaves the pending one
    // due; one drawn late in it takes the pending frame's place.
    deadline.frame_started(start + HZ_60 + ms(4));
    assert_eq!(
        deadline.next_frame(start + HZ_60 + ms(6), || HZ_60),
        start + HZ_60 * 2
    );
    deadline.frame_started(start + HZ_60 + ms(12));
    assert_eq!(
        deadline.next_frame(start + HZ_60 + ms(14), || HZ_60),
        start + HZ_60 * 3
    );
}

// A frame slower than the display, or the first after a pause, starts a
// new grid instead of waiting for a slot on the old one.
#[test]
fn a_slow_or_resumed_deadline_frame_starts_a_new_grid() {
    let mut deadline = Deadline::default();
    let start = Instant::now();
    let ms = Duration::from_millis;

    deadline.frame_started(start);
    assert_eq!(deadline.next_frame(start, || HZ_60), start + HZ_60);

    // Slow: it started on time and took longer than an interval.
    deadline.frame_started(start + HZ_60);
    let late = start + HZ_60 + ms(25);
    assert_eq!(deadline.next_frame(late, || HZ_60), late);

    // Resumed: the last deadline is long past.
    let resumed = start + ms(1_000);
    deadline.frame_started(resumed);
    assert_eq!(
        deadline.next_frame(resumed + ms(3), || HZ_60),
        resumed + HZ_60
    );
}

// Looking the display's refresh rate up costs a CoreGraphics or X11 round
// trip, so it happens once until the display may have changed rather than
// once per frame.
#[test]
fn a_deadline_looks_up_the_refresh_interval_until_the_display_changes() {
    let mut deadline = Deadline::default();
    let now = Instant::now();
    let hz_120 = Duration::from_micros(8_333);

    assert_eq!(deadline.next_frame(now, || hz_120), now + hz_120);
    assert_eq!(
        deadline.next_frame(now, || unreachable!("the interval is known")),
        now + hz_120
    );

    deadline.display_may_have_changed();
    let presented = now + hz_120 + Duration::from_millis(1);
    assert_eq!(
        deadline.next_frame(presented, || HZ_60),
        now + hz_120 + HZ_60
    );
}

// On macOS timed redraws, content updates and input drew between the
// display link's animation frames, so a spinner presented about 68 unevenly
// spaced frames a second to a 60 Hz display, most of which it never showed.
// A frame starts at once only if none has since the display's last refresh;
// the rest wait for the next refresh.
#[test]
fn the_gate_admits_one_frame_per_refresh() {
    let mut gate = RefreshGate::default();
    let refresh = Instant::now();
    let ms = Duration::from_millis;

    // Nothing has drawn yet.
    assert!(gate.admit(refresh + ms(1), false));
    gate.frame_started(refresh + ms(1));
    gate.refreshed(refresh, HZ_60);

    // A timed redraw or streamed content in the same refresh waits.
    assert!(!gate.admit(refresh + ms(5), false));
    assert!(!gate.admit(refresh + ms(16), false));

    // After the next refresh, which the gate extrapolates while the display
    // link is paused, the next frame may start.
    assert!(gate.admit(refresh + HZ_60 + ms(1), false));
    gate.frame_started(refresh + HZ_60 + ms(1));
    assert!(!gate.admit(refresh + HZ_60 + ms(3), false));
    assert!(gate.admit(refresh + HZ_60 * 4 + ms(3), false));
}

// An input frame must present at the next refresh, not one later, even when
// an animation or content frame already drew early in this refresh. It may
// start once per refresh on top of the paced frame.
#[test]
fn the_gate_admits_one_more_frame_per_refresh_for_input() {
    let mut gate = RefreshGate::default();
    let refresh = Instant::now();
    let ms = Duration::from_millis;
    gate.refreshed(refresh, HZ_60);

    // The spinner's frame at this refresh.
    assert!(gate.admit(refresh + ms(1), false));
    gate.frame_started(refresh + ms(1));

    // A key press later in the refresh draws at once.
    assert!(gate.admit(refresh + ms(8), true));
    gate.frame_started(refresh + ms(8));

    // Neither more input nor content draws again before the next refresh.
    assert!(!gate.admit(refresh + ms(12), true));
    assert!(!gate.admit(refresh + ms(12), false));

    // At the next refresh, the paced frame and an input frame may start.
    assert!(gate.admit(refresh + HZ_60 + ms(1), false));
    gate.frame_started(refresh + HZ_60 + ms(1));
    assert!(gate.admit(refresh + HZ_60 + ms(2), true));
}

// The extra frame is for the first input in each refresh. Further input in
// the same refresh waits for the next one, and a frame asked for both for
// content and for input counts as the input frame.
#[test]
fn the_gate_admits_only_the_first_input_frame_in_a_refresh() {
    let mut gate = RefreshGate::default();
    let refresh = Instant::now();
    let ms = Duration::from_millis;
    gate.refreshed(refresh, HZ_60);

    // Streamed content and a key press share one frame.
    assert!(gate.admit(refresh + ms(2), false));
    assert!(gate.admit(refresh + ms(2), true));
    gate.frame_started(refresh + ms(3));
    gate.frame_presented(refresh + ms(5));

    // That was this refresh's input frame.
    assert!(!gate.admit(refresh + ms(9), true));
    assert!(!gate.admit(refresh + ms(9), false));
    assert!(gate.admit(refresh + HZ_60 + ms(1), true));
}

// A frame that starts before a refresh and presents after it shows at the
// refresh after that, so the next frame waits for it rather than presenting
// in the same refresh.
#[test]
fn the_gate_counts_a_frame_from_when_it_presented() {
    let mut gate = RefreshGate::default();
    let refresh = Instant::now();
    let ms = Duration::from_millis;
    gate.refreshed(refresh, HZ_60);

    assert!(gate.admit(refresh + ms(12), true));
    gate.frame_started(refresh + ms(12));
    // While it draws, its start stands in for its present.
    assert!(!gate.admit(refresh + ms(14), false));
    gate.frame_presented(refresh + HZ_60 + ms(2));

    assert!(!gate.admit(refresh + HZ_60 + ms(3), false));
    assert!(!gate.admit(refresh + HZ_60 + ms(3), true));
    assert!(gate.admit(refresh + HZ_60 * 2 + ms(1), false));
}

// Until the display link reports a refresh, the gate admits frames one
// refresh interval apart rather than holding them. Once it has reported one,
// refreshes follow at the reported interval, as on a 120 Hz display.
#[test]
fn the_gate_admits_frames_an_interval_apart_until_it_knows_the_refreshes() {
    let mut gate = RefreshGate::default();
    let start = Instant::now();
    let ms = Duration::from_millis;

    gate.frame_started(start);
    gate.frame_presented(start + ms(2));
    assert!(!gate.admit(start + ms(18), false));
    assert!(gate.admit(start + ms(2) + HZ_60, false));

    let hz_120 = Duration::from_micros(8_333);
    gate.refreshed(start + ms(100), hz_120);
    gate.frame_started(start + ms(101));
    gate.frame_presented(start + ms(103));
    assert!(!gate.admit(start + ms(105), false));
    assert!(gate.admit(start + ms(100) + hz_120 + ms(1), false));
}
