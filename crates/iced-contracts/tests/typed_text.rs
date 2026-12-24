use iced_winit::conversion::types_text;
use iced_winit::winit::keyboard::ModifiersState as Held;

/// AppKit gives a Command chord's letter as its text. Option composes
/// characters there, and those are typed.
#[test]
fn a_command_chord_types_nothing_and_option_types_its_character() {
    for (held, types) in [
        (Held::empty(), true),
        (Held::SHIFT, true),
        (Held::ALT, true),
        (Held::META, false),
        (Held::META | Held::SHIFT, false),
        (Held::META | Held::ALT, false),
    ] {
        assert_eq!(types_text(held, true), types, "{held:?}");
        assert!(types_text(held, false), "{held:?} elsewhere");
    }
}
