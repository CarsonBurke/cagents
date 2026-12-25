//! Tab, Shift+Tab, Enter and closing brackets in the file editor follow the
//! buffer's indentation (#1078).

use super::*;
use crate::editor_indent::{EditorConfig, Style};
use text_editor::{Action, Cursor, Edit, Position};

fn document(name: &str, text: &str) -> EditorDocument {
    EditorDocument::unlinked(
        PathBuf::from(name),
        text.into(),
        blake3::hash(text.as_bytes()),
        false,
    )
}

fn at(line: usize, column: usize) -> Position {
    Position { line, column }
}

fn place(document: &mut EditorDocument, position: Position, anchor: Option<Position>) {
    document.content.set_cursor(Cursor {
        position,
        selection: anchor,
    });
}

fn edit(document: &mut EditorDocument, edit: Edit) -> Applied {
    document.apply(Action::Edit(edit))
}

fn caret(document: &EditorDocument) -> Position {
    document.content.cursor().position
}

const NESTED: &str = "fn a() {\n    if b {\n        c();\n    }\n}\n";

#[test]
fn tab_inserts_the_indentation_the_file_uses() {
    let mut tabs = document("a.go", "func a() {\n\tb()\n}\n");
    place(&mut tabs, at(1, 0), None);
    edit(&mut tabs, Edit::Indent);
    assert_eq!(tabs.content.text(), "func a() {\n\t\tb()\n}\n");
    assert_eq!(caret(&tabs), at(1, 1));

    let mut two = document("a.yml", "a:\n  b:\n    c: 1\n");
    place(&mut two, at(1, 0), None);
    edit(&mut two, Edit::Indent);
    assert_eq!(two.content.text(), "a:\n    b:\n    c: 1\n");
    // Spaces reach the next stop rather than adding a whole level.
    place(&mut two, at(0, 1), None);
    edit(&mut two, Edit::Indent);
    assert_eq!(two.content.text(), "a :\n    b:\n    c: 1\n");

    // The lines are read when Tab first needs them, not when the file opens.
    let mut lazy = document("a.rs", NESTED);
    assert_eq!(lazy.detected_indentation, None);
    place(&mut lazy, at(2, 8), Some(at(2, 12)));
    edit(&mut lazy, Edit::Indent);
    assert!(lazy.detected_indentation.is_some());
    assert_eq!(
        lazy.content.text(),
        "fn a() {\n    if b {\n            \n    }\n}\n",
        "a selection within one line is replaced, as typing would"
    );
}

#[test]
fn tab_starts_a_makefile_recipe_with_a_tab() {
    let aligned = "SRCS = a.c \\\n    b.c\nall:\n";
    for (name, text) in [
        ("Makefile", "all:\n"),
        ("GNUmakefile", "all:\n"),
        ("rules.mk", "all:\n"),
        // A list aligned with spaces says nothing about recipes.
        ("Makefile", aligned),
        ("Makefile", "SRCS = a.c \\\n    b.c\nx:\n\ty\nall:\n"),
    ] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, name, text);
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("editable fixture");
        };
        place(document, at(text.lines().count(), 0), None);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: Action::Edit(Edit::Indent),
        }));
        assert_eq!(buffer(&runtime), format!("{text}\t"), "{name}");
    }

    // The EditorConfig is the reader's own word for it.
    let mut spaces = document("Makefile", "all:\n");
    spaces.set_editorconfig(EditorConfig {
        style: Some(Style::Spaces),
        ..EditorConfig::default()
    });
    place(&mut spaces, at(1, 0), None);
    edit(&mut spaces, Edit::Indent);
    assert_eq!(spaces.content.text(), "all:\n    ");
}

#[test]
fn shift_tab_outdents_the_caret_line_with_the_caret_anywhere() {
    for (column, expected) in [(0, 0), (2, 0), (6, 2), (8, 4), (12, 8)] {
        let mut document = document("a.rs", NESTED);
        place(&mut document, at(2, column), None);
        edit(&mut document, Edit::Unindent);
        assert_eq!(
            document.content.text(),
            "fn a() {\n    if b {\n    c();\n    }\n}\n"
        );
        assert_eq!(caret(&document), at(2, expected), "from column {column}");
    }
    // Nothing to outdent is no edit, and no undo step.
    let mut flat = document("a.rs", NESTED);
    place(&mut flat, at(0, 3), None);
    assert_eq!(edit(&mut flat, Edit::Unindent), Applied::Unchanged);
    assert!(!flat.history.can_undo());
}

