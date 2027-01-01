use cagents::terminal::{CellText, HyperlinkSpan};

use super::*;

#[test]
fn scrollbar_requires_history_and_drag_clamps_to_real_offsets() {
    let bounds = Rectangle {
        x: 20.0,
        y: 30.0,
        width: 400.0,
        height: 300.0,
    };
    let scroll = ScrollSnapshot {
        total: 100,
        offset: 40,
        len: 20,
        alternate_screen: false,
        mouse_tracking: false,
        bracketed_paste: false,
        pruned: 0,
    };
    assert!(
        TerminalScrollbar::new(
            bounds,
            ScrollSnapshot {
                alternate_screen: true,
                ..scroll
            },
        )
        .is_none()
    );
    assert!(
        TerminalScrollbar::new(
            bounds,
            ScrollSnapshot {
                total: 20,
                ..scroll
            },
        )
        .is_none()
    );
    let bar = TerminalScrollbar::new(bounds, scroll).unwrap();
    assert_eq!(bar.thumb.height, 60.0);
    assert_eq!(bar.row_at(bar.thumb.y + 10.0, 10.0), 40);
    assert_eq!(bar.row_at(-500.0, 10.0), 0);
    assert_eq!(bar.row_at(900.0, 10.0), 80);
    // The end of travel follows output instead of holding the row this
    // frame shows at the bottom.
    assert_eq!(
        bar.scroll_at(bar.thumb.y + 10.0, 10.0),
        ViewportScroll::Row(40)
    );
    assert_eq!(bar.scroll_at(900.0, 10.0), ViewportScroll::Bottom);
    assert_eq!(bar.track.x + bar.track.width, bounds.x + bounds.width);
}

#[test]
fn shifted_paging_keys_move_the_viewport_and_nothing_else_does() {
    let named = |key| keyboard::Key::Named(key);
    let shift = keyboard::Modifiers::SHIFT;
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::PageUp), shift, 24),
        Some(ViewportScroll::Lines(-23))
    );
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::PageDown), shift, 24),
        Some(ViewportScroll::Lines(23))
    );
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::Home), shift, 24),
        Some(ViewportScroll::Top)
    );
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::End), shift, 24),
        Some(ViewportScroll::Bottom)
    );
    // A one-row grid still steps by a row rather than standing still.
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::PageUp), shift, 1),
        Some(ViewportScroll::Lines(-1))
    );
    // Unshifted and over-modified paging keys belong to the child.
    assert_eq!(
        viewport_scroll(
            &named(keyboard::key::Named::PageUp),
            keyboard::Modifiers::empty(),
            24
        ),
        None
    );
    assert_eq!(
        viewport_scroll(
            &named(keyboard::key::Named::PageUp),
            shift | keyboard::Modifiers::ALT,
            24
        ),
        None
    );
    // With Ctrl they go from prompt to prompt.
    let prompts = shift | keyboard::Modifiers::CTRL;
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::PageUp), prompts, 24),
        Some(ViewportScroll::Prompts(-1))
    );
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::PageDown), prompts, 24),
        Some(ViewportScroll::Prompts(1))
    );
    assert_eq!(
        viewport_scroll(&named(keyboard::key::Named::Home), prompts, 24),
        None
    );
    assert_eq!(
        viewport_scroll(&keyboard::Key::Character("a".into()), shift, 24),
        None
    );
}

#[test]
fn a_key_hands_over_what_it_types_without_ctrl() {
    let key = |text: &str| keyboard::Key::Character(text.into());
    let named = |named| keyboard::Key::Named(named);
    let physical_c = keyboard::key::Physical::Code(keyboard::key::Code::KeyC);

    // Ctrl+C, Ctrl+C under Caps Lock, and Ctrl+[ as winit reports them.
    assert_eq!(key_text(Some("\u{3}"), &key("c")).as_deref(), Some("c"));
    assert_eq!(key_text(Some("\u{3}"), &key("C")).as_deref(), Some("C"));
    assert_eq!(key_text(Some("\u{1b}"), &key("[")).as_deref(), Some("["));
    for (text, key) in [
        ("\r", keyboard::key::Named::Enter),
        ("\t", keyboard::key::Named::Tab),
        ("\u{1b}", keyboard::key::Named::Escape),
        ("\u{8}", keyboard::key::Named::Backspace),
        // As macOS types it, and Linux types Delete.
        ("\u{7f}", keyboard::key::Named::Backspace),
        ("\u{7f}", keyboard::key::Named::Delete),
    ] {
        assert_eq!(key_text(Some(text), &named(key)), None, "{key:?}");
    }
    // Ctrl+8 on Linux, and a C1 control, which no key types.
    assert_eq!(key_text(Some("\u{7f}"), &key("8")).as_deref(), Some("8"));
    assert_eq!(key_text(Some("\u{9b}"), &key("a")).as_deref(), Some("a"));
    // Text without a control character is the key's own.
    assert_eq!(key_text(Some("a"), &key("a")).as_deref(), Some("a"));
    assert_eq!(key_text(Some("é"), &key("é")).as_deref(), Some("é"));
    assert_eq!(key_text(None, &key("c")), None);

    // The press a terminal sends for Ctrl+C names the key and its text,
    // never the ETX winit typed for it.
    let press = key_press(
        &key("c"),
        &key("c"),
        physical_c,
        keyboard::Modifiers::CTRL,
        Some("\u{3}"),
        false,
        false,
    );
    assert_eq!(press.key, TerminalKey::Character('c'));
    assert!(press.modifiers.control);
    assert_eq!(press.text.as_deref(), Some("c"));
    assert_eq!(press.unshifted_codepoint, Some('c'));
}

/// macOS types U+007F for Backspace. Handed over as text, it would be what
/// Option typed, and the program would delete a character instead of a word.
#[test]
fn backspace_is_a_key_and_never_text() {
    use keyboard::key::{Code, Named, Physical};
    let backspace = keyboard::Key::Named(Named::Backspace);
    for modifiers in [
        keyboard::Modifiers::empty(),
        keyboard::Modifiers::ALT,
        keyboard::Modifiers::SHIFT,
    ] {
        let press = key_press(
            &backspace,
            &backspace,
            Physical::Code(Code::Backspace),
            modifiers,
            Some("\u{7f}"),
            false,
            true,
        );
        assert_eq!(press.key, TerminalKey::Backspace);
        assert_eq!(press.text, None, "{modifiers:?}");
        assert_eq!(press.modifiers, map_iced_modifiers(modifiers));
    }
}

/// `Option` held over the 8, which types `{` on a German Mac, and over the P.
/// The window's keyboard decides what it is: a terminal's device never enters
/// into it.
#[test]
fn option_types_or_is_alt_as_the_keyboard_has_it() {
    use keyboard::{
        Modifiers,
        key::{Code, Named, Physical},
    };
    let character = |text: &str| keyboard::Key::Character(text.into());
    let press = |key: &str, typed: &str, code, modifiers, option_types| {
        key_press(
            &character(key),
            &character(typed),
            Physical::Code(code),
            modifiers,
            Some(typed),
            false,
            option_types,
        )
    };
    let shift = Modifiers::ALT | Modifiers::SHIFT;

    // A German Mac: the character, with nothing left of the keys behind it.
    for (key, typed, code, modifiers) in [
        ("8", "{", Code::Digit8, Modifiers::ALT),
        ("7", "\\", Code::Digit7, shift),
    ] {
        let press = press(key, typed, code, modifiers, true);
        assert_eq!(press.text.as_deref(), Some(typed));
        assert_eq!(press.modifiers, KeyModifiers::default(), "{typed}");
        assert_eq!(press.unshifted_codepoint, key.chars().next());
        let release = key_release(
            &character(key),
            &character(typed),
            Physical::Code(code),
            modifiers,
            true,
        );
        assert_eq!(release.modifiers, press.modifiers, "{typed}");
    }

    // A Linux window, and a Mac with a US layout: Alt and what the key types
    // without it.
    for (typed, modifiers) in [("p", Modifiers::ALT), ("P", shift)] {
        let press = press("p", typed, Code::KeyP, modifiers, false);
        assert_eq!(press.key, TerminalKey::Character('p'));
        assert_eq!(press.text.as_deref(), Some(typed));
        assert_eq!(press.modifiers, map_iced_modifiers(modifiers));
    }

    // Control makes a chord of it on every layout, and a key that types
    // nothing has Alt.
    let control = Modifiers::ALT | Modifiers::CTRL;
    assert_eq!(
        press("8", "{", Code::Digit8, control, true).modifiers,
        map_iced_modifiers(control)
    );
    let left = keyboard::Key::Named(Named::ArrowLeft);
    let arrow = key_press(
        &left,
        &left,
        Physical::Code(Code::ArrowLeft),
        Modifiers::ALT,
        None,
        false,
        true,
    );
    assert!(arrow.modifiers.alt);
}

/// Alt is Alt in a window on Linux, whatever device its terminal is on.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_windows_alt_is_never_an_option_that_types() {
    assert!(!option_types());
}

/// Num Lock is a modifier to the toolkit, so a keypad key's unmodified name is
/// always its movement: 1 is End, and typed one (#1151).
#[test]
fn a_keypad_key_is_what_num_lock_makes_it() {
    use keyboard::key::{Code, Named, Physical};
    let character = |text: &str| keyboard::Key::Character(text.into());
    let named = keyboard::Key::Named;
    let press = |key: keyboard::Key, modified: keyboard::Key, code, text| {
        key_press(
            &key,
            &modified,
            Physical::Code(code),
            keyboard::Modifiers::empty(),
            text,
            false,
            false,
        )
    };

    let one = press(named(Named::End), character("1"), Code::Numpad1, Some("1"));
    assert_eq!(one.key, TerminalKey::Keypad(KeypadKey::Digit(1)));
    assert_eq!(one.text.as_deref(), Some("1"));
    let end = press(named(Named::End), named(Named::End), Code::Numpad1, None);
    assert_eq!(end.key, TerminalKey::Keypad(KeypadKey::End));
    let begin = press(
        keyboard::Key::Unidentified,
        keyboard::Key::Unidentified,
        Code::Numpad5,
        None,
    );
    assert_eq!(begin.key, TerminalKey::Keypad(KeypadKey::Begin));
    // A German keypad types a comma, not the full stop its place suggests.
    let comma = press(
        named(Named::Delete),
        character(","),
        Code::NumpadDecimal,
        Some(","),
    );
    assert_eq!(comma.key, TerminalKey::Keypad(KeypadKey::Separator));
    // The main keyboard's own keys stay themselves.
    let end = press(named(Named::End), named(Named::End), Code::End, None);
    assert_eq!(end.key, TerminalKey::End);

    let right = press(
        named(Named::Control),
        named(Named::Control),
        Code::ControlRight,
        None,
    );
    assert_eq!(right.key, TerminalKey::Modifier(ModifierKey::ControlRight));
    assert!(!produces_input(&right));
    // Caps Lock made a Control is a Control.
    let remapped = press(
        named(Named::Control),
        named(Named::Control),
        Code::CapsLock,
        None,
    );
    assert_eq!(
        remapped.key,
        TerminalKey::Modifier(ModifierKey::ControlLeft)
    );
}

#[test]
fn a_non_latin_layout_names_the_latin_key_in_its_place() {
    let key = |text: &str| keyboard::Key::Character(text.into());
    let physical = keyboard::key::Physical::Code;

    // Ctrl+С on a Russian layout names C, which the encoder makes ETX of,
    // and keeps the layout's text and character for the kitty protocol.
    let press = key_press(
        &key("с"),
        &key("с"),
        physical(keyboard::key::Code::KeyC),
        keyboard::Modifiers::CTRL,
        Some("с"),
        false,
        false,
    );
    assert_eq!(press.key, TerminalKey::Character('c'));
    assert_eq!(press.text.as_deref(), Some("с"));
    assert_eq!(press.unshifted_codepoint, Some('с'));
    // Its release names the same key, or a child reading releases would
    // see one key go down and another come up.
    let release = key_release(
        &key("с"),
        &key("с"),
        physical(keyboard::key::Code::KeyC),
        keyboard::Modifiers::CTRL,
        false,
    );
    assert_eq!(release.action, KeyAction::Release);
    assert_eq!(release.key, press.key);
    assert_eq!(release.unshifted_codepoint, Some('с'));
    assert_eq!(release.text, None);
    // Punctuation positions too: Ctrl+Ъ is Ctrl+] and Ctrl+Ж is Ctrl+;.
    assert_eq!(
        map_iced_key(
            &key("ъ"),
            &key("ъ"),
            physical(keyboard::key::Code::BracketRight)
        ),
        TerminalKey::Character(']')
    );
    assert_eq!(
        map_iced_key(
            &key("ж"),
            &key("ж"),
            physical(keyboard::key::Code::Semicolon)
        ),
        TerminalKey::Character(';')
    );
    // A Latin layout's key is its own, wherever it sits.
    assert_eq!(
        map_iced_key(&key("q"), &key("q"), physical(keyboard::key::Code::KeyA)),
        TerminalKey::Character('q')
    );
    assert_eq!(
        map_iced_key(
            &key("ü"),
            &key("ü"),
            physical(keyboard::key::Code::BracketLeft)
        ),
        TerminalKey::Character('ü')
    );
    // A non-Latin key with no US key in its place stays itself.
    assert_eq!(
        map_iced_key(
            &key("ё"),
            &key("ё"),
            physical(keyboard::key::Code::IntlBackslash)
        ),
        TerminalKey::Character('ё')
    );

    // Copy and paste follow the same key.
    let chord = if cfg!(target_os = "macos") {
        keyboard::Modifiers::LOGO
    } else {
        keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT
    };
    assert_eq!(
        clipboard_chord(&key("С"), physical(keyboard::key::Code::KeyC), chord),
        Some(ClipboardChord::Copy)
    );
    assert_eq!(
        clipboard_chord(&key("М"), physical(keyboard::key::Code::KeyV), chord),
        Some(ClipboardChord::Paste)
    );
    assert_eq!(
        clipboard_chord(&key("C"), physical(keyboard::key::Code::KeyC), chord),
        Some(ClipboardChord::Copy)
    );
    assert_eq!(
        clipboard_chord(
            &key("с"),
            physical(keyboard::key::Code::KeyC),
            keyboard::Modifiers::CTRL
        ),
        None
    );
}

