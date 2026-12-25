//! Selecting and copying a comparison's text, driven through the pane's own
//! view as the pointer and keyboard would drive it.
use super::*;
use crate::diff_view::build_diff;
use cosmic::iced::advanced::clipboard::Kind;
use cosmic::iced::advanced::mouse;
use cosmic::iced::keyboard::{self, key::Named};
use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
use cosmic::iced::{Event, Point, Size};
use iced_accessibility::accesskit::{Node, NodeId, Role};

const SIZE: Size = Size::new(900.0, 400.0);

#[derive(Default)]
struct Recorder(Vec<(Kind, String)>);

impl Clipboard for Recorder {
    fn read_text(&self, _kind: Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
        reply(None);
    }

    fn write(&mut self, kind: Kind, contents: String) {
        self.0.push((kind, contents));
    }
}

/// A repository pane showing the diff of two texts, under a simulated pointer
/// and keyboard.
pub(in crate::repository_widget) struct Pane {
    pub(in crate::repository_widget) card: CardId,
    pub(in crate::repository_widget) runtime: RepositoryRuntime,
    renderer: cosmic::Renderer,
    cache: Option<Cache>,
    clipboard: Recorder,
    pointer: Point,
    messages: usize,
}

impl Pane {
    pub(in crate::repository_widget) fn new(before: &str, after: &str) -> Self {
        let card = CardId::new();
        let (runtime, _) = super::super::tests::working_diff_runtime(card, before, after);
        let mut pane = Self {
            card,
            runtime,
            renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
            cache: Some(Cache::new()),
            clipboard: Recorder::default(),
            pointer: Point::ORIGIN,
            messages: 0,
        };
        pane.frame();
        pane
    }

    pub(in crate::repository_widget) fn split(mut self) -> Self {
        self.runtime.relay_diff_selection(DiffMode::Split);
        self.runtime.diff_mode = DiffMode::Split;
        self.frame();
        self
    }

    fn send(&mut self, event: Event) {
        drop(self.sent(event));
    }

    fn sent(&mut self, event: Event) -> Vec<RepositoryAction> {
        let mut ui: UserInterface<'_, _, cosmic::Theme, _> = UserInterface::build(
            diff_surface(self.card, &self.runtime, None),
            SIZE,
            self.cache.take().expect("a cache between events"),
            &mut self.renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[event],
            mouse::Cursor::Available(self.pointer),
            &mut self.renderer,
            &mut self.clipboard,
            &mut messages,
        );
        self.messages += messages.len();
        self.cache = Some(ui.into_cache());
        messages
    }

    pub(in crate::repository_widget) fn frame(&mut self) {
        self.send(Event::Window(iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        )));
    }

    /// The pane as `theme` draws it now, in RGBA.
    pub(in crate::repository_widget) fn pixels(&mut self, theme: &cosmic::Theme) -> Vec<u8> {
        use cosmic::iced::advanced::renderer::{Headless as _, Style};
        let mut ui = UserInterface::build(
            diff_surface(self.card, &self.runtime, None),
            SIZE,
            self.cache.take().expect("a cache between events"),
            &mut self.renderer,
        );
        ui.draw(
            &mut self.renderer,
            theme,
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        self.cache = Some(ui.into_cache());
        self.renderer.screenshot(
            Size::new(SIZE.width as u32, SIZE.height as u32),
            1.0,
            cosmic::iced::Color::TRANSPARENT,
        )
    }

    /// The pane as assistive technologies read it now.
    fn nodes(&mut self) -> Vec<(NodeId, Node)> {
        let ui: UserInterface<'_, _, cosmic::Theme, _> = UserInterface::build(
            diff_surface(self.card, &self.runtime, None),
            SIZE,
            self.cache.take().expect("a cache between events"),
            &mut self.renderer,
        );
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable).into();
        self.cache = Some(ui.into_cache());
        nodes
    }

    fn typography(&self) -> DiffTypography {
        self.runtime.diff_typography()
    }

    /// In the code of display row `row`, `column` characters along.
    pub(in crate::repository_widget) fn at(&self, side: Side, row: usize, column: f32) -> Point {
        let model = self.runtime.diff_model().unwrap();
        let gutter = self
            .typography()
            .gutter_width(model.row_count(DiffMode::Inline));
        let geometry = DiffScrollGeometry::new(SIZE.width, gutter, self.runtime.diff_mode);
        let left = columns(
            self.runtime.diff_mode,
            geometry.viewport_width,
            gutter,
            geometry.code_viewport,
        )
        .into_iter()
        .find(|column| column.side == side)
        .unwrap()
        .left;
        let line = self.typography().line_height;
        Point::new(
            left + DIFF_ROW_PADDING + column * self.typography().size * 0.6,
            (row as f32 + 0.5) * line - self.runtime.live_diff_viewport().offset,
        )
    }

    fn move_to(&mut self, point: Point) {
        self.pointer = point;
        self.send(Event::Mouse(mouse::Event::CursorMoved { position: point }));
    }

    fn press(&mut self, point: Point) {
        self.move_to(point);
        self.send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
    }

    pub(in crate::repository_widget) fn drag(&mut self, from: Point, to: Point) {
        self.press(from);
        self.move_to(to);
        self.send(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )));
    }

    fn key(&mut self, key: keyboard::Key, modifiers: keyboard::Modifiers) {
        drop(self.pressed(key, modifiers, false));
    }

    fn pressed(
        &mut self,
        key: keyboard::Key,
        modifiers: keyboard::Modifiers,
        repeat: bool,
    ) -> Vec<RepositoryAction> {
        self.sent(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }))
    }

    fn named(&mut self, key: Named, modifiers: keyboard::Modifiers) {
        self.key(keyboard::Key::Named(key), modifiers);
    }

    /// What Ctrl+C copies now, if anything.
    pub(in crate::repository_widget) fn copied(&mut self) -> Option<String> {
        self.clipboard.0.clear();
        self.key(
            keyboard::Key::Character("c".into()),
            keyboard::Modifiers::CTRL,
        );
        self.clipboard.0.pop().map(|(_, text)| text)
    }
}