#[test]
fn a_selection_of_lines_shifts_as_one_undo_step() {
    let text = "fn a() {\n    b();\n\n    c();\n}\n";
    let mut document = document("a.rs", text);
    // From the start of line 1 to the start of line 4, which it leaves out.
    place(&mut document, at(4, 0), Some(at(1, 0)));
    let Applied::Changed(Some(protocol)) = edit(&mut document, Edit::Indent) else {
        panic!("indenting changed nothing");
    };
    assert_eq!(
        protocol.new_text, "        b();\n\n        c();",
        "one edit, leaving the empty line as it is"
    );
    assert_eq!(
        document.content.text(),
        "fn a() {\n        b();\n\n        c();\n}\n"
    );
    assert_eq!(
        document.content.cursor(),
        Cursor {
            position: at(4, 0),
            selection: Some(at(1, 0)),
        },
        "the whole lines stay selected"
    );
    edit(&mut document, Edit::Unindent);
    edit(&mut document, Edit::Unindent);
    assert_eq!(document.content.text(), "fn a() {\nb();\n\nc();\n}\n");
    assert_eq!(
        edit(&mut document, Edit::Unindent),
        Applied::Unchanged,
        "nothing is left to outdent"
    );
    for expected in [
        "fn a() {\n    b();\n\n    c();\n}\n",
        "fn a() {\n        b();\n\n        c();\n}\n",
        text,
    ] {
        assert!(document.step_history(false).is_some());
        assert_eq!(document.content.text(), expected);
    }
    assert!(document.step_history(false).is_none());

    // A selection inside the lines moves with its text, made in either
    // direction.
    place(&mut document, at(3, 6), Some(at(1, 2)));
    edit(&mut document, Edit::Indent);
    assert_eq!(
        document.content.cursor(),
        Cursor {
            position: at(3, 10),
            selection: Some(at(1, 6)),
        }
    );
    edit(&mut document, Edit::Unindent);
    place(&mut document, at(1, 2), Some(at(3, 6)));
    edit(&mut document, Edit::Indent);
    assert_eq!(
        document.content.cursor(),
        Cursor {
            position: at(1, 6),
            selection: Some(at(3, 10)),
        }
    );
}

#[test]
fn a_whole_selected_line_shifts_rather_than_being_replaced() {
    // As a triple click or Select All in a one-line file selects it.
    let mut document = document("a.rs", "    b();\n");
    place(&mut document, at(0, 8), Some(at(0, 0)));
    edit(&mut document, Edit::Indent);
    assert_eq!(document.content.text(), "        b();\n");
    assert_eq!(
        document.content.cursor(),
        Cursor {
            position: at(0, 12),
            selection: Some(at(0, 0)),
        }
    );
    edit(&mut document, Edit::Unindent);
    assert_eq!(document.content.text(), "    b();\n");
    // Part of a line is replaced, as typing would.
    place(&mut document, at(0, 8), Some(at(0, 4)));
    edit(&mut document, Edit::Indent);
    assert_eq!(document.content.text(), "        \n");
}

#[test]
fn indentation_follows_carriage_return_lines_and_wide_characters() {
    let text = "fn a() {\r\n    \u{e9}();\r\n}\r\n";
    let mut document = document("a.rs", text);
    place(&mut document, at(1, 9), None);
    edit(&mut document, Edit::Enter);
    let line = |document: &EditorDocument, index| {
        document
            .content
            .with_line(index, |line, _| line.to_owned())
            .unwrap()
    };
    assert_eq!(line(&document, 1), "    \u{e9}();");
    assert_eq!(line(&document, 2), "    ");
    assert_eq!(caret(&document), at(2, 4));
    edit(&mut document, Edit::Indent);
    assert_eq!(line(&document, 2), "        ");
    place(&mut document, at(2, 0), Some(at(0, 3)));
    edit(&mut document, Edit::Unindent);
    assert_eq!(line(&document, 1), "\u{e9}();");
    assert_eq!(
        line(&document, 2),
        "        ",
        "the selection ends before it"
    );
    while document.step_history(false).is_some() {}
    assert_eq!(document.content.text(), text);
}