#[test]
fn ctrl_v_is_held_for_an_image_only_by_a_line_editor_taking_pastes() {
    let key = |text: &str| keyboard::Key::Character(text.into());
    let v = keyboard::key::Physical::Code(keyboard::key::Code::KeyV);
    let control = keyboard::Modifiers::CTRL;
    let agent = ScrollSnapshot {
        bracketed_paste: true,
        ..ScrollSnapshot::default()
    };
    assert!(holds_for_an_image(&key("v"), v, control, false, agent));
    // A non-Latin layout's key in the same place.
    assert!(holds_for_an_image(&key("м"), v, control, false, agent));
    let editor = ScrollSnapshot {
        alternate_screen: true,
        ..agent
    };
    let unbracketed = ScrollSnapshot::default();
    for (input, modifiers, repeat, scroll) in [
        (key("v"), control, false, editor),
        (key("v"), control, false, unbracketed),
        (key("v"), control, true, agent),
        (key("v"), control | keyboard::Modifiers::SHIFT, false, agent),
        (key("v"), control | keyboard::Modifiers::ALT, false, agent),
        (key("v"), keyboard::Modifiers::empty(), false, agent),
        (key("c"), control, false, agent),
    ] {
        let physical = match &input {
            keyboard::Key::Character(text) if text.as_str() == "c" => {
                keyboard::key::Physical::Code(keyboard::key::Code::KeyC)
            }
            _ => v,
        };
        assert!(
            !holds_for_an_image(&input, physical, modifiers, repeat, scroll),
            "{input:?} {modifiers:?} repeat={repeat} {scroll:?}"
        );
    }
}

/// A read that found no text is still answered, in request order, so a
/// paste can look for an image instead; the primary selection is told
/// apart from the clipboard.
#[test]
fn pending_reads_answer_absent_text_with_the_clipboard_read() {
    struct Answering;
    impl Clipboard for Answering {
        fn read_text(&self, kind: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
            reply(match kind {
                clipboard::Kind::Standard => None,
                clipboard::Kind::Primary => Some("selected".into()),
            });
        }
        fn write(&mut self, _: clipboard::Kind, _: String) {}
    }
    let mut reads = clipboard::PendingText::default();
    reads.request(&Answering, clipboard::Kind::Standard);
    reads.request(&Answering, clipboard::Kind::Primary);
    assert_eq!(
        reads.drain_replies().collect::<Vec<_>>(),
        [
            (clipboard::Kind::Standard, None),
            (clipboard::Kind::Primary, Some("selected".to_owned())),
        ]
    );
    assert!(reads.is_empty());
    reads.request(&Answering, clipboard::Kind::Standard);
    reads.request(&Answering, clipboard::Kind::Primary);
    assert_eq!(reads.drain_ready().collect::<Vec<_>>(), ["selected"]);
}

/// Control chords are the program's on every platform: Ctrl+C interrupts
/// and Ctrl+V quotes the next character. Only the platform's own copy and
/// paste chords stay in the terminal.
#[test]
fn control_chords_reach_the_program_and_command_chords_stay_on_macos() {
    let key = |text: &str| keyboard::Key::Character(text.into());
    let c = keyboard::key::Physical::Code(keyboard::key::Code::KeyC);
    let control = keyboard::Modifiers::CTRL;
    assert_eq!(clipboard_chord(&key("c"), c, control), None);
    assert!(reaches_the_child(control));
    assert!(reaches_the_child(control | keyboard::Modifiers::SHIFT));
    let command = keyboard::Modifiers::LOGO;
    if cfg!(target_os = "macos") {
        assert_eq!(
            clipboard_chord(&key("c"), c, command),
            Some(ClipboardChord::Copy)
        );
        assert_eq!(
            clipboard_chord(&key("c"), c, control | keyboard::Modifiers::SHIFT),
            None
        );
        assert!(!reaches_the_child(command));
    } else {
        assert_eq!(clipboard_chord(&key("c"), c, command), None);
        assert!(reaches_the_child(command));
    }
}

#[test]
fn cursor_blink_alternates_per_phase_and_restarts_after_a_stall() {
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((3, 4));
    // The first frame lights the cursor and asks for exactly one redraw,
    // one phase out.
    assert_eq!(
        state.advance_blink(start, anchor, BLINK),
        Some(start + BLINK_PHASE)
    );
    assert!(!state.cursor_dark);
    // Crossing a boundary flips the phase once.
    assert_eq!(
        state.advance_blink(start + BLINK_PHASE, anchor, BLINK),
        Some(start + BLINK_PHASE * 2)
    );
    assert!(state.cursor_dark);
    // A frame inside the phase changes nothing and does not move the
    // deadline.
    assert_eq!(
        state.advance_blink(start + BLINK_PHASE + BLINK_PHASE / 2, anchor, BLINK),
        Some(start + BLINK_PHASE * 2)
    );
    assert!(state.cursor_dark);
    // A long gap - unfocused, occluded - restarts the cycle lit instead of
    // folding every elapsed phase.
    let resumed = start + BLINK_PHASE * 9;
    state.advance_blink(resumed, anchor, BLINK);
    assert!(!state.cursor_dark);
    state.advance_blink(resumed + BLINK_PHASE, anchor, BLINK);
    assert!(state.cursor_dark);
    // A cursor that moved - the user typed - is lit again immediately.
    state.advance_blink(resumed + BLINK_PHASE, Some((3, 5)), BLINK);
    assert!(!state.cursor_dark);
}

#[test]
fn a_still_cursor_stops_blinking_lit_until_it_moves() {
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((3, 4));
    let mut frame = start;
    let mut frames = 0;
    // Follow every redraw the blink asks for, as the shell would.
    while let Some(next) = state.advance_blink(frame, anchor, BLINK) {
        assert!(next > frame);
        frame = next;
        frames += 1;
        assert!(frames < 100, "the blink never came to rest");
    }
    assert_eq!(frame, start + BLINK.timeout);
    assert!(!state.cursor_dark);
    // Frames drawn for something else leave the resting cursor lit.
    let later = frame + BLINK_PHASE * 7;
    assert_eq!(state.advance_blink(later, anchor, BLINK), None);
    assert!(!state.cursor_dark);
    // Moving the cursor starts a fresh blink with a fresh timeout.
    assert_eq!(
        state.advance_blink(later, Some((3, 5)), BLINK),
        Some(later + BLINK_PHASE)
    );
    state.advance_blink(later + BLINK_PHASE, Some((3, 5)), BLINK);
    assert!(state.cursor_dark);
}

#[test]
fn a_desktop_blink_sets_the_phase_and_the_rest() {
    let desktop = Blink {
        interval: Duration::from_millis(600),
        timeout: Duration::from_secs(3),
    };
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((0, 0));
    assert_eq!(
        state.advance_blink(start, anchor, desktop),
        Some(start + desktop.interval)
    );
    state.advance_blink(start + desktop.interval, anchor, desktop);
    assert!(state.cursor_dark);
    let mut frame = start + desktop.interval;
    while let Some(next) = state.advance_blink(frame, anchor, desktop) {
        frame = next;
    }
    assert_eq!(frame, start + desktop.timeout);
    assert!(!state.cursor_dark);
}

#[test]
fn a_desktop_with_blinking_off_holds_even_a_blinking_program_steady() {
    let desktop = Blink {
        interval: Duration::from_millis(600),
        timeout: Duration::from_secs(3),
    };
    assert_eq!(cursor_blink(true, None), Some(BLINK));
    assert_eq!(cursor_blink(true, Some(desktop)), Some(desktop));
    assert_eq!(cursor_blink(false, Some(desktop)), None);
    assert_eq!(cursor_blink(true, Some(Blink::STEADY)), None);
    // Turned off mid-blink, the dark cursor is lit again and a later blink
    // starts afresh.
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((0, 0));
    state.advance_blink(start, anchor, BLINK);
    state.advance_blink(start + BLINK_PHASE, anchor, BLINK);
    assert!(state.cursor_dark);
    state.hold_blink(anchor);
    assert!(!state.cursor_dark);
    let later = start + BLINK_PHASE * 3;
    assert_eq!(
        state.advance_blink(later, anchor, BLINK),
        Some(later + BLINK_PHASE)
    );
}

#[test]
fn a_changed_timeout_moves_the_rest_without_new_input() {
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((0, 0));
    state.advance_blink(start, anchor, BLINK);
    let shorter = Blink {
        interval: BLINK_PHASE,
        timeout: Duration::from_secs(2),
    };
    let past_it = start + Duration::from_secs(2);
    assert_eq!(state.advance_blink(past_it, anchor, shorter), None);
    assert!(!state.cursor_dark);
}

#[test]
fn typing_wakes_a_resting_cursor_where_it_stands() {
    let mut state = WidgetState::default();
    let start = Instant::now();
    let anchor = Some((3, 4));
    // Nothing has blinked yet, so a key needs no frame of its own.
    assert!(!state.restart_blink());
    let mut frame = start;
    while let Some(next) = state.advance_blink(frame, anchor, BLINK) {
        frame = next;
    }
    // A key the child answers without moving the cursor, such as
    // Backspace at the start of a prompt, still restarts the blink lit.
    assert!(state.restart_blink());
    let typed = frame + BLINK_PHASE * 3;
    assert_eq!(
        state.advance_blink(typed, anchor, BLINK),
        Some(typed + BLINK_PHASE)
    );
    assert!(!state.cursor_dark);
    state.advance_blink(typed + BLINK_PHASE, anchor, BLINK);
    assert!(state.cursor_dark);
    // Typing during the dark phase brings the cursor straight back.
    assert!(state.restart_blink());
    assert!(!state.cursor_dark);
}

#[test]
fn drag_uses_translated_cursor_coordinates_and_clamps_outside_the_grid() {
    let geometry = TerminalGeometry::new(
        Rectangle {
            x: 900.0,
            y: 40.0,
            width: 400.0,
            height: 300.0,
        },
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        DEFAULT_PADDING,
    );
    let cell = geometry.cell_bounds(9, 2).unwrap();
    let translated = Point::new(cell.center_x(), cell.center_y());
    let raw = Point::new(translated.x - 100.0, translated.y);
    let position = drag_position(mouse::Cursor::Available(translated), raw);
    assert_eq!(
        geometry.cell_at(Point::new(
            position.x - geometry.grid_bounds.x,
            position.y - geometry.grid_bounds.y,
        )),
        (9, 2)
    );
    let outside = Point::new(geometry.grid_bounds.x - 10.0, translated.y);
    let position = drag_position(mouse::Cursor::Available(outside), raw);
    assert_eq!(
        geometry.cell_at(Point::new(
            position.x - geometry.grid_bounds.x,
            position.y - geometry.grid_bounds.y,
        )),
        (0, 2)
    );
    // A scrollable that the pointer has left still translates the cursor.
    assert_eq!(
        drag_position(mouse::Cursor::Levitating(translated), raw),
        translated
    );
    assert_eq!(drag_position(mouse::Cursor::Unavailable, raw), raw);
}

#[test]
fn pointer_positions_inside_one_cell_share_a_motion_key() {
    let bounds = Rectangle {
        x: 12.0,
        y: 18.0,
        width: 400.0,
        height: 300.0,
    };
    let geometry = TerminalGeometry::new(
        bounds,
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        DEFAULT_PADDING,
    );
    let key = |x: f32, y: f32| {
        geometry
            .cursor_position(mouse::Cursor::Available(Point::new(x, y)))
            .map(|position| geometry.cell_at(position))
    };
    let cell = geometry.cell_bounds(3, 2).unwrap();
    assert_eq!(key(cell.x + 0.5, cell.y + 0.5), Some((3, 2)));
    assert_eq!(
        key(cell.x + cell.width - 0.5, cell.y + cell.height - 0.5),
        Some((3, 2))
    );
    assert_eq!(key(cell.x + cell.width + 0.5, cell.y + 0.5), Some((4, 2)));
    assert_eq!(key(cell.x + 0.5, cell.y + cell.height + 0.5), Some((3, 3)));
}

#[test]
fn pointer_cells_stay_inside_a_grid_still_awaiting_its_resize() {
    let bounds = Rectangle {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 300.0,
    };
    let geometry = TerminalGeometry::new(
        bounds,
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        DEFAULT_PADDING,
    );
    let corner = geometry
        .cell_bounds(geometry.columns - 1, geometry.rows - 1)
        .unwrap();
    let position = Point::new(
        corner.center_x() - geometry.grid_bounds.x,
        corner.center_y() - geometry.grid_bounds.y,
    );
    let laid_out = (geometry.columns - 1, geometry.rows - 1);
    assert_eq!(geometry.cell_at(position), laid_out);
    // The published grid is still the smaller one from before the resize.
    assert_eq!(geometry.cell_within(position, 5, 3), (4, 2));
    // A larger published grid never extends past the laid-out one.
    assert_eq!(
        geometry.cell_within(position, geometry.columns + 5, geometry.rows + 5),
        laid_out
    );
}

#[test]
fn scrollbar_gutter_never_overlaps_drawn_or_addressable_cells() {
    for scale in [1.0, 1.25, 2.0] {
        for padding in [0.0, 8.0, 16.0] {
            let bounds = Rectangle {
                x: 10.2,
                y: 20.4,
                width: 360.0,
                height: 220.0,
            };
            let geometry = TerminalGeometry::new(
                bounds,
                DEFAULT_FONT_SIZE,
                scale,
                "",
                LINE_HEIGHT_RATIO,
                padding,
            );
            let scroll = ScrollSnapshot {
                total: 100,
                offset: 80,
                len: 20,
                alternate_screen: false,
                mouse_tracking: false,
                bracketed_paste: false,
                pruned: 0,
            };
            let bar = TerminalScrollbar::new(bounds, scroll).unwrap();
            assert!(geometry.content_bounds.x + geometry.content_bounds.width <= bar.track.x);
            let final_cell = geometry
                .cell_bounds(geometry.columns - 1, geometry.rows - 1)
                .unwrap();
            assert!(final_cell.x + final_cell.width <= bar.track.x);
            assert!(final_cell.y + final_cell.height <= bounds.y + bounds.height);
            assert!(
                geometry
                    .cursor_position(mouse::Cursor::Available(Point::new(
                        bar.thumb.center_x(),
                        bar.thumb.center_y(),
                    )))
                    .is_none()
            );
            let final_center = Point::new(final_cell.center_x(), final_cell.center_y());
            let position = geometry
                .cursor_position(mouse::Cursor::Available(final_center))
                .unwrap();
            assert_eq!(
                (position.x / geometry.cell_width).floor() as u16,
                geometry.columns - 1
            );
            assert_eq!(
                (position.y / geometry.cell_height).floor() as u16,
                geometry.rows - 1
            );
            assert!(bar.thumb.x >= bar.track.x);
            assert!(bar.thumb.x + bar.thumb.width <= bar.track.x + bar.track.width);
            assert_eq!(bar.row_at(bar.thumb.y, 0.0), scroll.max_offset());
        }
    }
}

