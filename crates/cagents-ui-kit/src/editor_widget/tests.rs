use super::*;

/// Changing the system accent keeps the theme's name, and a Markdown
/// buffer's bullets and links are drawn in that accent, so the buffer must
/// be highlighted again when the accent changes (#3583).
#[test]
fn an_accent_change_under_the_same_theme_name_highlights_again() {
    use crate::editor_highlight::{self, Highlight, Settings};
    use cosmic::cosmic_theme::palette::Srgba;
    use cosmic::iced::theme::Base as _;
    use std::sync::Arc;

    let system = |accent: Srgba| {
        let mut theme = cosmic::Theme::dark().cosmic().clone();
        theme.accent.base = accent;
        theme.accent_text = Some(accent);
        cosmic::Theme::system(Arc::new(theme))
    };
    let blue = system(Srgba::new(0.2, 0.4, 0.9, 1.0));
    let orange = system(Srgba::new(0.9, 0.5, 0.1, 1.0));
    assert_eq!(blue.name(), orange.name(), "the accent keeps the name");

    let mut highlighter = editor_highlight::Highlighter::new(&Settings {
        code: crate::editor_highlight::Code {
            theme: crate::settings::SyntaxTheme::Ocean,
            dark: true,
            token: "md".to_owned(),
        },
        markdown: true,
        font: cosmic::iced::Font::MONOSPACE,
    });
    let bullet: Vec<(std::ops::Range<usize>, Highlight)> = highlighter
        .highlight_line("- [link](https://example.com)")
        .collect();
    let inks = |theme: &cosmic::Theme| {
        bullet
            .iter()
            .map(|(_, highlight)| editor_highlight::format(highlight, theme).color)
            .collect::<Vec<_>>()
    };
    assert_ne!(
        inks(&blue),
        inks(&orange),
        "the Markdown inks follow the accent"
    );

    let last = RefCell::<Option<cosmic::Theme>>::default();
    assert!(theme_changed(&last, &blue), "the first draw highlights");
    assert!(
        !theme_changed(&last, &blue.clone()),
        "an unchanged theme keeps the highlights"
    );
    assert!(
        theme_changed(&last, &orange),
        "a new accent highlights again"
    );
    assert!(!theme_changed(&last, &orange));
    assert!(
        theme_changed(&last, &cosmic::Theme::light()),
        "so does a new theme"
    );
}

fn native_state(editor: &NativeEditor) -> Vec<(String, String)> {
    editor
        .buffer()
        .lines
        .iter()
        .map(|line| (line.text().to_owned(), format!("{:?}", line.ending())))
        .collect()
}

/// The vendored editor splices a multiline insertion in once and drains a
/// multiline deletion once (#3001). Both must keep every line, its ending,
/// their order and the caret, and record a change that undoes exactly.
#[test]
fn native_multiline_insert_and_delete_keep_lines_order_and_history() {
    use cosmic::iced::advanced::graphics::text::cosmic_text::{
        self, Attrs, Buffer, Cursor, Edit as _, LineEnding, Metrics, Shaping,
    };
    fn lines(editor: &cosmic_text::Editor<'static>) -> Vec<(String, LineEnding)> {
        editor.with_buffer(|buffer| {
            buffer
                .lines
                .iter()
                .map(|line| (line.text().to_owned(), line.ending()))
                .collect()
        })
    }
    let source = "head tail\nnext\r\nlast";
    let mut buffer = Buffer::new_empty(Metrics::new(14.0, 20.0));
    buffer.set_text(source, &Attrs::new(), Shaping::Advanced, None);
    let mut editor = cosmic_text::Editor::new(buffer);
    let original = lines(&editor);
    let numbered: String = (0..1000).map(|i| format!("{i:04}\n")).collect();
    let data = format!("A\r\nB\n\rC\r{numbered}D");
    editor.start_change();
    let end = editor.insert_at(Cursor::new(0, 4), &data, None);
    let mut insertion = editor.finish_change().unwrap();

    let mut expected: Vec<(String, LineEnding)> = vec![
        ("headA".into(), LineEnding::CrLf),
        ("B".into(), LineEnding::LfCr),
        ("C".into(), LineEnding::Cr),
    ];
    expected.extend((0..1000).map(|i| (format!("{i:04}"), LineEnding::Lf)));
    expected.extend([
        ("D tail".into(), LineEnding::Lf),
        ("next".into(), LineEnding::CrLf),
        ("last".into(), LineEnding::None),
    ]);
    assert_eq!(lines(&editor), expected);
    assert_eq!((end.line, end.index), (1003, 1));
    assert_eq!(insertion.items[0].text, data);

    // Delete from inside the first inserted line to inside the last one.
    editor.start_change();
    editor.delete_range(Cursor::new(0, 2), Cursor::new(1003, 3));
    let mut deletion = editor.finish_change().unwrap();
    assert_eq!(
        lines(&editor),
        [
            ("heail".to_owned(), LineEnding::Lf),
            ("next".into(), LineEnding::CrLf),
            ("last".into(), LineEnding::None),
        ]
    );
    assert_eq!(
        deletion.items[0].text,
        format!("adA\r\nB\n\rC\r{numbered}D t")
    );

    deletion.reverse();
    assert!(editor.apply_change(&deletion));
    assert_eq!(lines(&editor), expected);
    insertion.reverse();
    assert!(editor.apply_change(&insertion));
    assert_eq!(lines(&editor), original);
}

#[test]
fn large_edits_preserve_native_line_endings_and_caret() {
    let source = "α token\r\nβ token\n\rγ token\rδ token\n".repeat(100) + "EOF";
    let replacement = "é inserted\r\n漢\n\r".repeat(100);
    for (first, last) in [(0, 400), (20, 300), (250, 400), (400, 400), (100, 100)] {
        for reverse in [false, true] {
            for edit in [
                Edit::Paste(Arc::new(replacement.clone())),
                Edit::Paste(Arc::new(String::new())),
                Edit::Delete,
                Edit::Backspace,
            ] {
                if first == last && !matches!(edit, Edit::Paste(_)) {
                    continue;
                }
                let mut content: Content = Content::with_text(&source);
                let mut native = NativeEditor::with_text(&source);
                let start = Position {
                    line: first,
                    column: if first == 400 { 3 } else { 2 },
                };
                let end = Position {
                    line: last,
                    column: 3,
                };
                let cursor = Cursor {
                    position: if reverse { start } else { end },
                    selection: (start != end).then_some(if reverse { end } else { start }),
                };
                content.set_cursor(cursor);
                native.move_to(cursor);
                native.perform(Action::Edit(edit.clone()));
                content.perform(Action::Edit(edit.clone()));
                assert_eq!(
                    native_state(&content.0.borrow().editor),
                    native_state(&native),
                    "{first}..{last}, reverse={reverse}, {edit:?}"
                );
                assert_eq!(content.cursor(), native.cursor());
                assert_eq!(content.text_snapshot().text().as_ref(), content.text());
            }
        }
    }
}

#[test]
fn large_pastes_normalize_word_and_line_selection_over_mixed_endings() {
    let source = "α token\r\nβ token\n\rγ token\rδ token\n".repeat(100);
    for selection in [Action::SelectWord, Action::SelectLine] {
        let mut content: Content = Content::with_text(&source);
        let mut native = NativeEditor::with_text(&source);
        let anchor = Cursor {
            position: Position {
                line: 10,
                column: 3,
            },
            selection: None,
        };
        content.move_to(anchor);
        native.move_to(anchor);
        content.perform(selection.clone());
        native.perform(selection);
        let caret = Cursor {
            position: Position {
                line: 300,
                column: 3,
            },
            selection: None,
        };
        content.move_to(caret);
        native.move_to(caret);
        let edit = Edit::Paste(Arc::new("new\r\n".repeat(200)));
        native.perform(Action::Edit(edit.clone()));
        content.perform_edit(edit);
        assert_eq!(
            native_state(&content.0.borrow().editor),
            native_state(&native)
        );
        assert_eq!(content.cursor(), native.cursor());
    }
}

#[test]
fn large_recorded_fragment_replay_keeps_separate_lf_cr_boundaries() {
    let mut content: Content = Content::with_text(&"suffix\n".repeat(400));
    let mut native = NativeEditor::with_text(&"suffix\n".repeat(400));
    let fragments = ["x\n", "\r", "y\r\n"].repeat(100);
    let text = fragments.concat();
    let mut length = 0;
    let breaks: Vec<_> = fragments
        .iter()
        .map(|fragment| {
            length += fragment.len();
            length
        })
        .collect();
    content.replace_range_with_breaks(
        Position {
            line: 100,
            column: 2,
        },
        Position {
            line: 110,
            column: 3,
        },
        &text,
        &breaks,
    );
    native.move_to(Cursor {
        position: Position {
            line: 110,
            column: 3,
        },
        selection: Some(Position {
            line: 100,
            column: 2,
        }),
    });
    for fragment in fragments {
        native.perform(Action::Edit(Edit::Paste(Arc::new(fragment.to_owned()))));
    }
    assert_eq!(
        native_state(&content.0.borrow().editor),
        native_state(&native)
    );
    assert_eq!(content.cursor(), native.cursor());
}

fn replay_separate_line_endings(content: &mut Content, start: usize, end: usize) {
    // The saved text pairs these bytes as LFCR, but the native lines
    // originally ended separately.
    let fragments = ["new words\n", "\r"].repeat(100);
    let text = fragments.concat();
    let mut offset = 0;
    let breaks: Vec<_> = fragments
        .iter()
        .map(|fragment| {
            offset += fragment.len();
            offset
        })
        .collect();
    content.replace_range_with_breaks(
        Position {
            line: start,
            column: 0,
        },
        Position {
            line: end,
            column: 0,
        },
        &text,
        &breaks,
    );
}

#[test]
fn rebuilt_buffer_retains_first_viewport_through_queued_edits() {
    let source = "row\n".repeat(600);
    let mut content: Content = Content::with_text(&source);
    layout_content(&mut content, 500.0, 240.0);
    seek_content(
        &mut content,
        ScrollTarget::Position(ScrollPosition {
            line: 90,
            vertical: 0.0,
            horizontal: 0.0,
        }),
        500.0,
        240.0,
    );
    let before = content.scroll_position();
    content.0.get_mut().layout = None; // exercise edits queued before a first configured layout
    for end in [400, 300] {
        replay_separate_line_endings(&mut content, 100, end);
        assert_eq!(content.0.borrow().pending_edit_scroll, Some(before));
    }
    content.move_to(Cursor {
        position: Position {
            line: 100,
            column: 0,
        },
        selection: None,
    });
    layout_content(&mut content, 500.0, 240.0);
    assert_eq!(content.scroll_position(), before);
    assert!(content.0.borrow().pending_edit_scroll.is_none());
    let shaped = content
        .0
        .borrow()
        .editor
        .buffer()
        .lines
        .iter()
        .filter(|line| line.shape_opt().is_some())
        .count();
    assert!(
        shaped < 40,
        "viewport seeding must not shape the intervening document: {shaped}"
    );
}

#[test]
fn large_paste_keeps_scroll_before_and_after_layout() {
    let source = "row\n".repeat(600);
    for queued in [false, true] {
        let mut content: Content = Content::with_text(&source);
        let mut reference: Content = Content::with_text(&source);
        for document in [&mut content, &mut reference] {
            layout_content(document, 500.0, 240.0);
            seek_content(
                document,
                ScrollTarget::Position(ScrollPosition {
                    line: 90,
                    vertical: 0.0,
                    horizontal: 0.0,
                }),
                500.0,
                240.0,
            );
            document.set_cursor(Cursor {
                position: Position {
                    line: 400,
                    column: 0,
                },
                selection: Some(Position {
                    line: 100,
                    column: 0,
                }),
            });
        }
        let paste = Action::Edit(Edit::Paste(Arc::new("new\n".repeat(200))));
        content.perform(paste.clone());
        reference.0.get_mut().editor.perform(paste);
        if !queued {
            layout_content(&mut content, 500.0, 240.0);
            layout_content(&mut reference, 500.0, 240.0);
        }
        content.perform(Action::Scroll { lines: -50 });
        reference
            .0
            .get_mut()
            .editor
            .perform(Action::Scroll { lines: -50 });
        layout_content(&mut content, 500.0, 240.0);
        layout_content(&mut reference, 500.0, 240.0);
        assert_eq!(
            content.scroll_position(),
            reference.scroll_position(),
            "queued={queued}"
        );
        assert_eq!(content.cursor(), reference.cursor());
        if !queued {
            assert!(content.scroll_position().line + 12 < content.cursor().position.line);
        }
    }
}

#[test]
fn rebuilt_buffer_explicit_restore_wins_over_queued_scroll() {
    let mut content: Content = Content::with_text(&"row\n".repeat(600));
    layout_content(&mut content, 500.0, 240.0);
    content.0.get_mut().layout = None;
    replay_separate_line_endings(&mut content, 100, 400);
    content.perform(Action::Scroll { lines: 50 });
    let restored = ScrollPosition {
        line: 20,
        vertical: 0.0,
        horizontal: 0.0,
    };
    content.restore_scroll_position(restored);
    assert_eq!(content.0.borrow().pending_edit_scroll_lines, 0);
    // Production applies an explicit restore after ordinary caret reveal.
    layout_content(&mut content, 500.0, 240.0);
    let target = content.0.get_mut().pending_scroll.take().unwrap();
    seek_content(&mut content, ScrollTarget::Position(target), 500.0, 240.0);
    assert_eq!(content.scroll_position(), restored);
}

/// Centres the caret of `text` at `position` in a 500 px wide view
/// `height` px tall with 20 px rows, and returns the view's first line and
/// where the caret's row starts in it.
fn centered(text: &str, position: Position, height: f32) -> (usize, f32) {
    let mut content: Content = Content::with_text(text);
    layout_content(&mut content, 500.0, height);
    content.set_cursor(Cursor {
        position,
        selection: None,
    });
    content.center_caret();
    assert!(content.0.borrow().center_caret);
    let mut highlighter = highlighter::PlainText::new(&());
    let editor = &mut content.0.get_mut().editor;
    center_caret(editor, height, Wrapping::Word, |editor| {
        editor.update(
            Size::new(500.0, height),
            cosmic::iced::Font::MONOSPACE,
            Pixels(16.0),
            LineHeight::Absolute(Pixels(20.0)),
            Wrapping::Word,
            &mut highlighter,
        );
    });
    let top = caret_top(editor, height).expect("the caret's rows are shaped");
    assert!(
        (0.0..=height - 20.0).contains(&top),
        "the caret at {position:?} is off screen, {top} px down a {height} px view",
    );
    assert_eq!(content.cursor().position, position);
    (content.scroll_position().line, top)
}

/// Go to line shows the line in the middle of the view, and clamps at
/// the document's ends, where the caret still shows.
#[test]
fn centering_puts_the_caret_line_mid_viewport() {
    let rows = "row\n".repeat(600);
    let at = |line| Position { line, column: 0 };
    // 240 px at 20 px a row is twelve rows: six of them above the caret.
    assert_eq!(centered(&rows, at(300), 240.0), (294, 120.0));
    assert_eq!(centered(&rows, at(2), 240.0).0, 0);
    // Near the end the view stops at the last line, with the caret on
    // screen below the middle.
    // Lines 589 to 600 fill the last view, so 595 is the last to centre.
    assert_eq!(centered(&rows, at(595), 240.0), (589, 120.0));
    for line in [597, 600] {
        let (_, top) = centered(&rows, at(line), 240.0);
        assert!(top > 120.0, "line {line} at {top}");
    }
    // A view too short to have a middle still shows the caret.
    centered(&rows, at(300), 30.0);
    centered(&rows, at(600), 30.0);
}

/// On a line wrapped over many rows, the caret's own row is centred,
/// not the line's first row.
#[test]
fn centering_finds_the_caret_row_of_a_wrapped_line() {
    let long = "word ".repeat(2_000);
    let text = format!("{}{long}\n{}", "row\n".repeat(50), "row\n".repeat(50));
    let end = Position {
        line: 50,
        column: long.len(),
    };
    let (line, top) = centered(&text, end, 240.0);
    assert_eq!(line, 50);
    assert_eq!(top, 120.0);
    centered(&text, end, 30.0);
}

/// A caret move or scroll restore after the request wins over it.
#[test]
fn a_later_move_or_restore_cancels_centering() {
    let mut content: Content = Content::with_text(&"row\n".repeat(50));
    content.center_caret();
    content.move_to(Cursor {
        position: Position { line: 3, column: 0 },
        selection: None,
    });
    assert!(!content.0.borrow().center_caret);
    content.center_caret();
    content.restore_scroll_position(ScrollPosition::default());
    assert!(!content.0.borrow().center_caret);
}

#[test]
fn large_plain_edits_keep_the_existing_highlighter() {
    let source = format!("prefix{}suffix", "row\n".repeat(600));
    let mut content: Content = Content::with_text(&source);
    content
        .0
        .get_mut()
        .finish_layout(&mut highlighter::PlainText::new(&()));
    let start = Position {
        line: 400,
        column: 1,
    };
    let paste = "new words\r\n".repeat(200);
    content.set_cursor(Cursor {
        position: start,
        selection: None,
    });
    content.perform(Action::Edit(Edit::Paste(Arc::new(paste))));
    assert!(!content.0.borrow().reset_highlighter);

    let pasted_end = content.cursor().position;
    assert_eq!(pasted_end.line, 600);
    content.set_cursor(Cursor {
        position: pasted_end,
        selection: Some(start),
    });
    content.perform(Action::Edit(Edit::Delete));
    assert!(!content.0.borrow().reset_highlighter);
    assert_eq!(content.cursor().position, start);
    assert_eq!(content.text(), source);
    assert_eq!(content.text_snapshot().text().as_ref(), source);
}

#[test]
fn large_paste_keeps_pointer_and_page_actions() {
    for action in [
        Action::Click(Point::new(24.0, 40.0)),
        Action::Drag(Point::new(40.0, 80.0)),
        Action::Move(Motion::PageDown),
        Action::Move(Motion::PageUp),
    ] {
        let source = "α token row\n".repeat(600);
        let mut content: Content = Content::with_text(&source);
        let mut reference: Content = Content::with_text(&source);
        for document in [&mut content, &mut reference] {
            layout_content(document, 500.0, 240.0);
            seek_content(
                document,
                ScrollTarget::Position(ScrollPosition {
                    line: 90,
                    vertical: 0.0,
                    horizontal: 0.0,
                }),
                500.0,
                240.0,
            );
            document.set_cursor(Cursor {
                position: Position {
                    line: 400,
                    column: 0,
                },
                selection: Some(Position {
                    line: 100,
                    column: 0,
                }),
            });
        }
        let paste = Action::Edit(Edit::Paste(Arc::new("new row\n".repeat(200))));
        content.perform(paste.clone());
        reference.0.get_mut().editor.perform(paste);
        assert!(content.0.borrow().pending_edit_scroll.is_none());
        let previously_shaped: Vec<_> = content
            .0
            .borrow()
            .editor
            .buffer()
            .lines
            .iter()
            .map(|line| line.shape_opt().is_some())
            .collect();
        content.perform(action.clone());
        reference.0.get_mut().editor.perform(action.clone());
        assert_eq!(content.cursor(), reference.cursor(), "{action:?}");
        assert_eq!(content.selection(), reference.selection(), "{action:?}");
        let newly_shaped = content
            .0
            .borrow()
            .editor
            .buffer()
            .lines
            .iter()
            .zip(previously_shaped)
            .filter(|(line, was_shaped)| !was_shaped && line.shape_opt().is_some())
            .count();
        assert!(
            newly_shaped < 100,
            "queued {action:?} eagerly shaped {newly_shaped} additional rows"
        );
        layout_content(&mut content, 500.0, 240.0);
        layout_content(&mut reference, 500.0, 240.0);
        assert_eq!(
            content.scroll_position(),
            reference.scroll_position(),
            "{action:?}"
        );
    }
}