#[test]
fn enter_keeps_the_indentation_and_opens_a_level_after_a_bracket() {
    let mut document = document("a.rs", NESTED);
    place(&mut document, at(2, 12), None);
    edit(&mut document, Edit::Enter);
    assert_eq!(
        document.content.text(),
        "fn a() {\n    if b {\n        c();\n        \n    }\n}\n"
    );
    assert_eq!(caret(&document), at(3, 8));
    // Enter again leaves the blank line empty rather than indented.
    edit(&mut document, Edit::Enter);
    assert_eq!(
        document.content.text(),
        "fn a() {\n    if b {\n        c();\n\n        \n    }\n}\n"
    );

    let mut braces = document_named("a.rs", "fn a() {}\n");
    place(&mut braces, at(0, 8), None);
    edit(&mut braces, Edit::Enter);
    assert_eq!(braces.content.text(), "fn a() {\n    \n}\n");
    assert_eq!(caret(&braces), at(1, 4));
    assert!(braces.step_history(false).is_some());
    assert_eq!(braces.content.text(), "fn a() {}\n", "one undo step");

    // Over a selection, the selection is replaced.
    let mut selected = document_named("a.rs", "    call(a, b);\n");
    place(&mut selected, at(0, 13), Some(at(0, 9)));
    edit(&mut selected, Edit::Enter);
    assert_eq!(selected.content.text(), "    call(\n        \n    );\n");

    // Whitespace between the brackets does not follow the closing one.
    let mut spaced = document_named("a.rs", "fn a() { }\n");
    place(&mut spaced, at(0, 9), None);
    edit(&mut spaced, Edit::Enter);
    assert_eq!(spaced.content.text(), "fn a() {\n    \n}\n");

    // A file written with CRLF stays one.
    let mut crlf = document_named("a.rs", "fn a() {\r\n}\r\n");
    place(&mut crlf, at(0, 8), None);
    edit(&mut crlf, Edit::Enter);
    assert_eq!(crlf.content.text(), "fn a() {\r\n    \r\n}\r\n");

    // Enter within the indentation moves the line down as it is.
    let mut within = document_named("a.rs", "    x\n");
    place(&mut within, at(0, 2), None);
    edit(&mut within, Edit::Enter);
    assert_eq!(within.content.text(), "\n    x\n");

    // Two trailing spaces end a Markdown line with a break; Enter keeps them.
    let mut markdown = document_named("a.md", "line  \n");
    place(&mut markdown, at(0, 6), None);
    edit(&mut markdown, Edit::Enter);
    assert_eq!(markdown.content.text(), "line  \n\n");

    let mut python = document_named("a.py", "def a():\n    pass\n");
    place(&mut python, at(0, 8), None);
    edit(&mut python, Edit::Enter);
    assert_eq!(python.content.text(), "def a():\n    \n    pass\n");
}

#[test]
fn new_lines_take_the_endings_the_file_is_written_with() {
    let paste = |text: &str| Edit::Paste(std::sync::Arc::new(text.to_owned()));

    let mut crlf = document_named("a.txt", "one\r\ntwo\r\n");
    place(&mut crlf, at(0, 3), None);
    edit(&mut crlf, paste("\na\nb"));
    assert_eq!(crlf.content.text(), "one\r\na\r\nb\r\ntwo\r\n");
    // Text already written that way is not doubled.
    edit(&mut crlf, paste("\r\nc"));
    assert_eq!(crlf.content.text(), "one\r\na\r\nb\r\nc\r\ntwo\r\n");
    // The last line has no ending; the one above it answers.
    place(&mut crlf, at(5, 0), None);
    edit(&mut crlf, Edit::Enter);
    edit(&mut crlf, paste("d\n"));
    assert!(
        crlf.content.text().ends_with("two\r\n\r\nd\r\n"),
        "{:?}",
        crlf.content.text()
    );
    while crlf.step_history(false).is_some() {}
    assert_eq!(crlf.content.text(), "one\r\ntwo\r\n");

    let mut lf = document_named("a.txt", "one\ntwo\n");
    place(&mut lf, at(0, 3), None);
    edit(&mut lf, paste("\r\na"));
    assert_eq!(lf.content.text(), "one\na\ntwo\n");

    // One line says nothing, so what was pasted stands.
    let mut single = document_named("a.txt", "one");
    place(&mut single, at(0, 3), None);
    edit(&mut single, paste("\r\ntwo"));
    assert_eq!(single.content.text(), "one\r\ntwo");
}

