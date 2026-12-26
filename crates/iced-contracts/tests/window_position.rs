use iced_core::{
    Point, Rectangle, Size,
    window::{Position, Settings},
};
use iced_winit::conversion::within;

const SCREEN: Size = Size::new(1_920.0, 1_080.0);
const SIZE: Size = Size::new(1_440.0, 900.0);

fn opens(monitors: &[Rectangle], x: f32, y: f32, size: Size) -> Rectangle {
    let settings = Settings {
        position: Position::Specific(Point::new(x, y)),
        size,
        min_size: Some(Size::new(900.0, 850.0)),
        ..Settings::default()
    };
    let opens = within(monitors, settings);
    let least = opens.min_size.unwrap();
    assert!(least.width <= opens.size.width && least.height <= opens.size.height);
    match opens.position {
        Position::Specific(corner) => Rectangle::new(corner, opens.size),
        other => panic!("opens at {other:?}"),
    }
}

/// The application opens its window where it was last.
#[test]
fn a_window_the_monitors_show_opens_where_it_was() {
    let first = Rectangle::new(Point::ORIGIN, SCREEN);
    let second = Rectangle::new(Point::new(1_920.0, 0.0), SCREEN);
    // On either, over both, and as large as one.
    for (x, y, size) in [
        (40.0, 40.0, SIZE),
        (2_000.0, 180.0, SIZE),
        (1_000.0, 40.0, SIZE),
        (1_920.0, 0.0, SCREEN),
    ] {
        assert_eq!(
            opens(&[first, second], x, y, size),
            Rectangle::new(Point::new(x, y), size)
        );
    }
}

#[test]
fn a_window_whose_monitor_is_gone_or_smaller_can_be_reached_whole() {
    let first = Rectangle::new(Point::ORIGIN, SCREEN);
    let gone = opens(&[first], 2_000.0, 40.0, SIZE);
    assert_eq!(gone, Rectangle::new(Point::new(480.0, 40.0), SIZE));

    let smaller = Rectangle::new(Point::new(1_920.0, 0.0), Size::new(1_280.0, 800.0));
    let shrunk = opens(&[first, smaller], 2_100.0, 60.0, SIZE);
    assert_eq!(shrunk, smaller);
    assert!(opens(&[smaller], -4_000.0, -4_000.0, SCREEN).is_within(&smaller));

    // One the system places is no larger than its monitor either.
    let settings = Settings {
        size: SCREEN,
        ..Settings::default()
    };
    assert_eq!(within(&[smaller], settings).size, smaller.size());
}