#[test]
fn scrollbar_tiny_viewport_keeps_thumb_and_drag_inside_track() {
    let scroll = ScrollSnapshot {
        total: 100,
        offset: 80,
        len: 20,
        alternate_screen: false,
        mouse_tracking: false,
        bracketed_paste: false,
        pruned: 0,
    };
    for width in [1.0, 4.0, 14.0] {
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width,
            height: 10.0,
        };
        let bar = TerminalScrollbar::new(bounds, scroll).unwrap();
        assert!(bar.thumb.x >= bounds.x);
        assert!(bar.thumb.x + bar.thumb.width <= bounds.x + bounds.width);
        // Half a track too short for a whole thumb leaves it room to travel.
        assert_eq!(bar.thumb.height, bounds.height / 2.0);
        assert_eq!(bar.row_at(0.0, 0.0), 0);
        assert_eq!(bar.row_at(100.0, 0.0), 80);
    }
}

fn pty_size(columns: u16) -> TerminalSize {
    TerminalSize {
        columns,
        rows: 40,
        cell_width_px: 10,
        cell_height_px: 21,
    }
}

/// Replays a card animating between two widths at 60 Hz, as the workspace
/// eases its layout, and returns every size the PTY was sent.
fn animate_card(from: f32, to: f32, pty: &mut PtySize, start: Instant) -> Vec<TerminalSize> {
    const FRAME: Duration = Duration::from_micros(16_667);
    let animation = Duration::from_millis(220);
    let mut applied = Vec::new();
    for frame in 0..60u32 {
        let elapsed = FRAME * frame;
        let progress = (elapsed.as_secs_f32() / animation.as_secs_f32()).min(1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: from + (to - from) * eased,
            height: 900.0,
        };
        let geometry =
            TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.0, "", LINE_HEIGHT_RATIO, 8.0);
        match pty.observe(geometry.terminal_size(), start + elapsed, false) {
            SizeSync::Apply(size) => {
                pty.applied(size);
                applied.push(size);
            }
            SizeSync::Settle(due) => assert!(due > start + elapsed),
            SizeSync::Current => {}
        }
    }
    applied
}

fn settled_size(width: f32) -> TerminalSize {
    let bounds = Rectangle {
        x: 0.0,
        y: 0.0,
        width,
        height: 900.0,
    };
    TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.0, "", LINE_HEIGHT_RATIO, 8.0)
        .terminal_size()
}

#[test]
fn an_animated_card_resizes_its_pty_once_at_the_final_width() {
    for (from, to) in [(540.0, 1080.0), (1080.0, 540.0)] {
        let start = Instant::now();
        let mut pty = PtySize::default();
        pty.applied(settled_size(from));

        // Each frame of the animation crosses a column boundary; the child
        // must see one SIGWINCH for the gesture, not one per frame.
        assert_eq!(
            animate_card(from, to, &mut pty, start),
            vec![settled_size(to)],
            "{from} -> {to}"
        );
    }
}

#[test]
fn a_spawned_terminal_takes_its_first_size_without_waiting() {
    let start = Instant::now();
    let mut pty = PtySize::default();
    assert_eq!(
        pty.observe(pty_size(120), start, true),
        SizeSync::Apply(pty_size(120))
    );
    pty.applied(pty_size(120));
    assert_eq!(pty.observe(pty_size(120), start, false), SizeSync::Current);
    assert_eq!(
        pty.observe(pty_size(95), start, false),
        SizeSync::Settle(start + RESIZE_SETTLE)
    );
    // A terminal that already has a size settles like any other resize,
    // including through the first layouts of a card that is remounted.
    assert_eq!(
        PtySize::default().observe(pty_size(120), start, false),
        SizeSync::Settle(start + RESIZE_SETTLE)
    );
}

#[test]
fn a_resize_waits_for_its_size_to_hold_still() {
    let start = Instant::now();
    let mut pty = PtySize::default();
    pty.applied(pty_size(80));

    assert_eq!(pty.observe(pty_size(80), start, false), SizeSync::Current);
    assert_eq!(
        pty.observe(pty_size(90), start, false),
        SizeSync::Settle(start + RESIZE_SETTLE)
    );
    // Seeing the same size again does not restart its wait.
    let later = start + RESIZE_SETTLE / 2;
    assert_eq!(
        pty.observe(pty_size(90), later, false),
        SizeSync::Settle(start + RESIZE_SETTLE)
    );
    // A different size does.
    assert_eq!(
        pty.observe(pty_size(95), later, false),
        SizeSync::Settle(later + RESIZE_SETTLE)
    );
    assert_eq!(
        pty.observe(pty_size(95), later + RESIZE_SETTLE, false),
        SizeSync::Apply(pty_size(95))
    );
    pty.applied(pty_size(95));
    assert_eq!(
        pty.observe(pty_size(95), later + RESIZE_SETTLE, false),
        SizeSync::Current
    );
}

#[test]
fn returning_to_the_applied_size_cancels_a_pending_resize() {
    let start = Instant::now();
    let mut pty = PtySize::default();
    pty.applied(pty_size(80));
    assert!(matches!(
        pty.observe(pty_size(60), start, false),
        SizeSync::Settle(_)
    ));
    assert_eq!(
        pty.observe(pty_size(80), start + Duration::from_millis(10), false),
        SizeSync::Current
    );
    // The abandoned size gets a fresh wait if layout produces it again.
    let again = start + RESIZE_SETTLE * 2;
    assert_eq!(
        pty.observe(pty_size(60), again, false),
        SizeSync::Settle(again + RESIZE_SETTLE)
    );
}

#[test]
fn a_failed_resize_is_retried_without_another_wait() {
    let start = Instant::now();
    let mut pty = PtySize::default();
    pty.observe(pty_size(80), start, false);
    let due = start + RESIZE_SETTLE;
    assert_eq!(
        pty.observe(pty_size(80), due, false),
        SizeSync::Apply(pty_size(80))
    );
    // The send failed, so nothing was recorded as applied.
    assert_eq!(
        pty.observe(pty_size(80), due + Duration::from_millis(1), false),
        SizeSync::Apply(pty_size(80))
    );
}

#[test]
fn fractional_scale_grid_and_resize_share_one_geometry() {
    let bounds = Rectangle {
        x: 20.0,
        y: 44.0,
        width: 311.3,
        height: 193.7,
    };
    let geometry =
        TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.25, "", LINE_HEIGHT_RATIO, 4.0);
    let size = geometry.terminal_size();

    assert_eq!(size.columns, geometry.columns);
    assert_eq!(size.rows, geometry.rows);
    assert_eq!(size.cell_width_px, 11);
    assert_eq!(size.cell_height_px, 23);
    assert_eq!(geometry.cell_width * geometry.scale_factor, 11.0);
    assert_eq!(geometry.cell_height * geometry.scale_factor, 23.0);
    assert!(geometry.content_bounds.y > 44.0);
}

#[test]
fn panning_fractional_scale_terminal_keeps_grid_and_pty_extent_stable() {
    let geometry_at = |x| {
        TerminalGeometry::new(
            Rectangle {
                x,
                y: 44.0,
                width: 483.2,
                height: 376.0,
            },
            DEFAULT_FONT_SIZE,
            1.25,
            "",
            LINE_HEIGHT_RATIO,
            4.0,
        )
    };
    let baseline = geometry_at(0.0);

    assert_eq!(baseline.rows, 20);
    assert_eq!(baseline.cell_width_px, 11);
    assert_eq!(baseline.cell_height_px, 23);
    assert_eq!(baseline.screen_height_px(), 460);

    assert!(
        geometry_at(0.2).content_bounds.width <= baseline.content_bounds.width,
        "absolute edge snapping should still conservatively clip the fixed grid"
    );

    for x in [0.2, 0.4, 0.6, 117.37] {
        let panned = geometry_at(x);

        assert_eq!(panned.terminal_size(), baseline.terminal_size());
        assert_eq!(panned.screen_width_px(), baseline.screen_width_px());
        assert_eq!(panned.screen_height_px(), baseline.screen_height_px());
        assert_eq!(panned.grid_bounds.width, baseline.grid_bounds.width);
        assert_eq!(panned.grid_bounds.height, baseline.grid_bounds.height);
        assert_eq!(panned.grid_bounds.y, baseline.grid_bounds.y);
        assert_eq!(panned.grid_bounds.x, ((x + 4.0) * 1.25).ceil() / 1.25);
    }
}

#[test]
fn configured_spacing_and_padding_share_resize_drawing_and_mouse_boundaries() {
    let bounds = Rectangle {
        x: 10.2,
        y: 20.4,
        width: 360.0,
        height: 220.0,
    };
    let geometry = TerminalGeometry::new(bounds, 16.0, 1.25, "", 1.75, 16.0);
    let size = geometry.terminal_size();
    assert_eq!(size.cell_height_px, 35);
    assert_eq!(size.rows, 6);
    assert_eq!(
        size.columns,
        ((bounds.width - 32.0 - SCROLLBAR_GUTTER) * 1.25 / size.cell_width_px as f32).floor()
            as u16
    );
    let second_cell = geometry.cell_bounds(1, 1).unwrap();
    let position = geometry
        .cursor_position(mouse::Cursor::Available(Point::new(
            second_cell.x + second_cell.width / 2.0,
            second_cell.y + second_cell.height / 2.0,
        )))
        .unwrap();
    assert!((position.x * 1.25 - size.cell_width_px as f32 * 1.5).abs() < 0.001);
    assert!((position.y * 1.25 - size.cell_height_px as f32 * 1.5).abs() < 0.001);
    assert!(
        geometry
            .cursor_position(mouse::Cursor::Available(Point::new(
                bounds.x + 8.0,
                bounds.y + 8.0,
            )))
            .is_none()
    );
    let last = geometry
        .cell_bounds(size.columns - 1, size.rows - 1)
        .unwrap();
    assert!(last.x + last.width <= bounds.x + bounds.width - 16.0);
    assert!(last.y + last.height <= bounds.y + bounds.height - 16.0);
}

#[test]
fn last_cell_and_clip_stay_inside_terminal_body_and_column() {
    let bounds = Rectangle {
        x: 400.0,
        y: 44.0,
        width: 317.3,
        height: 401.2,
    };
    let geometry =
        TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.25, "", LINE_HEIGHT_RATIO, 4.0);
    let last = geometry
        .cell_bounds(geometry.columns - 1, geometry.rows - 1)
        .unwrap();
    let right = |rectangle: Rectangle| rectangle.x + rectangle.width;
    let bottom = |rectangle: Rectangle| rectangle.y + rectangle.height;

    assert!(last.x >= geometry.content_bounds.x);
    assert!(last.y >= geometry.content_bounds.y);
    assert!(right(last) <= right(geometry.content_bounds));
    assert!(bottom(last) <= bottom(geometry.content_bounds));
    assert!(right(geometry.content_bounds) < right(bounds));

    let neighboring_viewport = Rectangle {
        x: bounds.x + 120.0,
        y: bounds.y,
        width: 80.0,
        height: bounds.height,
    };
    let clip = geometry
        .content_bounds
        .intersection(&neighboring_viewport)
        .unwrap();
    assert!(clip.x >= neighboring_viewport.x);
    assert!(right(clip) <= right(neighboring_viewport));
}

#[test]
fn the_text_anchor_is_the_first_cell_corner_inside_the_grid() {
    // A raw buffer is drawn from its top-left corner and its line box is
    // exactly one cell high, so the anchor must be the cell corner. The old
    // centre anchor belonged to iced's `Vertical::Center` text path; keeping
    // it here would push every row half a cell down.
    let geometry = TerminalGeometry::new(
        Rectangle {
            x: 20.0,
            y: 44.0,
            width: 300.0,
            height: 200.0,
        },
        DEFAULT_FONT_SIZE,
        1.25,
        "",
        LINE_HEIGHT_RATIO,
        4.0,
    );
    let first_cell = geometry.cell_bounds(0, 0).unwrap();
    let origin = geometry.text_origin(first_cell);

    assert_eq!(origin.x, first_cell.x);
    assert_eq!(origin.y, first_cell.y);
    assert!(origin.y >= geometry.content_bounds.y);
    let bottom = geometry.content_bounds.y + geometry.content_bounds.height;
    assert!(origin.y + geometry.cell_height <= bottom);
}

#[test]
fn out_of_grid_cursor_coordinates_have_no_drawable_cell() {
    let geometry = TerminalGeometry::new(
        Rectangle {
            x: 0.0,
            y: 44.0,
            width: 300.0,
            height: 200.0,
        },
        DEFAULT_FONT_SIZE,
        1.5,
        "",
        LINE_HEIGHT_RATIO,
        4.0,
    );

    assert!(
        geometry
            .cell_bounds(geometry.columns, geometry.rows - 1)
            .is_none()
    );
    assert!(
        geometry
            .cell_bounds(geometry.columns - 1, geometry.rows)
            .is_none()
    );
}

#[test]
fn a_uniform_row_coalesces_into_one_run_and_a_styled_span_splits_it() {
    let plain = cells("hello world", |_, cell| cell);
    let keyed = runs(&plain, |cell| (cell.foreground, cell.style)).count();
    assert_eq!(keyed, 1, "a uniformly styled row must be one run");

    // A trailing styled span splits the row in two, and the space joins the
    // unstyled run because it carries the same key.
    let suffix = cells("hello world", |index, mut cell| {
        cell.style.bold = index >= 6;
        cell
    });
    let split = runs(&suffix, |cell| (cell.foreground, cell.style)).collect::<Vec<_>>();
    assert_eq!(
        split
            .iter()
            .map(|run| (run.start, run.len, run.key.1.bold))
            .collect::<Vec<_>>(),
        vec![(0, 6, false), (6, 5, true)]
    );

    // An interior span splits it in three, bounded exactly by the styling.
    let interior = cells("hello world", |index, mut cell| {
        cell.style.bold = (6..9).contains(&index);
        cell
    });
    let split = runs(&interior, |cell| (cell.foreground, cell.style)).collect::<Vec<_>>();
    assert_eq!(
        split
            .iter()
            .map(|run| (run.start, run.len, run.key.1.bold))
            .collect::<Vec<_>>(),
        vec![(0, 6, false), (6, 3, true), (9, 2, false)]
    );
}