#[test]
fn rebuilt_editor_keeps_a_word_selection_made_before_layout() {
    let mut content: Content = Content::with_text(&"row words\n".repeat(600));
    layout_content(&mut content, 500.0, 240.0);
    replay_separate_line_endings(&mut content, 100, 400);
    content.move_to(Cursor {
        position: Position {
            line: 110,
            column: 6,
        },
        selection: None,
    });
    content.perform(Action::SelectWord);
    let selected = content.selection();
    layout_content(&mut content, 500.0, 240.0);
    assert_eq!(content.selection(), selected);
    assert_eq!(selected.as_deref(), Some("words"));
}

#[test]
fn first_layout_after_recorded_replay_keeps_word_and_line_selection_modes() {
    for selection in [Action::SelectWord, Action::SelectLine] {
        let mut content: Content = Content::with_text(&"row words\n".repeat(600));
        replay_separate_line_endings(&mut content, 100, 400);
        content.move_to(Cursor {
            position: Position {
                line: 110,
                column: 6,
            },
            selection: None,
        });
        content.perform(selection);
        let selected = content.selection();
        let cursor = content.cursor();
        layout_content(&mut content, 500.0, 240.0);
        assert_eq!(content.selection(), selected);
        assert_eq!(content.cursor(), cursor);
    }
}

#[test]
fn construction_preserves_exact_native_lines_endings_and_initial_cursor() {
    for source in [
        "",
        "plain",
        "one\ntwo\n",
        "one\r\ntwo\r\n",
        "one\rtwo\r",
        "one\n\rtwo\n\r",
        "\n\n\r\r\n\r\n",
        "Straße\rcafé\r\n東京\n\rtail",
        "α\r\nβ\nγ\rδ\n\r",
    ] {
        let original = NativeEditor::with_text(source);
        let content: Content = Content::with_text(source);
        let internal = content.0.borrow();
        let lines = |editor: &NativeEditor| {
            editor
                .buffer()
                .lines
                .iter()
                .map(|line| (line.text().to_owned(), line.ending()))
                .collect::<Vec<_>>()
        };
        assert_eq!(lines(&internal.editor), lines(&original), "{source:?}");
        assert_eq!(internal.editor.cursor(), original.cursor());
        drop(internal);
        assert_eq!(content.text(), source);
    }
}

struct ChangedLine(Option<usize>);
impl Highlighter for ChangedLine {
    type Settings = ();
    type Highlight = ();
    type Iterator<'a> = std::iter::Empty<(ops::Range<usize>, ())>;
    fn new(_: &()) -> Self {
        Self(None)
    }
    fn update(&mut self, _: &()) {}
    fn change_line(&mut self, line: usize) {
        self.0 = Some(line);
    }
    fn highlight_line(&mut self, _: &str) -> Self::Iterator<'_> {
        std::iter::empty()
    }
    fn current_line(&self) -> usize {
        self.0.unwrap_or(usize::MAX)
    }
}

#[test]
fn queued_native_edits_invalidate_highlighting_from_the_earliest_line() {
    let mut content: Content = Content::with_text(&"token\n".repeat(600));
    let mut highlighter = ChangedLine::new(&());
    let update = |content: &mut Content, highlighter: &mut ChangedLine| {
        let internal = content.0.get_mut();
        internal.editor.update(
            Size::new(800.0, 240.0),
            cosmic::iced::Font::MONOSPACE,
            Pixels(16.0),
            LineHeight::Absolute(Pixels(20.0)),
            Wrapping::Word,
            highlighter,
        );
        internal.finish_layout(highlighter);
    };
    update(&mut content, &mut highlighter);
    assert_eq!(highlighter.0.take(), Some(0));

    content.set_cursor(Cursor {
        position: Position {
            line: 100,
            column: 0,
        },
        selection: None,
    });
    content.perform(Action::Edit(Edit::Paste(Arc::new(
        "inserted\n".repeat(200),
    ))));
    assert_eq!(content.cursor().position.line, 300);
    content.perform(Action::Edit(Edit::Insert('x')));

    update(&mut content, &mut highlighter);
    assert_eq!(highlighter.0.take(), Some(100));
    update(&mut content, &mut highlighter);
    assert_eq!(highlighter.0, None);
}

#[test]
fn construction_and_recorded_rebuild_invalidate_highlighting_from_line_zero() {
    let mut content: Content = Content::with_text(&"token\n".repeat(300));
    let mut highlighter = ChangedLine::new(&());
    // Match the constructor's font and metrics, so those transitions do
    // not themselves renew the changed-line marker and mask a bad load.
    content.0.get_mut().editor.update(
        Size::new(800.0, 24.0),
        cosmic::iced::Font::DEFAULT,
        Pixels(1.0),
        LineHeight::Absolute(Pixels(1.0)),
        Wrapping::None,
        &mut highlighter,
    );
    assert_eq!(highlighter.0, Some(0));
    let config = EditorLayout {
        bounds: Size::new(800.0, 24.0),
        font: cosmic::iced::Font::DEFAULT,
        size: Pixels(1.0),
        line_height: LineHeight::Absolute(Pixels(1.0)),
        wrapping: Wrapping::None,
    };
    content.0.get_mut().layout = Some(config);
    replay_separate_line_endings(&mut content, 0, 300);
    content.move_to(Cursor {
        position: Position {
            line: 150,
            column: 0,
        },
        selection: None,
    });
    content.perform(Action::Edit(Edit::Insert('x')));
    highlighter.0 = None;
    // Bounded preparation already used PlainText and these exact metrics.
    // The actual syntax highlighter still needs a fresh line-zero marker.
    content.0.get_mut().editor.update(
        config.bounds,
        config.font,
        config.size,
        config.line_height,
        config.wrapping,
        &mut highlighter,
    );
    assert_eq!(
        highlighter.0,
        Some(0),
        "the queued keystroke must preserve the rebuild's invalidation"
    );
    content.0.get_mut().finish_layout(&mut highlighter);
    assert_eq!(highlighter.0, Some(0));
}

#[test]
fn large_document_construction_leaves_unvisited_lines_unshaped() {
    let source = "let token = 123; // native fixture\n".repeat(100_000);
    let started = Instant::now();
    let mut content: Content = Content::with_text(&source);
    eprintln!("100k-line construction: {:?}", started.elapsed());
    {
        let internal = content.0.borrow();
        let lines = &internal.editor.buffer().lines;
        assert_eq!(lines.len(), 100_001);
        assert!(lines.iter().all(|line| line.shape_opt().is_none()));
        assert!(lines.iter().all(|line| line.layout_opt().is_none()));
    }
    layout_content(&mut content, 800.0, 240.0);
    let internal = content.0.borrow();
    let lines = &internal.editor.buffer().lines;
    let shaped = lines
        .iter()
        .filter(|line| line.shape_opt().is_some())
        .count();
    assert!(
        (1..100).contains(&shaped),
        "only the viewport needs shapes: {shaped}"
    );
    assert!(lines.last().unwrap().shape_opt().is_none());
    assert!(lines.last().unwrap().layout_opt().is_none());
}

/// Tokens laid out as inline boxes, as the composer's image chips are:
/// each occurrence takes exactly its width in one piece, at a line's
/// height rather than a taller one, never breaks across a wrap, follows
/// edits, and goes back to text once its token is no longer given.
#[test]
fn native_inline_boxes_take_their_width_whole_and_follow_edits() {
    fn lay_out(editor: &mut NativeEditor, width: f32) {
        editor.update(
            Size::new(width, 200.0),
            cosmic::iced::Font::DEFAULT,
            Pixels(14.0),
            LineHeight::Absolute(Pixels(20.0)),
            Wrapping::WordOrGlyph,
            &mut highlighter::PlainText::new(&()),
        );
    }
    fn boxes(editor: &NativeEditor) -> Vec<(usize, std::ops::Range<usize>, f32, f32)> {
        editor
            .inline_boxes()
            .into_iter()
            .map(|placed| {
                (
                    placed.line,
                    placed.range,
                    placed.bounds.width,
                    placed.bounds.height,
                )
            })
            .collect()
    }
    let tokens: cosmic::iced::advanced::text::editor::InlineTokens = std::sync::Arc::from([
        ("[Image 458]".to_owned(), 4.0),
        ("[Image 9]".to_owned(), 3.0),
    ]);
    let text = "Compare [Image 458] with [Image 9] here.\nand [Image 458] again";
    let mut editor = NativeEditor::with_text(text);
    lay_out(&mut editor, 700.0);
    assert!(boxes(&editor).is_empty(), "no tokens, no boxes");
    let plain = editor.min_bounds();

    editor.set_inline_boxes(&tokens);
    lay_out(&mut editor, 700.0);
    assert_eq!(
        boxes(&editor),
        [
            (0, 8..19, 56.0, 20.0),
            (0, 25..34, 42.0, 20.0),
            (1, 4..15, 56.0, 20.0)
        ]
    );
    // The lines keep their height.
    assert_eq!(editor.min_bounds().height, plain.height);

    // However narrow the editor, a box wraps whole: each is still one
    // box of its full width, never split across two rows.
    for width in [60.0, 75.0, 90.0, 120.0] {
        lay_out(&mut editor, width);
        let placed = boxes(&editor);
        assert_eq!(placed.len(), 3, "at {width}: {placed:?}");
        assert!(
            placed
                .iter()
                .all(|(_, _, w, h)| *h == 20.0 && (*w == 56.0 || *w == 42.0)),
            "at {width}: {placed:?}"
        );
    }

    // An edit ahead of a token carries its box along.
    lay_out(&mut editor, 700.0);
    editor.perform(Action::Move(Motion::DocumentStart));
    editor.perform(Action::Edit(Edit::Insert('X')));
    lay_out(&mut editor, 700.0);
    assert_eq!(boxes(&editor)[0].1, 9..20);
    // A token split by an edit is text again.
    editor.perform(Action::Click(Point::new(0.0, 0.0)));
    editor.perform(Action::Move(Motion::DocumentStart));
    for _ in 0..12 {
        editor.perform(Action::Move(Motion::Right));
    }
    editor.perform(Action::Edit(Edit::Insert('!')));
    lay_out(&mut editor, 700.0);
    assert_eq!(
        boxes(&editor)
            .iter()
            .map(|placed| placed.0)
            .collect::<Vec<_>>(),
        [0, 1]
    );

    // Tokens no longer given leave every line as text.
    editor.set_inline_boxes(&std::sync::Arc::from([]));
    lay_out(&mut editor, 700.0);
    assert!(boxes(&editor).is_empty());

    // Tokens with nothing between them, even the same one twice, are a
    // box each rather than one box over both.
    let mut editor = NativeEditor::with_text("[Image 9][Image 9][Image 458]");
    editor.set_inline_boxes(&tokens);
    lay_out(&mut editor, 700.0);
    assert_eq!(
        boxes(&editor),
        [
            (0, 0..9, 42.0, 20.0),
            (0, 9..18, 42.0, 20.0),
            (0, 18..29, 56.0, 20.0)
        ]
    );

    // A character typed just after a token is text, even when a caret
    // move shapes its line before the next layout does.
    let mut editor = NativeEditor::with_text("a [Image 9]");
    editor.set_inline_boxes(&tokens);
    lay_out(&mut editor, 700.0);
    editor.perform(Action::Move(Motion::DocumentEnd));
    editor.perform(Action::Edit(Edit::Insert('Z')));
    editor.perform(Action::Move(Motion::Left));
    editor.perform(Action::Move(Motion::Right));
    lay_out(&mut editor, 700.0);
    assert_eq!(boxes(&editor), [(0, 2..11, 42.0, 20.0)]);

    // A paste that carries the caret past the window gives the lines
    // scrolled into view their boxes in the same layout.
    let mut editor = NativeEditor::with_text("");
    editor.set_inline_boxes(&tokens);
    lay_out(&mut editor, 700.0);
    let pasted = format!("{}last [Image 9]", "line\n".repeat(40));
    editor.perform(Action::Edit(Edit::Paste(std::sync::Arc::new(pasted))));
    lay_out(&mut editor, 700.0);
    assert_eq!(boxes(&editor), [(40, 5..14, 42.0, 20.0)]);
}

/// An overscan lets the native editor draw, and be clicked, past its
/// viewport (#2824): the composer's draft runs on into its inset there.
/// Scrolling and the visible runs still keep to the viewport. The editor
/// reports how far the text continues past each end, up to a line, even
/// where a whole-line scroll leaves nothing of the next line in a band,
/// or there is no band (#3077).
#[test]
fn native_overscan_draws_text_past_the_viewport_and_reports_how_far() {
    use cosmic::iced::advanced::text::editor::Selection;
    // Five 20 px lines fill the viewport exactly, so a scroll by whole
    // lines lands exactly on a line.
    fn lay_out(editor: &mut NativeEditor) {
        lay_out_at(editor, 700.0);
    }
    fn lay_out_at(editor: &mut NativeEditor, width: f32) {
        editor.update(
            Size::new(width, 100.0),
            cosmic::iced::Font::DEFAULT,
            Pixels(14.0),
            LineHeight::Absolute(Pixels(20.0)),
            Wrapping::Word,
            &mut highlighter::PlainText::new(&()),
        );
    }
    fn lines(runs: cosmic_text::LayoutRunIter<'_>) -> Vec<usize> {
        runs.map(|run| run.line_i).collect()
    }
    use cosmic::iced::advanced::graphics::text::cosmic_text;
    let text = (0..40)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut editor = NativeEditor::with_text(&text);
    editor.set_overscan(8.0, 8.0);
    lay_out(&mut editor);
    assert_eq!(editor.overflow(), (0.0, 20.0));
    assert_eq!(lines(editor.buffer().layout_runs()), [0, 1, 2, 3, 4]);
    assert_eq!(lines(editor.buffer().draw_runs()), [0, 1, 2, 3, 4, 5]);

    editor.perform(Action::Scroll { lines: 10 });
    lay_out(&mut editor);
    assert_eq!(editor.overflow(), (20.0, 20.0));
    assert_eq!(lines(editor.buffer().layout_runs()), [10, 11, 12, 13, 14]);
    assert_eq!(
        lines(editor.buffer().draw_runs()),
        [9, 10, 11, 12, 13, 14, 15]
    );
    // A new width discards every line's layout; the line above the
    // viewport is laid out again with the ones in it.
    lay_out_at(&mut editor, 600.0);
    assert_eq!(
        lines(editor.buffer().draw_runs()),
        [9, 10, 11, 12, 13, 14, 15]
    );
    editor.perform(Action::SelectAll);
    let Selection::Range(regions) = editor.selection() else {
        panic!("everything is selected");
    };
    assert!(regions.iter().any(|region| region.y < 0.0));
    assert!(regions.iter().any(|region| region.y >= 100.0));
    // A click on a line drawn in a band lands on it: the one above the
    // viewport, then the one below it.
    editor.perform(Action::Click(Point::new(5.0, -4.0)));
    assert_eq!(editor.cursor().position.line, 9);
    let mut editor = NativeEditor::with_text(&text);
    editor.set_overscan(8.0, 8.0);
    lay_out(&mut editor);
    editor.perform(Action::Scroll { lines: 10 });
    lay_out(&mut editor);
    editor.perform(Action::Click(Point::new(5.0, 104.0)));
    assert_eq!(editor.cursor().position.line, 15);
    // Below the band there is nothing drawn, and the click keeps to the
    // last line drawn, as a click below the text always has.
    editor.perform(Action::Click(Point::new(5.0, 140.0)));
    assert_eq!(editor.cursor().position.line, 15);

    // At the end of the text, the line above the viewport is drawn and
    // nothing is below it.
    let mut editor = NativeEditor::with_text(&text);
    editor.set_overscan(8.0, 8.0);
    lay_out(&mut editor);
    editor.perform(Action::Move(Motion::DocumentEnd));
    lay_out(&mut editor);
    assert_eq!(editor.overflow(), (20.0, 0.0));
    assert_eq!(lines(editor.buffer().draw_runs())[0], 34);

    // Without an overscan nothing past the viewport is drawn, though the
    // text still continues above it.
    editor.set_overscan(0.0, 0.0);
    lay_out(&mut editor);
    assert_eq!(editor.overflow(), (20.0, 0.0));
    assert_eq!(
        lines(editor.buffer().draw_runs()),
        lines(editor.buffer().layout_runs())
    );

    // Text that fits continues past neither end.
    let mut editor = NativeEditor::with_text("one\ntwo");
    editor.set_overscan(8.0, 8.0);
    lay_out(&mut editor);
    assert_eq!(editor.overflow(), (0.0, 0.0));

    // The caret is reported on its line, relative to the scrolled text
    // area, only while it is drawn and nothing is selected (#3077).
    let mut editor = NativeEditor::with_text(&text);
    editor.set_overscan(8.0, 8.0);
    lay_out(&mut editor);
    editor.perform(Action::Click(Point::new(5.0, 45.0)));
    lay_out(&mut editor);
    let caret = editor.caret().expect("a caret on line 2");
    assert_eq!((caret.y, caret.height), (40.0, 20.0));
    // Scrolled to the line above the viewport, it is in the band.
    editor.perform(Action::Scroll { lines: 3 });
    lay_out(&mut editor);
    assert_eq!(editor.caret().map(|caret| caret.y), Some(-20.0));
    // Scrolled further, and after a new width discards every layout, it
    // is not drawn and so not reported.
    editor.perform(Action::Scroll { lines: 7 });
    lay_out_at(&mut editor, 600.0);
    assert_eq!(editor.caret(), None);
    editor.perform(Action::SelectAll);
    assert_eq!(editor.caret(), None);
}