const BEFORE: &str = "fn main() {\n    let old = 1;\n    print(old);\n}\n";
const AFTER: &str = "fn main() {\n    let new = 2;\n    print(new);\n}\n";

/// A drag copies the code alone, without line numbers or signs, and changes
/// what is drawn without a message.
#[test]
fn a_drag_copies_code_without_numbers_or_signs() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 0, 0.0), pane.at(UNIFIED, 1, 11.1));
    pane.messages = 0;
    pane.drag(from, to);
    assert_eq!(pane.copied().as_deref(), Some("fn main() {\n    let old"));
    assert_eq!(pane.messages, 0);
}

/// Releasing a drag also fills the selection a middle click pastes.
#[test]
fn a_drag_fills_the_primary_selection() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 0, 0.0), pane.at(UNIFIED, 0, 2.1));
    pane.drag(from, to);
    assert!(
        pane.clipboard
            .0
            .iter()
            .any(|(kind, text)| *kind == Kind::Primary && text == "fn")
    );
}

/// In the split layout a drag that wanders over the other side goes on
/// selecting the one it began in.
#[test]
fn a_split_selection_stays_on_its_side() {
    let mut pane = Pane::new(BEFORE, AFTER).split();
    let (from, to) = (pane.at(OLD, 0, 0.0), pane.at(NEW, 2, 4.0));
    pane.drag(from, to);
    assert_eq!(
        pane.copied().as_deref(),
        Some("fn main() {\n    let old = 1;\n    print(old);")
    );
    let (from, to) = (pane.at(NEW, 1, 0.0), pane.at(NEW, 2, 40.0));
    pane.drag(from, to);
    assert_eq!(
        pane.copied().as_deref(),
        Some("    let new = 2;\n    print(new);")
    );
}

/// A changed line ending is drawn after its line, and is no part of it.
#[test]
fn a_line_endings_mark_is_not_copied() {
    let mut pane = Pane::new("one\r\ntwo\r\n", "one\ntwo\n");
    let point = pane.at(UNIFIED, 0, 1.0);
    pane.press(point);
    pane.key(
        keyboard::Key::Character("a".into()),
        keyboard::Modifiers::CTRL,
    );
    assert_eq!(pane.copied().as_deref(), Some("one\ntwo\none\ntwo"));
}

