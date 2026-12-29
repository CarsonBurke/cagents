use std::num::{NonZeroIsize, NonZeroU32};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use iced_winit::frame_pacing::{Cause, Pacer, PlatformPacer, paces_redraw_requests};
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

const MS: fn(u64) -> Duration = Duration::from_millis;

fn hz_60() -> Duration {
    HZ_60
}

// With vsync off, timed redraws, streamed content and input drew between an
// animation's frames, so a spinner presented about 68 unevenly spaced frames
// a second to a 60 Hz display, most of which it never showed. One frame may
// start per refresh; the rest are due at the next refresh.
#[test]
fn a_pacer_starts_one_frame_per_refresh() {
    let mut pacer = Pacer::default();
    let start = Instant::now();

    // The first frame starts at once, and the grid with it.
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);

    // A timed redraw or streamed content in the same refresh waits.
    assert_eq!(
        pacer.request(start + MS(5), Cause::Content, hz_60),
        Some(start + HZ_60)
    );
    assert_eq!(
        pacer.request(start + MS(16), Cause::Content, hz_60),
        Some(start + HZ_60)
    );

    // Once the next refresh has passed, a frame may start at once.
    pacer.frame_started(start + HZ_60);
    assert_eq!(
        pacer.request(start + HZ_60 + MS(2), Cause::Content, hz_60),
        Some(start + HZ_60 * 2)
    );
}

// Frames due on the grid keep its phase, so the time each wake-up takes
// neither accumulates nor lowers the rate below the display's.
#[test]
fn frames_due_on_the_grid_keep_its_phase() {
    let mut pacer = Pacer::default();
    let start = Instant::now();
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);

    let mut due = pacer.request(start + MS(2), Cause::Content, hz_60).unwrap();
    for (refresh, woke) in [(1, 2), (2, 0), (3, 1), (4, 3)] {
        assert_eq!(due, start + HZ_60 * refresh);
        // The animation's frame starts after the wake-up's latency, and asks
        // for the next one once it has presented.
        let started = due + Duration::from_micros(woke * 300);
        pacer.frame_started(started);
        due = pacer
            .request(started + MS(1), Cause::Content, hz_60)
            .unwrap();
    }
}

// An input frame drawn while the animation's next frame waits belongs to
// the refresh it drew in, not the one the animation waits for, so input in
// that next refresh still draws at once.
#[test]
fn an_input_frame_keeps_to_its_own_refresh() {
    let mut pacer = Pacer::default();
    let start = Instant::now();
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);
    let due = pacer.request(start + MS(2), Cause::Content, hz_60);
    assert_eq!(due, Some(start + HZ_60));

    // A key late in the refresh, with the animation's frame waiting.
    assert_eq!(pacer.request(start + MS(10), Cause::Input, hz_60), None);
    pacer.frame_started(start + MS(10));

    // The animation's frame at the next refresh, then another key in it.
    pacer.frame_started(start + HZ_60);
    assert_eq!(
        pacer.request(start + HZ_60 + MS(1), Cause::Input, hz_60),
        None
    );
}

// An input frame must present at the next refresh, not one later, even when
// an animation or content frame already drew in this refresh. Input may
// start one frame in each refresh on top of the paced frame; more input in
// the same refresh, such as a scroll or drag that reports faster than the
// display refreshes, waits for the next refresh, as content does.
#[test]
fn input_starts_one_more_frame_per_refresh() {
    let mut pacer = Pacer::default();
    let start = Instant::now();

    // The spinner's frame, then a scroll's.
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);
    assert_eq!(pacer.request(start + MS(4), Cause::Input, hz_60), None);
    assert_eq!(pacer.frame_started(start + MS(4)), Cause::Input);

    // Neither more scrolling nor content draws again before the next refresh.
    assert_eq!(
        pacer.request(start + MS(8), Cause::Input, hz_60),
        Some(start + HZ_60)
    );
    assert_eq!(
        pacer.request(start + MS(8), Cause::Content, hz_60),
        Some(start + HZ_60)
    );

    // At the next refresh the paced frame and an input frame may start.
    pacer.frame_started(start + HZ_60);
    assert_eq!(
        pacer.request(start + HZ_60 + MS(2), Cause::Input, hz_60),
        None
    );
}

// The answer to a key or a click can arrive after the input's own frame
// drew: a terminal's echo comes back from the daemon, and a key the
// application handles in its update reaches it a moment later. Shortly after
// such input, it or its answer may start one more frame in the refresh,
// while content still waits.
#[test]
fn an_answer_to_input_starts_one_more_frame_per_refresh() {
    let mut pacer = Pacer::default();
    let start = Instant::now();

    // The spinner's frame, then the key's.
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);
    assert_eq!(pacer.request(start + MS(4), Cause::Input, hz_60), None);
    pacer.frame_started(start + MS(4));

    // Content waits, but the echo, or another key, draws at once.
    assert_eq!(
        pacer.request(start + MS(6), Cause::Content, hz_60),
        Some(start + HZ_60)
    );
    assert_eq!(pacer.request(start + MS(7), Cause::Answer, hz_60), None);
    assert_eq!(pacer.frame_started(start + MS(7)), Cause::Answer);

    // Nothing else draws in this refresh.
    for cause in [Cause::Answer, Cause::Input, Cause::Content] {
        assert_eq!(
            pacer.request(start + MS(9), cause, hz_60),
            Some(start + HZ_60),
            "{cause:?}"
        );
    }

    // Two answers may also start in a refresh before any input does.
    pacer.frame_started(start + HZ_60);
    for after in [2, 5] {
        assert_eq!(
            pacer.request(start + HZ_60 + MS(after), Cause::Answer, hz_60),
            None
        );
        pacer.frame_started(start + HZ_60 + MS(after));
    }
    assert_eq!(
        pacer.request(start + HZ_60 + MS(8), Cause::Input, hz_60),
        Some(start + HZ_60 * 2)
    );
}