/// An overscan only adds what is drawn: where the editor scrolls, where
/// its cursor goes, which runs are in view and how tall it measures are
/// the same with or without one (#2824). Long lines wrap, so a line can
/// straddle the viewport's edge.
#[test]
fn native_overscan_leaves_scrolling_and_measurement_alone() {
    use cosmic::iced::advanced::text::Editor as _;
    fn lay_out(editor: &mut NativeEditor) {
        editor.update(
            Size::new(240.0, 100.0),
            cosmic::iced::Font::DEFAULT,
            Pixels(14.0),
            LineHeight::Relative(1.4),
            Wrapping::Word,
            &mut highlighter::PlainText::new(&()),
        );
    }
    fn observe(editor: &NativeEditor) -> impl PartialEq + std::fmt::Debug {
        let buffer = editor.buffer();
        (
            buffer.scroll(),
            editor.cursor().position,
            buffer
                .layout_runs()
                .map(|run| (run.line_i, run.line_top))
                .collect::<Vec<_>>(),
            editor.min_bounds(),
        )
    }
    let text = (0..60)
        .map(|line| {
            if line % 7 == 3 {
                format!("line {line} runs on long enough to wrap onto a second row and a third")
            } else {
                format!("line {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut plain = NativeEditor::with_text(&text);
    let mut overscanned = NativeEditor::with_text(&text);
    overscanned.set_overscan(8.2, 8.2);
    lay_out(&mut plain);
    lay_out(&mut overscanned);
    assert_eq!(observe(&plain), observe(&overscanned));
    for action in [
        Action::Scroll { lines: 9 },
        Action::Move(Motion::PageDown),
        Action::Move(Motion::Down),
        Action::Move(Motion::PageDown),
        Action::Click(Point::new(5.0, 50.0)),
        Action::Move(Motion::PageUp),
        Action::Scroll { lines: -3 },
        Action::Move(Motion::DocumentEnd),
        Action::Move(Motion::PageUp),
        Action::Move(Motion::DocumentStart),
    ] {
        plain.perform(action.clone());
        overscanned.perform(action.clone());
        lay_out(&mut plain);
        lay_out(&mut overscanned);
        assert_eq!(observe(&plain), observe(&overscanned), "after {action:?}");
    }
}

/// Lays `editor` out over `height` px and highlights it, as one frame does.
fn draw_frame(editor: &mut NativeEditor, height: f32, line_height: LineHeight) {
    let mut plain = highlighter::PlainText::new(&());
    editor.update(
        Size::new(500.0, height),
        cosmic::iced::Font::MONOSPACE,
        Pixels(14.0),
        line_height,
        Wrapping::Word,
        &mut plain,
    );
    editor.highlight(cosmic::iced::Font::MONOSPACE, &mut plain, |_| {
        highlighter::Format::default()
    });
}

/// Joining two lines brings one up from below that was never laid out, and
/// moving the caret before the next frame lays the joined line out again.
#[test]
fn an_edit_followed_by_a_move_lays_out_what_it_brought_into_view() {
    let rows = LineHeight::Absolute(Pixels(20.0));
    let mut editor = NativeEditor::with_text(&"token\n".repeat(400));
    draw_frame(&mut editor, 250.0, rows);
    editor.move_to(Cursor {
        position: Position { line: 2, column: 0 },
        selection: None,
    });
    draw_frame(&mut editor, 250.0, rows);
    editor.perform(Action::Edit(Edit::Backspace));
    editor.perform(Action::Move(Motion::Up));
    draw_frame(&mut editor, 250.0, rows);
    assert!(
        editor.buffer().lines[..13]
            .iter()
            .all(|line| line.layout_opt().is_some())
    );
}

/// Layout adds up row heights, which are not exact, so a pane can hold a row
/// fewer than its height divided by one says.
#[test]
fn every_pane_height_draws_at_a_fractional_line_height() {
    let mut editor = NativeEditor::with_text(&"token\n".repeat(200));
    for height in 300_u16..=1200 {
        draw_frame(&mut editor, height.into(), LineHeight::Relative(1.3));
    }
}

/// iced's own text editor, which the chat composer uses, lays its native
/// editor out the same way: construction, then `update` at its bounds.
/// A restored or recalled long draft must not shape lines it never shows
/// under the shared font lock (#2973).
#[test]
fn native_constructor_defers_shaping_to_the_viewport() {
    fn shaped(editor: &NativeEditor) -> usize {
        let lines = &editor.buffer().lines;
        lines
            .iter()
            .filter(|line| line.shape_opt().is_some())
            .count()
    }
    fn lay_out(editor: &mut NativeEditor) {
        editor.update(
            Size::new(700.0, 240.0),
            cosmic::iced::Font::DEFAULT,
            Pixels(14.0),
            LineHeight::Relative(1.4),
            Wrapping::Word,
            &mut highlighter::PlainText::new(&()),
        );
    }
    let draft = "A long draft line that the composer wraps at its width.\n".repeat(10_000);
    let mut editor = NativeEditor::with_text(&draft);
    assert_eq!(editor.line_count(), 10_001);
    assert_eq!(shaped(&editor), 0, "construction must not shape");

    lay_out(&mut editor);
    let visible = shaped(&editor);
    assert!((1..100).contains(&visible), "only the viewport: {visible}");
    assert!(editor.buffer().lines[10_000].shape_opt().is_none());

    // Moving the caret to the end shapes what the viewport scrolls to,
    // not the lines between.
    editor.perform(Action::Move(Motion::DocumentEnd));
    lay_out(&mut editor);
    assert_eq!(
        editor.cursor().position,
        Position {
            line: 10_000,
            column: 0
        }
    );
    let lines = &editor.buffer().lines;
    assert!(lines[10_000].shape_opt().is_some());
    assert!(lines[5_000].shape_opt().is_none());
    assert!(shaped(&editor) < 200, "{}", shaped(&editor));
}

#[test]
fn replacement_output_budget_counts_prefix_tail_and_sparse_aggregate() {
    let original = "λa🦀aZ";
    let snapshot = SearchSnapshot {
        source: TextSnapshot::from_lines([(original, LineEnding::None, "")]),
    };
    let matches = snapshot.find_matches("a", || false).unwrap();
    let expected = "λββ🦀ββZ";
    assert_eq!(
        snapshot
            .replace_matches_bounded(
                &matches,
                "a",
                "ββ",
                Default::default(),
                false,
                || false,
                expected.len()
            )
            .unwrap(),
        expected
    );
    assert!(
        snapshot
            .replace_matches_bounded(
                &matches,
                "a",
                "ββ",
                Default::default(),
                false,
                || false,
                expected.len() - 1
            )
            .is_err()
    );
    let edits = snapshot
        .replacement_edits_bounded(
            &matches,
            "a",
            "ββ",
            Default::default(),
            false,
            expected.len(),
        )
        .unwrap();
    assert_eq!(edits.len(), 2);
    assert!(
        snapshot
            .replacement_edits_bounded(
                &matches,
                "a",
                "ββ",
                Default::default(),
                false,
                expected.len() - 1
            )
            .is_err()
    );
    assert_eq!(snapshot.source.text().as_ref(), original);

    // Growth at an early match followed by shrinkage is valid; don't use
    // source-size-plus-intermediate-deltas as the allocation budget.
    let original = "a long";
    let snapshot = SearchSnapshot {
        source: TextSnapshot::from_lines([(original, LineEnding::None, "")]),
    };
    let options = crate::editor_search::FindOptions {
        regex: true,
        ..Default::default()
    };
    let matches = snapshot
        .find_matches_with("(a)|long", options, || false)
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot
            .replace_matches_bounded(
                &matches,
                "(a)|long",
                "$1$1$1",
                options,
                false,
                || false,
                original.len()
            )
            .unwrap(),
        "aaa "
    );
    assert_eq!(
        snapshot
            .replacement_edits_bounded(
                &matches,
                "(a)|long",
                "$1$1$1",
                options,
                false,
                original.len()
            )
            .unwrap()
            .len(),
        2
    );
    let pattern = regex::Regex::new("(a)|long").unwrap();
    for text in ["${0}${0}${0}", "λ$0🦀"] {
        let expected = pattern.replace_all(original, text).into_owned();
        assert_eq!(
            snapshot
                .replace_matches_bounded(
                    &matches,
                    "(a)|long",
                    text,
                    options,
                    false,
                    || false,
                    expected.len()
                )
                .unwrap(),
            expected
        );
        assert!(
            snapshot
                .replace_matches_bounded(
                    &matches,
                    "(a)|long",
                    text,
                    options,
                    false,
                    || false,
                    expected.len() - 1
                )
                .is_err()
        );
        assert!(
            snapshot
                .replacement_edits_bounded(
                    &matches,
                    "(a)|long",
                    text,
                    options,
                    false,
                    expected.len() - 1
                )
                .is_err()
        );
        assert_eq!(snapshot.source.text().as_ref(), original);
    }
}

#[test]
fn oversized_existing_buffer_replacements_allow_only_shrink_or_nongrowth() {
    let original = format!(
        "λ{}",
        "x".repeat(crate::editor::MAX_EDITABLE_FILE_BYTES as usize)
    );
    let snapshot = SearchSnapshot {
        source: TextSnapshot::from_lines([(original.as_str(), LineEnding::None, "")]),
    };
    let matches = [(
        Position { line: 0, column: 0 },
        Position { line: 0, column: 2 },
    )];
    for replacement in ["a", "zz"] {
        let output = snapshot
            .replace_matches_with(matches, "λ", replacement, Default::default(), false)
            .unwrap();
        assert_eq!(output.len(), original.len() - 2 + replacement.len());
        assert!(
            snapshot
                .replacement_edits(matches, "λ", replacement, Default::default(), false)
                .is_ok()
        );
    }
    assert!(
        snapshot
            .replace_matches_with(matches, "λ", "zzz", Default::default(), false)
            .unwrap_err()
            .contains("result size limit")
    );
    assert!(
        snapshot
            .replacement_edits(matches, "λ", "zzz", Default::default(), false)
            .is_err()
    );
    assert_eq!(snapshot.source.text().as_ref(), original);
}

#[test]
fn dense_replacement_cancellation_discards_partial_output_and_keeps_source() {
    let text = "λa".repeat(2048);
    let snapshot = SearchSnapshot {
        source: TextSnapshot::from_lines([(text.as_str(), LineEnding::None, "")]),
    };
    let matches = snapshot.find_matches("a", || false).unwrap();
    let checks = std::cell::Cell::new(0);
    let result = snapshot.replace_matches_with_cancellation(
        &matches,
        "a",
        "β",
        Default::default(),
        false,
        || {
            let calls = checks.get() + 1;
            checks.set(calls);
            calls >= 3
        },
    );
    assert_eq!(result.unwrap_err(), "Replacement cancelled.");
    assert_eq!(snapshot.source.text().as_ref(), text);
}

#[test]
#[ignore = "explicit full-buffer native paste benchmark"]
fn native_full_buffer_paste_microbenchmark() {
    for count in [10_000, 50_000, 100_000] {
        let mut content: Content = Content::with_text(&"token\n".repeat(count));
        content.set_cursor(Cursor {
            position: Position {
                line: count,
                column: 0,
            },
            selection: Some(Position { line: 0, column: 0 }),
        });
        let replacement = Arc::new("next\n".repeat(count));
        let started = Instant::now();
        let edit = content.perform_edit(Edit::Paste(replacement)).unwrap();
        eprintln!(
            "{count} lines full-buffer perform_edit(Paste): {:?} (unoptimized test profile)",
            started.elapsed()
        );
        assert_eq!(content.text(), "next\n".repeat(count));
        assert_eq!(edit.before.selection, Some(Position { line: 0, column: 0 }));
    }
}

#[test]
fn compact_search_keeps_unicode_regex_scope_and_zero_width_replacements_complete() {
    let text = "é1 λ22\nσ333";
    let snapshot = SearchSnapshot {
        source: TextSnapshot::from_lines([
            ("é1 λ22", LineEnding::Lf, "\n"),
            ("σ333", LineEnding::None, ""),
        ]),
    };
    let options = crate::editor_search::FindOptions {
        regex: true,
        ..Default::default()
    };
    let query = r"(\p{L})(\d+)";
    let matches = snapshot
        .find_matches_with(query, options, || false)
        .unwrap()
        .unwrap();
    assert_eq!(matches.len(), 3);
    assert_eq!(
        snapshot
            .replace_matches_with(&matches, query, "$2:$1", options, false)
            .unwrap(),
        "1:é 22:λ\n333:σ"
    );
    let scoped = matches.scoped(Some((
        Position { line: 0, column: 4 },
        Position { line: 1, column: 5 },
    )));
    assert_eq!(scoped.len(), 2);
    assert_eq!(scoped.allocation_id(), matches.allocation_id());
    assert_eq!(
        snapshot
            .replace_matches_with(&scoped, query, "$2:$1", options, false)
            .unwrap(),
        "é1 22:λ\n333:σ"
    );
    assert_eq!(snapshot.source.text().as_ref(), text);
    let single = SearchSnapshot {
        source: TextSnapshot::from_lines([("aλ b", LineEnding::None, "")]),
    };
    let empty = single
        .find_matches_with(r"\b", options, || false)
        .unwrap()
        .unwrap();
    assert_eq!(empty.len(), 4);
    assert_eq!(
        single
            .replace_matches_with(&empty, r"\b", "|", options, false)
            .unwrap(),
        "|aλ| |b|"
    );
}

#[test]
#[ignore = "explicit dense8MiB match allocation/paint-query/replacement benchmark"]
fn benchmark_dense_eight_mib_complete_matches_and_visible_queries() {
    use crate::editor_search::{FindOptions, find_in_lines};
    const BYTES: usize = 8 * 1024 * 1024;
    for irregular in [false, true] {
        let text = if irregular {
            format!("{}{}", "aλ".repeat(BYTES / 3), "a".repeat(BYTES % 3))
        } else {
            "a".repeat(BYTES)
        };
        assert_eq!(text.len(), BYTES);
        let options = FindOptions {
            regex: irregular,
            ..Default::default()
        };
        let query = if irregular { "." } else { "a" };
        let expected = if irregular {
            2 * (BYTES / 3) + BYTES % 3
        } else {
            BYTES
        };
        let started = Instant::now();
        let matches = find_in_lines(std::iter::once(text.as_str()), query, options, || false)
            .unwrap()
            .unwrap();
        let search_time = started.elapsed();
        assert_eq!(matches.len(), expected);
        let retained = matches.retained_bytes();
        assert!(retained < if irregular { 6 * BYTES } else { 1024 });
        MatchIndex::take_query_runs();
        let paint_started = Instant::now();
        for column in BYTES / 2..BYTES / 2 + 80 {
            let (_first, hits) = matches.visible(0, column, column + 1);
            assert!(hits.len() <= 2);
        }
        let query_time = paint_started.elapsed();
        let decoded = MatchIndex::take_query_runs();
        assert!(
            decoded < 400_000,
            "eighty visible glyph queries must not walk millions of matches"
        );
        let snapshot = SearchSnapshot {
            source: TextSnapshot::from_lines([(text.as_str(), LineEnding::None, "")]),
        };
        let replace_started = Instant::now();
        let replaced = snapshot
            .replace_matches_with(&matches, query, "b", options, false)
            .unwrap();
        let replace_time = replace_started.elapsed();
        assert_eq!(replaced.len(), expected);
        assert!(replaced.bytes().all(|byte| byte == b'b'));
        eprintln!(
            "find8MiB irregular={irregular} matches={expected} retained_index_bytes={retained} prior_pair_payload_bytes={} query_decoded_runs={decoded} search={search_time:?} visible80={query_time:?} replace_all={replace_time:?}; native glyph-layout traversal and processRSS are separate",
            expected * std::mem::size_of::<(Position, Position)>()
        );
    }
}

#[test]
fn capturing_and_searching_large_snapshot_never_materializes_whole_text() {
    let source = "let target = 1;\n".repeat(50_000);
    let content: Content = Content::with_text(&source);
    take_text_call_count();
    let snapshot = content.search_snapshot();
    assert!(!snapshot.source.is_materialized());
    assert_eq!(
        snapshot.find_matches("target", || false).unwrap().len(),
        50_000
    );
    assert_eq!(
        snapshot
            .find_matches_with(
                "tar(get)",
                crate::editor_search::FindOptions {
                    regex: true,
                    ..Default::default()
                },
                || false
            )
            .unwrap()
            .unwrap()
            .len(),
        50_000
    );
    let edits = snapshot
        .replacement_edits(
            [
                (
                    Position { line: 0, column: 4 },
                    Position {
                        line: 0,
                        column: 10,
                    },
                ),
                (
                    Position {
                        line: 49_999,
                        column: 4,
                    },
                    Position {
                        line: 49_999,
                        column: 10,
                    },
                ),
            ],
            "tar(get)",
            "new$1",
            crate::editor_search::FindOptions {
                regex: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(edits.len(), 2);
    assert!(edits.iter().all(|(_, _, text)| text == "newget"));
    assert!(!snapshot.source.is_materialized());
    assert_eq!(take_text_call_count(), 0);
}

#[test]
fn search_snapshot_preserves_native_positions_unicode_and_mixed_endings() {
    let source = "Straße\rSTRASSE\r\ncafé CAFÉ\n\rtail";
    let content: Content = Content::with_text(source);
    let snapshot = content.search_snapshot();
    assert_eq!(snapshot.source.text().as_ref(), content.text());
    for query in ["strasse", "café", " ", "tail", "s", ""] {
        assert_eq!(
            snapshot.find_matches(query, || false).unwrap(),
            content.find_matches(query)
        );
    }
    let matches = snapshot.find_matches("strasse", || false).unwrap();
    assert_eq!(
        snapshot.replace_matches(&matches, "road\nnext").unwrap(),
        "road\nnext\rroad\nnext\r\ncafé CAFÉ\n\rtail"
    );
}

#[test]
fn replace_all_builds_a_large_changed_length_document_in_source_order() {
    let text = "token\n".repeat(100_000);
    let content: Content = Content::with_text(&text);
    let snapshot = content.search_snapshot();
    let matches = snapshot.find_matches("token", || false).unwrap();
    assert_eq!(matches.len(), 100_000);
    assert_eq!(
        snapshot
            .replace_matches(&matches, "longer replacement")
            .unwrap(),
        "longer replacement\n".repeat(100_000)
    );
    assert_eq!(
        snapshot.replace_matches(&matches, "").unwrap(),
        "\n".repeat(100_000)
    );
}

#[test]
fn snapshot_search_cancels_inside_a_single_long_line() {
    let content: Content = Content::with_text(&"Straße ".repeat(100_000));
    let snapshot = content.search_snapshot();
    let checks = std::cell::Cell::new(0);
    assert!(
        snapshot
            .find_matches("strasse", || {
                checks.set(checks.get() + 1);
                checks.get() == 3
            })
            .is_none()
    );
    assert_eq!(checks.get(), 3);
}

#[test]
fn replace_matches_rejects_overlapping_or_invalid_unicode_ranges() {
    let content: Content = Content::with_text("café");
    let snapshot = content.search_snapshot();
    let at = |column| Position { line: 0, column };
    for matches in [
        vec![(at(0), at(3)), (at(2), at(5))],
        vec![(at(0), at(4))],
        vec![(at(9), at(9))],
    ] {
        assert!(snapshot.replace_matches(&matches, "x").is_none());
    }
}

#[test]
fn find_skips_partial_fold_hits_without_losing_overlapping_source_matches() {
    let source = "sß\nß\nsﬃ\niss";
    let content: Content = Content::with_text(source);
    let at = |line, column| Position { line, column };
    let expected = vec![
        (at(0, 1), at(0, 3)),
        (at(1, 0), at(1, 2)),
        (at(3, 1), at(3, 3)),
    ];
    assert_eq!(content.find_matches("ss"), expected);
    assert_eq!(
        content.search_snapshot().find_matches("ss", || false),
        Some(expected.into_iter().collect::<MatchIndex>())
    );
    assert_eq!(content.find_matches("ffi"), vec![(at(2, 1), at(2, 4))]);
    let partial: Content = Content::with_text("ß");
    assert!(partial.find_matches("s").is_empty());
    let ascii: Content = Content::with_text("sss");
    assert_eq!(ascii.find_matches("ss"), vec![(at(0, 0), at(0, 2))]);
}

#[test]
fn find_casefolds_unicode_preserves_whitespace_and_source_offsets() {
    let content: Content = Content::with_text("Straße\n  café CAFÉ\nİ");
    assert_eq!(
        content.find_matches("STRASSE"),
        vec![(
            Position { line: 0, column: 0 },
            Position { line: 0, column: 7 }
        )]
    );
    assert_eq!(content.find_matches(" ").len(), 3);
    assert_eq!(content.find_matches("CAFÉ").len(), 2);
    assert!(content.find_matches("").is_empty());
    // A match must cover a complete original character, even when folding
    // expands it into more than one scalar.
    assert!(content.find_matches("i").is_empty());
}

#[test]
fn pointer_drag_and_ime_paste_preserve_unselected_source_and_line_endings() {
    let mut content = Content::with_text("alpha beta\r\ngamma\n");
    layout_content(&mut content, 500.0, 200.0);
    content.perform(Action::Click(Point::new(0.0, 10.0)));
    content.perform(Action::Drag(Point::new(500.0, 10.0)));
    assert_eq!(content.selection().as_deref(), Some("alpha beta"));
    content.perform(Action::Edit(Edit::Paste(Arc::new("δ".into()))));
    assert_eq!(content.text(), "δ\r\ngamma\n");
}

#[test]
fn source_rows_map_bare_carriage_returns_without_changing_saved_bytes() {
    let source = "one\rtwo\r\nthree\n";
    let content: Content = Content::with_text(source);
    assert_eq!(content.text(), source);
    assert_eq!(content.source_line_ranges(), vec![0..2, 2..3, 3..4]);
}

fn layout_content(content: &mut Content, width: f32, height: f32) {
    // Mirror production layout: the widget syncs its wrapping mode into
    // content before shaping or seeking, and scroll canonicalization
    // reads it back.
    content.0.get_mut().wrapping = Wrapping::Word;
    let internal = content.0.get_mut();
    internal.layout = Some(EditorLayout {
        bounds: Size::new(width, height),
        font: cosmic::iced::Font::MONOSPACE,
        size: Pixels(16.0),
        line_height: LineHeight::Absolute(Pixels(20.0)),
        wrapping: Wrapping::Word,
    });
    let previous = internal.pending_edit_scroll.take();
    let lines = std::mem::take(&mut internal.pending_edit_scroll_lines);
    shape_after_splice(
        &mut internal.editor,
        previous,
        lines,
        Wrapping::Word,
        |editor| {
            editor.update(
                Size::new(width, height),
                cosmic::iced::Font::MONOSPACE,
                Pixels(16.0),
                LineHeight::Absolute(Pixels(20.0)),
                Wrapping::Word,
                &mut highlighter::PlainText::new(&()),
            )
        },
    );
}

fn seek_content(content: &mut Content, target: ScrollTarget, width: f32, height: f32) -> usize {
    let mut shapes = 0;
    let mut highlighter = highlighter::PlainText::new(&());
    // Mirror production layout (see above): this helper shapes with Word
    // wrapping, so content must agree before seeking.
    content.0.get_mut().wrapping = Wrapping::Word;
    seek_scroll(
        &mut content.0.get_mut().editor,
        target,
        Wrapping::Word,
        |editor| {
            shapes += 1;
            editor.update(
                Size::new(width, height),
                cosmic::iced::Font::MONOSPACE,
                Pixels(16.0),
                LineHeight::Absolute(Pixels(20.0)),
                Wrapping::Word,
                &mut highlighter,
            );
        },
    );
    shapes
}

#[test]
fn short_files_hide_the_scrollbar_while_long_files_scroll() {
    // Files that fit the viewport must not paint a scrollbar track; only
    // overflowing content scrolls. `draw` early-returns on `scrollable`,
    // so this geometry flag is the whole visibility contract.
    for source in [
        "".to_owned(),
        "one\n".to_owned(),
        "one\ntwo\nthree\n".to_owned(),
    ] {
        let mut content = Content::with_text(&source);
        layout_content(&mut content, 500.0, 200.0);
        for height in [211.0, 1000.7, 1762.0] {
            let bounds = Rectangle::new(Point::ORIGIN, Size::new(600.0, height));
            let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
            assert!(
                !editor.scroll_geometry(bounds).scrollable,
                "short file scrolls at height {height}"
            );
        }
    }
    let source = (1..=200).map(|i| format!("line {i}\n")).collect::<String>();
    let mut content = Content::with_text(&source);
    layout_content(&mut content, 500.0, 200.0);
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(600.0, 210.0));
    let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
    assert!(editor.scroll_geometry(bounds).scrollable);
}

#[test]
fn scrollbar_follows_native_scroll_without_changing_selection_or_text() {
    let source = (1..=200)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let mut content = Content::with_text(&source);
    layout_content(&mut content, 500.0, 200.0);
    let before = content.cursor();
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(600.0, 210.0));
    let initial = {
        let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
        editor.scroll_geometry(bounds)
    };
    content.perform(Action::Scroll { lines: 80 });
    layout_content(&mut content, 500.0, 200.0);
    let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
    let scrolled = editor.scroll_geometry(bounds);
    assert!(scrolled.thumb.y > initial.thumb.y);
    assert_eq!(content.cursor(), before);
    assert_eq!(content.text(), source);
    drop(editor);
    seek_content(
        &mut content,
        ScrollTarget::Fraction {
            fraction: 0.0,
            visible: scrolled.visible,
        },
        500.0,
        200.0,
    );
    let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
    assert_eq!(editor.scroll_geometry(bounds).thumb.y, initial.thumb.y);
}

#[test]
fn wrapped_single_line_can_be_scrolled_and_keeps_its_logical_line_number() {
    let mut content = Content::with_text(&"wrapped words ".repeat(200));
    layout_content(&mut content, 100.0, 100.0);
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(180.0, 110.0));
    let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
    let geometry = editor.scroll_geometry(bounds);
    assert!(geometry.scrollable);
    drop(editor);
    seek_content(
        &mut content,
        ScrollTarget::Fraction {
            fraction: 0.5,
            visible: geometry.visible,
        },
        100.0,
        100.0,
    );
    let internal = content.0.borrow();
    let buffer = internal.editor.buffer();
    assert!(buffer.scroll().vertical > 0.0);
    assert!(buffer.layout_runs().all(|run| run.line_i == 0));
}

#[test]
fn first_thumb_drag_reaches_a_distant_unshaped_wrapped_line_without_moving_selection() {
    let source = (0..1000)
        .map(|line| format!("{line}: {}\n", "wrapped words ".repeat(32)))
        .collect::<String>();
    let mut content = Content::with_text(&source);
    content.move_to(Cursor {
        position: Position { line: 0, column: 8 },
        selection: Some(Position { line: 0, column: 3 }),
    });
    layout_content(&mut content, 180.0, 200.0);
    let cursor = content.cursor();
    let selection = content.selection();
    let geometry = {
        let editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content);
        editor.scroll_geometry(Rectangle::new(Point::ORIGIN, Size::new(260.0, 210.0)))
    };
    let target = ScrollTarget::Fraction {
        fraction: 0.5,
        visible: geometry.visible,
    };
    let target_line = ((content.line_count() as f32 - geometry.visible) * 0.5).floor() as usize;
    assert!(
        content.0.borrow().editor.buffer().lines[target_line]
            .layout_opt()
            .is_none()
    );
    let started = Instant::now();
    let shapes = seek_content(&mut content, target, 180.0, 200.0);
    eprintln!(
        "first distant wrapped seek: {shapes} shape passes in {:?}",
        started.elapsed()
    );
    let internal = content.0.borrow();
    let buffer = internal.editor.buffer();
    assert_eq!(buffer.scroll().line, target_line);
    assert_eq!(
        buffer.layout_runs().next().map(|run| run.line_i),
        Some(target_line)
    );
    assert!(
        buffer.lines[900].layout_opt().is_none(),
        "seeking must not shape the unvisited tail"
    );
    drop(internal);
    assert_eq!(content.cursor(), cursor);
    assert_eq!(content.selection(), selection);
    assert_eq!(content.text(), source);
    assert!(
        shapes <= target_line + 2,
        "every intermediate seek step must cross a logical line"
    );
}

#[test]
fn logical_scroll_anchors_restore_wrapped_rows_without_moving_selection() {
    let source = (0..300)
        .map(|line| format!("{line}: {}\n", "wrapped words ".repeat(24)))
        .collect::<String>();
    let mut content = Content::with_text(&source);
    content.move_to(Cursor {
        position: Position { line: 0, column: 8 },
        selection: Some(Position { line: 0, column: 3 }),
    });
    layout_content(&mut content, 180.0, 200.0);
    let cursor = content.cursor();
    let selection = content.selection();
    let anchor = ScrollPosition {
        line: 120,
        vertical: 60.0,
        horizontal: 0.0,
    };
    seek_content(&mut content, ScrollTarget::Position(anchor), 180.0, 200.0);
    assert_eq!(content.scroll_position(), anchor);
    seek_content(
        &mut content,
        ScrollTarget::Fraction {
            fraction: 0.0,
            visible: 10.0,
        },
        180.0,
        200.0,
    );
    seek_content(&mut content, ScrollTarget::Position(anchor), 180.0, 200.0);
    assert_eq!(content.scroll_position(), anchor);
    assert_eq!(content.cursor(), cursor);
    assert_eq!(content.selection(), selection);
    assert_eq!(content.text(), source);
}

#[test]
fn horizontal_restore_keeps_glyph_hit_testing_caret_and_wrapping_in_agreement() {
    let renderer = headless_renderer();
    let layout = |content: &Content, wrapping| {
        let mut widget: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(content)
            .font(cosmic::iced::Font::MONOSPACE)
            .size(16.0)
            .wrapping(wrapping)
            .height(Length::Fill);
        let mut tree =
            widget::Tree::new(&widget as &dyn Widget<(), cosmic::Theme, cosmic::Renderer>);
        widget.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(260.0, 200.0)),
        );
    };
    let assert_damage_covers_viewport = |content: &Content| {
        let widget: TextEditor<'_, highlighter::PlainText, ()> =
            TextEditor::new(content).size(16.0);
        let clip =
            Rectangle::new(Point::ORIGIN, Size::new(260.0, 200.0)).shrink(widget.text_padding());
        let internal = content.0.borrow();
        let text = cosmic::iced::advanced::graphics::Text::Editor {
            editor: internal.editor.downgrade(),
            position: clip.position() + Vector::new(internal.horizontal_translation(), 0.0),
            color: cosmic::iced::Color::BLACK,
            clip_bounds: clip,
            transformation: Default::default(),
        };
        assert_eq!(text.visible_bounds(), Some(clip));
    };
    let source = "abcdefghij".repeat(30);
    let mut original = Content::with_text(&source);
    original.move_to(Cursor {
        position: Position {
            line: 0,
            column: 100,
        },
        selection: None,
    });
    layout(&original, Wrapping::None);
    let anchor = original.scroll_position();
    assert!(
        anchor.horizontal > 260.0,
        "caret-follow must pan beyond one viewport"
    );

    let mut restored = Content::with_text(&source);
    restored.move_to(Cursor {
        position: Position { line: 0, column: 3 },
        selection: Some(Position { line: 0, column: 0 }),
    });
    let cursor = restored.cursor();
    let selection = restored.selection();
    restored.restore_scroll_position(anchor);
    layout(&restored, Wrapping::None);
    assert_eq!(restored.scroll_position(), anchor);
    assert_damage_covers_viewport(&restored);
    assert_eq!(restored.cursor(), cursor);
    assert_eq!(restored.selection(), selection);
    layout(&restored, Wrapping::WordOrGlyph);
    assert_eq!(restored.0.borrow().horizontal_translation(), 0.0);
    layout(&restored, Wrapping::None);
    assert_eq!(restored.scroll_position(), anchor);

    let (column, document_x, pointer_x, end_column, drag_x) = {
        let internal = restored.0.borrow();
        let run = internal.editor.buffer().layout_runs().next().unwrap();
        let glyph = run
            .glyphs
            .iter()
            .find(|glyph| glyph.x > anchor.horizontal + 20.0)
            .unwrap();
        let end = run
            .glyphs
            .iter()
            .find(|end| end.start >= glyph.start + 3)
            .unwrap();
        (
            glyph.start,
            glyph.x,
            glyph.x + glyph.w * 0.25 - anchor.horizontal,
            end.start,
            end.x + end.w * 0.25 - anchor.horizontal,
        )
    };
    restored.perform(Action::Click(Point::new(pointer_x, 5.0)));
    layout(&restored, Wrapping::None);
    assert_eq!(restored.cursor().position.column, column);
    assert_eq!(
        restored.scroll_position(),
        anchor,
        "click must not jump the restored viewport"
    );
    let internal = restored.0.borrow();
    let Selection::Caret(caret) = internal.selection() else {
        panic!("click must leave a caret");
    };
    assert!((caret.x - document_x).abs() < 0.01);
    assert!(
        (caret.x + internal.horizontal_translation() - (document_x - anchor.horizontal)).abs()
            < 0.01
    );
    drop(internal);
    restored.perform(Action::Drag(Point::new(drag_x, 5.0)));
    layout(&restored, Wrapping::None);
    assert_eq!(
        restored.selection().as_deref(),
        Some(&source[column..end_column])
    );
    assert_eq!(
        restored.scroll_position(),
        anchor,
        "drag must keep its starting viewport"
    );
    restored.perform(Action::ClearSelection);
    restored.perform(Action::Edit(Edit::Insert('Z')));
    layout(&restored, Wrapping::None);
    assert_eq!(
        restored.scroll_position(),
        anchor,
        "editing a visible caret must not jump X"
    );
    assert_damage_covers_viewport(&restored);
    let mut edited = source.clone();
    edited.insert(end_column, 'Z');
    restored.perform(Action::Move(Motion::Home));
    layout(&restored, Wrapping::None);
    assert_eq!(
        restored.scroll_position().horizontal,
        0.0,
        "keyboard navigation reveals the caret"
    );
    assert_eq!(restored.text(), edited);
    restored.restore_scroll_position(ScrollPosition {
        line: 0,
        vertical: f32::INFINITY,
        horizontal: f32::NAN,
    });
    layout(&restored, Wrapping::None);
    assert_eq!(restored.scroll_position(), ScrollPosition::default());
}

