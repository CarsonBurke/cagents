use iced_winit::conversion::{preedit_selection, types_text};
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

/// The selection slices the composed text, which a range that ends before it
/// begins would end the application at.
#[test]
fn a_composed_selection_given_backwards_is_read_forwards() {
    assert_eq!(preedit_selection((1, 4)), 1..4);
    assert_eq!(preedit_selection((4, 1)), 1..4);
    assert_eq!(preedit_selection((2, 2)), 2..2);
}