#[test]
fn a_run_spans_its_cells_and_stops_at_the_grid_edge() {
    let geometry = TerminalGeometry::new(
        Rectangle {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 200.0,
        },
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        4.0,
    );
    let single = geometry.run_bounds(3, 1, 0).unwrap();
    let five = geometry.run_bounds(3, 5, 0).unwrap();
    assert_eq!(five.x, single.x, "a run starts at its first cell");
    assert_eq!(five.width, single.width * 5.0);
    assert_eq!(five.height, single.height);

    // A run reaching past the last column is clamped, never extended.
    let clamped = geometry.run_bounds(geometry.columns - 2, 10, 0).unwrap();
    let last = geometry.run_bounds(geometry.columns - 1, 1, 0).unwrap();
    assert!(clamped.x + clamped.width <= last.x + last.width + f32::EPSILON);
    assert!(geometry.run_bounds(0, 0, 0).is_none());
}

fn cells(text: &str, style: impl Fn(usize, CellSnapshot) -> CellSnapshot) -> Vec<CellSnapshot> {
    text.chars()
        .enumerate()
        .map(|(index, character)| {
            style(
                index,
                CellSnapshot {
                    text: CellText::new(&character.to_string()),
                    ..CellSnapshot::default()
                },
            )
        })
        .collect()
}

#[test]
fn the_grid_pitch_is_a_whole_number_of_physical_pixels() {
    // Backgrounds, the cursor and mouse hit-testing all derive from the
    // pitch, so a fractional pitch would put them on half pixels at every
    // scale factor a fractional display actually reports.
    for scale in [1.0f32, 1.25, 1.5, 2.0] {
        let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, scale, "");
        let physical = metrics.width * scale;
        assert!(
            (physical - physical.round()).abs() <= 1e-3,
            "scale {scale}: pitch {physical}px is not a whole pixel"
        );
        let physical = metrics.height * scale;
        assert!(
            (physical - physical.round()).abs() <= 1e-3,
            "scale {scale}: row height {physical}px is not a whole pixel"
        );
    }
}

/// Every installed family whose faces `fontdb` flags as `monospaced` or
/// not, interned and deduplicated.
///
/// The flag is the font's own metadata, which is exactly what the grid
/// cannot trust - `AR PL New Sung Mono` claims to be monospaced and draws
/// Latin proportionally - so this is a source of candidate names, nothing
/// more.
fn installed_families(monospaced: bool) -> Vec<&'static str> {
    let guard = font_system()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut names: Vec<&'static str> = guard
        .db()
        .faces()
        .filter(|face| face.monospaced == monospaced)
        .filter(|face| declares_advances(guard.db(), face.id))
        .filter_map(|face| face.families.first())
        .map(|(name, _)| intern_family(name))
        .collect();
    drop(guard);
    names.sort_unstable();
    names.dedup();
    names
}

/// Whether `face` says how wide its glyphs are. One that doesn't can't be
/// shaped, and the application leaves it out.
fn declares_advances(
    database: &cosmic_text::fontdb::Database,
    face: cosmic_text::fontdb::ID,
) -> bool {
    use cosmic_text::skrifa::{FontRef, raw::TableProvider};

    database
        .with_face_data(face, |data, index| {
            FontRef::from_index(data, index)
                .and_then(|font| font.hhea())
                .is_ok_and(|hhea| hhea.number_of_h_metrics() > 0)
        })
        .unwrap_or(false)
}

/// Whether every face of `family` measures fixed-pitch, which is what
/// [`CellMetrics::measure`] accepts a family on.
fn family_is_fixed_pitch(font_size: f32, family: &'static str) -> bool {
    (0..FACE_COUNT).all(|index| {
        let key = Face::from_index(index);
        advance(ADVANCE_SAMPLE, font_size, family, key)
            .is_none_or(|base| is_fixed_pitch(font_size, family, key, base))
    })
}

#[test]
fn the_grid_pitch_follows_the_font_family() {
    // `resolve` memoises on its inputs, so a family missing from that key
    // would hand a newly chosen family the previous one's pitch and drift
    // every glyph off its column.
    for family in installed_families(true) {
        let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, family);
        let expected = advance(
            ADVANCE_SAMPLE,
            DEFAULT_FONT_SIZE,
            metrics.family,
            Face::PLAIN,
        )
        .unwrap_or((DEFAULT_FONT_SIZE * 0.6).max(1.0))
        .round()
        .max(1.0);

        assert_eq!(
            metrics.width, expected,
            "{family} was memoised at another family's pitch"
        );
        assert_eq!(
            metrics.family == family,
            family_is_fixed_pitch(DEFAULT_FONT_SIZE, family),
            "{family} must be drawn with exactly when every face of it \
                 measures fixed-pitch"
        );
    }

    // A name the system cannot resolve is served by an arbitrary face from
    // cosmic-text's globally sorted match list, so the only thing that can
    // be asserted of it is that same invariant.
    for name in ["Cagents Test Alpha", "Cagents Test Beta"] {
        let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, name);
        assert_eq!(
            metrics.family == name,
            family_is_fixed_pitch(DEFAULT_FONT_SIZE, intern_family(name)),
            "{name} names no installed family and must only be drawn with \
                 if whatever answered for it holds the grid"
        );
    }
    assert_eq!(
        CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, "   ").family,
        "",
        "a family that names nothing must fall back to the system monospace"
    );
}

#[test]
fn a_family_name_is_interned_once_and_an_empty_name_is_the_system_monospace() {
    let first = intern_family("Cagents Interned Family");
    let second = intern_family(&format!("  {first}  "));

    assert!(
        first.as_ptr() == second.as_ptr(),
        "a repeated family must reuse its allocation instead of leaking again"
    );
    assert_eq!(
        font("", Face::PLAIN).family,
        cosmic::iced::font::Family::Monospace
    );
    assert_eq!(
        font(first, Face::PLAIN).family,
        cosmic::iced::font::Family::Name(first)
    );
}

/// Shapes `cells` through the real text stack and returns the glyph
/// positions along with the width the shaper reports for the whole run.
fn shaped_positions(
    metrics: &CellMetrics,
    cells: &[CellSnapshot],
    single: bool,
) -> (Vec<f32>, f32) {
    let mut content = String::new();
    let mut spans = Vec::new();
    let mut guard = font_system()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let buffer = shape_segment(
        guard.raw(),
        metrics,
        cells,
        &mut content,
        &mut spans,
        single,
    );
    drop(guard);
    let mut positions = Vec::new();
    let mut width = 0.0f32;
    for run in buffer.layout_runs() {
        positions.extend(run.glyphs.iter().map(|glyph| glyph.x));
        width += run.line_w;
    }
    (positions, width)
}

/// Asserts that shaping `cells` as one buffer puts the Nth glyph exactly N
/// pitches along and leaves the run exactly as wide as its columns.
fn assert_columns(metrics: &CellMetrics, cells: &[CellSnapshot], case: &str) {
    let (positions, width) = shaped_positions(metrics, cells, false);

    assert_eq!(positions.len(), cells.len(), "{case}: one glyph per cell");
    for (column, x) in positions.iter().enumerate() {
        let expected = metrics.width * column as f32;
        assert!(
            (x - expected).abs() <= 1e-3,
            "{case}: column {column} drew at {x}, expected {expected}"
        );
    }
    let expected = metrics.width * cells.len() as f32;
    assert!(
        (width - expected).abs() <= 1e-3,
        "{case}: run is {width} wide, expected {expected}"
    );
}

#[test]
fn every_shaped_glyph_lands_on_its_own_column() {
    // The invariant the whole design rests on, and the one a previous
    // attempt at coalescing broke: drawing N cells as a single shaped
    // primitive must put the Nth glyph exactly N pitches along. Measured
    // from the real shaper at the scale factors a fractional display
    // reports, not derived from an advance estimate.
    //
    // The family is user-settable, which is the axis the invariant breaks
    // along, so every installed monospace family is exercised as well as
    // the default, and at more than one font size: the pitch is rounded to
    // whole physical pixels, so each size divides a face's own advance
    // differently.
    let cells = cells("the quick brown fox 0123456789", |_, cell| cell);
    let mut families = installed_families(true);
    families.push("");
    for family in families {
        for (font_size, scale) in [
            (DEFAULT_FONT_SIZE, 1.0f32),
            (DEFAULT_FONT_SIZE, 1.25),
            (DEFAULT_FONT_SIZE, 1.5),
            (DEFAULT_FONT_SIZE, 2.0),
            (11.0, 1.0),
            (23.0, 1.25),
        ] {
            let metrics = CellMetrics::resolve(font_size, scale, family);
            assert_columns(
                &metrics,
                &cells,
                &format!("{family:?} at {font_size}px, scale {scale}"),
            );
        }
    }
}

#[test]
fn a_family_that_is_not_fixed_pitch_falls_back_instead_of_shearing_the_grid() {
    // The pitch comes from `M` alone, so a family whose other glyphs
    // advance less puts the Nth glyph of a coalesced run left of column N
    // while its background, selection, decorations and cursor stay on the
    // pitch. Nothing downstream can catch that: cosmic-text answers an
    // unknown or proportional family with an arbitrary installed face, so a
    // finite advance is no evidence of a usable grid.
    let Some(proportional) = installed_families(false)
        .into_iter()
        .find(|family| !family_is_fixed_pitch(DEFAULT_FONT_SIZE, family))
    else {
        // Nothing to exercise on a host with no proportional font.
        return;
    };
    let cells = cells("the quick brown fox 0123456789", |_, cell| cell);

    // The family really is hostile: measured as `measure` used to, with the
    // pitch taken from `M` and no fixed-pitch check, its glyphs leave their
    // columns by whole cells.
    let width = advance(ADVANCE_SAMPLE, DEFAULT_FONT_SIZE, proportional, Face::PLAIN)
        .expect("a resolvable family measures an advance")
        .round()
        .max(1.0);
    let unchecked = CellMetrics {
        width,
        height: (DEFAULT_FONT_SIZE * LINE_HEIGHT_RATIO).round(),
        faces: std::array::from_fn(|index| {
            let key = Face::from_index(index);
            advance(ADVANCE_SAMPLE, DEFAULT_FONT_SIZE, proportional, key)
                .map_or(DEFAULT_FONT_SIZE, |base| DEFAULT_FONT_SIZE * width / base)
        }),
        family: proportional,
    };
    let (sheared, _) = shaped_positions(&unchecked, &cells, false);
    assert!(
        sheared
            .iter()
            .enumerate()
            .any(|(column, x)| (x - width * column as f32).abs() > width),
        "{proportional} was chosen for shearing the grid but did not"
    );

    // So it must not be drawn with at all.
    let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, proportional);
    assert_eq!(
        metrics,
        CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, ""),
        "{proportional} must fall back to the system monospace whole"
    );
    assert_columns(&metrics, &cells, proportional);
}

#[test]
fn a_style_change_inside_a_run_does_not_move_the_grid() {
    // Bold and italic faces have their own advances, which is why the
    // previous design had to split a run at every style change. The
    // monospace snap removes that constraint, so spans must now be able to
    // carry the style without moving a single column.
    let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, "");
    let cells = cells("mixed weight text", |index, mut cell| {
        cell.style.bold = index % 3 == 0;
        cell.style.italic = index % 4 == 0;
        cell
    });

    assert_columns(&metrics, &cells, "mixed styles");
}

#[test]
fn faint_text_reaches_the_renderer_with_translucent_foreground_only() {
    let metrics = CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, "");
    let cells = cells("ABC", |index, mut cell| {
        cell.foreground = Rgb {
            red: 200,
            green: 100,
            blue: 50,
        };
        cell.background = Rgb {
            red: 20,
            green: 40,
            blue: 60,
        };
        cell.style.faint = index != 0;
        cell
    });
    let mut content = String::new();
    let mut spans = Vec::new();
    let mut guard = font_system()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let buffer = shape_segment(
        guard.raw(),
        &metrics,
        &cells,
        &mut content,
        &mut spans,
        false,
    );
    drop(guard);
    let colors: Vec<_> = buffer
        .layout_runs()
        .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.color_opt.unwrap()))
        .collect();
    assert_eq!(
        colors,
        [
            cosmic_text::Color::rgba(200, 100, 50, 255),
            cosmic_text::Color::rgba(200, 100, 50, 128),
            cosmic_text::Color::rgba(200, 100, 50, 128),
        ]
    );
}

#[test]
fn segments_coalesce_ascii_and_isolate_everything_else() {
    let plain = cells("hello world", |_, cell| cell);
    assert_eq!(
        segments(&plain).collect::<Vec<_>>(),
        vec![Segment {
            start: 0,
            len: 11,
            single: false
        }],
        "a plain ASCII row is one segment, spaces included"
    );

    // A blank ends a segment and draws nothing; a wide cluster is isolated
    // so that its two-column advance cannot displace the cells after it.
    let mixed = cells("ab漢cd", |index, mut cell| {
        if index == 1 {
            cell.text = CellText::new("");
        }
        cell
    });
    assert_eq!(
        segments(&mixed).collect::<Vec<_>>(),
        vec![
            Segment {
                start: 0,
                len: 1,
                single: false
            },
            Segment {
                start: 2,
                len: 1,
                single: true
            },
            Segment {
                start: 3,
                len: 2,
                single: false
            },
        ]
    );

    // An invisible cell draws nothing, so it ends a segment too.
    let hidden = cells("abcd", |index, mut cell| {
        cell.style.invisible = index == 2;
        cell
    });
    assert_eq!(
        segments(&hidden)
            .map(|segment| (segment.start, segment.len))
            .collect::<Vec<_>>(),
        vec![(0, 2), (3, 1)]
    );
}

#[test]
fn printed_links_use_cell_columns_and_preserve_balanced_url_punctuation() {
    let line = row("é (https://example.org/a_(b)). next");
    assert_eq!(
        printed_link_at(&line, 8).unwrap().as_str(),
        "https://example.org/a_(b)"
    );
    assert!(printed_link_at(&line, 1).is_none());
    assert!(printed_link_at(&row("javascript:alert(1)"), 5).is_none());
    assert_eq!(
        printed_link_at(&row("(file:///tmp/report%20one.html)."), 8)
            .unwrap()
            .to_file_path()
            .unwrap(),
        std::path::PathBuf::from("/tmp/report one.html")
    );
    assert!(printed_link_at(&row("file://remote/etc/passwd"), 5).is_none());
    assert_eq!(
        printed_link_at(&row("https://example.org/a?b=1&c=2"), 10)
            .unwrap()
            .query(),
        Some("b=1&c=2")
    );
}

fn row(text: &str) -> Arc<RowSnapshot> {
    Arc::new(RowSnapshot {
        wrapped: false,
        hyperlinks: Vec::new(),
        cells: cells(text, |_, cell| cell),
    })
}