#[test]
fn dragging_short_viewports_is_bounded_and_fit_content_is_inert() {
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 20.0));
    let fit = ScrollGeometry::new(bounds, bounds, 1.0, 0.0, 1.0, 200.0, 0.0);
    assert!(!fit.scrollable);
    assert_eq!(fit.fraction_at(500.0, 0.0), 0.0);
    assert!(fit.thumb.height <= bounds.height);
    assert!(
        fit.horizontal.is_none(),
        "a canvas that fits needs no horizontal track"
    );
    let bounds = Rectangle {
        height: 200.0,
        ..bounds
    };
    let scrolling = ScrollGeometry::new(bounds, bounds, 100.0, 40.0, 10.0, 200.0, 0.0);
    assert_eq!(scrolling.fraction_at(-500.0, 0.0), 0.0);
    assert_eq!(scrolling.fraction_at(500.0, 0.0), 1.0);

    // A canvas wider than the viewport gets a track whose thumb maps the
    // pointer back onto the full offset range in both directions.
    let wide = ScrollGeometry::new(bounds, bounds, 1.0, 0.0, 1.0, 600.0, 400.0)
        .horizontal
        .expect("a canvas three viewports wide must be pannable");
    assert_eq!(wide.maximum, 400.0);
    assert!(wide.thumb.width < wide.track.width);
    assert!(
        (wide.thumb.x + wide.thumb.width - (wide.track.x + wide.track.width)).abs() < 0.01,
        "a fully panned canvas puts the thumb at the end of its track"
    );
    assert_eq!(wide.offset_at(-500.0, 0.0), 0.0);
    assert_eq!(wide.offset_at(500.0, 0.0), 400.0);
    assert!(wide.track.y >= bounds.y + bounds.height - crate::design::SCROLLBAR_GUTTER);
}

/// A software renderer, which is all the editor needs: shaping, glyph
/// metrics and hit testing come from cosmic-text, not the GPU.
fn headless_renderer() -> cosmic::Renderer {
    use cosmic::iced::advanced::renderer::Headless;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(cosmic::Renderer::new(
            cosmic::iced::Font::MONOSPACE,
            Pixels(16.0),
            Some("tiny-skia"),
        ))
        .unwrap()
}

fn pointer_event(
    editor: &mut TextEditor<'_, highlighter::PlainText, Action>,
    tree: &mut widget::Tree,
    node: &layout::Node,
    renderer: &cosmic::Renderer,
    input: (mouse::Event, Point),
    viewport: &Rectangle,
    published: &mut Vec<Action>,
) -> bool {
    let mut shell = Shell::new(published);
    editor.update(
        tree,
        &Event::Mouse(input.0),
        Layout::new(node),
        mouse::Cursor::Available(input.1),
        renderer,
        &mut cosmic::iced::advanced::clipboard::Null,
        &mut shell,
        viewport,
    );
    shell.is_event_captured()
}

