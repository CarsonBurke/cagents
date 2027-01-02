//! The pane's input as the host's requests.

use cagents_browser::protocol::{self as wire, PaneId, Request};
use cosmic::iced::{keyboard::key::Physical, mouse::Interaction};

use super::super::{
    BrowserInput, BrowserKeyLocation, BrowserModifiers, BrowserMouseButton, ButtonState, ImeInput,
    TouchState, input::wheel_pixels,
};

/// What the host is asked to do with one input event, if it takes it.
pub(super) fn request(pane: PaneId, input: BrowserInput) -> Option<Request> {
    let pointer = |point: super::super::DevicePoint, action| Request::Pointer {
        pane,
        x: point.x as f32,
        y: point.y as f32,
        action,
    };
    Some(match input {
        BrowserInput::MouseMove { point } => pointer(point, wire::Pointer::Move),
        BrowserInput::MouseLeave => Request::Pointer {
            pane,
            x: 0.0,
            y: 0.0,
            action: wire::Pointer::Leave,
        },
        BrowserInput::MouseButton {
            state,
            button,
            point,
        } => {
            let button = mouse_button(button)?;
            pointer(
                point,
                match state {
                    ButtonState::Pressed => wire::Pointer::Press { button },
                    ButtonState::Released => wire::Pointer::Release { button },
                },
            )
        }
        BrowserInput::Wheel { x, y, unit, point } => {
            let (dx, dy) = wheel_pixels(x, y, unit);
            Request::Wheel {
                pane,
                x: point.x as f32,
                y: point.y as f32,
                dx: dx as f32,
                dy: dy as f32,
            }
        }
        BrowserInput::Touch { state, id, point } => Request::Touch {
            pane,
            id,
            x: point.x as f32,
            y: point.y as f32,
            action: match state {
                TouchState::Down => wire::Touch::Press,
                TouchState::Move => wire::Touch::Move,
                TouchState::Up => wire::Touch::Release,
                TouchState::Cancel => wire::Touch::Cancel,
            },
        },
        BrowserInput::DragFiles { at } => Request::DragFiles {
            pane,
            at: at.map(|point| (point.x as f32, point.y as f32)),
        },
        BrowserInput::DropFiles { point, paths } => {
            // Chromium names files in Unicode, so it can't open one whose
            // name isn't. Such a drop is taken back whole: a page that got
            // only some of the files would look as if it had them all.
            let named: Option<Vec<&str>> = paths.iter().map(|path| path.to_str()).collect();
            let Some(paths) = named.filter(|paths| !paths.is_empty()) else {
                return Some(Request::DragFiles { pane, at: None });
            };
            Request::DropFiles {
                pane,
                x: point.x as f32,
                y: point.y as f32,
                paths: paths.join("\0"),
            }
        }
        BrowserInput::Key {
            state,
            key,
            physical_key,
            location,
            modifiers,
            repeat,
            // The host follows input method composition itself: the
            // widget's flag is also set while one is merely enabled.
            composing: _,
        } => Request::Key {
            pane,
            pressed: state == ButtonState::Pressed,
            key,
            code: match physical_key {
                Physical::Code(code) => format!("{code:?}"),
                Physical::Unidentified(_) => String::new(),
            },
            location: match location {
                BrowserKeyLocation::Standard => wire::KeyLocation::Standard,
                BrowserKeyLocation::Left => wire::KeyLocation::Left,
                BrowserKeyLocation::Right => wire::KeyLocation::Right,
                BrowserKeyLocation::Numpad => wire::KeyLocation::Numpad,
            },
            modifiers: modifiers_of(modifiers),
            repeat,
        },
        BrowserInput::Ime(ime) => Request::Ime {
            pane,
            ime: match ime {
                ImeInput::Opened => return None,
                ImeInput::Preedit { text, selection } => {
                    let selection = selection.map(|range| {
                        (
                            utf16_offset(&text, range.start),
                            utf16_offset(&text, range.end),
                        )
                    });
                    wire::Ime::Preedit { text, selection }
                }
                ImeInput::Commit(text) => wire::Ime::Commit { text },
                ImeInput::Closed => wire::Ime::Cancel,
            },
        },
        // The clipboard reaches CEF panes in a later phase of #5557.
        BrowserInput::Editing(_) => return None,
    })
}

/// Whether `request` puts text in the page's focused field or erases some.
/// Enter alone does neither worth keeping: it sends a search as often as it
/// starts a line, and a line's own text counts.
pub(super) fn edits_field(request: &Request) -> bool {
    match request {
        Request::Key {
            pressed: true,
            key,
            modifiers,
            ..
        } => {
            let shortcut = modifiers.control || modifiers.alt || modifiers.meta;
            matches!(key.as_str(), "Backspace" | "Delete") || (!shortcut && types_text(key))
        }
        Request::Ime {
            ime: wire::Ime::Commit { text },
            ..
        } => !text.is_empty(),
        _ => false,
    }
}

