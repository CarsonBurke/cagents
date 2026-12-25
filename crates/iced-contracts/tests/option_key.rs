use iced_winit::option_key::{is_alt, is_alt_on};

/// Option is Alt on the two US layouts Ghostty names and on ABC, which is
/// treated as one of them. On any other, whatever its name begins with, and on
/// one that can't be read, it types what the layout has there.
#[test]
fn option_is_alt_only_on_the_us_layouts_and_abc() {
    for (layout, alt) in [
        (Some("com.apple.keylayout.US"), true),
        (Some("com.apple.keylayout.USInternational"), true),
        (Some("com.apple.keylayout.USInternational-PC"), false),
        (Some("com.apple.keylayout.ABC"), true),
        // ABC Extended.
        (Some("com.apple.keylayout.USExtended"), false),
        (Some("com.apple.keylayout.ABC-AZERTY"), false),
        (Some("com.apple.keylayout.ABC-QWERTZ"), false),
        (Some("com.apple.keylayout.German"), false),
        (Some(""), false),
        (None, false),
    ] {
        assert_eq!(is_alt_on(layout), alt, "{layout:?}");
    }
}

/// A window elsewhere has a real Alt key, whatever device its terminals run on.
#[cfg(not(target_os = "macos"))]
#[test]
fn alt_is_always_alt_elsewhere() {
    assert!(is_alt());
}

/// Before the first window has the keyboard, no layout has been read.
#[cfg(target_os = "macos")]
#[test]
fn option_types_until_a_layout_is_read() {
    assert!(!is_alt());
}