#[test]
fn clipped_and_external_presses_blur_without_publishing_editor_actions() {
    let renderer = headless_renderer();
    let size = Size::new(600.0, 200.0);
    let viewport = Rectangle::with_size(Size::new(250.0, 200.0));
    for point in [Point::new(400.0, 60.0), Point::new(650.0, 60.0)] {
        for button in [
            mouse::Button::Left,
            mouse::Button::Middle,
            mouse::Button::Right,
        ] {
            let mut content = Content::with_text("selected text\n");
            content.set_cursor(Cursor {
                position: Position { line: 0, column: 8 },
                selection: Some(Position { line: 0, column: 0 }),
            });
            let mut editor = wheel_editor(&content, Wrapping::None);
            let mut tree =
                widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
            let node = editor.layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size));
            tree.state
                .downcast_mut::<State<highlighter::PlainText>>()
                .focus = Some(Focus::now());
            let before = (content.text(), content.cursor(), content.selection());
            let mut actions = Vec::new();
            let captured = pointer_event(
                &mut editor,
                &mut tree,
                &node,
                &renderer,
                (mouse::Event::ButtonPressed(button), point),
                &viewport,
                &mut actions,
            );
            assert!(actions.is_empty(), "outside {button:?} emitted {actions:?}");
            assert!(!captured, "an external control owns the press");
            let state = tree.state.downcast_ref::<State<highlighter::PlainText>>();
            assert!(state.focus.is_none());
            assert!(state.drag_click.is_none());
            assert_eq!(
                (content.text(), content.cursor(), content.selection()),
                before
            );
        }
    }
}

#[test]
fn visible_pointer_presses_keep_editor_and_context_menu_behavior() {
    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));
    for button in [
        mouse::Button::Left,
        mouse::Button::Middle,
        mouse::Button::Right,
    ] {
        let content = Content::with_text("visible text\n");
        let mut editor = wheel_editor(&content, Wrapping::None);
        let mut tree =
            widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
        let node = editor.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut actions = Vec::new();
        assert!(pointer_event(
            &mut editor,
            &mut tree,
            &node,
            &renderer,
            (mouse::Event::ButtonPressed(button), Point::new(60.0, 30.0)),
            &viewport,
            &mut actions,
        ));
        let state = tree.state.downcast_ref::<State<highlighter::PlainText>>();
        assert!(state.focus.is_some());
        if button == mouse::Button::Right {
            assert!(actions.is_empty());
            // The menu is the host's, and may close without the editor
            // seeing a press: the next click in the text still counts.
            assert!(pointer_event(
                &mut editor,
                &mut tree,
                &node,
                &renderer,
                (
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    Point::new(90.0, 30.0),
                ),
                &viewport,
                &mut actions,
            ));
        }
        assert!(matches!(actions.as_slice(), [Action::Click(_)]));
    }
}

#[test]
fn right_click_reports_hit_position_and_escape_with_shown_popup_leaves_dismissal_to_host() {
    #[derive(Debug, Clone, PartialEq)]
    enum Msg {
        Edit(Action),
        Hover(Option<Position>),
        Context(Option<Position>),
    }

    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let content = Content::with_text("fn alpha() { beta(); }\n");
    let mut editor = TextEditor::new(&content)
        .padding(10.0)
        .on_action(Msg::Edit)
        .on_hover(Msg::Hover)
        .on_context_menu(Msg::Context)
        .popup(
            Some(cosmic::widget::text("hover").into()),
            Some(Position { line: 0, column: 3 }),
        );
    let mut tree = widget::Tree::new(&editor as &dyn Widget<Msg, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(&mut tree, &renderer, &limits);

    // 1. Right-click inside the text publishes the hit buffer position without
    //    emitting a caret-moving edit action.
    let mut messages = Vec::new();
    let mut clipboard = cosmic::iced::advanced::clipboard::Null;
    let mut shell = Shell::new(&mut messages);
    editor.update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
        Layout::new(&node),
        mouse::Cursor::Available(Point::new(40.0, 18.0)),
        &renderer,
        &mut clipboard,
        &mut shell,
        &viewport,
    );
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, Msg::Context(Some(pos)) if pos.line == 0)),
        "right-click over text must publish the hit position: {messages:?}"
    );
    assert!(
        !messages.iter().any(|msg| matches!(msg, Msg::Edit(_))),
        "right-click must not emit an edit/click action that moves the caret"
    );

    // 2. While unfocused with a shown pointer-dwell popup, Escape clears the
    //    internal hover state without publishing Hover(None) uncaptured, so
    //    the host's Escape handler dismisses the popup once instead of
    //    double-dismissing a panel beneath it.
    {
        let state = tree.state.downcast_mut::<State<highlighter::PlainText>>();
        state.focus = None;
        state.hover = Some((
            Position { line: 0, column: 3 },
            std::time::Instant::now(),
            true,
        ));
        state.shown_hover = Some(Position { line: 0, column: 3 });
    }
    messages.clear();
    let mut shell = Shell::new(&mut messages);
    editor.update(
        &mut tree,
        &Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
            key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
            modified_key: cosmic::iced::keyboard::Key::Named(
                cosmic::iced::keyboard::key::Named::Escape,
            ),
            physical_key: cosmic::iced::keyboard::key::Physical::Code(
                cosmic::iced::keyboard::key::Code::Escape,
            ),
            location: cosmic::iced::keyboard::Location::Standard,
            modifiers: cosmic::iced::keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard,
        &mut shell,
        &viewport,
    );
    assert!(
        !messages.iter().any(|msg| matches!(msg, Msg::Hover(None))),
        "Escape over a shown popup must not pre-clear hover uncaptured: {messages:?}"
    );
    let state = tree.state.downcast_ref::<State<highlighter::PlainText>>();
    assert!(
        state.hover.is_some(),
        "state.hover stays intact so if a modal or another pane took Escape, CursorLeft/Unfocused can still dismiss it"
    );
}

#[test]
fn primary_paste_resolves_once_and_cannot_follow_a_replaced_buffer() {
    type Reply = Box<dyn FnOnce(Option<String>) + Send>;

    #[derive(Default)]
    struct DelayedClipboard(RefCell<Option<Reply>>);

    impl Clipboard for DelayedClipboard {
        fn read_text(&self, kind: clipboard::Kind, reply: Reply) {
            assert_eq!(kind, clipboard::Kind::Primary);
            assert!(self.0.replace(Some(reply)).is_none());
        }

        fn write(&mut self, _: clipboard::Kind, _: String) {}
    }

    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let content = Content::with_text("first buffer\n");
    let mut editor = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(&mut tree, &renderer, &limits);
    let mut clipboard = DelayedClipboard::default();
    let middle = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle));
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let update = |editor: &mut TextEditor<'_, highlighter::PlainText, Action>,
                  tree: &mut widget::Tree,
                  node: &layout::Node,
                  clipboard: &mut DelayedClipboard,
                  event: &Event| {
        let mut actions = Vec::new();
        editor.update(
            tree,
            event,
            Layout::new(node),
            mouse::Cursor::Available(Point::new(60.0, 30.0)),
            &renderer,
            clipboard,
            &mut Shell::new(&mut actions),
            &viewport,
        );
        actions
    };

    let pressed = update(&mut editor, &mut tree, &node, &mut clipboard, &middle);
    assert!(matches!(pressed.as_slice(), [Action::Click(_)]));
    assert!(update(&mut editor, &mut tree, &node, &mut clipboard, &redraw()).is_empty());
    clipboard.0.take().unwrap()(Some("primary selection".into()));
    let pasted = update(&mut editor, &mut tree, &node, &mut clipboard, &redraw());
    assert!(matches!(
        pasted.as_slice(),
        [Action::Edit(Edit::Paste(text))] if text.as_str() == "primary selection"
    ));
    assert!(update(&mut editor, &mut tree, &node, &mut clipboard, &redraw()).is_empty());

    update(&mut editor, &mut tree, &node, &mut clipboard, &middle);
    let replacement = Content::with_text("second buffer\n");
    let mut editor = wheel_editor(&replacement, Wrapping::None);
    editor.diff(&mut tree);
    let node = editor.layout(&mut tree, &renderer, &limits);
    clipboard.0.take().unwrap()(Some("late selection".into()));
    assert!(update(&mut editor, &mut tree, &node, &mut clipboard, &redraw()).is_empty());
}

/// #3551: a selection made with the keyboard becomes the primary selection
/// when its key comes up, and only from the editor that made it (#3420).
#[test]
fn a_keyboard_selection_becomes_the_primary_selection() {
    use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};

    #[derive(Default)]
    struct Recorder(Vec<(clipboard::Kind, String)>);
    impl Clipboard for Recorder {
        fn read_text(&self, _: clipboard::Kind, _: Box<dyn FnOnce(Option<String>) + Send>) {}
        fn write(&mut self, kind: clipboard::Kind, text: String) {
            self.0.push((kind, text));
        }
    }

    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut content = Content::with_text("first\nsecond\n");
    let mut clipboard = Recorder::default();
    let mut tree = None;
    let mut send = |content: &Content<cosmic::Renderer>, focused: bool, event: Event| {
        let mut editor = wheel_editor(content, Wrapping::None);
        let tree = tree.get_or_insert_with(|| {
            widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>)
        });
        let state = tree
            .state
            .downcast_mut::<State<highlighter::PlainText, cosmic::Theme>>();
        state.focus = focused.then(Focus::now);
        let node = editor.layout(tree, &renderer, &limits);
        let mut actions = Vec::new();
        editor.update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut actions),
            &viewport,
        );
        (actions, std::mem::take(&mut clipboard.0))
    };
    let select_all = |modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character("a".into()),
            modified_key: Key::Character("a".into()),
            physical_key: key::Physical::Code(key::Code::KeyA),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    let released = || {
        Event::Keyboard(keyboard::Event::KeyReleased {
            key: Key::Character("a".into()),
            modified_key: Key::Character("a".into()),
            physical_key: key::Physical::Code(key::Code::KeyA),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
        })
    };

    let (actions, written) = send(&content, true, select_all(Modifiers::COMMAND));
    assert!(matches!(actions.as_slice(), [Action::SelectAll]));
    assert!(
        written.is_empty(),
        "nothing is selected until the app applies it"
    );
    content.perform(Action::SelectAll);
    let (_, written) = send(&content, true, released());
    assert!(matches!(
        written.as_slice(),
        [(clipboard::Kind::Primary, text)] if text == "first\nsecond\n"
    ));
    // Later keys leave another program's primary selection alone.
    assert!(send(&content, true, released()).1.is_empty());

    // An editor that lost the keyboard keeps its selection to itself.
    send(&content, true, select_all(Modifiers::COMMAND));
    assert!(send(&content, false, released()).1.is_empty());
    assert!(send(&content, true, released()).1.is_empty());
}

#[test]
fn explicit_focus_operation_still_requests_selection_clearing() {
    let renderer = headless_renderer();
    let content = Content::with_text("selection\n");
    let mut editor = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));
    let node = editor.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    operation::Focusable::unfocus(tree.state.downcast_mut::<State<highlighter::PlainText>>());
    let mut actions = Vec::new();
    pointer_event(
        &mut editor,
        &mut tree,
        &node,
        &renderer,
        (
            mouse::Event::CursorMoved {
                position: Point::new(30.0, 30.0),
            },
            Point::new(30.0, 30.0),
        ),
        &viewport,
        &mut actions,
    );
    assert!(matches!(actions.as_slice(), [Action::ClearSelection]));
}

#[test]
fn admitted_drag_and_scrollbar_grabs_settle_outside_the_viewport() {
    let renderer = headless_renderer();
    let size = Size::new(600.0, 200.0);
    for kind in 0..3 {
        let source = format!("{}\n", "wide text ".repeat(150)).repeat(100);
        let content = Content::with_text(&source);
        let mut editor = wheel_editor(&content, Wrapping::None);
        let mut tree =
            widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
        let node = editor.layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size));
        let geometry = editor.scroll_geometry(node.bounds());
        let (start, outside, viewport) = match kind {
            0 => (
                Point::new(30.0, 30.0),
                Point::new(400.0, 60.0),
                Rectangle::with_size(Size::new(250.0, 200.0)),
            ),
            1 => (
                geometry.thumb.center(),
                Point::new(geometry.track.center_x(), 180.0),
                Rectangle::with_size(Size::new(600.0, 100.0)),
            ),
            _ => {
                let horizontal = geometry.horizontal.expect("wide content has a thumb");
                (
                    horizontal.thumb.center(),
                    Point::new(500.0, horizontal.track.center_y()),
                    Rectangle::with_size(Size::new(250.0, 200.0)),
                )
            }
        };
        assert!(viewport.contains(start));
        assert!(!viewport.contains(outside));
        let mut actions = Vec::new();
        assert!(pointer_event(
            &mut editor,
            &mut tree,
            &node,
            &renderer,
            (mouse::Event::ButtonPressed(mouse::Button::Left), start),
            &viewport,
            &mut actions,
        ));
        actions.clear();
        let before_horizontal = content.0.borrow().horizontal;
        pointer_event(
            &mut editor,
            &mut tree,
            &node,
            &renderer,
            (mouse::Event::CursorMoved { position: outside }, outside),
            &viewport,
            &mut actions,
        );
        let state = tree.state.downcast_ref::<State<highlighter::PlainText>>();
        match kind {
            0 => assert!(matches!(actions.as_slice(), [Action::Drag(_)])),
            1 => {
                assert!(state.scrollbar_grab.is_some());
                assert!(
                    matches!(state.scrollbar_target, Some(ScrollTarget::Fraction { fraction, .. }) if fraction > 0.0)
                );
            }
            _ => {
                assert!(state.horizontal_grab.is_some());
                assert!(content.0.borrow().horizontal > before_horizontal);
            }
        }
        pointer_event(
            &mut editor,
            &mut tree,
            &node,
            &renderer,
            (mouse::Event::ButtonReleased(mouse::Button::Left), outside),
            &viewport,
            &mut actions,
        );
        let state = tree.state.downcast_ref::<State<highlighter::PlainText>>();
        assert!(state.drag_click.is_none());
        assert!(state.scrollbar_grab.is_none());
        assert!(state.horizontal_grab.is_none());
    }
}

#[test]
fn completion_and_hover_overlays_follow_the_scrolled_pane() {
    let renderer = headless_renderer();
    let content: Content = Content::with_text("fn main() {}\n");
    let viewport = Rectangle::new(Point::ORIGIN, Size::new(420.0, 300.0));
    for at in [None, Some(Position { line: 0, column: 3 })] {
        let mut editor: TextEditor<'_, highlighter::PlainText, ()> = TextEditor::new(&content)
            .size(16.0)
            .height(Length::Fill)
            .popup(Some(cosmic::widget::text("Native result").into()), at);
        let mut tree =
            widget::Tree::new(&editor as &dyn Widget<(), cosmic::Theme, cosmic::Renderer>);
        let node = editor
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            )
            .move_to(Point::new(1000.0, 40.0));
        let mut popup = editor
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::new(-900.0, 0.0),
            )
            .expect("the translated pane's visible anchor must retain its popup");
        let popup_layout = popup.as_overlay_mut().layout(&renderer, viewport.size());
        assert!(viewport.contains(popup_layout.bounds().position()));
        assert!(popup_layout.bounds().x >= 100.0);
        drop(popup);
        assert!(
            editor
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_none(),
            "an offscreen pane must not raise a popup"
        );
    }
}

/// The viewport every wheel test lays out and points its cursor into.
const WHEEL_VIEWPORT: Size = Size {
    width: 260.0,
    height: 200.0,
};

/// Drives the real widget so the assertions read the offset the editor
/// will draw and the scroll it asked the application to perform, rather
/// than any intermediate the conversion happens to keep.
fn wheel_editor<'a>(
    content: &'a Content,
    wrapping: Wrapping,
) -> TextEditor<'a, highlighter::PlainText, Action> {
    TextEditor::new(content)
        .font(cosmic::iced::Font::MONOSPACE)
        .size(16.0)
        .wrapping(wrapping)
        .height(Length::Fill)
        .on_action(|action| action)
}

/// What the editor of `content` answers to `event` with the pointer at `x` in
/// its first line, once `content` has done it.
fn perform_event(
    content: &mut Content,
    tree: &mut widget::Tree,
    renderer: &cosmic::Renderer,
    x: f32,
    event: Event,
) -> Vec<Action> {
    let viewport = Rectangle::with_size(WHEEL_VIEWPORT);
    let mut published = Vec::new();
    {
        let mut editor = wheel_editor(content, Wrapping::None);
        let node = editor.layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        editor.update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(x, 12.0)),
            renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut published),
            &viewport,
        );
    }
    for action in &published {
        content.perform(action.clone());
    }
    published
}

fn wheel_editor_tree(content: &Content) -> widget::Tree {
    let editor = wheel_editor(content, Wrapping::None);
    widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>)
}

#[test]
fn shift_and_a_click_extend_the_selection() {
    use cosmic::iced::keyboard::Modifiers;

    let renderer = headless_renderer();
    let (start, end) = (1.0, WHEEL_VIEWPORT.width - 40.0);
    let modified = |held| Event::Keyboard(keyboard::Event::ModifiersChanged(held));
    let pressed = || Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let released = || Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    let moved = |x| {
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(x, 12.0),
        })
    };
    let mut content = Content::with_text("one line");
    let mut tree = wheel_editor_tree(&content);
    let mut send = |x, event| {
        let actions = perform_event(&mut content, &mut tree, &renderer, x, event);
        (actions, content.selection())
    };

    send(start, pressed());
    send(start, released());
    send(start, modified(Modifiers::SHIFT));
    // The second press soon after the first is no double click.
    for _ in 0..2 {
        let (actions, selected) = send(end, pressed());
        assert!(matches!(actions[..], [Action::Drag(_)]), "{actions:?}");
        assert_eq!(selected.as_deref(), Some("one line"));
        send(end, released());
    }

    // Held, it goes on as a drag.
    send(end, pressed());
    assert_eq!(send(start, moved(start)).1, None);
    assert_eq!(send(end, moved(end)).1.as_deref(), Some("one line"));
    send(end, released());

    send(end, modified(Modifiers::empty()));
    let (actions, selected) = send(end, pressed());
    assert!(matches!(actions[..], [Action::Click(_)]), "{actions:?}");
    assert_eq!(selected, None);
}

/// Every point of a word selects it, its outer letters' outer halves too,
/// where the caret lands on the word's edge.
#[test]
fn a_double_click_takes_only_the_word_under_it() {
    let renderer = headless_renderer();
    let mut carets = std::collections::BTreeSet::new();
    for x in (1..130).step_by(2).map(|x| x as f32) {
        let mut content = Content::with_text("foo bar");
        let mut tree = wheel_editor_tree(&content);
        // A press too late to be the second of a double click is a first.
        let doubled = (0..20).any(|_| {
            let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
            let actions = perform_event(&mut content, &mut tree, &renderer, x, press);
            matches!(actions[..], [Action::SelectWord])
        });
        assert!(doubled, "at {x}");
        let caret = content.cursor().position.column;
        let word = if caret <= 3 { "foo" } else { "bar" };
        assert_eq!(content.selection().as_deref(), Some(word), "at {caret}");
        carets.insert(caret);
    }
    assert!(carets.contains(&3) && carets.contains(&4), "{carets:?}");
}

