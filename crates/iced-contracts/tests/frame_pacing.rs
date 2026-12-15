use std::num::{NonZeroIsize, NonZeroU32};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use iced_winit::frame_pacing::{Deadline, paces_redraw_requests};
use iced_winit::winit::raw_window_handle::{
    AppKitWindowHandle, RawWindowHandle, WaylandWindowHandle, WebWindowHandle, Win32WindowHandle,
    XcbWindowHandle, XlibWindowHandle,
};

const HZ_60: Duration = Duration::from_micros(16_667);

// An animation that asks for every frame requests its next redraw right
// after a present. Only Wayland's frame callbacks and the web's animation
// frames hold it for the display; with vsync off, X11, Windows and macOS
// delivered it at once, so a spinner drew hundreds of frames a second.
#[test]
fn only_wayland_and_the_web_pace_redraw_requests() {
    let view = NonNull::<u8>::dangling().cast();

    assert!(paces_redraw_requests(RawWindowHandle::Wayland(
        WaylandWindowHandle::new(view)
    )));
    assert!(paces_redraw_requests(RawWindowHandle::Web(
        WebWindowHandle::new(1)
    )));

    for handle in [
        RawWindowHandle::Xlib(XlibWindowHandle::new(1)),
        RawWindowHandle::Xcb(XcbWindowHandle::new(NonZeroU32::MIN)),
        RawWindowHandle::Win32(Win32WindowHandle::new(NonZeroIsize::MIN)),
        RawWindowHandle::AppKit(AppKitWindowHandle::new(view)),
    ] {
        assert!(!paces_redraw_requests(handle), "{handle:?}");
    }
}

// A deadline counts from when the frame started, so the time a frame takes
// to draw and present does not lower the frame rate below the display's.
#[test]
fn a_deadline_frame_is_due_one_interval_after_its_frame_started() {
    let mut deadline = Deadline::default();
    let start = Instant::now();

    assert_eq!(deadline.next_frame(start, || HZ_60), start + HZ_60);

    deadline.frame_started(start);
    let presented = start + Duration::from_millis(5);
    assert_eq!(deadline.next_frame(presented, || HZ_60), start + HZ_60);

    // A frame slower than the display is due at once.
    let late = start + Duration::from_millis(20);
    assert!(deadline.next_frame(late, || HZ_60) <= late);
}

// Looking the display's refresh rate up costs a CoreGraphics or X11 round
// trip, so it happens once per display rather than once per frame.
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
    assert_eq!(deadline.next_frame(now, || HZ_60), now + HZ_60);
}