#[test]
fn copying_soft_wrapped_rows_preserves_spaces_and_hard_breaks() {
    let mut first = (*row("long ")).clone();
    first.wrapped = true;
    let rows = vec![Arc::new(first), row("path"), row("next")];
    let grid = selection_grid(&rows, 5);
    assert_eq!(
        selection_text(grid, (at(7, 0), at(9, 3))),
        "long path\nnext"
    );
}

/// `text` as the grid holds it: a wide character's second cell is blank, and
/// so is a cell where `text` has a `\0`.
fn wide_cells(text: &str, wrapped: bool) -> Arc<RowSnapshot> {
    let mut cells = Vec::new();
    for character in text.chars() {
        if character == '\0' {
            cells.push(CellSnapshot::default());
            continue;
        }
        cells.push(CellSnapshot {
            text: CellText::new(&character.to_string()),
            ..CellSnapshot::default()
        });
        if unicode_width::UnicodeWidthChar::width(character) == Some(2) {
            cells.push(CellSnapshot::default());
        }
    }
    Arc::new(RowSnapshot {
        cells,
        wrapped,
        hyperlinks: Vec::new(),
    })
}

/// A wide character with one cell left to it goes on in the next row, and the
/// cell it leaves blank is no space the program printed.
#[test]
fn copying_a_line_broken_before_a_wide_character_adds_no_space() {
    let rows = vec![wide_cells("日本語\0", true), wide_cells("文字 x", false)];
    let grid = selection_grid(&rows, 7);
    assert_eq!(selection_text(grid, (at(7, 0), at(8, 5))), "日本語文字 x");
    // Nor is it one where the view ends with its row.
    let last = selection_grid(&rows[..1], 7);
    assert_eq!(selection_text(last, (at(7, 0), at(7, 6))), "日本語");
    // One that fits to the edge leaves no cell, and a blank one before
    // anything else is a space.
    let rows = vec![wide_cells("a日本語", true), wide_cells("文字", false)];
    let grid = selection_grid(&rows, 7);
    assert_eq!(selection_text(grid, (at(7, 0), at(8, 3))), "a日本語文字");
    let rows = vec![wide_cells("word\0", true), wide_cells("next", false)];
    let grid = selection_grid(&rows, 5);
    assert_eq!(selection_text(grid, (at(7, 0), at(8, 3))), "word next");
}

#[test]
fn a_link_broken_before_a_wide_character_is_one_link() {
    let snapshot = RenderSnapshot {
        lines: vec![
            wide_cells("see docs/a\0", true),
            wide_cells("界.md now", false),
        ]
        .into(),
        ..RenderSnapshot::empty()
    };
    for (row, column) in [(0, 6), (0, 10), (1, 0), (1, 1), (1, 4)] {
        let link = links::at(&snapshot, row, column, std::path::Path::new("/repo"))
            .unwrap_or_else(|| panic!("a link at {row}:{column}"));
        assert_eq!(link.url.as_str(), "file:///repo/docs/a%E7%95%8C.md");
        assert_eq!(link.spans, vec![(0, 4, 11), (1, 0, 5)]);
    }
}

/// Mac keyboards have no Insert key, so macOS binds no Insert chords.
#[cfg(target_os = "linux")]
#[test]
fn shift_insert_pastes_without_ctrl_or_alt() {
    let key = keyboard::Key::Named(keyboard::key::Named::Insert);
    let physical = keyboard::key::Physical::Code(keyboard::key::Code::Insert);
    assert_eq!(
        clipboard_chord(&key, physical, keyboard::Modifiers::SHIFT),
        Some(ClipboardChord::Paste)
    );
    assert_eq!(
        clipboard_chord(
            &key,
            physical,
            keyboard::Modifiers::SHIFT | keyboard::Modifiers::ALT
        ),
        None
    );
}

#[test]
fn links_use_osc8_wrapping_and_cwd_relative_file_positions() {
    let mut first = (*row("https://exam")).clone();
    first.wrapped = true;
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(first), row("ple.org/a?b=1")].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        terminal_link_at(&snapshot, 1, 3, std::path::Path::new("/repo"))
            .unwrap()
            .as_str(),
        "https://example.org/a?b=1"
    );
    let snapshot = RenderSnapshot {
        lines: vec![row("src/lib.rs:42:5")].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        terminal_link_at(&snapshot, 0, 4, std::path::Path::new("/repo"))
            .unwrap()
            .as_str(),
        "file:///repo/src/lib.rs#L42:5"
    );
    let mut linked = (*row("friendly label")).clone();
    linked.hyperlinks.push(HyperlinkSpan {
        start: 0,
        end: 14,
        uri: "https://example.org/path".into(),
    });
    assert_eq!(
        printed_link_at(&linked, 9).unwrap().as_str(),
        "https://example.org/path"
    );
}

#[test]
fn terminal_links_open_plain_and_quoted_paths_without_filesystem_probes() {
    for (text, target) in [
        ("./missing/report.md", "file:///repo/./missing/report.md"),
        ("README.md", "file:///repo/README.md"),
        (".gitignore", "file:///repo/.gitignore"),
        (".env.local", "file:///repo/.env.local"),
        ("/tmp/missing.txt", "file:///tmp/missing.txt"),
        (
            "\"docs/report one.md\"",
            "file:///repo/docs/report%20one.md",
        ),
        (
            "`docs/report one.md:12:3`",
            "file:///repo/docs/report%20one.md#L12:3",
        ),
        ("www.example.org/path", "https://www.example.org/path"),
    ] {
        let snapshot = RenderSnapshot {
            lines: vec![row(text)].into(),
            ..RenderSnapshot::empty()
        };
        // URL normalization removes redundant ./ components.
        let expected = url::Url::parse(target).unwrap();
        assert_eq!(
            terminal_link_at(&snapshot, 0, 5, std::path::Path::new("/repo")),
            Some(expected),
            "{text}"
        );
    }
    for text in [
        "ordinary",
        ".",
        "..",
        ".5",
        "javascript:alert(1)",
        "mailto:person@example.org",
        "src/lib.rs:0",
        "src/lib.rs:0:2",
    ] {
        let snapshot = RenderSnapshot {
            lines: vec![row(text)].into(),
            ..RenderSnapshot::empty()
        };
        assert!(
            terminal_link_at(&snapshot, 0, 2, std::path::Path::new("/repo")).is_none(),
            "{text}"
        );
    }
}

/// A range of lines opens the file at the first one. Verses, times, ports and
/// versions are written with the same signs.
#[test]
fn terminal_links_open_ranges_of_lines_at_the_first() {
    let link = |text: &str, column: u16| {
        let snapshot = RenderSnapshot {
            lines: vec![row(text)].into(),
            ..RenderSnapshot::empty()
        };
        terminal_link_at(&snapshot, 0, column, std::path::Path::new("/repo"))
            .map(|url| url.to_string())
    };
    for (text, target) in [
        ("src/lib.rs:42-50", "file:///repo/src/lib.rs#L42:1"),
        ("src/lib.rs:42–50", "file:///repo/src/lib.rs#L42:1"),
        ("src/lib.rs:42:5-9", "file:///repo/src/lib.rs#L42:5"),
        ("(src/lib.rs:42-50),", "file:///repo/src/lib.rs#L42:1"),
        ("src/lib.rs#L42-L50", "file:///repo/src/lib.rs#L42:1"),
        ("src/lib.rs#L42:7", "file:///repo/src/lib.rs#L42:7"),
        ("Makefile:3-9", "file:///repo/Makefile#L3:1"),
        ("\"a report.md\":12-18", "file:///repo/a%20report.md#L12:1"),
        ("\"a report.md\":12-", "file:///repo/a%20report.md#L12:1"),
    ] {
        assert_eq!(link(text, 4).as_deref(), Some(target), "{text}");
    }
    let suffix = link("\"a report.md\":12-18", 17);
    assert_eq!(suffix.as_deref(), Some("file:///repo/a%20report.md#L12:1"));
    for text in [
        "3:42-50",
        "12:30-45",
        "12:30-13:00",
        "localhost:3000-3010",
        "127.0.0.1:8000-8010",
        "db.internal:5432-5440",
        "node:18-20",
        "bitnami/redis:7-8",
        "v1.2:3-4",
        "src/lib.rs:50-42",
        "\"key\":3-4",
    ] {
        assert_eq!(link(text, 2), None, "{text}");
    }
}

#[test]
fn terminal_artifact_shorthand_is_not_a_concrete_file_link() {
    let directory = tempfile::tempdir().unwrap();
    for matches in [0, 1, 2] {
        if matches > 0 {
            std::fs::write(
                directory.path().join(format!("tree-real-{matches}.png")),
                "fixture",
            )
            .unwrap();
        }
        for text in [
            "tree-real-*.png",
            ".worktrees/review/docs/tree-fixture-dark-{collapsed,expanded,expanded-11,search}.png",
            "docs/tree-?.png",
            "docs/tree-[12].png",
        ] {
            let snapshot = RenderSnapshot {
                lines: vec![row(text)].into(),
                ..RenderSnapshot::empty()
            };
            assert!(
                terminal_link_at(&snapshot, 0, 5, directory.path()).is_none(),
                "{text}, {matches} matches"
            );
        }
    }
    for text in [
        "\"tree-real-*.png\"",
        "`tree-real-*.png`",
        "'tree-real-*.png'",
    ] {
        let snapshot = RenderSnapshot {
            lines: vec![row(text)].into(),
            ..RenderSnapshot::empty()
        };
        assert_eq!(
            terminal_link_at(&snapshot, 0, 5, directory.path()),
            Some(url::Url::from_file_path(directory.path().join("tree-real-*.png")).unwrap()),
            "quoted literal {text}"
        );
    }
    let snapshot = RenderSnapshot {
        lines: vec![row("file:///concrete/tree-real-*.png")].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        terminal_link_at(&snapshot, 0, 5, directory.path())
            .unwrap()
            .to_file_path()
            .unwrap(),
        std::path::PathBuf::from("/concrete/tree-real-*.png")
    );
}

#[test]
fn terminal_link_spans_exclude_prose_and_follow_soft_wraps() {
    let mut first = (*row("(https://example.")).clone();
    first.wrapped = true;
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(first), row("org/a_(b)). next")].into(),
        ..RenderSnapshot::empty()
    };
    let link = links::at(&snapshot, 1, 3, std::path::Path::new("/repo")).unwrap();
    assert_eq!(link.url.as_str(), "https://example.org/a_(b)");
    assert_eq!(link.spans, vec![(0, 1, 17), (1, 0, 9)]);
    assert!(links::at(&snapshot, 0, 0, std::path::Path::new("/repo")).is_none());
    assert!(links::at(&snapshot, 1, 9, std::path::Path::new("/repo")).is_none());
}

#[test]
fn terminal_links_validate_explicit_hyperlinks_and_bound_hover_work() {
    let mut line = (*row("label")).clone();
    line.hyperlinks.push(HyperlinkSpan {
        start: 0,
        end: 5,
        uri: "file://remote/etc/passwd".into(),
    });
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(line)].into(),
        ..RenderSnapshot::empty()
    };
    assert!(links::at(&snapshot, 0, 2, std::path::Path::new("/repo")).is_none());
    let snapshot = RenderSnapshot {
        lines: vec![row(&format!("https://example.org/{}", "x".repeat(5000)))].into(),
        ..RenderSnapshot::empty()
    };
    assert!(links::at(&snapshot, 0, 2, std::path::Path::new("/repo")).is_none());
    let mut huge = (*row(&"x".repeat(65535))).clone();
    huge.wrapped = true;
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(huge), row(" https://example.org")].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        links::at(&snapshot, 1, 5, std::path::Path::new("/repo"))
            .unwrap()
            .url
            .as_str(),
        "https://example.org/"
    );
}

#[test]
fn terminal_file_hyperlinks_open_only_paths_on_the_terminals_machine() {
    let hyperlink = |uri: &str| {
        let mut line = (*row("label")).clone();
        line.hyperlinks.push(HyperlinkSpan {
            start: 0,
            end: 5,
            uri: uri.into(),
        });
        let snapshot = RenderSnapshot {
            lines: vec![Arc::new(line)].into(),
            ..RenderSnapshot::empty()
        };
        links::at(&snapshot, 0, 2, std::path::Path::new("/repo")).map(|link| link.url)
    };
    for uri in [
        "file:///tmp/a%20b/%E7%95%8C.md",
        "file://localhost/tmp/a%20b/%E7%95%8C.md",
        "file://LOCALHOST/tmp/a%20b/%E7%95%8C.md",
    ] {
        let url = hyperlink(uri).unwrap_or_else(|| panic!("{uri} opens"));
        assert_eq!(url.as_str(), "file:///tmp/a%20b/%E7%95%8C.md");
        assert_eq!(
            cagents::document_link::resolve(std::path::Path::new("/"), url.as_str()),
            Ok(cagents::document_link::DocumentLink::Local {
                path: "/tmp/a b/界.md".into(),
                fragment: None,
            })
        );
    }
    // The terminal host respells links naming its own machine before
    // they get here. This window may run elsewhere, so a host name that
    // happens to be its own still names another machine's file.
    for host in std::iter::once("elsewhere".to_owned()).chain(cagents::file_url::test_host_name()) {
        assert_eq!(hyperlink(&format!("file://{host}/tmp/a")), None, "{host}");
    }
}

#[test]
fn terminal_link_cache_tracks_snapshot_and_directory_without_retaining_history() {
    let mut cache = links::Cache::default();
    let snapshot = Arc::new(RenderSnapshot {
        lines: vec![row("README.md")].into(),
        ..RenderSnapshot::empty()
    });
    assert_eq!(
        cache
            .at(&snapshot, 0, 2, std::path::Path::new("/one"))
            .unwrap()
            .url
            .as_str(),
        "file:///one/README.md"
    );
    assert_eq!(
        cache
            .at(&snapshot, 0, 2, std::path::Path::new("/two"))
            .unwrap()
            .url
            .as_str(),
        "file:///two/README.md"
    );
    let weak = Arc::downgrade(&snapshot);
    drop(snapshot);
    assert!(weak.upgrade().is_none());
    let snapshot = Arc::new(RenderSnapshot {
        lines: vec![row("ordinary")].into(),
        ..RenderSnapshot::empty()
    });
    assert!(
        cache
            .at(&snapshot, 0, 2, std::path::Path::new("/two"))
            .is_none()
    );
}

