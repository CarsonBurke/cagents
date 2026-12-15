//! A card's input from iced, as every engine takes it.

use cosmic::iced::{keyboard, mouse};

use super::{
    BrowserInput, BrowserKeyLocation, BrowserModifiers, BrowserMouseButton, ButtonState,
    DevicePoint, WheelUnit,
};

// Servo's paint thread treats wheel deltas as device pixels, including when
// the DOM event advertises DeltaLine. Match servoshell's line-wheel distance
// before dispatch so ordinary mouse notches do not move just one pixel.
const WHEEL_LINE_PIXELS: f64 = 76.0;

pub(crate) fn wheel_pixels(x: f64, y: f64, unit: WheelUnit) -> (f64, f64) {
    // Pixel deltas arrive here already in device pixels: the widget scales
    // iced's logical deltas as it scales pointer positions.
    let factor = match unit {
        WheelUnit::Lines => WHEEL_LINE_PIXELS,
        WheelUnit::Pixels => 1.0,
    };
    (x * factor, y * factor)
}

pub(crate) fn normalize_wheel(input: BrowserInput) -> BrowserInput {
    match input {
        BrowserInput::Wheel { x, y, unit, point } => {
            let (x, y) = wheel_pixels(x, y, unit);
            BrowserInput::Wheel {
                x,
                y,
                unit: WheelUnit::Pixels,
                point,
            }
        }
        input => input,
    }
}

pub(crate) fn local_device_point(
    window_x: f32,
    window_y: f32,
    bounds_x: f32,
    bounds_y: f32,
    scale_factor: f32,
) -> DevicePoint {
    let scale = if scale_factor.is_finite() {
        scale_factor.max(0.01)
    } else {
        1.0
    };
    DevicePoint {
        x: f64::from((window_x - bounds_x) * scale),
        y: f64::from((window_y - bounds_y) * scale),
    }
}

pub(crate) fn iced_mouse_button(button: mouse::Button) -> BrowserMouseButton {
    match button {
        mouse::Button::Left => BrowserMouseButton::Left,
        mouse::Button::Middle => BrowserMouseButton::Middle,
        mouse::Button::Right => BrowserMouseButton::Right,
        mouse::Button::Back => BrowserMouseButton::Back,
        mouse::Button::Forward => BrowserMouseButton::Forward,
        mouse::Button::Other(value) => BrowserMouseButton::Other(value),
    }
}

pub(crate) fn iced_modifiers(modifiers: keyboard::Modifiers) -> BrowserModifiers {
    BrowserModifiers {
        alt: modifiers.alt(),
        control: modifiers.control(),
        shift: modifiers.shift(),
        meta: modifiers.logo(),
        caps_lock: false,
        num_lock: false,
    }
}

pub(crate) fn iced_key(
    state: ButtonState,
    key: &keyboard::Key,
    physical: keyboard::key::Physical,
    location: keyboard::Location,
    modifiers: keyboard::Modifiers,
    repeat: bool,
    composing: bool,
) -> BrowserInput {
    let key = match key {
        keyboard::Key::Named(named) => format!("{named:?}"),
        keyboard::Key::Character(character) => character.to_string(),
        keyboard::Key::Unidentified => "Unidentified".into(),
    };
    BrowserInput::Key {
        state,
        key,
        physical_key: physical,
        location: match location {
            keyboard::Location::Standard => BrowserKeyLocation::Standard,
            keyboard::Location::Left => BrowserKeyLocation::Left,
            keyboard::Location::Right => BrowserKeyLocation::Right,
            keyboard::Location::Numpad => BrowserKeyLocation::Numpad,
        },
        modifiers: iced_modifiers(modifiers),
        repeat,
        composing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_are_widget_local_and_scaled() {
        assert_eq!(
            local_device_point(25.0, 50.0, 5.0, 10.0, 1.5),
            DevicePoint { x: 30.0, y: 60.0 }
        );
    }
}