// The first frame in a refresh is its paced frame, whatever asked for it, so
// input in the same refresh after it may still draw at once, but only once.
// A frame the grid held for input counts the same way as one drawn at once.
#[test]
fn the_first_frame_in_a_refresh_is_its_paced_frame() {
    let mut pacer = Pacer::default();
    let start = Instant::now();

    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    assert_eq!(pacer.request(start, Cause::Input, hz_60), None);
    pacer.frame_started(start + MS(1));

    assert_eq!(pacer.request(start + MS(5), Cause::Input, hz_60), None);
    pacer.frame_started(start + MS(5));
    assert_eq!(
        pacer.request(start + MS(9), Cause::Input, hz_60),
        Some(start + HZ_60)
    );

    // The held input frame draws at the next refresh, as its paced frame.
    pacer.frame_started(start + HZ_60);
    assert_eq!(
        pacer.request(start + HZ_60 + MS(1), Cause::Input, hz_60),
        None
    );
}

// A frame slower than the display, or the first after a pause, starts at
// once and a new grid with it, rather than waiting for a slot on the old one.
#[test]
fn a_slow_or_resumed_frame_starts_a_new_grid() {
    let mut pacer = Pacer::default();
    let start = Instant::now();
    assert_eq!(pacer.request(start, Cause::Content, hz_60), None);
    pacer.frame_started(start);

    // Slow: the frame took longer than an interval to draw.
    let late = start + MS(25);
    assert_eq!(pacer.request(late, Cause::Content, hz_60), None);
    pacer.frame_started(late);
    assert_eq!(
        pacer.request(late + MS(3), Cause::Content, hz_60),
        Some(late + HZ_60)
    );

    // Resumed: nothing drew for a second.
    let resumed = start + MS(1_000);
    assert_eq!(pacer.request(resumed, Cause::Content, hz_60), None);
    pacer.frame_started(resumed);
    assert_eq!(
        pacer.request(resumed + MS(3), Cause::Content, hz_60),
        Some(resumed + HZ_60)
    );
}

// Looking the display's refresh rate up costs a CoreGraphics or X11 round
// trip, so it happens once until the display may have changed rather than
// once per frame. A 120 Hz display gets a 120 Hz grid.
#[test]
fn a_pacer_looks_up_the_refresh_interval_until_the_display_changes() {
    let mut pacer = Pacer::default();
    let start = Instant::now();
    let hz_120 = Duration::from_micros(8_333);

    assert_eq!(pacer.request(start, Cause::Content, || hz_120), None);
    pacer.frame_started(start);
    assert_eq!(
        pacer.request(start + MS(1), Cause::Content, || unreachable!(
            "the interval is known"
        )),
        Some(start + hz_120)
    );

    pacer.display_may_have_changed();
    assert_eq!(
        pacer.request(start + MS(2), Cause::Content, hz_60),
        Some(start + HZ_60)
    );
}

// While a spinner turns, a Wayland compositor nearly always has a frame it has
// yet to show, and winit holds every redraw until it has. A key's frame then
// started at the next refresh and was shown at the one after.
#[test]
fn a_key_goes_ahead_of_the_redraws_a_platform_holds() {
    let mut pacer = PlatformPacer::default();

    // The platform holds nothing before the first frame.
    assert!(pacer.request(false, Cause::Content));
    assert_eq!(pacer.frame_started(false), Cause::Content);

    // The spinner's next frame waits, and the key's does not.
    assert!(!pacer.request(true, Cause::Content));
    assert!(pacer.request(true, Cause::Input));
    assert_eq!(pacer.frame_started(true), Cause::Input);
}

// Frames that go ahead are drawn on top of the platform's own, so there are as
// many in a refresh as where the shell paces frames itself.
#[test]
fn a_key_and_its_answer_go_ahead_once_per_refresh() {
    let mut pacer = PlatformPacer::default();
    assert!(pacer.request(false, Cause::Content));
    pacer.frame_started(false);

    for cause in [Cause::Input, Cause::Answer] {
        assert!(pacer.request(true, cause));
        assert_eq!(pacer.frame_started(true), cause);
    }
    for cause in [Cause::Answer, Cause::Input, Cause::Content] {
        assert!(!pacer.request(true, cause), "{cause:?}");
    }

    // The platform's next frame shows what waited. It was not asked for by a
    // key's answer, which still has a frame of its own.
    assert_eq!(pacer.frame_started(false), Cause::Content);
    assert!(pacer.request(true, Cause::Answer));
    pacer.frame_started(true);
    assert!(!pacer.request(true, Cause::Input));
    assert!(pacer.request(true, Cause::Answer));
}

// A scroll or a drag reports about as often as the display refreshes, so going
// ahead would draw every refresh twice.
#[test]
fn a_scroll_waits_for_the_platform() {
    let mut pacer = PlatformPacer::default();
    assert!(pacer.request(false, Cause::Motion));
    assert_eq!(pacer.frame_started(false), Cause::Motion);

    assert!(!pacer.request(true, Cause::Motion));
    assert!(pacer.request(true, Cause::Input));
}