/// Sweeping the pointer across text publishes nothing until it rests on
/// one character for the dwell: a hover that never reached the
/// application needs no ending, and each published message costs the
/// application an update. Moving off a published hover ends it once.
#[test]
fn only_a_published_hover_is_ended_when_the_pointer_moves_on() {
    #[derive(Debug, Clone, PartialEq)]
    enum Probe {
        Edit,
        Hover(Option<Position>),
    }
    let renderer = headless_renderer();
    let content = Content::with_text(&"abcdefghij".repeat(4));
    let mut editor = TextEditor::new(&content)
        .font(cosmic::iced::Font::MONOSPACE)
        .size(16.0)
        .wrapping(Wrapping::None)
        .height(Length::Fill)
        .on_action(|_| Probe::Edit)
        .on_hover(Probe::Hover);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Probe, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let deliver = |editor: &mut TextEditor<'_, highlighter::PlainText, Probe>,
                   tree: &mut widget::Tree,
                   event: Event,
                   at: Point| {
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        editor.update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
        published
    };
    let moved = |x: f32| {
        (
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, 12.0),
            }),
            Point::new(x, 12.0),
        )
    };
    let mut swept = Vec::new();
    for step in 0..12 {
        let (event, at) = moved(20.0 + step as f32 * 9.0);
        swept.extend(deliver(&mut editor, &mut tree, event, at));
    }
    assert_eq!(swept, [], "a sweep that never dwells publishes nothing");

    let (_, rest) = moved(20.0 + 11.0 * 9.0);
    let dwelt = deliver(
        &mut editor,
        &mut tree,
        Event::Window(window::Event::RedrawRequested(
            Instant::now() + Duration::from_secs(1),
        )),
        rest,
    );
    assert!(
        matches!(dwelt.as_slice(), [Probe::Hover(Some(_))]),
        "a dwell publishes the hover: {dwelt:?}"
    );

    let (event, at) = moved(20.0);
    assert_eq!(
        deliver(&mut editor, &mut tree, event, at),
        [Probe::Hover(None)],
        "moving off a published hover ends it"
    );
    let (event, at) = moved(20.0 + 6.0 * 9.0);
    assert_eq!(
        deliver(&mut editor, &mut tree, event, at),
        [],
        "the hover it ended was the only one published"
    );
}

/// A popup anchored in the text, such as a diagnostic the keyboard
/// opened, is still dismissed by the pointer moving on, though the
/// editor never published a hover of its own.
#[test]
fn moving_the_pointer_still_dismisses_an_anchored_popup() {
    #[derive(Debug, Clone, PartialEq)]
    enum Probe {
        Edit,
        Hover(Option<Position>),
    }
    let renderer = headless_renderer();
    let content = Content::with_text(&"abcdefghij".repeat(4));
    let mut editor = TextEditor::new(&content)
        .font(cosmic::iced::Font::MONOSPACE)
        .size(16.0)
        .wrapping(Wrapping::None)
        .height(Length::Fill)
        .on_action(|_| Probe::Edit)
        .on_hover(Probe::Hover)
        .popup(
            Some(cosmic::widget::text("A diagnostic").into()),
            Some(Position { line: 0, column: 2 }),
        );
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Probe, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let mut published = Vec::new();
    // Past the gutter, and characters apart, so the second move leaves
    // the first's hover.
    for x in [60.0, 100.0] {
        let at = Point::new(x, 12.0);
        let mut shell = Shell::new(&mut published);
        editor.update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
    }
    assert_eq!(published, [Probe::Hover(None)]);
}

/// The pointer reaching for a popup's controls crosses the gap beneath
/// the anchor's line, where it reads the next line's text, then rests on
/// the popup, where the editor's cursor levitates: neither ends the
/// hover, and text beside them still does.
#[test]
fn the_pointer_reaches_a_popup_across_the_gap_below_its_line() {
    #[derive(Debug, Clone, PartialEq)]
    enum Probe {
        Edit,
        Hover(Option<Position>),
    }
    let renderer = headless_renderer();
    let content = Content::with_text(&format!("{}\n", "abcdefghij".repeat(4)).repeat(6));
    let mut editor = TextEditor::new(&content)
        .font(cosmic::iced::Font::MONOSPACE)
        .size(16.0)
        .wrapping(Wrapping::None)
        .height(Length::Fill)
        .on_action(|_| Probe::Edit)
        .on_hover(Probe::Hover)
        .popup(
            Some(cosmic::widget::text("Symbol information").into()),
            Some(Position { line: 0, column: 4 }),
        );
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Probe, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let popup = {
        let mut overlay = editor
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &bounds,
                Vector::ZERO,
            )
            .expect("the anchored popup is on screen");
        overlay
            .as_overlay_mut()
            .layout(&renderer, WHEEL_VIEWPORT)
            .bounds()
    };
    // Over the popup the runtime hands the editor a levitating cursor,
    // since the overlay above it owns the pointer there.
    let move_to = |editor: &mut TextEditor<'_, highlighter::PlainText, Probe>,
                   tree: &mut widget::Tree,
                   at: Point| {
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        editor.update(
            tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Layout::new(&node),
            if popup.contains(at) {
                mouse::Cursor::Levitating(at)
            } else {
                mouse::Cursor::Available(at)
            },
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
        published
    };
    let x = popup.x + 6.0;
    // On the anchor's line, then down through the gap into the popup.
    let mut published = Vec::new();
    for at in [
        Point::new(x, popup.y - 10.0),
        Point::new(x, popup.y - 2.0),
        Point::new(x, popup.y + 4.0),
        Point::new(popup.x + popup.width - 4.0, popup.y + 4.0),
    ] {
        published.extend(move_to(&mut editor, &mut tree, at));
    }
    assert_eq!(published, [], "the popup stayed open on the way to it");
    // Text beside the popup still dismisses it.
    assert_eq!(
        move_to(
            &mut editor,
            &mut tree,
            Point::new(popup.x - 20.0, popup.y + popup.height + 10.0)
        ),
        [Probe::Hover(None)]
    );
}

/// A hover the pointer opened stays while the pointer crosses other text
/// toward its popup, as a diagonal path to a control at the popup's far
/// edge does; resting on other text replaces it, and leaving the text
/// ends it.
#[test]
fn a_shown_hover_waits_for_the_pointer_to_rest_before_it_is_replaced() {
    #[derive(Debug, Clone, PartialEq)]
    enum Probe {
        Edit,
        Hover(Option<Position>),
    }
    let renderer = headless_renderer();
    let content = Content::with_text(&format!("{}\n", "abcdefghij".repeat(4)).repeat(6));
    let mut editor = TextEditor::new(&content)
        .font(cosmic::iced::Font::MONOSPACE)
        .size(16.0)
        .wrapping(Wrapping::None)
        .height(Length::Fill)
        .on_action(|_| Probe::Edit)
        .on_hover(Probe::Hover)
        .popup(
            Some(cosmic::widget::text("Symbol information").into()),
            Some(Position { line: 0, column: 4 }),
        );
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Probe, cosmic::Theme, cosmic::Renderer>);
    let node = editor.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let popup = {
        let mut overlay = editor
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &bounds,
                Vector::ZERO,
            )
            .expect("the anchored popup is on screen");
        overlay
            .as_overlay_mut()
            .layout(&renderer, WHEEL_VIEWPORT)
            .bounds()
    };
    let deliver = |editor: &mut TextEditor<'_, highlighter::PlainText, Probe>,
                   tree: &mut widget::Tree,
                   event: Event,
                   at: Point| {
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        editor.update(
            tree,
            &event,
            Layout::new(&node),
            if popup.contains(at) {
                mouse::Cursor::Levitating(at)
            } else {
                mouse::Cursor::Available(at)
            },
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
        published
    };
    let moved = |at: Point| Event::Mouse(mouse::Event::CursorMoved { position: at });
    let dwelt = |seconds: u64| {
        Event::Window(window::Event::RedrawRequested(
            Instant::now() + Duration::from_secs(seconds),
        ))
    };
    let word = Point::new(popup.x + 2.0, popup.y - 12.0);
    assert_eq!(deliver(&mut editor, &mut tree, moved(word), word), []);
    let opened = deliver(&mut editor, &mut tree, dwelt(1), word);
    assert!(
        matches!(opened.as_slice(), [Probe::Hover(Some(_))]),
        "{opened:?}"
    );

    // Along the line and down to the popup's far corner.
    let mut crossed = Vec::new();
    for step in 1..=8 {
        let at = Point::new(
            word.x + (popup.width - 6.0) * step as f32 / 8.0,
            word.y + (popup.y + 6.0 - word.y) * step as f32 / 8.0,
        );
        crossed.extend(deliver(&mut editor, &mut tree, moved(at), at));
    }
    let corner = Point::new(popup.x + popup.width - 4.0, popup.y + 6.0);
    crossed.extend(deliver(&mut editor, &mut tree, dwelt(5), corner));
    assert_eq!(crossed, [], "the popup stayed for the pointer to reach");

    // Resting on other text replaces the hover; leaving the text ends it.
    let other = Point::new(popup.x - 20.0, popup.y + popup.height + 10.0);
    assert_eq!(deliver(&mut editor, &mut tree, moved(other), other), []);
    let replaced = deliver(&mut editor, &mut tree, dwelt(10), other);
    assert!(
        matches!(replaced.as_slice(), [Probe::Hover(Some(_))]),
        "{replaced:?}"
    );
    let outside = Point::new(WHEEL_VIEWPORT.width + 50.0, 12.0);
    assert_eq!(
        deliver(&mut editor, &mut tree, moved(outside), outside),
        [Probe::Hover(None)]
    );
}

/// The horizontal range follows the widest line anyone has looked at: it
/// survives scrolling away and edits elsewhere, and goes with the line.
#[test]
fn the_horizontal_range_goes_when_its_widest_line_does() {
    let renderer = headless_renderer();
    let range = |content: &Content| {
        let mut widget = wheel_editor(content, Wrapping::None);
        let mut tree =
            widget::Tree::new(&widget as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
        widget.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
        );
        widget
            .scroll_geometry(Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT))
            .horizontal
            .map(|scroll| scroll.maximum)
    };
    let at = |line, column| Position { line, column };
    let wide = "abcdefghij".repeat(30);
    let mut content = Content::with_text(&format!("one\ntwo\n{wide}\n{}", "short\n".repeat(400)));
    let full = range(&content).expect("a wide line on screen can be panned to");

    // Edits beside and above the wide line leave its range alone, including
    // once it is far off screen and nothing would measure it again.
    content.replace_range_with_breaks(at(1, 0), at(1, 3), "2", &[]);
    assert_eq!(range(&content), Some(full));
    content.set_cursor(Cursor {
        position: at(390, 0),
        selection: None,
    });
    assert_eq!(range(&content), Some(full));
    content.replace_range_with_breaks(at(0, 0), at(0, 0), "zero\nhalf\n", &[]);
    content.replace_range_with_breaks(at(392, 0), at(392, 5), "", &[]);
    assert_eq!(range(&content), Some(full));
    content.replace_range_with_breaks(at(0, 0), at(2, 0), "", &[]);
    assert_eq!(range(&content), Some(full));

    // Shortened, it is measured again; deleted, it leaves no range and no
    // offset into empty space.
    content.replace_range_with_breaks(at(2, 0), at(2, 100), "", &[]);
    let shorter = range(&content).expect("the rest of the line is still wide");
    assert!(shorter < full, "{shorter} < {full}");
    content.replace_range_with_breaks(at(2, 0), at(3, 0), "", &[]);
    assert_eq!(range(&content), None);
    assert_eq!(content.scroll_position().horizontal, 0.0);
}

#[test]
fn shift_wheel_pans_the_unwrapped_canvas_to_both_bounds() {
    let renderer = headless_renderer();
    let content = Content::with_text(&"abcdefghij".repeat(30));
    let mut widget = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&widget as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let node = widget.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let mut published = Vec::new();
    let feed = |widget: &mut TextEditor<'_, highlighter::PlainText, Action>,
                tree: &mut widget::Tree,
                published: &mut Vec<Action>,
                event: Event| {
        let mut clipboard = cosmic::iced::advanced::clipboard::Null;
        let mut shell = Shell::new(published);
        widget.update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(100.0, 100.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &bounds,
        );
    };
    let wheel = |delta| Event::Mouse(mouse::Event::WheelScrolled { delta });
    let modifiers = |modifiers| Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers));
    let vertical = |published: &Vec<Action>| match published.last() {
        Some(Action::Scroll { lines }) => *lines,
        other => panic!("a wheel over the editor must publish a scroll, got {other:?}"),
    };

    assert_eq!(content.scroll_position().horizontal, 0.0);
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        modifiers(keyboard::Modifiers::SHIFT),
    );
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 }),
    );
    assert_eq!(content.scroll_position().horizontal, 60.0);
    assert_eq!(vertical(&published), 0);

    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 }),
    );
    assert_eq!(
        content.scroll_position().horizontal,
        0.0,
        "Shift must pan both ways"
    );

    // A real horizontal component wins outright, so a diagonal lands on
    // its own `x` rather than a sum. `interaction::wheel_as_horizontal`
    // documents why: summing cancels an opposite-sign diagonal exactly.
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Pixels { x: -8.0, y: -4.0 }),
    );
    assert_eq!(content.scroll_position().horizontal, 8.0);

    // The gesture a sum would discard. Opposite-sign components must still
    // pan by `x`, never cancel to a dead gesture.
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Pixels { x: -6.0, y: 6.0 }),
    );
    assert_eq!(
        content.scroll_position().horizontal,
        14.0,
        "an opposite-sign diagonal must not cancel itself"
    );

    // High-resolution deltas stay continuous instead of quantizing to a
    // wheel notch or a line.
    for _ in 0..4 {
        feed(
            &mut widget,
            &mut tree,
            &mut published,
            wheel(mouse::ScrollDelta::Pixels { x: 0.0, y: -0.5 }),
        );
    }
    assert_eq!(content.scroll_position().horizontal, 16.0);

    // The wheel must stop exactly where a thumb dragged to the end of its
    // track stops, so the two routes cannot disagree about the canvas.
    let maximum = widget
        .scroll_geometry(bounds)
        .horizontal
        .expect("a long unwrapped line must be pannable")
        .maximum;
    assert!(maximum > 0.0);
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Pixels {
            x: 0.0,
            y: -100_000.0,
        }),
    );
    assert_eq!(content.scroll_position().horizontal, maximum);
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Pixels {
            x: 0.0,
            y: 100_000.0,
        }),
    );
    assert_eq!(content.scroll_position().horizontal, 0.0);

    // Releasing Shift restores plain vertical scrolling, and the wheel's
    // own horizontal delta keeps panning without a modifier.
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        modifiers(keyboard::Modifiers::default()),
    );
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 }),
    );
    assert_eq!(content.scroll_position().horizontal, 0.0);
    assert!(vertical(&published) > 0);
    feed(
        &mut widget,
        &mut tree,
        &mut published,
        wheel(mouse::ScrollDelta::Lines { x: -1.0, y: 0.0 }),
    );
    assert_eq!(content.scroll_position().horizontal, 60.0);
    assert_eq!(vertical(&published), 0);
}

/// A pane that narrows (a sidebar opening, a split, the window settling
/// on its size) keeps no horizontal track for the width it used to have:
/// only a line wider than the editor overflows it. Issue #5785.
#[test]
fn narrowing_the_editor_leaves_no_overflow_behind() {
    let renderer = headless_renderer();
    let lay_out = |editor: &mut TextEditor<'_, highlighter::PlainText, Action>,
                   tree: &mut widget::Tree,
                   width: f32| {
        let size = Size::new(width, 200.0);
        editor.layout(tree, &renderer, &layout::Limits::new(Size::ZERO, size));
        editor
            .scroll_geometry(Rectangle::with_size(size))
            .horizontal
            .map(|scroll| scroll.maximum)
    };

    let content = Content::with_text("fn short() {}\n".repeat(20).as_str());
    let mut editor = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    assert_eq!(lay_out(&mut editor, &mut tree, 900.0), None);
    assert_eq!(
        lay_out(&mut editor, &mut tree, 896.0),
        None,
        "a few pixels of lost width must not become a scroll range"
    );
    assert_eq!(lay_out(&mut editor, &mut tree, 400.0), None);

    // A line that really is wider than the editor still overflows it,
    // and by no more than that line.
    let content = Content::with_text(&format!("{}\nshort\n", "wide ".repeat(40)));
    let mut editor = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    assert_eq!(lay_out(&mut editor, &mut tree, 2000.0), None);
    let narrow = lay_out(&mut editor, &mut tree, 400.0).expect("the wide line overflows");
    let narrower = lay_out(&mut editor, &mut tree, 300.0).expect("the wide line overflows");
    assert!(
        (narrower - narrow - 100.0).abs() < 0.5,
        "the range is the line's overflow: {narrow} at 400, {narrower} at 300"
    );

    // Scrolled to the end of that line, then widened: the range shrinks to
    // what still overflows, and the offset with it.
    let line = narrow + 400.0;
    lay_out(&mut editor, &mut tree, 400.0);
    let bounds = Rectangle::with_size(Size::new(400.0, 200.0));
    assert!(editor.pan_horizontally(bounds, f32::MAX / 4.0));
    assert!((content.0.borrow().horizontal - narrow).abs() < 0.5);
    let wider = lay_out(&mut editor, &mut tree, line - 100.0).expect("100px still overflow");
    assert!(
        (wider - 100.0).abs() < 0.5,
        "widening keeps only the real overflow, not the old offset: {wider}"
    );
    assert!((content.0.borrow().horizontal - wider).abs() < 0.5);
    assert_eq!(lay_out(&mut editor, &mut tree, line + 100.0), None);
    assert_eq!(content.0.borrow().horizontal, 0.0);

    // A smaller font narrows every line, so the width measured at the
    // larger one must not linger as overflow.
    let content = Content::with_text(&format!("{}\n", "wide ".repeat(40)));
    let mut editor = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&editor as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    assert!(lay_out(&mut editor, &mut tree, 1200.0).is_some());
    let mut editor = editor.size(8.0);
    assert_eq!(lay_out(&mut editor, &mut tree, 1200.0), None);
}

#[test]
fn wrapped_documents_gain_no_horizontal_range_from_the_wheel() {
    let renderer = headless_renderer();
    let content = Content::with_text(&"wrapped words ".repeat(200));
    let mut widget = wheel_editor(&content, Wrapping::Word);
    let mut tree =
        widget::Tree::new(&widget as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let node = widget.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    assert!(
        widget.scroll_geometry(bounds).horizontal.is_none(),
        "wrapped text has no canvas to pan"
    );
    let mut published = Vec::new();
    for event in [
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::SHIFT,
        )),
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -120.0 },
        }),
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: -120.0, y: 0.0 },
        }),
    ] {
        let mut clipboard = cosmic::iced::advanced::clipboard::Null;
        let mut shell = Shell::new(&mut published);
        widget.update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(100.0, 100.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &bounds,
        );
        assert_eq!(content.scroll_position().horizontal, 0.0);
    }
    // A wrapped buffer has no canvas, so the redirect has nowhere to go -
    // and a gesture the user modified onto the horizontal axis must then
    // do nothing at all rather than move the document vertically.
    assert_eq!(
        published
            .iter()
            .filter_map(|action| match action {
                Action::Scroll { lines } => Some(*lines),
                _ => None,
            })
            .sum::<i32>(),
        0,
        "Shift+wheel must never scroll vertically, even with nothing to pan"
    );
}