/// Whether `request` is the person doing something in the page, rather than
/// pointing at it or scrolling it.
pub(super) fn uses_page(request: &Request) -> bool {
    match request {
        Request::Pointer {
            action: wire::Pointer::Press { .. },
            ..
        }
        | Request::Touch {
            action: wire::Touch::Press,
            ..
        }
        | Request::DropFiles { .. } => true,
        // A page that has the keyboard hears the Ctrl of a shortcut of the
        // window's too.
        Request::Key {
            pressed: true, key, ..
        } => !matches!(
            key.as_str(),
            "Control" | "Shift" | "Alt" | "AltGraph" | "Meta" | "Super" | "CapsLock" | "NumLock"
        ),
        // One that leaves the page ends its composing, if it had any.
        Request::Ime { ime, .. } => match ime {
            wire::Ime::Preedit { text, .. } | wire::Ime::Commit { text } => !text.is_empty(),
            wire::Ime::Cancel => false,
        },
        _ => false,
    }
}

/// Whether `key` is the text it types rather than a key's name, as the host
/// tells them apart.
fn types_text(key: &str) -> bool {
    key == "Space"
        || key.chars().count() == 1
        || key
            .chars()
            .any(|character| !character.is_ascii_alphanumeric())
}

fn mouse_button(button: BrowserMouseButton) -> Option<wire::MouseButton> {
    Some(match button {
        BrowserMouseButton::Left => wire::MouseButton::Left,
        BrowserMouseButton::Middle => wire::MouseButton::Middle,
        BrowserMouseButton::Right => wire::MouseButton::Right,
        BrowserMouseButton::Back => wire::MouseButton::Back,
        BrowserMouseButton::Forward => wire::MouseButton::Forward,
        BrowserMouseButton::Other(_) => return None,
    })
}

fn modifiers_of(modifiers: BrowserModifiers) -> wire::Modifiers {
    wire::Modifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        meta: modifiers.meta,
        caps_lock: modifiers.caps_lock,
        num_lock: modifiers.num_lock,
    }
}

/// A byte offset into `text` as UTF-16 code units, the page's measure.
fn utf16_offset(text: &str, byte: usize) -> u32 {
    let mut byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    text[..byte].encode_utf16().count() as u32
}

/// The iced pointer shape for a CSS cursor.
pub(super) fn interaction(cursor: wire::Cursor) -> Interaction {
    use wire::Cursor;
    match cursor {
        Cursor::Default => Interaction::Idle,
        Cursor::None => Interaction::Hidden,
        Cursor::ContextMenu => Interaction::ContextMenu,
        Cursor::Help => Interaction::Help,
        Cursor::Pointer => Interaction::Pointer,
        Cursor::Progress => Interaction::Progress,
        Cursor::Wait => Interaction::Wait,
        Cursor::Cell => Interaction::Cell,
        Cursor::Crosshair => Interaction::Crosshair,
        Cursor::Text | Cursor::VerticalText => Interaction::Text,
        Cursor::Alias => Interaction::Alias,
        Cursor::Copy => Interaction::Copy,
        Cursor::Move => Interaction::Move,
        Cursor::NoDrop => Interaction::NoDrop,
        Cursor::NotAllowed => Interaction::NotAllowed,
        Cursor::Grab => Interaction::Grab,
        Cursor::Grabbing => Interaction::Grabbing,
        Cursor::AllScroll => Interaction::AllScroll,
        Cursor::ColResize => Interaction::ResizingColumn,
        Cursor::RowResize => Interaction::ResizingRow,
        Cursor::EwResize => Interaction::ResizingHorizontally,
        Cursor::NsResize => Interaction::ResizingVertically,
        Cursor::NeswResize => Interaction::ResizingDiagonallyUp,
        Cursor::NwseResize => Interaction::ResizingDiagonallyDown,
        Cursor::ZoomIn => Interaction::ZoomIn,
        Cursor::ZoomOut => Interaction::ZoomOut,
    }
}

#[cfg(test)]
mod tests {
    use cosmic::iced::keyboard::key::Code;

    use super::*;
    use crate::browser::{DevicePoint, WheelUnit};

    const PANE: PaneId = PaneId(3);

    #[test]
    fn a_key_goes_by_its_dom_names() {
        let request = request(
            PANE,
            BrowserInput::Key {
                state: ButtonState::Pressed,
                key: "a".into(),
                physical_key: Physical::Code(Code::KeyA),
                location: BrowserKeyLocation::Standard,
                modifiers: BrowserModifiers {
                    control: true,
                    ..BrowserModifiers::default()
                },
                repeat: false,
                composing: false,
            },
        );
        let Some(Request::Key {
            pressed,
            key,
            code,
            modifiers,
            ..
        }) = request
        else {
            panic!("{request:?}");
        };
        assert!(pressed);
        assert_eq!((key.as_str(), code.as_str()), ("a", "KeyA"));
        assert!(modifiers.control && !modifiers.shift);
    }