fn document_named(name: &str, text: &str) -> EditorDocument {
    document(name, text)
}

#[test]
fn a_closing_bracket_typed_into_the_indentation_returns_to_its_opener() {
    let mut document = document("a.rs", "fn a() {\n    if b {\n        c();\n        ");
    place(&mut document, at(3, 8), None);
    edit(&mut document, Edit::Insert('}'));
    assert_eq!(
        document.content.text(),
        "fn a() {\n    if b {\n        c();\n    }"
    );
    assert_eq!(caret(&document), at(3, 5));
    edit(&mut document, Edit::Enter);
    edit(&mut document, Edit::Insert('}'));
    assert_eq!(
        document.content.text(),
        "fn a() {\n    if b {\n        c();\n    }\n}"
    );
    // After text, a bracket is only typed.
    let mut typed = document_named("a.rs", "    x");
    place(&mut typed, at(0, 5), None);
    edit(&mut typed, Edit::Insert(')'));
    assert_eq!(typed.content.text(), "    x)");
    // So is one typed before the line's text.
    let mut before_text = document_named("a.rs", "fn a() {\n        x\n");
    place(&mut before_text, at(1, 8), None);
    edit(&mut before_text, Edit::Insert(')'));
    assert_eq!(before_text.content.text(), "fn a() {\n        )x\n");
    // And one closing nothing above it, as in prose or a list.
    let mut unopened = document_named("a.rs", "a\n    b\n    ");
    place(&mut unopened, at(2, 4), None);
    edit(&mut unopened, Edit::Insert(')'));
    assert_eq!(unopened.content.text(), "a\n    b\n    )");
    let mut markdown = document_named("a.md", "- see (a\n    ");
    place(&mut markdown, at(1, 4), None);
    edit(&mut markdown, Edit::Insert(')'));
    assert_eq!(markdown.content.text(), "- see (a\n    )");
}

#[test]
fn brackets_in_strings_and_comments_do_not_decide_where_a_closer_goes() {
    let text = "fn a() {\n    let b = \"{\"; // {\n    if c {\n        d();\n    }\n        ";
    let mut document = document("a.rs", text);
    place(&mut document, at(5, 8), None);
    edit(&mut document, Edit::Insert('}'));
    assert!(
        document.content.text().ends_with("    }\n}"),
        "the closer returns to `fn a() {{`: {:?}",
        document.content.text()
    );
}

#[test]
fn undo_puts_a_moved_closing_bracket_back_where_it_was_typed() {
    let mut document = document("a.rs", "fn a() {\n        ");
    document.history_time = Some(Instant::now());
    place(&mut document, at(1, 8), None);
    edit(&mut document, Edit::Insert('}'));
    assert_eq!(document.content.text(), "fn a() {\n}");
    assert!(document.step_history(false).is_some());
    assert_eq!(document.content.text(), "fn a() {\n        }");
    assert!(document.step_history(false).is_some());
    assert_eq!(document.content.text(), "fn a() {\n        ");
    assert!(document.step_history(true).is_some());
    assert!(document.step_history(true).is_some());
    assert_eq!(document.content.text(), "fn a() {\n}");
}

#[test]
fn a_flat_buffer_is_read_whole_once_then_only_around_the_caret() {
    let mut document = document("notes.txt", &"flat line\n".repeat(200));
    let insert = |document: &mut EditorDocument, line, text: &str| {
        let position = at(line, 0);
        document
            .content
            .replace_range_recorded(position, position, text);
    };
    // Shift+Tab on a flat line changes nothing but reads the lines.
    place(&mut document, at(150, 0), None);
    edit(&mut document, Edit::Unindent);
    assert!(document.indentation_read);
    assert_eq!(document.detected_indentation, None, "no indentation to see");
    // Tab-indented lines appear far from the caret: not read again.
    insert(&mut document, 0, "\tx\n\tx\n");
    place(&mut document, at(160, 0), None);
    edit(&mut document, Edit::Unindent);
    assert_eq!(document.detected_indentation, None);
    // Near the caret they are.
    insert(&mut document, 158, "\tx\n\tx\n");
    place(&mut document, at(161, 0), None);
    edit(&mut document, Edit::Unindent);
    assert_eq!(
        document.detected_indentation.map(|detected| detected.style),
        Some(Style::Tabs)
    );
}