/// A selection over a fold copies the lines it hides, and the caret steps
/// over it.
#[test]
fn a_fold_is_copied_whole_and_stepped_over() {
    let lines: Vec<String> = (0..80).map(|line| format!("line {line}\n")).collect();
    let before = lines.concat();
    let after = before
        .replace("line 2\n", "new 2\n")
        .replace("line 70\n", "new 70\n");
    let mut pane = Pane::new(&before, &after);
    let point = pane.at(UNIFIED, 0, 0.0);
    pane.press(point);
    pane.key(
        keyboard::Key::Character("a".into()),
        keyboard::Modifiers::CTRL,
    );
    let copied = pane.copied().unwrap();
    assert!(copied.contains("line 40\nline 41\n"));
    assert_eq!(copied.lines().count(), 82);

    let layout = pane.runtime.diff_layout().unwrap();
    let folded = layout.folded(DiffMode::Inline);
    let fold = (0..folded.len())
        .find_map(|display| match folded.row(display) {
            DisplayRow::Fold { rows, .. } => Some(rows),
            DisplayRow::Code(_) => None,
        })
        .expect("a fold between the changes");
    assert!(pane.runtime.covers(&fold));
    assert_eq!(pane.runtime.neighbour(fold.start - 1, true), Some(fold.end));
    assert_eq!(
        pane.runtime.neighbour(fold.end, false),
        Some(fold.start - 1)
    );
}

/// The keys move the caret and, with Shift, select. A caret that leaves the
/// screen brings the view along.
#[test]
fn the_keyboard_selects_and_scrolls() {
    let before: String = (0..200).map(|line| format!("old {line}\n")).collect();
    let after = before.replace("old", "new");
    let mut pane = Pane::new(&before, &after);
    let point = pane.at(UNIFIED, 0, 0.0);
    pane.press(point);
    pane.send(Event::Mouse(mouse::Event::ButtonReleased(
        mouse::Button::Left,
    )));
    let shift = keyboard::Modifiers::SHIFT;
    pane.named(Named::ArrowDown, shift);
    pane.named(Named::End, shift);
    assert_eq!(pane.copied().as_deref(), Some("old 0\nold 1"));

    // Escape first lets go of the selection, and is then nobody's here.
    pane.named(Named::Escape, keyboard::Modifiers::empty());
    assert_eq!(pane.copied(), None);

    pane.named(Named::End, keyboard::Modifiers::CTRL);
    for _ in 0..4 {
        pane.frame();
    }
    let selection = pane.runtime.selection().unwrap();
    assert_eq!(selection.head.row, 399);
    let (top, height) = pane.runtime.extent(399);
    let shown = pane.runtime.live_diff_viewport();
    assert!(top >= shown.offset && top + height <= shown.offset + SIZE.height + 0.5);
}

/// An agent's edit elsewhere leaves the selection on its lines. One to the
/// selected line itself drops it: it never lands on other text.
#[test]
fn a_rebuilt_comparison_keeps_a_selection_on_its_own_lines() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 5, 0.0), pane.at(UNIFIED, 5, 1.1));
    pane.drag(from, to);
    assert_eq!(pane.copied().as_deref(), Some("}"));

    let previous = pane.runtime.diff_model().unwrap().clone();
    let model = build_diff(BEFORE, &format!("// first\n{AFTER}"));
    let held = pane.runtime.selection().unwrap();
    let moved = carried(&previous, &model, DiffMode::Inline, held).unwrap();
    assert_eq!(line(&model, UNIFIED, moved.head.row), Some("}"));

    let model = build_diff(BEFORE, &AFTER.replace("}\n", "} // end\n"));
    assert_eq!(carried(&previous, &model, DiffMode::Inline, held), None);
}

