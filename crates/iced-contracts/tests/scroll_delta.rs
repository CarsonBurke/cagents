use iced_winit::conversion::scroll_delta;
use iced_winit::core::mouse::ScrollDelta;
use iced_winit::winit::dpi::PhysicalPosition;
use iced_winit::winit::event::MouseScrollDelta;

// winit reports a trackpad's precise delta in physical pixels; widgets scroll
// by logical ones. On a 2x display, as on every Mac, a delta passed through
// unconverted scrolled twice as far as the fingers moved.
#[test]
fn precise_scroll_moves_logical_pixels() {
    let delta = MouseScrollDelta::PixelDelta(PhysicalPosition::new(-6.0, 24.0));

    assert_eq!(
        scroll_delta(delta, 2.0),
        ScrollDelta::Pixels { x: -3.0, y: 12.0 }
    );
    assert_eq!(
        scroll_delta(delta, 1.0),
        ScrollDelta::Pixels { x: -6.0, y: 24.0 }
    );
}

#[test]
fn line_scroll_is_unscaled() {
    let delta = MouseScrollDelta::LineDelta(0.5, -3.0);

    assert_eq!(
        scroll_delta(delta, 2.0),
        ScrollDelta::Lines { x: 0.5, y: -3.0 }
    );
}