#[test]
fn a_shift_of_many_lines_reaches_the_language_server_as_one_edit() {
    let card = CardId::new();
    let text = "fn a() {\nb();\n\nc();\n}\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", text);
    runtime.set_lsp_document(Some(LspDocumentId(0)));
    drop(runtime.take_lsp_intents());
    drop(runtime.take_lsp_edits());
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("editable fixture");
    };
    place(document, at(3, 4), Some(at(1, 0)));
    for action in [Edit::Indent, Edit::Indent, Edit::Unindent] {
        let before = buffer(&runtime);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: Action::Edit(action),
        }));
        let intents = runtime.take_lsp_intents();
        assert_eq!(intents.len(), 1, "one version per shift: {intents:?}");
        let edits = runtime.take_lsp_edits();
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(apply_lsp(&before, &edits[0]), buffer(&runtime));
    }
    assert_eq!(buffer(&runtime), "fn a() {\n    b();\n\n    c();\n}\n");
}

fn buffer(runtime: &RepositoryRuntime) -> String {
    runtime.editor_text().expect("an editable buffer")
}

/// Applies an edit whose positions are in ASCII text.
fn apply_lsp(text: &str, edit: &LspTextEdit) -> String {
    let offset = |position: crate::lsp::LspPosition| {
        text.split_inclusive('\n')
            .take(position.line as usize)
            .map(str::len)
            .sum::<usize>()
            + position.character as usize
    };
    let (start, end) = (offset(edit.range.start), offset(edit.range.end));
    format!("{}{}{}", &text[..start], edit.new_text, &text[end..])
}

#[test]
fn editorconfig_decides_over_the_files_own_lines() {
    let mut document = document("a.rs", NESTED);
    document.set_editorconfig(EditorConfig {
        style: Some(Style::Tabs),
        ..EditorConfig::default()
    });
    place(&mut document, at(0, 0), None);
    edit(&mut document, Edit::Indent);
    assert!(document.content.text().starts_with("\tfn a() {"));
    assert_eq!(
        document.detected_indentation, None,
        "the lines are not read when the EditorConfig decides"
    );
}

#[test]
fn tab_in_the_focused_file_editor_indents_and_is_kept_from_focus_traversal() {
    use cosmic::iced::{
        Event, Rectangle, Size,
        advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Tree, operation},
        },
        mouse,
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    for focused in [true, false] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
        let published = {
            let DocumentState::Editable(document) = &runtime.document else {
                panic!("the fixture opens an editable buffer");
            };
            let mut element = editable_document_view(card, &runtime, document, TabFocus::default());
            let mut tree = Tree::new(&element);
            let bounds = Rectangle::with_size(Size::new(600.0, 400.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            if focused {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut operation::focusable::focus::<()>(editor_focus_id(card)),
                );
            }
            let tab = Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Tab),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some("\t".into()),
                repeat: false,
            });
            let mut published = Vec::new();
            let mut shell = Shell::new(&mut published);
            element.as_widget_mut().update(
                &mut tree,
                &tab,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &bounds,
            );
            assert_eq!(
                shell.is_event_captured(),
                focused,
                "only a focused buffer keeps Tab from moving focus"
            );
            drop(shell);
            published
        };
        if !focused {
            assert!(published.is_empty());
            continue;
        }
        assert!(matches!(
            published.as_slice(),
            [
                RepositoryAction::EditorFocus {
                    change: text_editor::FocusChange::Keyboard,
                    ..
                },
                RepositoryAction::EditorAction {
                    action: Action::Edit(Edit::Indent),
                    ..
                }
            ]
        ));
        for action in published {
            drop(runtime.update(action));
        }
        assert_eq!(
            runtime.editor_text().as_deref(),
            Some(&*format!("    {NESTED}"))
        );
    }
}

/// The file editor, between a control before it and one after, as the
/// window lays them out, with the window's own handling of Tab.
fn editor_between_controls<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    tab: TabFocus<'_>,
) -> Element<'a, RepositoryAction> {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the fixture opens an editable buffer");
    };
    let control = |name: &'static str| {
        widget::button::custom(crate::design::caption(name))
            .id(widget::Id::new(name))
            .on_press(RepositoryAction::ToggleTabFocus { card })
    };
    crate::interaction::window_input(
        widget::column::with_children(vec![
            control("before").into(),
            widget::container(editable_document_view(card, runtime, document, tab))
                .height(300)
                .into(),
            control("after").into(),
        ]),
        true,
    )
}