#[test]
fn terminal_link_hit_testing_handles_wide_character_tails() {
    let mut line = (*row("docs/界.md")).clone();
    line.cells.insert(6, CellSnapshot::default());
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(line)].into(),
        ..RenderSnapshot::empty()
    };
    let link = links::at(&snapshot, 0, 6, std::path::Path::new("/repo")).unwrap();
    assert_eq!(link.url.as_str(), "file:///repo/docs/%E7%95%8C.md");
    assert_eq!(link.spans, vec![(0, 0, 10)]);
}

#[test]
fn terminal_links_resolve_quoted_spaces_across_soft_wraps() {
    let mut first = (*row("\"docs/report ")).clone();
    first.wrapped = true;
    let snapshot = RenderSnapshot {
        lines: vec![Arc::new(first), row("one.md:12:3\"")].into(),
        ..RenderSnapshot::empty()
    };
    let link = links::at(&snapshot, 1, 2, std::path::Path::new("/repo")).unwrap();
    assert_eq!(link.url.as_str(), "file:///repo/docs/report%20one.md#L12:3");
    assert_eq!(link.spans, vec![(0, 1, 13), (1, 0, 11)]);
    let snapshot = RenderSnapshot {
        lines: vec![row("\"other\" README.md \"next\"")].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        links::at(&snapshot, 0, 10, std::path::Path::new("/repo"))
            .unwrap()
            .url
            .as_str(),
        "file:///repo/README.md"
    );
}

#[test]
fn terminal_links_keep_locations_after_quoted_file_paths() {
    let snapshot = RenderSnapshot {
        lines: vec![row("\"docs/report one.md\":12:3")].into(),
        ..RenderSnapshot::empty()
    };
    for column in [5, 15, 20, 23] {
        let link = links::at(&snapshot, 0, column, std::path::Path::new("/repo")).unwrap();
        assert_eq!(link.url.as_str(), "file:///repo/docs/report%20one.md#L12:3");
        assert_eq!(link.spans, vec![(0, 1, 19), (0, 20, 25)]);
        assert_eq!(
            cagents::document_link::resolve(std::path::Path::new("/"), link.url.as_str()).unwrap(),
            cagents::document_link::DocumentLink::Local {
                path: std::path::PathBuf::from("/repo/docs/report one.md"),
                fragment: Some("L12:3".into()),
            },
        );
    }
}

#[test]
fn terminal_link_context_hit_testing_uses_translated_cursor_in_grid_coordinates() {
    let snapshot = Arc::new(RenderSnapshot {
        columns: 40,
        rows: 8,
        lines: vec![row("README.md:3:1")].into(),
        ..RenderSnapshot::empty()
    });
    let node = layout::Node::new(Size::new(400.0, 300.0)).move_to(Point::new(744.0, 45.0));
    let translation = cosmic::iced::Vector::new(690.0, 0.0);
    let layout = Layout::new(&node).with_virtual_offset(translation);
    let geometry = TerminalGeometry::new(
        layout.bounds(),
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        DEFAULT_PADDING,
    );
    let cell = geometry.cell_bounds(3, 0).unwrap();
    // iced's scrollable supplies content coordinates to its children;
    // virtual_offset records the camera separately for accessibility.
    let screen = Point::new(cell.center_x() - translation.x, cell.center_y());
    let translated = mouse::Cursor::Available(screen + translation);
    let link = links::Cache::default()
        .at_cursor(
            &snapshot,
            geometry,
            translated,
            std::path::Path::new("/repo"),
        )
        .unwrap();
    assert_eq!(link.url.as_str(), "file:///repo/README.md#L3:1");
    assert!(
        links::Cache::default()
            .at_cursor(
                &snapshot,
                geometry,
                mouse::Cursor::Available(screen),
                std::path::Path::new("/repo")
            )
            .is_none()
    );
}

fn shape_cache_geometry(family: &str) -> TerminalGeometry {
    TerminalGeometry::new(
        Rectangle {
            x: 0.0,
            y: 0.0,
            width: 900.0,
            height: 400.0,
        },
        DEFAULT_FONT_SIZE,
        1.0,
        family,
        LINE_HEIGHT_RATIO,
        4.0,
    )
}

/// The shaped buffer of every cached row.
fn shaped_buffers(cache: &ShapeCache) -> Vec<Arc<cosmic_text::Buffer>> {
    cache
        .rows
        .iter()
        .map(|cached| {
            // A plain ASCII row coalesces into exactly one segment, so a
            // reshape that failed to drop the previous one shows up here.
            assert_eq!(
                cached.segments.len(),
                1,
                "a reshaped row must replace its segments, not append to them"
            );
            Arc::clone(&cached.segments[0].buffer)
        })
        .collect()
}

#[test]
fn shaped_rows_survive_equal_content_but_not_changed_content() {
    let geometry = shape_cache_geometry("");
    let mut cache = ShapeCache::default();
    let mut rows = vec![row("first row"), row("second row")];

    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 80);
    let baseline = shaped_buffers(&cache);
    assert_eq!(baseline.len(), rows.len(), "every row shapes");

    // Nothing moved, so nothing reshapes and the font system is never
    // touched again.
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 80);
    for (before, after) in baseline.iter().zip(&shaped_buffers(&cache)) {
        assert!(
            Arc::ptr_eq(before, after),
            "an untouched row must keep its buffer"
        );
    }

    // IPC reconstructs moved rows in fresh allocations. Equal content
    // still has exactly the same glyphs and attributes.
    rows[1] = row("second row");
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 80);
    let replaced = shaped_buffers(&cache);
    assert!(
        Arc::ptr_eq(&baseline[0], &replaced[0]),
        "a row nobody touched must not reshape"
    );
    assert!(
        Arc::ptr_eq(&baseline[1], &replaced[1]),
        "equal content must retain its shaped buffer"
    );
    assert!(Arc::ptr_eq(
        cache.rows[1].source.as_ref().unwrap(),
        &rows[1]
    ));

    // And a row whose content actually changed, for the same reason.
    rows[0] = row("FIRST ROW");
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 80);
    let rewritten = shaped_buffers(&cache);
    assert!(!Arc::ptr_eq(&replaced[0], &rewritten[0]));
    assert!(
        Arc::ptr_eq(&replaced[1], &rewritten[1]),
        "one rewritten row must not cost the others their buffers"
    );
}

#[test]
fn scrolling_reuses_overlapping_rows_reconstructed_by_ipc() {
    let geometry = shape_cache_geometry("");
    let mut cache = ShapeCache::default();
    cache.scroll_to(100);
    cache.refresh(
        &geometry,
        DEFAULT_FONT_SIZE,
        &[row("one"), row("two"), row("three")],
        80,
    );
    let before = shaped_buffers(&cache);
    cache.scroll_to(101);
    cache.refresh(
        &geometry,
        DEFAULT_FONT_SIZE,
        &[row("two"), row("three"), row("four")],
        80,
    );
    let down = shaped_buffers(&cache);
    assert!(Arc::ptr_eq(&before[1], &down[0]));
    assert!(Arc::ptr_eq(&before[2], &down[1]));
    assert!(!Arc::ptr_eq(&before[0], &down[2]));

    cache.scroll_to(100);
    // Concurrent output changed the middle row: scrolling cannot reuse it.
    cache.refresh(
        &geometry,
        DEFAULT_FONT_SIZE,
        &[row("one"), row("TWO"), row("three")],
        80,
    );
    let up = shaped_buffers(&cache);
    assert!(!Arc::ptr_eq(&down[0], &up[1]));
    assert!(Arc::ptr_eq(&down[1], &up[2]));

    cache.scroll_to(u64::MAX);
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &[row("new page")], 80);
    assert_eq!(shaped_buffers(&cache).len(), 1);
}

#[test]
fn changing_line_height_reshapes_unchanged_text_to_the_new_cell_box() {
    let bounds = Rectangle {
        x: 0.0,
        y: 0.0,
        width: 900.0,
        height: 400.0,
    };
    let compact = TerminalGeometry::new(bounds, 16.0, 1.25, "", 1.0, 8.0);
    let spacious = TerminalGeometry::new(bounds, 16.0, 1.25, "", 2.0, 8.0);
    let rows = vec![row("unchanged text")];
    let mut cache = ShapeCache::default();
    cache.refresh(&compact, 16.0, &rows, 80);
    assert_eq!(cache.rows[0].segments[0].buffer.metrics().line_height, 16.0);
    cache.refresh(&spacious, 16.0, &rows, 80);
    assert_eq!(cache.rows[0].segments[0].buffer.metrics().line_height, 32.0);
}

#[test]
fn a_shape_parameter_change_invalidates_every_cached_row() {
    // The font size, the column limit and the family all change what a row
    // shapes to and none of them is visible in a row's pointer, so they are
    // compared separately and clear the cache whole.
    let geometry = shape_cache_geometry("");
    let rows = vec![row("first row"), row("second row")];
    let invalidates = |geometry: &TerminalGeometry, font_size: f32, columns: usize| {
        let mut cache = ShapeCache::default();
        cache.refresh(&shape_cache_geometry(""), DEFAULT_FONT_SIZE, &rows, 80);
        let before = shaped_buffers(&cache);
        cache.refresh(geometry, font_size, &rows, columns);
        before
            .iter()
            .zip(&shaped_buffers(&cache))
            .all(|(before, after)| !Arc::ptr_eq(before, after))
    };

    assert!(
        invalidates(&geometry, DEFAULT_FONT_SIZE + 2.0, 80),
        "a font size change must reshape every row"
    );
    assert!(
        invalidates(&geometry, DEFAULT_FONT_SIZE, 4),
        "a column limit change must reshape every row"
    );
    assert!(
        !invalidates(&geometry, DEFAULT_FONT_SIZE, 80),
        "unchanged parameters must reshape nothing"
    );

    // A family only counts as a change when the host has one the metrics
    // will actually keep.
    if let Some(family) = installed_families(true)
        .into_iter()
        .find(|family| CellMetrics::resolve(DEFAULT_FONT_SIZE, 1.0, family).family == *family)
    {
        assert!(
            invalidates(&shape_cache_geometry(family), DEFAULT_FONT_SIZE, 80),
            "a family change must reshape every row"
        );
    }
}

/// A grid whose first row sits well inside scrollback, so that anything
/// confusing a viewport row for an absolute one fails here.
fn selection_grid(rows: &[Arc<RowSnapshot>], columns: u16) -> SelectionGrid<'_> {
    SelectionGrid {
        rows,
        offset: 7,
        columns,
    }
}

fn at(row: u64, column: u16) -> SelectionCell {
    SelectionCell { row, column }
}

#[test]
fn a_selection_covers_the_same_span_whichever_way_it_was_dragged() {
    let rows = vec![row("first row"), row("second row"), row("third row")];
    let grid = selection_grid(&rows, 12);
    let dragged = |anchor, head| {
        Selection::new(anchor, SelectionMode::Character, grid)
            .extended_to(head, grid)
            .span()
    };

    let (top, bottom) = (at(7, 4), at(9, 2));
    assert_eq!(dragged(top, bottom), (top, bottom));
    assert_eq!(dragged(bottom, top), (top, bottom));
    assert_eq!(
        selection_text(grid, dragged(bottom, top)),
        selection_text(grid, dragged(top, bottom))
    );

    // And leftward within one row, where only the column differs.
    let (left, right) = (at(8, 1), at(8, 4));
    assert_eq!(dragged(right, left), (left, right));
}

#[test]
fn selected_text_trims_each_row_and_joins_them_with_newlines() {
    let rows = vec![row("cargo check     "), row("ok              ")];
    let grid = selection_grid(&rows, 16);
    assert_eq!(
        selection_text(grid, (at(7, 0), at(8, 15))),
        "cargo check\nok"
    );
    // A partial first row still runs to the end of that row, and only the
    // last row stops at the head column.
    assert_eq!(selection_text(grid, (at(7, 6), at(8, 0))), "check\no");

    // A wide cluster's trailing cell carries no text, so the glyph its
    // first cell contributed is not repeated.
    let wide = Arc::new(RowSnapshot {
        wrapped: false,
        hyperlinks: Vec::new(),
        cells: vec![
            CellSnapshot {
                text: CellText::new("日"),
                ..CellSnapshot::default()
            },
            CellSnapshot::default(),
            CellSnapshot {
                text: CellText::new("x"),
                ..CellSnapshot::default()
            },
        ],
    });
    let rows = vec![wide];
    assert_eq!(
        selection_text(selection_grid(&rows, 3), (at(7, 0), at(7, 2))),
        "日x"
    );
}

#[test]
fn copying_cursor_addressed_output_preserves_unwritten_spaces() {
    let rows = vec![Arc::new(RowSnapshot {
        wrapped: false,
        hyperlinks: Vec::new(),
        cells: vec![
            CellSnapshot {
                text: CellText::new("a"),
                ..CellSnapshot::default()
            },
            CellSnapshot::default(),
            CellSnapshot {
                text: CellText::new("日"),
                ..CellSnapshot::default()
            },
            CellSnapshot::default(),
            CellSnapshot::default(),
            CellSnapshot {
                text: CellText::new("b"),
                ..CellSnapshot::default()
            },
        ],
    })];
    assert_eq!(
        selection_text(selection_grid(&rows, 6), (at(7, 0), at(7, 5))),
        "a 日 b"
    );
}

#[test]
fn a_word_stays_whole_once_the_drag_scrolls_it_out_of_view() {
    let rows = vec![row("open filename now")];
    let pressed = Selection::new(at(7, 8), SelectionMode::Word, selection_grid(&rows, 17));
    // Its row is gone from the view by the time the drag ends.
    let rows = vec![row("last words here")];
    let view = SelectionGrid {
        rows: &rows,
        offset: 40,
        columns: 17,
    };
    assert_eq!(
        pressed.extended_to(at(40, 6), view).span(),
        (at(7, 5), at(40, 9))
    );
    let rows = vec![row("very first words")];
    let view = SelectionGrid {
        rows: &rows,
        offset: 2,
        columns: 17,
    };
    assert_eq!(
        pressed.extended_to(at(2, 6), view).span(),
        (at(2, 5), at(7, 12))
    );
}

#[test]
fn a_selection_keeps_what_is_left_of_it_as_the_history_drops_rows() {
    let selection = |anchor, head| Selection {
        anchor: (anchor, anchor),
        head: (head, head),
        mode: SelectionMode::Character,
    };
    let dragged_up = selection(at(9, 3), at(6, 4));
    assert_eq!(dragged_up.among_kept(6), Some(dragged_up));
    assert_eq!(
        dragged_up.among_kept(8),
        Some(selection(at(9, 3), at(8, 0)))
    );
    assert_eq!(dragged_up.among_kept(10), None);
}