/// The other layout keeps a selection that is all of one side, and drops one
/// that mixes both.
#[test]
fn switching_layout_keeps_a_selection_of_one_side() {
    let mut pane = Pane::new(BEFORE, AFTER);
    // The two removed lines come before the two added ones.
    let (from, to) = (pane.at(UNIFIED, 1, 0.0), pane.at(UNIFIED, 2, 40.0));
    pane.drag(from, to);
    let mut pane = pane.split();
    let selection = pane.runtime.selection().unwrap();
    assert_eq!(selection.side, OLD);
    assert_eq!(
        pane.copied().as_deref(),
        Some("    let old = 1;\n    print(old);")
    );

    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 1, 0.0), pane.at(UNIFIED, 3, 4.0));
    pane.drag(from, to);
    let pane = pane.split();
    assert_eq!(pane.runtime.selection(), None);
}

/// The unified row of a line whose whitespace change is hidden shows the new
/// text, where a place in the old one means nothing.
#[test]
fn a_selection_in_hidden_old_text_does_not_change_layout() {
    let model = super::super::tests::unspaced_diff("\u{e9}  a\nsame\n", "\u{e9} a\nsame\n");
    assert_eq!(model.hidden_whitespace(), 1);
    let select = |side, row, byte| Selection::caret(side, At { row, byte });
    for (selection, kept) in [
        (select(OLD, 0, 3), false),
        (select(NEW, 0, 3), true),
        (select(OLD, 1, 2), true),
    ] {
        assert_eq!(
            relaid(&model, DiffMode::Split, selection).is_some(),
            kept,
            "{selection:?}"
        );
    }
}

/// A patch without the hidden changes would not be the selected lines', and
/// nor would one that moves another line. A message about them says what they
/// leave out.
#[test]
fn hidden_whitespace_withholds_the_patch() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let after = AFTER.replace("fn main() {", "fn  main() {");
    for (model, copies, hides) in [
        (
            super::super::tests::unspaced_diff(BEFORE, after.as_str()),
            false,
            true,
        ),
        (
            super::super::tests::unspaced_diff("y\nx\n  x\n", "x\ny\n"),
            false,
            false,
        ),
        (build_diff(BEFORE, &after), true, false),
    ] {
        pane.runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(super::super::tests::staged_text_diff(model)),
        );
        drop(
            pane.runtime
                .diff_text_command(pane.card, DiffTextCommand::SelectAll),
        );
        assert_eq!(pane.runtime.diff_patch().is_some(), copies);
        assert!(pane.runtime.diff_reference().is_some());
        let quote = pane.runtime.diff_quote().unwrap();
        assert_eq!(
            quote.contains("the unstaged changes (whitespace changes are hidden):"),
            hides,
            "{quote}"
        );
    }
}

/// The comparison is one stop for the keyboard, and shows its caret there.
#[test]
fn the_text_is_where_the_keyboard_goes() {
    let pane = Pane::new(BEFORE, AFTER);
    assert_eq!(
        pane.runtime.content_focus_target(pane.card),
        Some(diff_focus_id(pane.card))
    );
}

/// The menu's commands act on whole lines, and a command that can do nothing
/// for them is off.
#[test]
fn the_menus_commands_take_the_selected_lines() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 1, 4.0), pane.at(UNIFIED, 4, 3.0));
    pane.drag(from, to);
    let runtime = &pane.runtime;
    assert_eq!(
        runtime.text_without_removed().as_deref(),
        Some("    let new = 2;\n   ")
    );
    assert!(runtime.diff_reference().unwrap().ends_with(":2-3"));
    let patch = runtime.diff_patch().unwrap();
    assert!(patch.ends_with(
        "@@ -1,4 +1,4 @@\n fn main() {\n-    let old = 1;\n-    print(old);\n+    let new = 2;\n+    print(new);\n }\n"
    ));

    // A right-click elsewhere takes the line it is on.
    let point = pane.at(UNIFIED, 0, 2.0);
    pane.move_to(point);
    pane.send(Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Right,
    )));
    assert_eq!(pane.copied().as_deref(), Some("fn main() {"));
    assert_eq!(pane.runtime.diff_patch(), None);
    assert!(pane.runtime.diff_reference().unwrap().ends_with(":1"));
}