fn key_press(named: keyboard::key::Named, modifiers: keyboard::Modifiers) -> cosmic::iced::Event {
    let key = keyboard::Key::Named(named);
    cosmic::iced::Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    })
}

/// A word deletion takes what is selected, or the word beside the caret, and
/// at either end of the file nothing.
#[test]
fn word_deletions_in_the_file_editor_take_the_selection_or_one_word() {
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Size, mouse};
    use keyboard::key::Named;

    const TEXT: &str = "one two three\n";
    const LESS_TWO: &str = "one  three\n";
    let word = if cfg!(target_os = "macos") {
        keyboard::Modifiers::ALT
    } else {
        keyboard::Modifiers::CTRL
    };
    let card = CardId::new();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let both = [Named::Backspace, Named::Delete];
    for (keys, caret, anchor, double_clicked, expected) in [
        (&both[..], at(1, 0), Some(at(0, 0)), false, ""),
        (&both[..], at(0, 7), Some(at(0, 4)), false, LESS_TWO),
        (&both[..], at(0, 4), Some(at(0, 7)), false, LESS_TWO),
        (&both[..], at(0, 5), None, true, LESS_TWO),
        (&both[..1], at(0, 7), None, false, LESS_TWO),
        (&both[1..], at(0, 4), None, false, LESS_TWO),
        (&both[..1], at(0, 0), None, false, TEXT),
        (&both[1..], at(1, 0), None, false, TEXT),
        // An empty line's double click selects nothing.
        (&both[..1], at(1, 0), None, true, "one two three"),
    ] {
        for key in keys {
            let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.txt", TEXT);
            let DocumentState::Editable(document) = &mut runtime.document else {
                panic!("the fixture opens an editable buffer");
            };
            place(document, caret, anchor);
            if double_clicked {
                document.apply(Action::SelectWord);
            }
            let mut published = Vec::new();
            {
                let mut ui = UserInterface::build(
                    editor_between_controls(card, &runtime, TabFocus::default()),
                    Size::new(600.0, 400.0),
                    Cache::new(),
                    &mut renderer,
                );
                ui.operate(
                    &renderer,
                    &mut focusable::focus::<()>(editor_focus_id(card)),
                );
                let _ = ui.update(
                    &[key_press(*key, word)],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut published,
                );
            }
            for action in published {
                drop(runtime.update(action));
            }
            assert_eq!(
                runtime.editor_text().as_deref(),
                Some(expected),
                "{key:?} at {caret:?}, selected from {anchor:?}"
            );
        }
    }
}

/// The first Ctrl+Shift+arrow after a double or triple click moves the edge
/// that click showed, not the caret hidden inside it.
#[test]
fn a_double_clicked_word_extends_from_its_edge_in_the_file_editor() {
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Size, mouse};
    use keyboard::key::Named;

    let word = if cfg!(target_os = "macos") {
        keyboard::Modifiers::ALT
    } else {
        keyboard::Modifiers::CTRL
    };
    let card = CardId::new();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    for (click, key, expected) in [
        (Action::SelectWord, Named::ArrowRight, "two three"),
        (Action::SelectWord, Named::ArrowLeft, "one two"),
        (Action::SelectLine, Named::ArrowRight, "one two three\n"),
    ] {
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.txt", "one two three\n");
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("the fixture opens an editable buffer");
        };
        place(document, at(0, 5), None);
        document.apply(click);
        let mut published = Vec::new();
        {
            let mut ui = UserInterface::build(
                editor_between_controls(card, &runtime, TabFocus::default()),
                Size::new(600.0, 400.0),
                Cache::new(),
                &mut renderer,
            );
            ui.operate(
                &renderer,
                &mut focusable::focus::<()>(editor_focus_id(card)),
            );
            let _ = ui.update(
                &[key_press(key, word | keyboard::Modifiers::SHIFT)],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
        }
        for action in published {
            drop(runtime.update(action));
        }
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("the buffer stays editable");
        };
        assert_eq!(
            document.content.selection().as_deref(),
            Some(expected),
            "{key:?}"
        );
    }
}