#[test]
fn blank_terminal_rows_and_right_padding_do_not_start_selection() {
    let rows = vec![
        row("  prompt   "),
        row("           "),
        Arc::new(RowSnapshot::default()),
    ];
    let grid = selection_grid(&rows, 11);
    assert_eq!(
        grid.selection_start(at(7, 0)),
        Some(at(7, 0)),
        "indentation belongs to output"
    );
    assert_eq!(grid.selection_start(at(7, 7)), Some(at(7, 7)));
    assert_eq!(
        grid.selection_start(at(7, 8)),
        None,
        "right padding is not text"
    );
    assert_eq!(grid.selection_start(at(8, 0)), None);
    assert_eq!(grid.selection_start(at(9, 0)), None);
    assert_eq!(grid.selection_start(at(10, 0)), None);
    assert_eq!(grid.selected_columns((at(7, 8), at(9, 10)), 7), None);
    assert_eq!(selection_text(grid, (at(8, 0), at(9, 10))), "");
}

#[test]
fn selection_ends_at_output_but_preserves_interior_blank_lines_and_spaces() {
    let rows = vec![
        row("first line    "),
        row("              "),
        row("last   line   "),
        row("              "),
    ];
    let grid = selection_grid(&rows, 14);
    let span = (at(7, 0), at(10, 13));
    assert_eq!(selection_text(grid, span), "first line\n\nlast   line");
    assert_eq!(grid.selected_columns(span, 7), Some((0, 9)));
    assert_eq!(grid.selected_columns(span, 8), None);
    assert_eq!(grid.selected_columns(span, 9), Some((0, 10)));
    assert_eq!(grid.selected_columns(span, 10), None);
    assert_eq!(
        grid.selected_columns((at(9, 4), at(9, 6)), 9),
        Some((4, 6)),
        "interior spaces can be selected"
    );
    assert_eq!(
        selection_text(grid, (at(0, 0), at(u64::MAX, 13))),
        "first line\n\nlast   line",
        "capture bounds limit old scrollback selections"
    );
}

#[test]
fn selections_cover_whole_wide_and_combining_graphemes() {
    let rows = vec![Arc::new(RowSnapshot {
        wrapped: false,
        hyperlinks: Vec::new(),
        cells: vec![
            CellSnapshot {
                text: CellText::new("e\u{301}"),
                ..CellSnapshot::default()
            },
            CellSnapshot {
                text: CellText::new("日"),
                ..CellSnapshot::default()
            },
            CellSnapshot::default(),
            CellSnapshot::default(),
        ],
    })];
    let grid = selection_grid(&rows, 4);
    assert_eq!(
        grid.selection_start(at(7, 2)),
        Some(at(7, 2)),
        "wide tail remains a distinct gesture anchor"
    );
    assert_eq!(grid.selection_start(at(7, 3)), None);
    assert_eq!(grid.selected_columns((at(7, 1), at(7, 1)), 7), Some((1, 2)));
    assert_eq!(selection_text(grid, (at(7, 2), at(7, 2))), "日");
    assert_eq!(selection_text(grid, (at(7, 0), at(7, 3))), "e\u{301}日");
    let mut drag = WidgetState::default();
    drag.begin_selection(grid, at(7, 2), Point::new(20.0, 0.0), false);
    drag.extend_selection(grid, at(7, 1));
    let selection = drag.selection.unwrap();
    assert_ne!(
        selection.anchor, selection.head,
        "dragging left over one wide glyph is not a click"
    );
    assert_eq!(selection_text(grid, selection.span()), "日");
}

#[test]
fn agent_clicks_are_deferred_but_drags_never_reach_the_child() {
    let rows = vec![row("agent output"), row("            ")];
    let grid = selection_grid(&rows, 12);
    let position = Point::new(30.0, 10.0);
    let mut clicked = WidgetState::default();
    clicked.begin_selection(grid, at(7, 2), position, true);
    assert!(clicked.selecting);
    assert_eq!(
        clicked.selection_click.take(),
        Some(position),
        "release can forward one intact click"
    );
    let mut dragged = WidgetState::default();
    dragged.begin_selection(grid, at(7, 2), position, true);
    dragged.extend_selection(grid, at(7, 6));
    assert_eq!(
        dragged.selection_click.take(),
        None,
        "a text drag cannot also click the application"
    );
    assert_eq!(
        selection_text(grid, dragged.selection.unwrap().span()),
        "ent o"
    );
    let mut blank = WidgetState::default();
    blank.begin_selection(grid, at(8, 2), position, false);
    assert!(!blank.selecting);
    assert!(blank.selection.is_none());
    blank.begin_selection(grid, at(8, 2), position, true);
    assert!(
        blank.selection.is_none(),
        "agent blank-space clicks do not invent a selection"
    );
    assert_eq!(
        blank.selection_click.take(),
        Some(position),
        "blank-space clicks still reach agent controls"
    );
}

#[test]
fn mouse_routing_preserves_generic_tuis_and_explicit_agent_mouse_input() {
    let plain = KeyModifiers::default();
    assert_eq!(
        selection_routing(false, false, false, plain),
        SelectionRouting::Local
    );
    assert_eq!(
        selection_routing(false, true, false, plain),
        SelectionRouting::Application,
        "ordinary TUIs retain mouse reporting"
    );
    assert_eq!(
        selection_routing(false, true, true, plain),
        SelectionRouting::ClickOrSelect,
        "confirmed idle or active agents allow local drags"
    );
    for agent in [false, true] {
        assert_eq!(
            selection_routing(
                false,
                true,
                agent,
                KeyModifiers {
                    shift: true,
                    ..plain
                }
            ),
            SelectionRouting::Local
        );
        assert_eq!(
            selection_routing(false, true, agent, KeyModifiers { alt: true, ..plain }),
            SelectionRouting::Application
        );
        assert_eq!(
            selection_routing(
                false,
                true,
                agent,
                KeyModifiers {
                    control: true,
                    ..plain
                }
            ),
            SelectionRouting::Application
        );
    }
    assert_eq!(
        selection_routing(true, true, false, plain),
        SelectionRouting::Local,
        "retained output stays selectable after exit"
    );
}

#[test]
fn a_double_click_takes_the_whole_token_and_a_blank_run_whole_too() {
    let token = "src/app/chat_ui.rs:488";
    let rows = vec![row(&format!("see {token}   next"))];
    let grid = selection_grid(&rows, 40);
    let clicked = |column, mode| Selection::new(at(7, column), mode, grid).span();

    // A path with a line number in it is one thing the user meant to
    // grab, not five tokens separated by punctuation.
    let start = "see ".len() as u16;
    let span = clicked(start + 6, SelectionMode::Word);
    assert_eq!(span, (at(7, start), at(7, start + token.len() as u16 - 1)));
    assert_eq!(selection_text(grid, span), token);

    let blanks = start + token.len() as u16;
    assert_eq!(
        clicked(blanks + 1, SelectionMode::Word),
        (at(7, blanks), at(7, blanks + 2))
    );

    // A triple click takes the row whole, however far into it it landed.
    assert_eq!(clicked(5, SelectionMode::Line), (at(7, 0), at(7, 39)));
}

/// A path the grid broke is one word, and the line it stands in one line.
#[test]
fn a_word_or_line_the_width_broke_is_selected_whole() {
    let wrapped = |text: &str| {
        Arc::new(RowSnapshot {
            wrapped: true,
            ..(*row(text)).clone()
        })
    };
    let rows = vec![
        row("before"),
        wrapped("at src/te"),
        wrapped("rminal/wi"),
        row("dget.rs ok"),
        row("after"),
    ];
    let grid = selection_grid(&rows, 9);
    for (line, column) in [(8, 5), (9, 0), (10, 6)] {
        let word = Selection::new(at(line, column), SelectionMode::Word, grid).span();
        assert_eq!(word, (at(8, 3), at(10, 6)));
        assert_eq!(selection_text(grid, word), "src/terminal/widget.rs");
        let whole = Selection::new(at(line, column), SelectionMode::Line, grid).span();
        assert_eq!(whole, (at(8, 0), at(10, 8)));
    }
    // A line that ends with its row stays apart from the next.
    let word = Selection::new(at(7, 5), SelectionMode::Word, grid).span();
    assert_eq!(selection_text(grid, word), "before");
}

#[test]
fn shift_click_moves_the_end_of_a_selection() {
    let rows = vec![row("first row"), row("second row"), row("third row")];
    let grid = selection_grid(&rows, 12);
    let press = |state: &mut WidgetState, cell: SelectionCell| {
        let position = Point::new(
            f32::from(cell.column) * 10.0,
            (cell.row - grid.offset) as f32 * 20.0,
        );
        state.begin_selection(grid, cell, position, false);
    };
    let extend = |state: &mut WidgetState, cell: SelectionCell| {
        let position = Point::new(
            f32::from(cell.column) * 10.0,
            (cell.row - grid.offset) as f32 * 20.0,
        );
        state.extend_to_click(grid, cell, position)
    };
    let span = |state: &WidgetState| state.selection.unwrap().span();

    let mut state = WidgetState::default();
    assert!(!extend(&mut state, at(8, 3)), "there is nothing to extend");

    // From a click, which selected nothing itself.
    press(&mut state, at(7, 2));
    state.selection = None;
    state.selecting = false;
    assert!(extend(&mut state, at(9, 4)));
    assert!(state.selecting, "a drag goes on from there");
    assert_eq!(span(&state), (at(7, 2), at(9, 4)));
    // The other end stays, on either side of it.
    assert!(extend(&mut state, at(8, 1)));
    assert_eq!(span(&state), (at(7, 2), at(8, 1)));
    // The second click of a double click selects its word.
    assert!(!extend(&mut state, at(8, 1)));

    state.clear_selection();
    assert!(!extend(&mut state, at(9, 1)));
}

#[test]
fn a_selection_dragged_past_an_edge_scrolls_faster_the_farther_it_is() {
    let geometry = TerminalGeometry::new(
        Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0)),
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        DEFAULT_PADDING,
    );
    let height = geometry.grid_bounds.height;
    let at = |y| edge_scroll(Point::new(10.0, y), geometry);
    assert_eq!((at(0.0), at(height - 1.0)), (0, 0));
    assert_eq!((at(-1.0), at(height)), (-1, 1));
    assert_eq!(at(-2.5 * geometry.cell_height), -3);
    assert_eq!(at(height + 1000.0 * geometry.cell_height), 10);
}

/// One command the widget handed its terminal, in the order it did.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Sent {
    Scroll(ViewportScroll),
    Report(MouseButton),
    Key(TerminalKey),
}

/// Replays what `update` does with wheel, drag and frame events so that a
/// test can count the commands a gesture actually produces. `Widget::update`
/// itself needs a live renderer, which no unit test can build.
struct ScrollPump {
    state: WidgetState,
    scroll: ScrollSnapshot,
    scroll_size: isize,
    scroll_speed: f32,
    sent: Vec<Sent>,
}

impl ScrollPump {
    fn new(scroll: ScrollSnapshot) -> Self {
        Self {
            state: WidgetState::default(),
            scroll,
            scroll_size: DEFAULT_ROWS_PER_WHEEL_NOTCH,
            scroll_speed: 1.0,
            sent: Vec::new(),
        }
    }

    fn with_size(mut self, scroll_size: isize) -> Self {
        self.scroll_size = scroll_size.max(1);
        self
    }

    fn with_speed(mut self, scroll_speed: f32) -> Self {
        self.scroll_speed = scroll_speed;
        self
    }

    fn shifted(mut self) -> Self {
        self.state.modifiers.shift = true;
        self
    }

    /// One wheel event of `notches` detents.
    fn wheel(&mut self, notches: f32) {
        self.feed(WheelTravel::Notches(notches));
    }

    /// One trackpad event, already divided down to `rows` of the grid.
    fn trackpad(&mut self, rows: f32) {
        self.feed(WheelTravel::Rows(rows));
    }
    fn feed(&mut self, travel: WheelTravel) {
        match self
            .state
            .wheel_effect(travel, self.scroll, self.scroll_size, self.scroll_speed)
        {
            WheelEffect::Idle => {}
            WheelEffect::Viewport(delta) => self.owe(ViewportScroll::Lines(delta)),
            WheelEffect::Report { button, notches } => {
                self.sent.extend((0..notches).map(|_| Sent::Report(button)))
            }
            WheelEffect::Keys { key, presses } => {
                self.sent.extend((0..presses).map(|_| Sent::Key(key)));
            }
        }
    }

    fn drag_to(&mut self, row: u64) {
        self.owe(ViewportScroll::Row(row));
    }

    fn owe(&mut self, next: ViewportScroll) {
        if let Some(superseded) = self.state.owe_scroll(next) {
            self.sent.push(Sent::Scroll(superseded));
        }
    }

    fn frame(&mut self) {
        if let Some(owed) = self.state.take_owed_scroll() {
            self.sent.push(Sent::Scroll(owed));
        }
    }
}

const SCROLLBACK: ScrollSnapshot = ScrollSnapshot {
    total: 1000,
    offset: 500,
    len: 24,
    alternate_screen: false,
    mouse_tracking: false,
    bracketed_paste: false,
    pruned: 0,
};