/// A key opens the menu for what is selected, wherever that is on screen, and
/// for the caret's line when nothing is.
#[test]
fn a_key_opens_the_menu_for_the_selection() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 1, 0.0), pane.at(UNIFIED, 1, 8.0));
    pane.drag(from, to);
    let selected = pane.runtime.selection();
    pane.key(keyboard::Key::Named(Named::F10), keyboard::Modifiers::SHIFT);
    assert_eq!(pane.runtime.selection(), selected);

    let mut pane = Pane::new(BEFORE, AFTER);
    let at = pane.at(UNIFIED, 0, 2.0);
    pane.drag(at, at);
    pane.key(
        keyboard::Key::Named(Named::ContextMenu),
        keyboard::Modifiers::empty(),
    );
    // The open menu has the keyboard now, so this asks the pane itself.
    assert_eq!(
        Document::selected_text(&pane.runtime).as_deref(),
        Some("fn main() {")
    );
}

/// Asking about the selected lines hands them on as the start of a message.
#[test]
fn asking_an_agent_quotes_the_selected_lines() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 3, 0.0), pane.at(UNIFIED, 3, 8.0));
    pane.drag(from, to);
    let quote = pane.runtime.diff_quote().unwrap();
    assert!(quote.contains(":2, in the unstaged changes:"), "{quote}");
    assert!(quote.contains("\n    let new = 2;\n"), "{quote}");
    // Stage, Revert and a divider come before the nine that take nothing.
    assert_eq!(pane.runtime.diff_text_menu(pane.card).len(), 12);
}

/// A comparison replaced under a double-click's drag moves the word it began
/// on, and the drag goes on from there.
#[test]
fn a_drag_goes_on_from_its_word_when_the_comparison_is_replaced() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let word = pane.at(UNIFIED, 1, 5.0);
    for _ in 0..2 {
        pane.press(word);
    }
    assert_eq!(pane.copied().as_deref(), Some("let"));

    let model = build_diff(BEFORE, &format!("// first\n{AFTER}"));
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(model)),
    );
    pane.frame();
    let next = pane.at(UNIFIED, 2, 9.0);
    pane.move_to(next);
    assert_eq!(pane.copied().as_deref(), Some("let old"));
    let above = pane.at(UNIFIED, 1, 0.5);
    pane.move_to(above);
    assert_eq!(pane.copied().as_deref(), Some("fn main() {\n    let"));
}

/// The document names the caret's line by the node that line has, and by the
/// same one each time, or a reader would lose it or hear it again.
#[test]
fn the_carets_line_is_one_node_from_read_to_read() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let point = pane.at(UNIFIED, 0, 0.0);
    pane.press(point);
    let mut line = || {
        let nodes = pane.nodes();
        let (_, document) = nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Document)
            .expect("the diff is a document");
        let id = document.active_descendant().expect("the caret has a line");
        let (_, line) = nodes
            .iter()
            .find(|(node, _)| *node == id)
            .expect("the line is in the tree");
        (id, line.label().map(str::to_owned))
    };
    let first = line();
    assert_eq!(first.1.as_deref(), Some("fn main() {"));
    assert_eq!(line(), first);
}