/// Escape gives up the keyboard without losing the editor's place in the
/// Tab order: Tab then moves to the control after it, and Shift+Tab to the
/// one before, rather than to the window's first or last control. The
/// editor reports reaching the keyboard from it, and losing it.
#[test]
fn escape_then_tab_moves_on_from_the_file_editor() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::advanced::widget::{Id, Operation, operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Rectangle, Size, mouse};

    #[derive(Default)]
    struct Focused(Option<Id>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            state: &mut dyn focusable::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }

    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    for (modifiers, expected) in [
        (keyboard::Modifiers::empty(), "after"),
        (keyboard::Modifiers::SHIFT, "before"),
    ] {
        let mut ui = UserInterface::build(
            editor_between_controls(card, &runtime, TabFocus::default()),
            Size::new(600.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut focusable::focus::<()>(editor_focus_id(card)),
        );
        let mut published = Vec::new();
        for event in [
            key_press(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            key_press(keyboard::key::Named::Tab, modifiers),
        ] {
            let _ = ui.update(
                std::slice::from_ref(&event),
                mouse::Cursor::Available(Point::new(590.0, 390.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
        }
        let mut found = Focused::default();
        ui.operate(&renderer, &mut found);
        assert_eq!(found.0, Some(Id::new(expected)), "{modifiers:?}");
        let focus = published
            .iter()
            .filter_map(|action| match action {
                RepositoryAction::EditorFocus { change, .. } => Some(*change),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            focus,
            [
                text_editor::FocusChange::Keyboard,
                text_editor::FocusChange::Lost
            ]
        );
    }
}

/// With Tab moving focus, the focused editor leaves Tab and Shift+Tab to
/// the window's focus traversal rather than indenting.
#[test]
fn tab_moving_focus_leaves_tab_to_focus_traversal() {
    use cosmic::iced::advanced::{
        Layout, Shell, clipboard, layout,
        widget::{Tree, operation},
    };
    use cosmic::iced::{Rectangle, Size, mouse};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the fixture opens an editable buffer");
    };
    let tab = TabFocus {
        moves: true,
        toggle: Some("Ctrl+M"),
        ..TabFocus::default()
    };
    let mut element = editable_document_view(card, &runtime, document, tab);
    let mut tree = Tree::new(&element);
    let bounds = Rectangle::with_size(Size::new(600.0, 400.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(editor_focus_id(card)),
    );
    for modifiers in [keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT] {
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        element.as_widget_mut().update(
            &mut tree,
            &key_press(keyboard::key::Named::Tab, modifiers),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &bounds,
        );
        assert!(!shell.is_event_captured(), "{modifiers:?}");
        drop(shell);
        assert!(
            !published
                .iter()
                .any(|action| matches!(action, RepositoryAction::EditorAction { .. })),
            "{modifiers:?} edits nothing: {published:?}"
        );
    }
}

/// Assistive technology announces the editor by its file's name, as a
/// multi-line text field, and says how the keyboard leaves it.
#[test]
fn file_editor_is_named_and_says_how_to_leave_it() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    use cosmic::iced::{Size, mouse};
    use iced_accessibility::accesskit::Role;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the fixture opens an editable buffer");
    };
    for (tab, description) in [
        (
            TabFocus {
                toggle: Some("Ctrl+Shift+M"),
                ..TabFocus::default()
            },
            "Tab indents. To leave the editor, press Escape, then Tab or Shift+Tab. \
             Press Ctrl+Shift+M to make Tab move focus instead.",
        ),
        (
            TabFocus::default(),
            "Tab indents. To leave the editor, press Escape, then Tab or Shift+Tab.",
        ),
        (
            TabFocus {
                moves: true,
                toggle: Some("Ctrl+Shift+M"),
                ..TabFocus::default()
            },
            "Tab moves focus instead of indenting. Press Ctrl+Shift+M to indent with Tab again.",
        ),
    ] {
        let mut element = editable_document_view(card, &runtime, document, tab);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0)),
        );
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let editor = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .map(|node| node.node())
            .find(|node| node.role() == Role::MultilineTextInput)
            .expect("the editor is published to assistive technology");
        assert_eq!(editor.label(), Some("a.rs"));
        assert_eq!(editor.description(), Some(description));
        assert!(!editor.is_read_only());
    }
}