/// A high-resolution trackpad reports a small nonzero `x` on a drag that is
/// plainly vertical. Testing the horizontal component for exact zero would
/// hand the whole gesture to that jitter, panning by a fraction of a pixel
/// while the vertical delta was discarded.
#[test]
fn a_mostly_vertical_trackpad_drag_still_pans_by_its_dominant_axis() {
    let renderer = headless_renderer();
    let content = Content::with_text(&"abcdefghij".repeat(30));
    let mut widget = wheel_editor(&content, Wrapping::None);
    let mut tree =
        widget::Tree::new(&widget as &dyn Widget<Action, cosmic::Theme, cosmic::Renderer>);
    let bounds = Rectangle::new(Point::ORIGIN, WHEEL_VIEWPORT);
    let node = widget.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, WHEEL_VIEWPORT),
    );
    let mut published = Vec::new();
    for event in [
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::SHIFT,
        )),
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: -0.4, y: -40.0 },
        }),
    ] {
        let mut clipboard = cosmic::iced::advanced::clipboard::Null;
        let mut shell = Shell::new(&mut published);
        widget.update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(100.0, 100.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &bounds,
        );
    }
    assert_eq!(
        content.scroll_position().horizontal,
        40.0,
        "the dominant axis decides the pan, not a nonzero test on x"
    );
}

#[test]
fn a_selection_search_window_ending_inside_a_character_still_finds_it() {
    // A word selection reports only the point it was made at; the search
    // for its span looks the selection's length in bytes past that
    // point, which here ends inside the three-byte dash.
    let text = "ab\u{2014}\n";
    let mut content: Content = Content::with_text(text);
    content.set_cursor(Cursor {
        position: Position { line: 0, column: 1 },
        selection: None,
    });
    content.perform(Action::SelectWord);
    assert_eq!(content.selection().as_deref(), Some("ab"));
    assert_eq!(
        content.selected_cursor(),
        Cursor {
            position: Position { line: 0, column: 2 },
            selection: Some(Position { line: 0, column: 0 }),
        }
    );
}

/// Every kind of edit the native buffer performs, at random places and
/// over random selections, is recorded exactly: undoing the whole
/// history reproduces the original bytes, including mixed line endings,
/// and redoing it reproduces the final ones.
#[test]
fn recorded_native_edits_undo_and_redo_byte_for_byte() {
    use history::{EditKind, History, Replay};
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound.max(1) as u64) as usize
    };
    let original = "fn main() {\r\n    let é = 1;\n\n\tprintln!(\"漢字\");\r\n}\n";
    let native_lines = |content: &Content| {
        (0..content.line_count())
            .map(|index| {
                let line = content.line(index).unwrap();
                (line.text.into_owned(), line.ending)
            })
            .collect::<Vec<_>>()
    };
    let start = Instant::now();
    for round in 0..60 {
        let mut content: Content = Content::with_text(original);
        let original_lines = native_lines(&content);
        let mut history = History::default();
        for step in 0..30 {
            let lines = content.line_count();
            let pick = |line: usize, column: usize, content: &Content| {
                let line = line % lines;
                let text = content.line(line).unwrap().text.into_owned();
                let mut column = column % (text.len() + 1);
                while !text.is_char_boundary(column) {
                    column -= 1;
                }
                Position { line, column }
            };
            // Half the time the caret moves, which seals the step the way
            // the editor does; otherwise the edit continues from where the
            // last one left it and may coalesce into its step.
            if step == 0 || next(2) == 0 {
                let position = pick(next(lines), next(40), &content);
                let selection = (next(3) == 0).then(|| pick(next(lines), next(40), &content));
                content.set_cursor(Cursor {
                    position,
                    selection,
                });
                history.seal();
            }
            let selection = content.cursor().selection;
            // Unindent runs with the caret anywhere, including inside
            // the indentation, where cosmic-text 0.19 used to underflow
            // (vendor/cosmic-text/LOCAL_CHANGES.md).
            let edit = match next(8) {
                0 | 1 => Edit::Insert(['a', ' ', 'é', '漢', '\t', 'z'][next(6)]),
                2 => Edit::Enter,
                3 => Edit::Backspace,
                4 => Edit::Delete,
                5 => Edit::Paste(Arc::new(
                    ["x", "two\nlines", "crlf\r\nend", "\n", "tab\t"][next(5)].to_owned(),
                )),
                6 => Edit::Unindent,
                _ => Edit::Indent,
            };
            let kind = match &edit {
                Edit::Insert(_) | Edit::Enter => EditKind::Insert,
                Edit::Backspace if selection.is_none() => EditKind::DeleteBackward,
                Edit::Delete if selection.is_none() => EditKind::DeleteForward,
                _ => EditKind::Other,
            };
            let now = start + Duration::from_millis((round * 100_000 + step * 200) as u64);
            if let Some(edit) = content.perform_edit(edit) {
                history.record(edit.change, kind, edit.before, content.cursor(), now);
            }
            assert_eq!(
                content.text_snapshot().text().as_ref(),
                content.text(),
                "snapshot round {round} step {step}"
            );
            assert_eq!(content.text_len(), content.text().len());
        }
        let last = content.text();
        let last_lines = native_lines(&content);
        while history.undo(&mut content) == Replay::Applied {
            assert_eq!(content.text_snapshot().text().as_ref(), content.text());
        }
        assert_eq!(content.text(), original, "round {round}");
        assert_eq!(
            native_lines(&content),
            original_lines,
            "native undo, round {round}"
        );
        while history.redo(&mut content) == Replay::Applied {
            assert_eq!(content.text_snapshot().text().as_ref(), content.text());
        }
        assert_eq!(content.text(), last, "round {round}");
        assert_eq!(
            native_lines(&content),
            last_lines,
            "native redo, round {round}"
        );
    }
}

#[test]
fn deleting_lf_then_crlf_preserves_native_line_boundaries_on_replay() {
    use history::{EditKind, History, Replay};
    let original = "a\r\nb\n";
    let mut content: Content = Content::with_text(original);
    let mut history = History::default();
    let cursor = Cursor {
        position: Position { line: 0, column: 1 },
        selection: None,
    };
    content.set_cursor(cursor);
    let now = Instant::now();
    let edit = content.perform_edit(Edit::Enter).unwrap();
    history.record(
        edit.change,
        EditKind::Insert,
        edit.before,
        content.cursor(),
        now,
    );
    content.set_cursor(cursor);
    history.seal();
    for _ in 0..2 {
        let edit = content.perform_edit(Edit::Delete).unwrap();
        history.record(
            edit.change,
            EditKind::DeleteForward,
            edit.before,
            content.cursor(),
            now,
        );
    }
    assert_eq!(content.text(), "ab\n");
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(content.text(), original);
    assert_eq!(history.undo(&mut content), Replay::Empty);
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(content.text(), "ab\n");
}

#[test]
fn replacing_multiple_native_lines_preserves_their_boundaries_on_replay() {
    use history::{EditKind, History, Replay};
    let original = "a\r\nb\n";
    let mut content: Content = Content::with_text(original);
    let mut history = History::default();
    content.set_cursor(Cursor {
        position: Position { line: 0, column: 1 },
        selection: None,
    });
    let now = Instant::now();
    let edit = content.perform_edit(Edit::Enter).unwrap();
    history.record(
        edit.change,
        EditKind::Insert,
        edit.before,
        content.cursor(),
        now,
    );
    content.set_cursor(Cursor {
        position: Position { line: 2, column: 1 },
        selection: Some(Position { line: 0, column: 1 }),
    });
    let edit = content.perform_edit(Edit::Delete).unwrap();
    assert_eq!(edit.change.removed_breaks, [2, 4, 6]);
    history.record(
        edit.change,
        EditKind::Other,
        edit.before,
        content.cursor(),
        now,
    );
    assert_eq!(content.text(), "a\n");
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(content.text(), "a\n\r\nb\n");
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(content.text(), original);
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(content.text(), "a\n");
}

#[test]
fn a_typed_run_is_one_undo_step_that_restores_the_caret() {
    use history::{EditKind, History, Replay};
    let mut content: Content = Content::with_text("let x;\n");
    let mut history = History::default();
    content.set_cursor(Cursor {
        position: Position { line: 0, column: 5 },
        selection: None,
    });
    let now = Instant::now();
    for character in "yz".chars() {
        let edit = content.perform_edit(Edit::Insert(character)).unwrap();
        history.record(
            edit.change,
            EditKind::Insert,
            edit.before,
            content.cursor(),
            now,
        );
    }
    assert_eq!(content.text(), "let xyz;\n");
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(content.text(), "let x;\n");
    assert_eq!(content.cursor().position, Position { line: 0, column: 5 });
    assert_eq!(history.undo(&mut content), Replay::Empty);
    // Backspace at the very start changes nothing and records nothing.
    content.set_cursor(Cursor {
        position: Position { line: 0, column: 0 },
        selection: None,
    });
    assert!(content.perform_edit(Edit::Backspace).is_none());
}

/// Next to a repeated character the before and after texts alone cannot
/// say which copy an edit touched; the caret does, and a run that stays
/// at the caret stays one undo step.
#[test]
fn native_runs_beside_a_repeated_character_are_one_undo_step() {
    use history::{EditKind, History, Replay};
    for (text, column, edits, kind, edited) in [
        (
            "helo\n",
            2,
            vec![Edit::Insert('x'), Edit::Insert('l')],
            EditKind::Insert,
            "hexllo\n",
        ),
        (
            "abbc\n",
            1,
            vec![Edit::Delete, Edit::Delete],
            EditKind::DeleteForward,
            "ac\n",
        ),
        (
            "abbc\n",
            2,
            vec![Edit::Backspace, Edit::Backspace],
            EditKind::DeleteBackward,
            "bc\n",
        ),
    ] {
        let mut content: Content = Content::with_text(text);
        let mut history = History::default();
        let caret = Cursor {
            position: Position { line: 0, column },
            selection: None,
        };
        content.set_cursor(caret);
        let now = Instant::now();
        for edit in edits {
            let edit = content.perform_edit(edit).unwrap();
            history.record(edit.change, kind, edit.before, content.cursor(), now);
        }
        assert_eq!(content.text(), edited);
        assert_eq!(history.undo(&mut content), Replay::Applied);
        assert_eq!(content.text(), text);
        assert_eq!(content.cursor(), caret);
        assert_eq!(history.undo(&mut content), Replay::Empty, "{edited:?}");
    }
}

#[test]
fn undo_reselects_the_whole_word_or_line_a_keystroke_replaced() {
    use history::{EditKind, History};
    for (select, expected) in [
        (Action::SelectWord, "xylophone"),
        (Action::SelectLine, "play the xylophone"),
    ] {
        let mut content: Content = Content::with_text("play the xylophone\nnext\n");
        let mut history = History::default();
        content.set_cursor(Cursor {
            position: Position {
                line: 0,
                column: 12,
            },
            selection: None,
        });
        content.perform(select);
        let edit = content.perform_edit(Edit::Insert('x')).unwrap();
        history.record(
            edit.change,
            EditKind::Insert,
            edit.before,
            content.cursor(),
            Instant::now(),
        );
        history.undo(&mut content);
        assert_eq!(content.text(), "play the xylophone\nnext\n");
        assert_eq!(content.selection().as_deref(), Some(expected));
    }
}

#[test]
fn an_empty_selection_is_never_restored() {
    let mut content: Content = Content::with_text("abc\n");
    let at = Position { line: 0, column: 1 };
    content.set_cursor(Cursor {
        position: at,
        selection: Some(at),
    });
    assert_eq!(content.cursor().selection, None);
    content.perform(Action::Edit(Edit::Backspace));
    assert_eq!(
        content.text(),
        "bc\n",
        "Backspace must delete, not clear a selection"
    );
}

#[test]
fn a_replacement_refuses_text_the_buffer_does_not_hold() {
    use history::EditBuffer;
    let mut content: Content = Content::with_text("one\r\ntwo\n");
    let at = Position { line: 0, column: 2 };
    assert_eq!(
        content.range_end(at, "e\r\nt"),
        Some(Position { line: 1, column: 1 })
    );
    assert_eq!(content.range_end(at, "e\nt"), None);
    assert_eq!(
        content.range_end(at, "e\r\ntwo\n"),
        Some(Position { line: 2, column: 0 })
    );
    assert!(!content.replace(at, "x", "y", &[]));
    assert_eq!(content.text(), "one\r\ntwo\n");
    assert!(content.replace(at, "e\r\ntw", "E", &[]));
    assert_eq!(content.text(), "onEo\n");
}

#[test]
fn history_chords_act_only_in_the_focused_editor() {
    let press = |character: &str, modifiers, focused: bool| KeyPress {
        key: keyboard::Key::Character(character.into()),
        modified_key: keyboard::Key::Character(character.into()),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        modifiers,
        text: None,
        status: if focused {
            Status::Focused { is_hovered: false }
        } else {
            Status::Active
        },
        repeat: false,
        composing: false,
    };
    let ctrl = keyboard::Modifiers::COMMAND;
    let ctrl_shift = keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT;
    assert_eq!(
        history_command(&press("z", ctrl, true)),
        Some(HistoryCommand::Undo)
    );
    assert_eq!(
        history_command(&press("Z", ctrl_shift, true)),
        Some(HistoryCommand::Redo)
    );
    assert_eq!(
        history_command(&press("y", ctrl, true)),
        Some(HistoryCommand::Redo)
    );
    assert_eq!(history_command(&press("z", ctrl, false)), None);
    assert_eq!(
        history_command(&press("z", keyboard::Modifiers::empty(), true)),
        None
    );
    assert_eq!(
        history_command(&press("z", ctrl | keyboard::Modifiers::ALT, true)),
        None
    );
    let backspace = KeyPress {
        key: keyboard::Key::Named(keyboard::key::Named::Backspace),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Backspace),
        ..press("", ctrl, false)
    };
    assert!(
        default_bindings::<()>(backspace, false).is_none(),
        "an unfocused editor must not delete a word typed at another widget"
    );
}

#[test]
fn tab_indents_only_in_the_focused_editor_and_leaves_chords_alone() {
    use keyboard::{Modifiers, key::Named};
    let press = |modifiers, focused: bool| KeyPress {
        key: keyboard::Key::Named(Named::Tab),
        modified_key: keyboard::Key::Named(Named::Tab),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
        modifiers,
        text: Some("\t".into()),
        status: if focused {
            Status::Focused { is_hovered: false }
        } else {
            Status::Active
        },
        repeat: false,
        composing: false,
    };
    assert_eq!(
        indentation_edit(&press(Modifiers::empty(), true)),
        Some(Edit::Indent)
    );
    assert_eq!(
        indentation_edit(&press(Modifiers::SHIFT, true)),
        Some(Edit::Unindent)
    );
    // Unfocused, Tab moves focus through the window as before.
    assert_eq!(indentation_edit(&press(Modifiers::empty(), false)), None);
    for chord in [Modifiers::CTRL, Modifiers::ALT, Modifiers::LOGO] {
        assert_eq!(indentation_edit(&press(chord, true)), None);
        assert_eq!(
            indentation_edit(&press(chord | Modifiers::SHIFT, true)),
            None
        );
    }
    let space = KeyPress {
        key: keyboard::Key::Character(" ".into()),
        ..press(Modifiers::empty(), true)
    };
    assert_eq!(indentation_edit(&space), None);
}

#[test]
fn modified_deletions_reach_as_far_as_the_platforms_text_fields() {
    use keyboard::{Modifiers, key::Named};
    let backspace = keyboard::Key::Named(Named::Backspace);
    let delete = keyboard::Key::Named(Named::Delete);
    let word = if cfg!(target_os = "macos") {
        Modifiers::ALT
    } else {
        Modifiers::CTRL
    };
    assert_eq!(
        deletion_motion(word, &backspace),
        Some(Motion::PreviousWord)
    );
    assert_eq!(deletion_motion(word, &delete), Some(Motion::NextWord));
    assert_eq!(deletion_motion(word | Modifiers::SHIFT, &backspace), None);
    assert_eq!(deletion_motion(Modifiers::empty(), &backspace), None);
    assert_eq!(
        deletion_motion(word, &keyboard::Key::Character("w".into())),
        None
    );
    let line = deletion_motion(Modifiers::LOGO, &backspace);
    if cfg!(target_os = "macos") {
        assert_eq!(line, Some(Motion::Home));
        assert_eq!(deletion_motion(Modifiers::LOGO, &delete), Some(Motion::End));
        // Control+Backspace is a terminal habit, not a Mac text chord.
        assert_eq!(deletion_motion(Modifiers::CTRL, &backspace), None);
    } else {
        assert_eq!(line, None);
    }

    let focused = |named, modifiers| KeyPress {
        key: keyboard::Key::Named(named),
        modified_key: keyboard::Key::Named(named),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        modifiers,
        text: None,
        status: Status::Focused { is_hovered: false },
        repeat: false,
        composing: false,
    };

    // macOS: Option deletes a word, Command deletes to the line boundary,
    // Caps Lock does not interfere, and the binding checks live selection when applied.
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::ALT), false, true),
        Some(Binding::DeleteWordBackward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::ALT), true, true),
        Some(Binding::DeleteWordBackward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Delete, Modifiers::ALT), false, true),
        Some(Binding::DeleteWordForward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::LOGO), false, true),
        Some(Binding::DeleteLineBackward),
    );
    assert_eq!(
        deletion_for::<()>(
            &focused(Named::Backspace, Modifiers::LOGO | Modifiers::CAPS_LOCK),
            false,
            true,
        ),
        Some(Binding::DeleteLineBackward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Delete, Modifiers::LOGO), false, true),
        Some(Binding::DeleteLineForward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::CTRL), false, true),
        None,
    );
    assert_eq!(
        deletion_for::<()>(
            &focused(Named::Backspace, Modifiers::ALT | Modifiers::SHIFT),
            false,
            true,
        ),
        None,
    );

    // Non-macOS: Control deletes a word; Logo/Alt do not.
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::CTRL), false, false),
        Some(Binding::DeleteWordBackward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Delete, Modifiers::CTRL), false, false),
        Some(Binding::DeleteWordForward),
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::LOGO), false, false),
        None,
    );
    assert_eq!(
        deletion_for::<()>(&focused(Named::Backspace, Modifiers::ALT), false, false),
        None,
    );
}