/// Space stages the selected lines and Delete reverts them, once however long
/// the key is held. A caret alone is no selection.
#[test]
fn space_stages_and_delete_reverts_the_selected_lines() {
    let space = || keyboard::Key::Character(" ".into());
    let delete = || keyboard::Key::Named(Named::Delete);
    let none = keyboard::Modifiers::empty();
    let mut pane = Pane::new(BEFORE, AFTER);
    let at = pane.at(UNIFIED, 3, 2.0);
    pane.drag(at, at);
    assert!(pane.pressed(space(), none, false).is_empty());
    assert!(pane.pressed(delete(), none, false).is_empty());

    // Only the first added line.
    let (from, to) = (pane.at(UNIFIED, 3, 0.0), pane.at(UNIFIED, 3, 8.0));
    pane.drag(from, to);
    assert!(pane.pressed(space(), none, true).is_empty());
    let shift = keyboard::Modifiers::SHIFT;
    assert!(pane.pressed(space(), shift, false).is_empty());
    let staged = pane.pressed(space(), none, false);
    let [RepositoryAction::StageLines { lines, stage, .. }] = &staged[..] else {
        panic!("{staged:?}");
    };
    assert!(*stage);
    let Some(HunkStaging::Patch(request)) = pane.runtime.line_staging(lines, true) else {
        panic!("a patch");
    };
    assert_eq!(
        request.hunks,
        "@@ -1,4 +1,5 @@\n fn main() {\n     let old = 1;\n     print(old);\n+    let new = 2;\n }\n"
    );
    assert!(pane.runtime.line_staging(lines, false).is_none());

    let mut reverted = pane.pressed(delete(), none, false);
    let action = reverted.pop().expect("Delete reverts");
    drop(pane.runtime.update(action));
    assert_eq!(
        pane.runtime.editor_text().unwrap(),
        "fn main() {\n    print(new);\n}\n"
    );
    drop(
        pane.runtime
            .update(RepositoryAction::Undo { card: pane.card }),
    );
    assert_eq!(pane.runtime.editor_text().unwrap(), AFTER);
}

/// Enter opens the caret's line in the editor, once however long it is held,
/// and says why when the file isn't there to edit.
#[test]
fn enter_opens_the_carets_line_in_the_editor() {
    let enter = || keyboard::Key::Named(Named::Enter);
    let none = keyboard::Modifiers::empty();
    let mut pane = Pane::new(BEFORE, AFTER);
    assert!(pane.pressed(enter(), none, false).is_empty());
    let at = pane.at(UNIFIED, 3, 2.0);
    pane.drag(at, at);
    assert!(pane.pressed(enter(), none, true).is_empty());
    let shift = keyboard::Modifiers::SHIFT;
    assert!(pane.pressed(enter(), shift, false).is_empty());
    let opened = pane.pressed(enter(), none, false);
    assert!(
        matches!(
            opened[..],
            [RepositoryAction::DiffText {
                command: DiffTextCommand::OpenInEditor,
                ..
            }]
        ),
        "{opened:?}"
    );
    // Held on, it breaks no lines in the file it opened.
    let held = Event::Keyboard(keyboard::Event::KeyPressed {
        key: enter(),
        modified_key: enter(),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: none,
        text: None,
        repeat: true,
    });
    assert!(crate::interaction::follows_menu_key(&held));

    pane.runtime.document = DocumentState::None;
    assert!(matches!(
        pane.runtime.diff_text_key(pane.card, &enter()),
        Some(RepositoryAction::LinesRefused { .. })
    ));
}

/// A selection whose lines an agent has changed names other lines than the
/// reader chose, so it stages and reverts nothing until it is made again, and
/// lines carried by an action name nothing in the comparison after.
#[test]
fn lines_that_changed_under_a_selection_are_neither_staged_nor_reverted() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 0, 0.0), pane.at(UNIFIED, 5, 1.1));
    pane.drag(from, to);
    let earlier = pane.runtime.lines_ref().unwrap();
    assert!(pane.runtime.line_staging(&earlier, true).is_some());
    let refusals = |pane: &Pane| -> Vec<bool> {
        let entries = pane.runtime.change_entries();
        entries.iter().map(|(_, _, why)| why.is_some()).collect()
    };
    assert_eq!(refusals(&pane), [false, false]);
    let show = |pane: &mut Pane, after: &str| {
        let model = build_diff(BEFORE, after);
        pane.runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(super::super::tests::staged_text_diff(model)),
        );
        pane.frame();
    };
    // Both ends are where they were; what is between them isn't.
    show(&mut pane, &AFTER.replace("new = 2", "new = 3"));
    assert!(!pane.runtime.selection().unwrap().is_empty());
    assert!(pane.runtime.selection_altered());
    assert_eq!(refusals(&pane), [true, true]);
    assert!(pane.runtime.line_staging(&earlier, true).is_none());
    let space = keyboard::Key::Character(" ".into());
    let pressed = pane.pressed(space, keyboard::Modifiers::empty(), false);
    assert!(
        matches!(pressed[..], [RepositoryAction::LinesRefused { .. }]),
        "{pressed:?}"
    );

    pane.drag(from, to);
    assert!(!pane.runtime.selection_altered());
    // The same lines further down are still the ones chosen.
    let (from, to) = (pane.at(UNIFIED, 5, 0.0), pane.at(UNIFIED, 5, 1.1));
    pane.drag(from, to);
    show(
        &mut pane,
        &format!("// first\n{}", AFTER.replace("new = 2", "new = 3")),
    );
    assert!(!pane.runtime.selection_altered());
}