/// An editor mounted again, as after a diff or another tab was shown in
/// its place, tells its document where focus is on its first event, so a
/// document told it held the keyboard before does not keep saying how to
/// leave an editor that no longer has it.
#[test]
fn a_remounted_editor_reports_where_focus_is() {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
    use cosmic::iced::{Rectangle, Size, mouse};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    drop(runtime.update(RepositoryAction::EditorFocus {
        card,
        change: text_editor::FocusChange::Keyboard,
    }));
    let published = {
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("the fixture opens an editable buffer");
        };
        let mut element = editable_document_view(card, &runtime, document, TabFocus::default());
        let mut tree = Tree::new(&element);
        let bounds = Rectangle::with_size(Size::new(600.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        element.as_widget_mut().update(
            &mut tree,
            &cosmic::iced::Event::Mouse(mouse::Event::CursorLeft),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &bounds,
        );
        drop(shell);
        published
    };
    assert!(matches!(
        published.as_slice(),
        [RepositoryAction::EditorFocus {
            change: text_editor::FocusChange::Lost,
            ..
        }]
    ));
    for action in published {
        drop(runtime.update(action));
    }
    assert!(!runtime.keyboard_focus);
}

/// The editor can get the keyboard while the pointer is down on a button of
/// its notice, and the hint about Tab appears with it. The button stays under
/// the pointer and still answers the release.
#[test]
fn a_press_on_a_notice_survives_the_tab_hint() {
    use crate::ui_controls::accessibility_probe::{control_bounds, headless_renderer};
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse};

    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("the fixture opens an editable buffer");
    };
    document.ask_about(DiskVersionOrigin::Changed);
    fn view(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
        editor_between_controls(card, runtime, TabFocus::default())
    }
    let compare = |runtime: &RepositoryRuntime| {
        control_bounds(view(card, runtime), 600.0)
            .into_iter()
            .find(|(name, _)| name == "Compare")
            .expect("the notice offers a comparison")
            .1
    };
    for (before, after) in [(false, true), (true, false)] {
        runtime.keyboard_focus = before;
        let bounds = compare(&runtime);
        let at = bounds.center();
        let mut renderer = headless_renderer();
        let mut published = Vec::new();
        let mut cache = Cache::new();
        for (keyboard_focus, button) in [
            (before, mouse::Event::ButtonPressed(mouse::Button::Left)),
            (after, mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            runtime.keyboard_focus = keyboard_focus;
            assert!(
                compare(&runtime).contains(at),
                "the button moved from under the pointer: {before} to {after}"
            );
            let mut ui = UserInterface::build(
                view(card, &runtime),
                Size::new(600.0, 400.0),
                cache,
                &mut renderer,
            );
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    Event::Mouse(button),
                ],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
            cache = ui.into_cache();
        }
        assert!(
            published
                .iter()
                .any(|action| matches!(action, RepositoryAction::CompareWithDisk { .. })),
            "{before} to {after}: {published:?}"
        );
    }
}

/// Focus follows the pointer into a pane, also when a key came before it, so
/// only a key makes the editor explain Tab.
#[test]
fn the_pointer_moving_into_the_editor_is_not_the_keyboard() {
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", NESTED);
    let at = Point::new(300.0, 200.0);
    let moved = Event::Mouse(mouse::Event::CursorMoved { position: at });
    let key = key_press(keyboard::key::Named::Shift, keyboard::Modifiers::empty());
    for (events, expected) in [
        (
            [key.clone(), moved.clone()],
            text_editor::FocusChange::Pointer,
        ),
        ([moved, key], text_editor::FocusChange::Keyboard),
    ] {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = UserInterface::build(
            editor_between_controls(card, &runtime, TabFocus::default()),
            Size::new(600.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        let mut published = Vec::new();
        let mut update = |ui: &mut UserInterface<'_, _, _, _>, events: &[Event]| {
            let _ = ui.update(
                events,
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
        };
        update(&mut ui, &events);
        ui.operate(
            &crate::ui_controls::accessibility_probe::headless_renderer(),
            &mut focusable::focus::<()>(editor_focus_id(card)),
        );
        update(
            &mut ui,
            &[Event::Window(cosmic::iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            ))],
        );
        assert!(
            published.iter().any(|action| matches!(
                action,
                RepositoryAction::EditorFocus { change, .. } if *change == expected
            )),
            "{expected:?}: {published:?}"
        );
    }
}
