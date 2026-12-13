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
    let Applied::Changed(protocols) = edit(&mut document, Edit::Indent) else {
        panic!("indenting changed nothing");
    };
    assert_eq!(protocols.len(), 2, "the empty line is left as it is");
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
            let mut element = editable_document_view(card, &runtime, document);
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
            [RepositoryAction::EditorAction {
                action: Action::Edit(Edit::Indent),
                ..
            }]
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