/// Once the selected lines are gone, as after staging them, the keyboard goes
/// on from where they were.
#[test]
fn the_caret_stays_where_staged_lines_were() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 4, 0.0), pane.at(UNIFIED, 4, 8.0));
    pane.drag(from, to);
    let model = build_diff(
        &BEFORE.replace("    print(old);\n", "    print(new);\n"),
        AFTER,
    );
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(model)),
    );
    let selection = pane.runtime.selection().unwrap();
    assert!(selection.is_empty());
    assert_eq!(selection.head, At { row: 4, byte: 0 });
}

/// The staged comparison of a file edited again since: five lines came above
/// the staged change and one below it went.
fn staged_then_edited() -> Pane {
    let head: String = (1..=80).map(|line| format!("line {line}\n")).collect();
    let staged = head.replace("line 40\n", "staged 40\n");
    let buffer = format!("{}{}", "top\n".repeat(5), staged.replace("line 70\n", ""));
    let mut pane = Pane::new(&staged, &buffer);
    let card = pane.card;
    let runtime = &mut pane.runtime;
    runtime.selected.as_mut().unwrap().staged = true;
    let FileListState::Ready(files) = &mut runtime.files else {
        panic!("the list is ready");
    };
    files[0].staged = true;
    drop(runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::HeadToIndex,
    }));
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(super::super::tests::staged_text_diff(build_diff(
            &head, &staged,
        ))),
    );
    pane
}

fn buffer_line(runtime: &RepositoryRuntime, line: usize) -> String {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("a buffer is open");
    };
    document
        .content
        .text()
        .lines()
        .nth(line)
        .unwrap_or_default()
        .to_owned()
}

/// A staged line has another number in the file once that is edited again.
#[test]
fn open_in_editor_goes_to_the_line_where_it_is_now() {
    let mut pane = staged_then_edited();
    let model = pane.runtime.diff_model().unwrap();
    let row = model
        .inline_rows
        .iter()
        .position(|row| row.kind == DiffRowKind::Addition)
        .unwrap();
    pane.runtime
        .select(Some(Selection::caret(UNIFIED, At { row, byte: 0 })));
    drop(pane.runtime.update(RepositoryAction::DiffText {
        card: pane.card,
        command: DiffTextCommand::OpenInEditor,
    }));
    let DocumentState::Editable(document) = &pane.runtime.document else {
        panic!("a buffer is open");
    };
    let caret = document.content.cursor().position.line;
    assert_eq!(buffer_line(&pane.runtime, caret), "staged 40");
}

#[test]
fn switching_between_a_staged_diff_and_the_editor_keeps_the_line() {
    let mut pane = staged_then_edited();
    let card = pane.card;
    super::super::test_support::read_line(&mut pane.runtime, card, 41);
    assert_eq!(super::super::tests::top_text(&pane.runtime), "line 41");
    drop(
        pane.runtime
            .update(RepositoryAction::ApplySourceSurface { card, diff: false }),
    );
    let top = pane.runtime.viewports.editor.line;
    assert_eq!(buffer_line(&pane.runtime, top), "line 41");

    // The editor is moved, and what it shows is found in the comparison.
    let DocumentState::Editable(document) = &mut pane.runtime.document else {
        panic!("a buffer is open");
    };
    document
        .content
        .restore_scroll_position(text_editor::ScrollPosition {
            line: top + 10,
            vertical: 0.0,
            horizontal: 0.0,
        });
    drop(
        pane.runtime
            .update(RepositoryAction::ApplySourceSurface { card, diff: true }),
    );
    assert_eq!(super::super::tests::top_text(&pane.runtime), "line 51");
}