#[test]
fn ceditor_word_deletion_handles_punctuation_spaces_selection_edges_and_undo() {
    use crate::editor_history::{self, EditKind, Replay};
    use cosmic::iced::{
        Event, Length, Size,
        advanced::{clipboard, mouse, widget::operation},
        keyboard::{self, Key, Location, Modifiers, key::Named},
        runtime::{UserInterface, user_interface::Cache},
    };
    use std::time::{Duration, Instant};

    let word_mod = if cfg!(target_os = "macos") {
        Modifiers::ALT
    } else {
        Modifiers::CTRL
    };
    let named_key = |named: Named, modifiers: Modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let editor_id = cosmic::iced::widget::Id::new("ceditor-word-delete-test");
    let bounds = Size::new(480.0, 200.0);
    let mut content = Content::<cosmic::Renderer>::with_text("foo(bar)   baz!");
    content.perform(Action::Move(Motion::DocumentEnd));
    let mut history = editor_history::History::new();
    let start = Instant::now();
    let mut tick = 0u64;
    let mut cache = Cache::new();
    let mut first = true;

    let mut step = |content: &mut Content<cosmic::Renderer>,
                    history: &mut editor_history::History,
                    cache: &mut Cache,
                    first: &mut bool,
                    renderer: &mut cosmic::Renderer,
                    event: Event| {
        let taken = std::mem::take(cache);
        let editor = TextEditor::new(content)
            .id(editor_id.clone())
            .height(Length::Fill)
            .on_action(|action| action)
            .key_binding(|press| default_bindings(press, false));
        let mut ui = UserInterface::build(cosmic::Element::from(editor), bounds, taken, renderer);
        if *first {
            ui.operate(
                renderer,
                &mut operation::focusable::focus::<()>(editor_id.clone()),
            );
            *first = false;
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&event),
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        *cache = ui.into_cache();
        for action in messages {
            match action {
                Action::Edit(edit) => {
                    let selection = content.selection();
                    let kind = match &edit {
                        Edit::Backspace if selection.is_none() => EditKind::DeleteBackward,
                        Edit::Delete if selection.is_none() => EditKind::DeleteForward,
                        _ => EditKind::Other,
                    };
                    tick += 1;
                    let now = start + Duration::from_secs(tick);
                    if let Some(performed) = content.perform_edit(edit) {
                        history.record(
                            performed.change,
                            kind,
                            performed.before,
                            content.cursor(),
                            now,
                        );
                    }
                }
                other => content.perform(other),
            }
        }
    };

    // Ctrl+Backspace after punctuation and spaces: "!" -> "baz" -> ")   " -> "bar".
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Backspace, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "foo(bar)   baz");
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Backspace, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "foo(bar)   ");
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Backspace, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "foo(bar");

    // Undo restores ")   ", redo removes it again.
    assert_eq!(history.undo(&mut content), Replay::Applied);
    assert_eq!(content.text().trim_end_matches('\n'), "foo(bar)   ");
    assert_eq!(history.redo(&mut content), Replay::Applied);
    assert_eq!(content.text().trim_end_matches('\n'), "foo(bar");

    // With an active selection, Ctrl+Backspace deletes only the selection (even though
    // `default_bindings` received `selected = false` — live selection check wins!).
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::ArrowLeft, Modifiers::SHIFT),
    );
    assert_eq!(content.selection().as_deref(), Some("r"));
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Backspace, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "foo(ba");

    // Ctrl+Delete from start deletes "foo" then "(", and at both ends is a no-op.
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Home, Modifiers::empty()),
    );
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Backspace, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "foo(ba");
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Delete, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "(ba");
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::End, Modifiers::empty()),
    );
    step(
        &mut content,
        &mut history,
        &mut cache,
        &mut first,
        &mut renderer,
        named_key(Named::Delete, word_mod),
    );
    assert_eq!(content.text().trim_end_matches('\n'), "(ba");
}

#[test]
fn find_match_quads_coalesce_contiguous_glyphs_and_separate_distinct_runs() {
    fn lay_out(text: &str, width: f32, wrapping: Wrapping) -> NativeEditor {
        let mut editor = NativeEditor::with_text(text);
        editor.update(
            Size::new(width, 200.0),
            cosmic::iced::Font::DEFAULT,
            Pixels(14.0),
            LineHeight::Absolute(Pixels(20.0)),
            wrapping,
            &mut highlighter::PlainText::new(&()),
        );
        editor
    }

    // Single line with two separate multi-character matches ("foobar"),
    // plus a non-matching line.
    let text = "prefix foobar middle foobar suffix\nno hits on this line\nfoobar";
    let editor = lay_out(text, 800.0, Wrapping::None);
    let content = Content::<cosmic::Renderer>::with_text(text);
    let matches = content.find_matches("foobar");
    assert_eq!(matches.len(), 3);
    let text_bounds = Rectangle::new(Point::new(10.0, 20.0), Size::new(800.0, 200.0));

    let mut quads = Vec::new();
    for run in editor.buffer().layout_runs() {
        let mut run_quads = Vec::new();
        emit_find_match_quads(&run, &matches, 0, text_bounds, 0.0, |rect, current| {
            run_quads.push((run.line_i, rect, current));
        });
        if run.line_i == 0 {
            // Two 6-char matches -> exactly 2 coalesced quads (not 12).
            assert_eq!(run_quads.len(), 2);
            assert!(run_quads[0].2, "first match is current");
            assert!(!run_quads[1].2, "second match is not current");
            assert!(
                run_quads[0].1.x + run_quads[0].1.width < run_quads[1].1.x,
                "separate matches on the same line stay separate"
            );
            // Verify coalesced quad bounds match the exact outer extent of
            // the glyphs belonging to each match.
            let first_span: Vec<_> = run
                .glyphs
                .iter()
                .filter(|g| g.start >= 7 && g.end <= 13)
                .collect();
            assert_eq!(first_span.len(), 6);
            let expected_x = text_bounds.x + first_span.first().unwrap().x;
            let expected_right =
                text_bounds.x + first_span.last().unwrap().x + first_span.last().unwrap().w;
            assert!((run_quads[0].1.x - expected_x).abs() < 1e-3);
            assert!(((run_quads[0].1.x + run_quads[0].1.width) - expected_right).abs() < 1e-3);
        } else if run.line_i == 1 {
            assert!(run_quads.is_empty(), "non-matching line emits zero quads");
        } else if run.line_i == 2 {
            assert_eq!(run_quads.len(), 1);
            assert!(!run_quads[0].2);
        }
        quads.extend(run_quads);
    }
    assert_eq!(quads.len(), 3);

    // Adjacent matches with distinct current highlight stay separate.
    let adjacent_text = "foofoo";
    let adjacent_editor = lay_out(adjacent_text, 400.0, Wrapping::None);
    let adjacent_matches =
        Content::<cosmic::Renderer>::with_text(adjacent_text).find_matches("foo");
    assert_eq!(adjacent_matches.len(), 2);
    let mut adjacent_quads = Vec::new();
    for run in adjacent_editor.buffer().layout_runs() {
        emit_find_match_quads(
            &run,
            &adjacent_matches,
            0,
            text_bounds,
            0.0,
            |rect, current| adjacent_quads.push((rect, current)),
        );
    }
    assert_eq!(adjacent_quads.len(), 2);
    assert!(adjacent_quads[0].1);
    assert!(!adjacent_quads[1].1);

    // Wrapped line match emits one coalesced quad per visual segment.
    let wrapped_text = "alpha beta gamma delta epsilon targetword omega";
    let wrapped_editor = lay_out(wrapped_text, 120.0, Wrapping::Word);
    let wrapped_matches =
        Content::<cosmic::Renderer>::with_text(wrapped_text).find_matches("targetword");
    let runs: Vec<_> = wrapped_editor.buffer().layout_runs().collect();
    assert!(runs.len() > 1, "test input must wrap across visual runs");
    let mut wrapped_quads = Vec::new();
    for run in runs {
        emit_find_match_quads(
            &run,
            &wrapped_matches,
            0,
            Rectangle::new(Point::ORIGIN, Size::new(120.0, 200.0)),
            0.0,
            |rect, current| wrapped_quads.push((rect, current)),
        );
    }
    assert_eq!(wrapped_quads.len(), 1);
    assert!(wrapped_quads[0].1);

    // A single logical-line match that wraps across two visual lines emits
    // one coalesced quad per visual segment, both marked current.
    let wrapped_span_text = "alpha beta gamma delta epsilon targetword omega";
    let wrapped_span_editor = lay_out(wrapped_span_text, 120.0, Wrapping::Word);
    let wrapped_span_matches = Content::<cosmic::Renderer>::with_text(wrapped_span_text)
        .find_matches("gamma delta epsilon targetword");
    assert_eq!(wrapped_span_matches.len(), 1);
    let mut wrapped_span_quads = Vec::new();
    for run in wrapped_span_editor.buffer().layout_runs() {
        emit_find_match_quads(
            &run,
            &wrapped_span_matches,
            0,
            Rectangle::new(Point::ORIGIN, Size::new(120.0, 200.0)),
            0.0,
            |rect, current| wrapped_span_quads.push((run.line_top, rect, current)),
        );
    }
    assert!(
        wrapped_span_quads.len() >= 2,
        "wrapped match should emit one coalesced quad per visual row, got {}",
        wrapped_span_quads.len()
    );
    assert!(wrapped_span_quads.iter().all(|(_, _, current)| *current));
    for pair in wrapped_span_quads.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "each wrapped visual row should have at most one coalesced quad"
        );
    }

    // Horizontal clipping trims a partially visible match into one quad.
    let clipped_bounds = Rectangle::new(Point::new(10.0, 20.0), Size::new(30.0, 200.0));
    let clipped_editor = lay_out("foobar", 400.0, Wrapping::None);
    let clipped_matches = Content::<cosmic::Renderer>::with_text("foobar").find_matches("foobar");
    let mut clipped_quads = Vec::new();
    for run in clipped_editor.buffer().layout_runs() {
        emit_find_match_quads(
            &run,
            &clipped_matches,
            0,
            clipped_bounds,
            -8.0,
            |rect, current| clipped_quads.push((rect, current)),
        );
    }
    assert_eq!(clipped_quads.len(), 1);
    assert!(clipped_quads[0].0.x >= clipped_bounds.x);
    assert!(
        clipped_quads[0].0.x + clipped_quads[0].0.width <= clipped_bounds.x + clipped_bounds.width
    );
}

#[test]
fn diagnostics_for_line_windows_single_and_multiline_ranges() {
    let diag = |start_line, start_col, end_line, end_col, severity| Diagnostic {
        start: Position {
            line: start_line,
            column: start_col,
        },
        end: Position {
            line: end_line,
            column: end_col,
        },
        severity,
    };
    // Unsorted mix: file-spanning multi-line diagnostic, nested multi-line
    // diagnostics, and 2,000 single-line diagnostics across lines 0..2000.
    let mut raw = Vec::with_capacity(2005);
    for line in (0..2000).rev() {
        raw.push(diag(line, 1, line, 5, crate::lsp::LspSeverity::Warning));
    }
    raw.push(diag(0, 0, 1999, 10, crate::lsp::LspSeverity::Error));
    raw.push(diag(490, 2, 510, 4, crate::lsp::LspSeverity::Information));
    raw.push(diag(500, 0, 500, 3, crate::lsp::LspSeverity::Hint));
    raw.push(diag(1200, 0, 1205, 8, crate::lsp::LspSeverity::Error));

    let indexed = Diagnostics::new(raw.clone());
    assert_eq!(indexed.len(), raw.len());

    // Compare against brute-force scan across representative visible lines,
    // including boundaries and lines inside multi-line spans.
    for line in [
        0, 1, 489, 490, 500, 510, 511, 1199, 1200, 1203, 1205, 1999, 2500,
    ] {
        let mut expected: Vec<_> = raw
            .iter()
            .filter(|d| d.start.line <= line && d.end.line >= line)
            .map(|d| (d.start, d.end, d.severity))
            .collect();
        expected.sort_by_key(|(s, e, _)| (s.line, s.column, e.line, e.column));

        let mut actual = Vec::new();
        let mut visited_nodes = 0;
        indexed.visit_overlapping_counted(0, indexed.len(), line, &mut visited_nodes, &mut |d| {
            actual.push((d.start, d.end, d.severity));
        });
        assert_eq!(actual, expected, "line {line} mismatch");
        // Even with a 0..=1999 file-spanning diagnostic at index 0, node
        // visits stay O(log D + K) rather than scanning all 2,004 items.
        assert!(
            visited_nodes < 128,
            "expected O(log D + K) visits on line {line}, got {visited_nodes}"
        );
    }
}

#[test]
fn resolve_cosmic_theme_borrows_passed_cosmic_theme_without_global_lookup() {
    let dark = cosmic::Theme::dark();
    let resolved = resolve_cosmic_theme(&dark);
    assert!(matches!(resolved, Cow::Borrowed(ptr) if std::ptr::eq(ptr, &dark)));
}

#[test]
fn text_editor_and_text_input_ignore_extra_modifiers_on_select_all_copy_and_cut() {
    use keyboard::{
        Modifiers,
        key::{Code, Physical},
    };

    let command = Modifiers::COMMAND;
    let other = if cfg!(target_os = "macos") {
        Modifiers::CTRL
    } else {
        Modifiers::LOGO
    };

    let editor_press = |letter: &'static str, code: Code, modifiers: Modifiers| KeyPress {
        key: keyboard::Key::Character(letter.into()),
        modified_key: keyboard::Key::Character(letter.into()),
        physical_key: Physical::Code(code),
        modifiers,
        text: None,
        status: Status::Focused { is_hovered: false },
        repeat: false,
        composing: false,
    };

    for (letter, code, expected) in [
        ("a", Code::KeyA, Binding::<()>::SelectAll),
        ("c", Code::KeyC, Binding::Copy),
        ("x", Code::KeyX, Binding::Cut),
    ] {
        assert_eq!(
            Binding::from_key_press(editor_press(letter, code, command)),
            Some(expected.clone()),
        );
        assert_eq!(
            Binding::from_key_press(editor_press(letter, code, command | Modifiers::CAPS_LOCK)),
            Some(expected),
        );
        for extra in [Modifiers::SHIFT, Modifiers::ALT, other] {
            assert_eq!(
                Binding::<()>::from_key_press(editor_press(letter, code, command | extra)),
                None,
                "editor must leave {letter} with extra modifier {extra:?} alone",
            );
        }
    }

    assert_eq!(
        Binding::<()>::from_key_press(editor_press("v", Code::KeyV, command)),
        Some(Binding::Paste),
    );
    assert_eq!(
        Binding::<()>::from_key_press(editor_press("v", Code::KeyV, command | Modifiers::SHIFT)),
        Some(Binding::Paste),
    );
    assert_eq!(
        Binding::<()>::from_key_press(editor_press("v", Code::KeyV, command | Modifiers::ALT)),
        None,
    );
    assert_eq!(
        Binding::<()>::from_key_press(editor_press("v", Code::KeyV, command | other)),
        None,
    );

    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(300.0, 48.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut element: cosmic::Element<'_, String> =
        cosmic::iced::widget::text_input("Field", "hello world")
            .on_input(|value| value)
            .into();
    let mut tree = widget::Tree::new(element.as_widget());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);

    let mut clipboard = cosmic::iced::advanced::clipboard::Null;
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Layout::new(&node),
        mouse::Cursor::Available(node.bounds().center()),
        &renderer,
        &mut clipboard,
        &mut shell,
        &viewport,
    );

    let mut send_chord = |letter: &'static str, code: Code, modifiers: Modifiers| {
        messages.clear();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(letter.into()),
                modified_key: keyboard::Key::Character(letter.into()),
                physical_key: Physical::Code(code),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            }),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        let captured = shell.is_event_captured();
        (captured, messages.clone())
    };

    for extra in [Modifiers::SHIFT, Modifiers::ALT, other] {
        let (captured, emitted) = send_chord("a", Code::KeyA, command | extra);
        assert!(
            !captured && emitted.is_empty(),
            "text_input must not capture a with extra modifier {extra:?}",
        );
    }

    let (captured, emitted) = send_chord("a", Code::KeyA, command);
    assert!(captured && emitted.is_empty(), "Cmd/Ctrl+A selects all");
    for (letter, code) in [("c", Code::KeyC), ("x", Code::KeyX)] {
        for extra in [Modifiers::SHIFT, Modifiers::ALT, other] {
            let (captured, emitted) = send_chord(letter, code, command | extra);
            assert!(
                !captured && emitted.is_empty(),
                "text_input must not capture {letter} with extra modifier {extra:?} while text is selected",
            );
        }
    }
    let (captured, emitted) = send_chord("c", Code::KeyC, command);
    assert!(captured && emitted.is_empty(), "Cmd/Ctrl+C copies");
    let (captured, emitted) = send_chord("a", Code::KeyA, command | Modifiers::CAPS_LOCK);
    assert!(
        captured && emitted.is_empty(),
        "Caps Lock must not disable Cmd/Ctrl+A"
    );
    let (captured, emitted) = send_chord("x", Code::KeyX, command);
    assert!(
        captured && emitted == [String::new()],
        "Cmd/Ctrl+X cuts the selected text: {emitted:?}",
    );
}

#[test]
fn gutter_line_numbers_cache_across_redraws_and_invalidate_on_size_change() {
    let text: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    let content = Content::with_text(&text);
    let mut editor: TextEditor<'_, highlighter::PlainText, ()> =
        TextEditor::new(&content).size(13.0).height(Length::Fill);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = widget::Tree::new(&editor as &dyn Widget<(), cosmic::Theme, cosmic::Renderer>);
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0));
    let node = editor.layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(600.0, 400.0));
    let theme = cosmic::Theme::dark();

    editor.draw(
        &tree,
        &mut renderer,
        &theme,
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let first_builds = tree
        .state
        .downcast_ref::<State<highlighter::PlainText>>()
        .gutter_cache
        .borrow()
        .builds;
    assert!(first_builds > 0, "first draw shapes visible gutter numbers");

    // Repeated redraw at the same viewport/font/size builds zero new paragraphs.
    editor.draw(
        &tree,
        &mut renderer,
        &theme,
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let second_builds = tree
        .state
        .downcast_ref::<State<highlighter::PlainText>>()
        .gutter_cache
        .borrow()
        .builds;
    assert_eq!(second_builds, first_builds);

    // Changing text size invalidates the cache and reshapes visible numbers.
    let mut resized: TextEditor<'_, highlighter::PlainText, ()> =
        TextEditor::new(&content).size(16.0).height(Length::Fill);
    let resized_node = resized.layout(&mut tree, &renderer, &limits);
    resized.draw(
        &tree,
        &mut renderer,
        &theme,
        &renderer::Style::default(),
        Layout::new(&resized_node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let resized_builds = tree
        .state
        .downcast_ref::<State<highlighter::PlainText>>()
        .gutter_cache
        .borrow()
        .builds;
    assert!(resized_builds > second_builds);
}