#[test]
fn a_frame_of_wheel_events_is_one_viewport_command_but_still_one_report_per_notch() {
    // Eight notches inside one frame move the viewport eight notches'
    // worth of rows in one command; the seven positions in between are
    // never presented, so applying them would buy nothing and cost eight
    // of everything.
    let mut pump = ScrollPump::new(SCROLLBACK);
    for _ in 0..8 {
        pump.wheel(1.0);
    }
    assert!(
        pump.sent.is_empty(),
        "a viewport move may not be sent before its frame"
    );
    pump.frame();
    // A frame with nothing owed must stay silent, or an idle terminal
    // would scroll itself.
    pump.frame();
    assert_eq!(
        pump.sent,
        vec![Sent::Scroll(ViewportScroll::Lines(
            -8 * DEFAULT_ROWS_PER_WHEEL_NOTCH
        ))]
    );

    // One detent moves two rows by default, so scrollback and an
    // alternate-screen application both move at the same pace. A mouse
    // report stays at one because the application counts detents itself
    // and the protocol means exactly one report per detent.
    let mut scrollback = ScrollPump::new(SCROLLBACK);
    scrollback.wheel(1.0);
    scrollback.frame();
    assert_eq!(
        scrollback.sent,
        vec![Sent::Scroll(ViewportScroll::Lines(
            -DEFAULT_ROWS_PER_WHEEL_NOTCH
        ))]
    );
    let mut fast = ScrollPump::new(SCROLLBACK).with_size(4);
    fast.wheel(1.0);
    fast.frame();
    assert_eq!(fast.sent, vec![Sent::Scroll(ViewportScroll::Lines(-4))]);
    let mut accelerated = ScrollPump::new(SCROLLBACK).with_size(1).with_speed(2.0);
    accelerated.wheel(1.0);
    accelerated.frame();
    assert_eq!(
        accelerated.sent,
        vec![Sent::Scroll(ViewportScroll::Lines(-2))]
    );

    let mut full_screen = ScrollPump::new(ScrollSnapshot {
        alternate_screen: true,
        ..SCROLLBACK
    });
    full_screen.wheel(1.0);
    full_screen.frame();
    assert_eq!(
        full_screen.sent,
        vec![Sent::Key(TerminalKey::ArrowUp); DEFAULT_ROWS_PER_WHEEL_NOTCH as usize]
    );

    let mut tracked = ScrollPump::new(ScrollSnapshot {
        mouse_tracking: true,
        bracketed_paste: false,
        ..SCROLLBACK
    });
    tracked.wheel(1.0);
    tracked.frame();
    assert_eq!(tracked.sent, vec![Sent::Report(MouseButton::WheelUp)]);

    // Reports are counted in detents and sent one by one: three downward
    // detents are three downward reports, in gesture order, none of it
    // deferred to a frame.
    let mut reporting = ScrollPump::new(ScrollSnapshot {
        mouse_tracking: true,
        bracketed_paste: false,
        ..SCROLLBACK
    });
    for _ in 0..3 {
        reporting.wheel(-1.0);
    }
    reporting.frame();
    assert_eq!(
        reporting.sent,
        vec![Sent::Report(MouseButton::WheelDown); 3]
    );

    // Shift claims the gesture for the viewport even where the child is
    // reading the wheel, and then it coalesces like any other.
    let mut shifted = ScrollPump::new(ScrollSnapshot {
        mouse_tracking: true,
        bracketed_paste: false,
        ..SCROLLBACK
    })
    .shifted();
    for _ in 0..4 {
        shifted.wheel(1.0);
    }
    shifted.frame();
    assert_eq!(
        shifted.sent,
        vec![Sent::Scroll(ViewportScroll::Lines(
            -4 * DEFAULT_ROWS_PER_WHEEL_NOTCH
        ))]
    );
}

#[test]
fn scroll_speed_scales_rows_before_rounding_and_never_changes_mouse_reports() {
    let mut fractional = ScrollPump::new(SCROLLBACK).with_size(4).with_speed(0.25);
    fractional.wheel(1.0);
    fractional.frame();
    assert_eq!(
        fractional.sent,
        vec![Sent::Scroll(ViewportScroll::Lines(-1))]
    );
    for speed in [0.25, 4.0] {
        let mut reporting = ScrollPump::new(ScrollSnapshot {
            mouse_tracking: true,
            bracketed_paste: false,
            ..SCROLLBACK
        })
        .with_speed(speed);
        reporting.trackpad(1.0);
        reporting.wheel(1.0);
        reporting.frame();
        assert_eq!(reporting.sent, vec![Sent::Report(MouseButton::WheelUp); 2]);
    }
}

#[test]
fn a_trackpad_keeps_its_fraction_and_an_absolute_target_orders_against_deltas() {
    // Sub-row trackpad deltas accumulate instead of rounding away, so a
    // high-resolution trackpad keeps moving, and only ever by whole rows.
    // The notch size is not applied here: a finger reports the distance it
    // actually travelled and the content has to stay under it.
    let mut pump = ScrollPump::new(SCROLLBACK);
    for _ in 0..5 {
        pump.trackpad(0.5);
    }
    pump.frame();
    assert_eq!(pump.sent, vec![Sent::Scroll(ViewportScroll::Lines(-2))]);
    // The half row left over is carried across the frame boundary rather
    // than discarded, so one more tick of the same size completes a row.
    pump.trackpad(0.5);
    pump.frame();
    assert_eq!(pump.sent[1], Sent::Scroll(ViewportScroll::Lines(-1)));

    // A scrollbar drag names an absolute row, which discards the deltas it
    // supersedes.
    let mut drag = ScrollPump::new(SCROLLBACK);
    drag.wheel(3.0);
    drag.drag_to(120);
    drag.frame();
    assert_eq!(drag.sent, vec![Sent::Scroll(ViewportScroll::Row(120))]);

    // A delta after an absolute row cannot be folded into it, because only
    // the terminal knows which row that one clamped to, so the two are
    // sent in gesture order.
    let mut mixed = ScrollPump::new(SCROLLBACK);
    mixed.drag_to(120);
    mixed.wheel(3.0);
    mixed.frame();
    assert_eq!(
        mixed.sent,
        vec![
            Sent::Scroll(ViewportScroll::Row(120)),
            Sent::Scroll(ViewportScroll::Lines(-3 * DEFAULT_ROWS_PER_WHEEL_NOTCH)),
        ]
    );
}

#[test]
fn top_inset_clears_first_row_and_scrollbar_while_preserving_columns() {
    let bounds = Rectangle {
        x: 0.0,
        y: 0.0,
        width: 800.0,
        height: 400.0,
    };
    let inset = 48.0;
    let plain = TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.0, "", LINE_HEIGHT_RATIO, 8.0);
    let cleared = TerminalGeometry::with_top_inset(
        bounds,
        DEFAULT_FONT_SIZE,
        1.0,
        "",
        LINE_HEIGHT_RATIO,
        8.0,
        inset,
    );
    assert_eq!(cleared.columns, plain.columns);
    assert!(cleared.rows < plain.rows);
    assert!(
        cleared.content_bounds.y >= bounds.y + inset,
        "first row must start below top inset: {:?}",
        cleared.content_bounds
    );
    assert!(
        cleared.grid_bounds.y >= bounds.y + inset,
        "grid must start below top inset: {:?}",
        cleared.grid_bounds
    );

    let scroll = ScrollSnapshot {
        offset: 0,
        total: 200,
        len: 20,
        alternate_screen: false,
        ..ScrollSnapshot::default()
    };
    let bar_bounds = Rectangle {
        y: bounds.y + inset,
        height: bounds.height - inset,
        ..bounds
    };
    let bar = TerminalScrollbar::new(bar_bounds, scroll).unwrap();
    assert!(bar.track.y >= bounds.y + inset);
}

/// Editors mark errors with a wavy underline and hints with a dotted one: each
/// shape is drawn as itself, and carries on from one cell into the next.
#[test]
fn each_underline_shape_is_drawn_as_itself() {
    for (width, scale) in [
        (8, 1.0),
        (10, 1.25),
        (17, 2.0),
        (24, 1.0),
        (5, 1.0),
        (3, 1.0),
        (1, 1.0),
    ] {
        let marks = |shape| underline_marks(shape, width, scale);
        for shape in [Underline::None, Underline::Single, Underline::Double] {
            assert!(marks(shape).is_empty(), "{shape:?} is an unbroken line");
        }
        for shape in [Underline::Curly, Underline::Dotted, Underline::Dashed] {
            for mark in marks(shape) {
                assert!(mark.x + mark.width <= width, "{shape:?}: {mark:?}");
                assert!(mark.height <= mark.up, "{shape:?}: {mark:?}");
            }
        }
        // Dots stay apart, within a cell and between two.
        let dots = marks(Underline::Dotted);
        let next_cell = dots[0].x + width;
        for (index, dot) in dots.iter().enumerate() {
            let next = dots.get(index + 1).map_or(next_cell, |next| next.x);
            assert!(width < 2 || dot.x + dot.width < next, "{width}: {dots:?}");
        }
        // A wave has no gap, within a cell or between two.
        let wave = marks(Underline::Curly);
        let mut end = 0;
        for mark in &wave {
            assert_eq!(mark.x, end);
            end += mark.width;
        }
        assert_eq!(end, width);
        let heights = wave.iter().map(|mark| mark.up).collect::<Vec<_>>();
        assert!(
            heights
                .iter()
                .zip(heights.iter().cycle().skip(1))
                .all(|(here, next)| here.abs_diff(*next) <= 1),
            "{heights:?}"
        );
    }
    let covered = |shape| {
        underline_marks(shape, 8, 1.0)
            .iter()
            .map(|mark| mark.width)
            .sum::<u32>()
    };
    assert_eq!(covered(Underline::Curly), 8);
    assert!(covered(Underline::Dotted) < 8);
    assert!(covered(Underline::Dashed) < 8);
    assert_ne!(
        underline_marks(Underline::Dotted, 8, 1.0),
        underline_marks(Underline::Dashed, 8, 1.0)
    );
}

#[test]
fn tui_alternate_screen_scrolling_reuses_moved_rows_without_reshaping() {
    let geometry = shape_cache_geometry("");
    let make_line = |index: usize| {
        row(&format!(
            "  src/module_{index:03}.rs:{index:04} | compiling target with realistic terminal output"
        ))
    };
    let mut cache = ShapeCache::default();
    let mut rows: Vec<Arc<RowSnapshot>> = (0..50).map(make_line).collect();
    // Alternate screen / scroll-region / scrollback-at-cap: scroll offset stays 0.
    cache.scroll_to(0);
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 120);
    assert_eq!(cache.shaped_rows_last_refresh, 50);

    let reused_started = std::time::Instant::now();
    for frame in 0..40 {
        let before = shaped_buffers(&cache);
        // Simulate 1-line TUI scroll with fixed top header (row 0) and bottom
        // status bar (row 49): rows 2..49 shift to 1..48, row 48 gets new text.
        let mut next = Vec::with_capacity(50);
        next.push(Arc::new((*rows[0]).clone()));
        for existing in &rows[2..49] {
            next.push(Arc::new((**existing).clone()));
        }
        next.push(make_line(50 + frame));
        next.push(Arc::new((*rows[49]).clone()));
        rows = next;

        cache.scroll_to(0);
        cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 120);
        assert_eq!(
            cache.shaped_rows_last_refresh, 1,
            "only the single newly exposed line should reshape on TUI scroll"
        );
        let after = shaped_buffers(&cache);
        assert!(Arc::ptr_eq(&before[0], &after[0]), "header reused");
        assert!(Arc::ptr_eq(&before[49], &after[49]), "footer reused");
        for slot in 1..48 {
            assert!(
                Arc::ptr_eq(&before[slot + 1], &after[slot]),
                "shifted row {slot} must keep its shaped buffer"
            );
        }
        assert!(!Arc::ptr_eq(&before[1], &after[48]));
    }
    let reused_elapsed = reused_started.elapsed();

    // Baseline: shaping all 50 rows fresh for 40 frames (previous behavior when offset == 0).
    let fresh_started = std::time::Instant::now();
    for _ in 0..40 {
        let mut cold = ShapeCache::default();
        cold.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 120);
        assert_eq!(cold.shaped_rows_last_refresh, 50);
    }
    let fresh_elapsed = fresh_started.elapsed();
    eprintln!(
        "TUI 50-row scroll x40 frames: moved-row reuse={reused_elapsed:?} vs full reshape={fresh_elapsed:?}"
    );
}

#[test]
fn background_and_decoration_changes_reuse_shaped_buffers_while_glyph_changes_reshape() {
    let geometry = shape_cache_geometry("");
    let mut cache = ShapeCache::default();
    let base = row("highlighted line");
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &[Arc::clone(&base)], 80);
    assert_eq!(cache.shaped_rows_last_refresh, 1);
    let baseline = shaped_buffers(&cache);

    // Background, underline, strikethrough, overline, blink, wrapped, and
    // hyperlinks are painted outside cosmic-text buffers and must not reshape.
    let mut decorated = (*base).clone();
    decorated.wrapped = true;
    decorated.hyperlinks.push(cagents::terminal::HyperlinkSpan {
        start: 0,
        end: 5,
        uri: "https://example.test".into(),
    });
    for cell in &mut decorated.cells {
        cell.background = Rgb {
            red: 40,
            green: 50,
            blue: 60,
        };
        cell.style.underline = Underline::Curly;
        cell.style.strikethrough = true;
        cell.style.overline = true;
        cell.style.blink = true;
    }
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &[Arc::new(decorated)], 80);
    assert_eq!(cache.shaped_rows_last_refresh, 0);
    assert!(Arc::ptr_eq(&baseline[0], &shaped_buffers(&cache)[0]));

    // Foreground, bold, italic, faint, and invisible all change glyph output.
    for mutate in [
        Box::new(|row: &mut RowSnapshot| {
            row.cells[0].foreground = Rgb {
                red: 255,
                green: 0,
                blue: 0,
            };
        }) as Box<dyn Fn(&mut RowSnapshot)>,
        Box::new(|row: &mut RowSnapshot| row.cells[0].style.bold = true),
        Box::new(|row: &mut RowSnapshot| row.cells[0].style.italic = true),
        Box::new(|row: &mut RowSnapshot| row.cells[0].style.faint = true),
        Box::new(|row: &mut RowSnapshot| row.cells[0].style.invisible = true),
    ] {
        cache.refresh(&geometry, DEFAULT_FONT_SIZE, &[Arc::clone(&base)], 80);
        let before = shaped_buffers(&cache);
        let mut changed = (*base).clone();
        mutate(&mut changed);
        cache.refresh(&geometry, DEFAULT_FONT_SIZE, &[Arc::new(changed)], 80);
        assert_eq!(cache.shaped_rows_last_refresh, 1);
        assert!(!Arc::ptr_eq(&before[0], &shaped_buffers(&cache)[0]));
    }
}

#[test]
fn duplicate_and_shrunk_rows_reuse_moved_buffers_without_losing_distinct_slots() {
    let geometry = shape_cache_geometry("");
    let mut cache = ShapeCache::default();
    let rows = vec![
        row("--------"),
        row("alpha"),
        row("--------"),
        row("beta"),
        row("gamma"),
    ];
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &rows, 80);
    assert_eq!(cache.shaped_rows_last_refresh, 5);
    let before = shaped_buffers(&cache);

    // Shrink from 5 rows to 3 while shifting the surviving lines up.
    let shrunk = vec![row("--------"), row("beta"), row("gamma")];
    cache.refresh(&geometry, DEFAULT_FONT_SIZE, &shrunk, 80);
    assert_eq!(cache.shaped_rows_last_refresh, 0);
    let after = shaped_buffers(&cache);
    assert!(Arc::ptr_eq(&before[0], &after[0]));
    assert!(Arc::ptr_eq(&before[3], &after[1]));
    assert!(Arc::ptr_eq(&before[4], &after[2]));
}