    #[test]
    fn only_keys_that_change_a_field_s_text_edit_it() {
        let edits = |key: &str, modifiers: BrowserModifiers, state| {
            let request = request(
                PANE,
                BrowserInput::Key {
                    state,
                    key: key.into(),
                    physical_key: Physical::Code(Code::KeyA),
                    location: BrowserKeyLocation::Standard,
                    modifiers,
                    repeat: false,
                    composing: false,
                },
            );
            edits_field(&request.unwrap())
        };
        let plain = BrowserModifiers::default();
        let control = BrowserModifiers {
            control: true,
            ..plain
        };
        let alt = BrowserModifiers { alt: true, ..plain };
        for key in ["a", "é", "?", " ", "Space", "Backspace", "Delete"] {
            assert!(edits(key, plain, ButtonState::Pressed), "{key}");
            assert!(!edits(key, plain, ButtonState::Released), "{key} released");
        }
        for key in [
            "Enter", "Tab", "Escape", "PageDown", "ArrowUp", "F5", "Shift",
        ] {
            assert!(!edits(key, plain, ButtonState::Pressed), "{key}");
        }
        assert!(edits("Backspace", control, ButtonState::Pressed));
        for modifiers in [control, alt] {
            assert!(!edits("a", modifiers, ButtonState::Pressed));
        }
        let commit = |text: &str| {
            let input = BrowserInput::Ime(ImeInput::Commit(text.into()));
            edits_field(&request(PANE, input).unwrap())
        };
        assert!(commit("日本"));
        assert!(!commit(""));
    }

    #[test]
    #[cfg(unix)]
    fn a_drop_with_a_file_chromium_cannot_name_is_taken_back() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};
        let dropped = |paths: Vec<PathBuf>| {
            request(
                PANE,
                BrowserInput::DropFiles {
                    point: DevicePoint { x: 1.0, y: 2.0 },
                    paths,
                },
            )
        };
        let named = PathBuf::from("/a b.txt");
        assert!(matches!(
            dropped(vec![named.clone()]),
            Some(Request::DropFiles { paths, .. }) if paths == "/a b.txt"
        ));
        let unnamed = PathBuf::from(OsStr::from_bytes(b"/\xff"));
        for paths in [vec![unnamed.clone()], vec![named, unnamed]] {
            assert!(matches!(
                dropped(paths),
                Some(Request::DragFiles { at: None, .. })
            ));
        }
    }

    #[test]
    fn a_wheel_line_scrolls_by_one_notch() {
        let Some(Request::Wheel { dx, dy, x, y, .. }) = request(
            PANE,
            BrowserInput::Wheel {
                x: 0.0,
                y: -1.0,
                unit: WheelUnit::Lines,
                point: DevicePoint { x: 10.0, y: 20.0 },
            },
        ) else {
            panic!()
        };
        assert_eq!((x, y, dx), (10.0, 20.0, 0.0));
        let (_, line) = wheel_pixels(0.0, -1.0, WheelUnit::Lines);
        assert_eq!(f64::from(dy), line);
    }

    #[test]
    fn a_finger_keeps_its_id_through_each_phase_of_its_touch() {
        let phases = [
            (TouchState::Down, wire::Touch::Press),
            (TouchState::Move, wire::Touch::Move),
            (TouchState::Up, wire::Touch::Release),
            (TouchState::Cancel, wire::Touch::Cancel),
        ];
        for (state, expected) in phases {
            let request = request(
                PANE,
                BrowserInput::Touch {
                    state,
                    id: 7,
                    point: DevicePoint { x: 15.5, y: 40.0 },
                },
            );
            assert_eq!(
                request,
                Some(Request::Touch {
                    pane: PANE,
                    id: 7,
                    x: 15.5,
                    y: 40.0,
                    action: expected,
                })
            );
        }
    }

    #[test]
    fn a_preedit_s_selection_counts_utf16_units() {
        let Some(Request::Ime {
            ime: wire::Ime::Preedit { selection, .. },
            ..
        }) = request(
            PANE,
            BrowserInput::Ime(ImeInput::Preedit {
                // Two bytes, then four bytes and two UTF-16 units.
                text: "é😀x".into(),
                selection: Some(2..6),
            }),
        )
        else {
            panic!()
        };
        assert_eq!(selection, Some((1, 3)));
        assert_eq!(utf16_offset("é", 1), 0, "inside a character");
    }

    #[test]
    fn buttons_the_page_has_no_name_for_are_left_out() {
        assert!(
            request(
                PANE,
                BrowserInput::MouseButton {
                    state: ButtonState::Pressed,
                    button: BrowserMouseButton::Other(9),
                    point: DevicePoint { x: 0.0, y: 0.0 },
                },
            )
            .is_none()
        );
    }
}
