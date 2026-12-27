//! Selecting and copying a comparison's text, driven through the pane's own
//! view as the pointer and keyboard would drive it.
use super::*;
use crate::diff_view::build_diff;
use crate::repository_widget::tests::StubDiffReview;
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
            diff_surface(self.card, &self.runtime),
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
            diff_surface(self.card, &self.runtime),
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
            diff_surface(self.card, &self.runtime),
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

    /// What the copy chord copies now, if anything.
    pub(in crate::repository_widget) fn copied(&mut self) -> Option<String> {
        self.clipboard.0.clear();
        self.key(
            keyboard::Key::Character("c".into()),
            keyboard::Modifiers::COMMAND,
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
        keyboard::Modifiers::COMMAND,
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
        keyboard::Modifiers::COMMAND,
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

/// A comment opens beneath the last line it is on, which may be folded away
/// or off the screen when the lines were selected upwards or all at once. It
/// is drawn before the comment takes the keyboard.
#[test]
fn a_commented_line_is_shown_wherever_it_was() {
    use crate::github::ReviewDiffSide::{Left, Right};
    let lines: Vec<String> = (0..80).map(|line| format!("line {line}\n")).collect();
    let before = lines.concat();
    let after = before
        .replace("line 2\n", "new 2\n")
        .replace("line 70\n", "new 70\n");
    // The rows above line 41 hold both sides of the first change.
    for (side, line, row) in [(Right, 41, 41), (Right, 80, 81), (Left, 71, 71)] {
        let mut pane = Pane::new(&before, &after);
        drop(pane.runtime.reveal_reviewed_line(side, line));
        let folded = pane.runtime.diff_layout().unwrap().folded(DiffMode::Inline);
        assert!(
            matches!(folded.row(folded.display(row)), DisplayRow::Code(shown) if shown == row),
            "{side:?} {line} is not folded"
        );
        let (top, height) = pane.runtime.extent(row);
        let offset = pane.runtime.diff_viewport.offset;
        assert!(
            top >= offset && top + height <= offset + SIZE.height,
            "{side:?} {line} is on screen"
        );
    }

    let mut pane = Pane::new(&before, &after);
    drop(pane.runtime.reveal_reviewed_line(Right, 900));
    assert_eq!(pane.runtime.diff_viewport.offset, 0.0);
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

    pane.named(Named::End, keyboard::Modifiers::COMMAND);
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
    // Two for the lines and two for their change, three copies, two for
    // elsewhere and two for the text, with a line between each.
    assert_eq!(
        pane.runtime
            .diff_text_menu::<view::NoReview, _>(pane.card, None, std::convert::identity)
            .len(),
        14
    );
}

/// The menu stages or reverts the change the caret is in, so the keyboard
/// needs no button beside the code.
#[test]
fn the_menu_stages_or_reverts_the_change_at_the_caret() {
    let after = "one\nTWO\nthree\nfour\nfive\n";
    let mut pane = Pane::new("one\ntwo\nthree\nfour\n", after);
    let card = pane.card;
    for (row, hunk) in [
        (0, None),
        (1, Some(0)),
        (2, Some(0)),
        (3, None),
        (5, Some(1)),
    ] {
        pane.runtime
            .select(Some(Selection::caret(UNIFIED, At { row, byte: 0 })));
        let entries = pane.runtime.change_entries();
        for label in ["Stage this change", "Revert this change"] {
            let (_, _, refusal) = entries
                .iter()
                .find(|(named, ..)| named == label)
                .expect("it is offered");
            assert_eq!(refusal.is_none(), hunk.is_some(), "{label}, row {row}");
        }
        let Some(hunk) = hunk else { continue };
        let RepositoryAction::StageHunk {
            hunk: asked, stage, ..
        } = pane.runtime.text_action(card, DiffTextCommand::StageChange)
        else {
            panic!("it stages");
        };
        assert!(stage);
        assert_eq!(asked.hunk, pane.runtime.diff_model().unwrap().hunks[hunk]);
    }

    let revert = pane
        .runtime
        .text_action(card, DiffTextCommand::RevertChange);
    drop(pane.runtime.update(revert));
    assert!(pane.runtime.is_dirty(), "the last change is taken back");
}

/// While whitespace is ignored the menu says what to do about it, rather than
/// to wait for changes that have all been read.
#[test]
fn the_menu_says_that_hidden_whitespace_withholds_a_change() {
    let (before, after) = ("a\nb\nc\nd\n", "  a\nb\nc\nD\n");
    let mut pane = Pane::new(before, after);
    pane.runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(
            super::super::tests::unspaced_diff(before, after),
        )),
    );
    let model = pane.runtime.diff_model().unwrap();
    let row = model.change_starts(DiffMode::Inline)[0];
    assert!(pane.runtime.hunks_withheld());
    pane.runtime.select(Some(Selection {
        side: UNIFIED,
        anchor: At { row, byte: 0 },
        head: At {
            row: row + 1,
            byte: 1,
        },
    }));
    assert_eq!(
        pane.runtime
            .change_entries()
            .iter()
            .map(|(label, _, refusal)| (&**label, *refusal))
            .collect::<Vec<_>>(),
        [
            (
                "Stage this change",
                Some("Show whitespace to stage part of the file")
            ),
            (
                "Revert this change",
                Some("Show whitespace to revert part of the file")
            )
        ]
    );
}

/// Once the last change is staged or unstaged the pane shows it on the other
/// side of the index. There the menu says where to undo that, rather than to
/// wait for something.
#[test]
fn the_menu_says_where_to_undo_a_stage_the_pane_followed() {
    for (stage, status, section) in [
        (true, "M ", "Staged"),
        (false, " M", "Unstaged"),
        (false, "??", "Untracked"),
    ] {
        let mut pane = Pane::new(BEFORE, AFTER);
        let card = pane.card;
        let runtime = &mut pane.runtime;
        let file = |staged| RepositoryFile {
            staged,
            unstaged: !staged,
            status: Some(status.into()),
            ..listed(&Pane::new(BEFORE, AFTER).runtime)
        };
        if !stage {
            drop(runtime.update(RepositoryAction::OpenWorkingDiff {
                card,
                file: file(true),
                basis: DiffBasis::HeadToIndex,
            }));
            show(runtime, BEFORE, AFTER);
        }
        assert_eq!(runtime.followed_refusal(), None);
        list(runtime, card, vec![file(stage)]);
        if !stage {
            not_committed(runtime, card);
        }
        let basis = if stage {
            DiffBasis::HeadToIndex
        } else {
            DiffBasis::IndexToWorktree
        };
        assert_eq!(runtime.diff_basis, basis);
        show(runtime, BEFORE, AFTER);

        let reason = runtime.followed_refusal();
        assert!(reason.is_some_and(|reason| reason.ends_with(&format!("from {section}"))));

        let row = runtime
            .diff_model()
            .unwrap()
            .change_starts(DiffMode::Inline)[0];
        runtime.select(Some(Selection::caret(UNIFIED, At { row, byte: 0 })));
        let label = if stage {
            "Unstage this change"
        } else {
            "Stage this change"
        };
        // The key says the same of the selected lines, and so does the entry
        // for the change they are part of.
        let entries = runtime.change_entries();
        let refusal = |command: DiffTextCommand| {
            entries
                .iter()
                .find(|(_, offered, _)| *offered == command)
                .and_then(|(_, _, refusal)| *refusal)
        };
        assert_eq!(refusal(DiffTextCommand::StageLines), reason);
        assert_eq!(refusal(DiffTextCommand::StageChange), reason);
        assert!(entries.iter().any(|(named, ..)| named == label));
        let line = |byte| At { row, byte };
        runtime.select(Some(Selection {
            side: UNIFIED,
            anchor: line(0),
            head: line(4),
        }));
        let space = keyboard::Key::Character(" ".into());
        assert!(matches!(
            runtime.diff_text_key(card, &space),
            Some(RepositoryAction::LinesRefused { reason: said, .. }) if Some(said) == reason
        ));

        // Opened from there, it is what the reader asked for.
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file: file(stage),
            basis,
        }));
        show(runtime, BEFORE, AFTER);
        assert_eq!(runtime.followed_refusal(), None);
    }
}

/// A file read as staged that comes into conflict, at once or after it was
/// unstaged, is in neither of those lists.
#[test]
fn a_followed_file_in_conflict_is_sent_to_the_conflicts() {
    for unstaged_first in [false, true] {
        let mut pane = Pane::new(BEFORE, AFTER);
        let card = pane.card;
        let runtime = &mut pane.runtime;
        let file = |staged, unstaged| RepositoryFile {
            staged,
            unstaged,
            conflicted: staged && unstaged,
            ..listed(&Pane::new(BEFORE, AFTER).runtime)
        };
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file: file(true, false),
            basis: DiffBasis::HeadToIndex,
        }));
        show(runtime, BEFORE, AFTER);
        if unstaged_first {
            list(runtime, card, vec![file(false, true)]);
            not_committed(runtime, card);
            show(runtime, BEFORE, AFTER);
        }
        list(runtime, card, vec![file(true, true)]);
        if !unstaged_first {
            not_committed(runtime, card);
        }
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        let reason = runtime.followed_refusal().expect("it isn't staged now");
        assert!(reason.ends_with("from Conflicts"), "{reason}");
    }
}

/// Staging a change moves the caret on to the next one, in either layout, so
/// that change after change can be staged without finding a place again.
#[test]
fn staging_change_after_change_keeps_a_caret() {
    let before = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let after = "one\nTWO\nthree\nfive\nsix\nSEVEN\n";
    // What the index holds as the changes are staged, from the first.
    let staged = [
        "one\nTWO\nthree\nfour\nfive\nsix\nseven\n",
        "one\nTWO\nthree\nfive\nsix\nseven\n",
    ];
    for split in [false, true] {
        let mut pane = Pane::new(before, after);
        if split {
            pane = pane.split();
        }
        let mode = pane.runtime.diff_mode;
        let model = pane.runtime.diff_model().unwrap().clone();
        assert_eq!(model.hunks.len(), 3);
        // The last row of the first change, where its lines were read to.
        let first = model.change_starts(mode)[0] + usize::from(!split);
        pane.runtime.set_keyboard(true);
        pane.runtime.select(Some(caret_on(&model, mode, first)));
        for index in staged {
            pane.runtime.index_mutation_started();
            pane.runtime.index_mutation_finished();
            pane.runtime.set_diff_state(
                DiffBasis::IndexToWorktree,
                DiffState::ready(super::super::tests::staged_text_diff(build_diff(
                    index, after,
                ))),
            );
            let model = pane.runtime.diff_model().unwrap();
            let caret = pane.runtime.selection().expect("a caret to go on from");
            assert!(caret.is_empty());
            assert_eq!(caret.head.row, model.change_starts(mode)[0], "{split}");
            assert!(pane.runtime.selected_change().is_some());
            assert!(pane.runtime.take_reveal(), "it is brought into view");
        }

        // An edit to an unchanged line leaves the caret near it, and what is
        // on screen where it is.
        let model = pane.runtime.diff_model().unwrap().clone();
        pane.runtime.select(Some(caret_on(&model, mode, 2)));
        pane.runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(super::super::tests::staged_text_diff(build_diff(
                &staged[1].replace("three\n", ""),
                &after.replace("three\n", ""),
            ))),
        );
        assert_eq!(pane.runtime.selection().unwrap().head.row, 2);
        assert!(!pane.runtime.take_reveal());

        // Without the keyboard there is nothing to go on with.
        pane.runtime.set_keyboard(false);
        if !split {
            let model = pane.runtime.diff_model().unwrap().clone();
            let change = model.change_starts(mode)[0];
            pane.runtime.select(Some(caret_on(&model, mode, change)));
            pane.runtime.set_diff_state(
                DiffBasis::IndexToWorktree,
                DiffState::ready(super::super::tests::staged_text_diff(build_diff(
                    "one\nsix\n",
                    "one\nsix\nother\n",
                ))),
            );
            assert_eq!(pane.runtime.selection(), None);
        }
    }
}

/// Answers the comparison `runtime` shows with one of two texts.
fn show(runtime: &mut RepositoryRuntime, before: &str, after: &str) {
    runtime.set_diff_state(
        runtime.diff_basis.clone(),
        DiffState::ready(super::super::tests::staged_text_diff(build_diff(
            before, after,
        ))),
    );
}

/// Git's list of changed files, asked for now and answered at once.
fn list(runtime: &mut RepositoryRuntime, card: CardId, files: Vec<RepositoryFile>) {
    drop(runtime.refresh_visible(card));
    let identity = AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    };
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    }));
}

/// Answers the search of the last commit for the change that left Git's list.
fn not_committed(runtime: &mut RepositoryRuntime, card: CardId) {
    assert!(runtime.finds_change());
    let identity = runtime.current_identity(card, runtime.selected_path().unwrap().into());
    let previous = runtime.diff_basis.clone();
    drop(runtime.update(RepositoryAction::DiffBasisRefreshed {
        identity,
        previous,
        result: Ok(ResolvedBasis::NoCommit),
    }));
}

/// The open file as Git lists it.
fn listed(runtime: &RepositoryRuntime) -> RepositoryFile {
    runtime.selected.clone().expect("a file is open")
}

/// A text that lost its last change keeps the keyboard's place until Git has
/// said where the change went, and then gives it up once.
#[test]
fn a_text_without_changes_waits_for_git_to_say_so() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    let runtime = &mut pane.runtime;
    show(runtime, BEFORE, BEFORE);
    assert_eq!(runtime.settle_diff_keyboard(), None, "it was elsewhere");

    // The text can come back before Git answers.
    show(runtime, BEFORE, AFTER);
    runtime.set_keyboard(true);
    assert_eq!(runtime.settle_diff_keyboard(), None, "it is still there");
    show(runtime, BEFORE, BEFORE);
    assert_eq!(runtime.settle_diff_keyboard(), None);
    show(runtime, BEFORE, AFTER);
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Text));
    assert_eq!(runtime.settle_diff_keyboard(), None, "it is told once");

    // A file that stays listed, as for its mode, has no text to come.
    runtime.set_keyboard(true);
    show(runtime, BEFORE, BEFORE);
    assert_eq!(runtime.settle_diff_keyboard(), None);
    let file = listed(runtime);
    list(runtime, card, vec![file]);
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Finished));
    assert_eq!(runtime.settle_diff_keyboard(), None);

    // The person went to another pane meanwhile.
    show(runtime, BEFORE, AFTER);
    runtime.set_keyboard(true);
    show(runtime, BEFORE, BEFORE);
    runtime.release_diff_keyboard();
    assert_eq!(runtime.settle_diff_keyboard(), None);
    show(runtime, BEFORE, AFTER);
    assert_eq!(runtime.settle_diff_keyboard(), None);
}

/// Changes that are only hidden are still there, so the file isn't finished.
#[test]
fn hidden_changes_do_not_finish_a_file() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let runtime = &mut pane.runtime;
    let spaced = BEFORE.replace("    ", "  ");
    show(runtime, BEFORE, &spaced);
    runtime.set_keyboard(true);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(super::super::tests::staged_text_diff(
            super::super::tests::unspaced_diff(BEFORE, spaced),
        )),
    );
    assert!(runtime.diff_model().unwrap().is_empty());
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Pane));
}

/// A change staged under the reader goes on as the staged comparison, whose
/// text keeps the keyboard throughout.
#[test]
fn a_staged_change_keeps_the_keyboard_in_its_text() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    let runtime = &mut pane.runtime;
    runtime.set_keyboard(true);
    let staged = RepositoryFile {
        staged: true,
        unstaged: false,
        status: Some("M ".into()),
        ..listed(runtime)
    };
    list(runtime, card, vec![staged]);
    assert_eq!(runtime.diff_basis, DiffBasis::HeadToIndex);
    assert!(runtime.diff_text_visible() && runtime.has_keyboard());
    assert_eq!(runtime.settle_diff_keyboard(), None);
    show(runtime, BEFORE, AFTER);
    assert!(runtime.diff_text_visible() && runtime.has_keyboard());
    assert_eq!(runtime.settle_diff_keyboard(), None);
}

/// A change that has left Git's list is looked for in the last commit first.
/// Without it the file is finished, also when its text was read again first
/// and had no change left.
#[test]
fn a_discarded_change_gives_up_the_keyboard_once_it_is_not_found() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    let runtime = &mut pane.runtime;
    runtime.set_keyboard(true);
    list(runtime, card, Vec::new());
    assert!(runtime.finds_change() && runtime.diff_text_visible());
    assert_eq!(runtime.settle_diff_keyboard(), None);

    not_committed(runtime, card);
    assert!(runtime.lost_change());
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Finished));

    let mut pane = Pane::new(BEFORE, AFTER);
    let card = pane.card;
    let runtime = &mut pane.runtime;
    runtime.set_keyboard(true);
    show(runtime, BEFORE, BEFORE);
    assert_eq!(runtime.settle_diff_keyboard(), None);
    list(runtime, card, Vec::new());
    assert_eq!(runtime.settle_diff_keyboard(), None, "it may be committed");
    not_committed(runtime, card);
    assert!(runtime.lost_change());
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Finished));
}

/// Another file's text gets the keyboard once it is drawn, with the caret on
/// its change. One that was only renamed has no text, and leaves it with the
/// pane.
#[test]
fn a_step_to_another_file_takes_the_keyboard_along() {
    for renamed in [false, true] {
        let mut pane = Pane::new(BEFORE, AFTER);
        let card = pane.card;
        let runtime = &mut pane.runtime;
        runtime.set_keyboard(true);
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file: RepositoryFile {
                path: "new-name.txt".into(),
                staged: true,
                staged_old_path: Some(OldPath::Renamed("old-name.txt".into())),
                ..RepositoryFile::default()
            },
            basis: DiffBasis::HeadToIndex,
        }));
        assert_eq!(runtime.settle_diff_keyboard(), None, "it is being read");
        show(runtime, BEFORE, if renamed { BEFORE } else { AFTER });
        if renamed {
            assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Pane));
            continue;
        }
        assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Text));
        let change = runtime
            .diff_model()
            .unwrap()
            .change_starts(runtime.diff_mode)[0];
        assert_eq!(runtime.selection().unwrap().head.row, change);
    }
}

/// An error in place of the text leaves nothing to wait for, and the keyboard
/// with the pane, which offers to try again.
#[test]
fn an_error_in_place_of_the_text_gives_up_the_keyboard() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let runtime = &mut pane.runtime;
    runtime.set_keyboard(true);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Error("Git didn’t answer".into())),
    );
    assert_eq!(runtime.settle_diff_keyboard(), Some(DiffKeyboard::Pane));
}

/// A revert that is still to be saved by hand keeps the pane; one that saves
/// itself waits for the save, and for Git after it.
#[test]
fn a_reverted_change_waits_only_for_a_save_that_is_coming() {
    for auto_save in [false, true] {
        let mut pane = Pane::new(BEFORE, AFTER);
        let card = pane.card;
        let runtime = &mut pane.runtime;
        runtime.set_auto_save(auto_save);
        runtime.source_surface = SourceSurface::Editor;
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        assert!(runtime.is_dirty());
        runtime.source_surface = SourceSurface::Diff;
        show(runtime, BEFORE, AFTER);
        runtime.set_keyboard(true);
        show(runtime, BEFORE, BEFORE);
        let expected = (!auto_save).then_some(DiffKeyboard::Pane);
        assert_eq!(runtime.settle_diff_keyboard(), expected);
    }
}

/// A hunk's buttons say which lines they are for.
#[test]
fn a_hunk_is_named_by_its_lines() {
    use crate::repository_widget::view::hunk_lines;
    let lines = |before: &str, after: &str| hunk_lines(&build_diff(before, after).hunks[0]);
    assert_eq!(lines("a\nb\n", "a\nB\n"), "line 2");
    assert_eq!(lines("a\n", "a\nb\nc\n"), "lines 2–3");
    assert_eq!(lines("a\nb\nc\n", "a\n"), "removed lines 2–3");
}

/// The menu comments on the selected lines of a pull request, on the new side
/// where there is one.
#[test]
fn the_menu_comments_on_the_selected_lines() {
    use crate::github::ReviewDiffSide::{Left, Right};
    let mut pane = Pane::new(BEFORE, AFTER);
    let basis = DiffBasis::PullRequest {
        number: 1,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: Oid::parse("1".repeat(40)).unwrap(),
        merge_base: Oid::parse("2".repeat(40)).unwrap(),
    };
    let review = StubDiffReview {
        authority: true,
        current: Some(basis.clone()),
        has_annotation: false,
    };
    for (shown, _) in &mut pane.runtime.diffs {
        *shown = basis.clone();
    }
    pane.runtime.diff_basis = basis;
    for ((from, to), label, expected) in [
        ((1, 1), "Comment on this line", (Left, 2, 2)),
        ((1, 2), "Comment on selected lines", (Left, 2, 3)),
        ((2, 4), "Comment on selected lines", (Right, 2, 3)),
        ((0, 0), "Comment on this line", (Right, 1, 1)),
    ] {
        pane.runtime.select(Some(Selection {
            side: UNIFIED,
            anchor: At { row: from, byte: 0 },
            head: At { row: to, byte: 4 },
        }));
        assert_eq!(pane.runtime.commented_lines(), Some(expected), "{label}");
        let (side, first, last) = expected;
        let context = DiffReviewContext::new(
            pane.card,
            &pane.runtime,
            &review,
            "file.rs",
            pane.runtime.diff_model().unwrap(),
        );
        let Some(RepositoryAction::ReviewLine { anchor, .. }) =
            context.comment_action(side, first, last)
        else {
            panic!("a comment begins");
        };
        assert_eq!(
            (anchor.side, anchor.start_line, anchor.line),
            (side, u64::from(first), u64::from(last))
        );
        let entries = |review: Option<DiffReviewContext<'_, StubDiffReview>>| {
            pane.runtime
                .diff_text_menu(pane.card, review, std::convert::identity)
                .len()
        };
        assert_eq!(
            entries(Some(context)),
            entries(None) + 2,
            "a review adds one entry, set apart by a divider"
        );
    }

    let unread = StubDiffReview {
        authority: false,
        current: None,
        has_annotation: false,
    };
    let context = DiffReviewContext::new(
        pane.card,
        &pane.runtime,
        &unread,
        "file.rs",
        pane.runtime.diff_model().unwrap(),
    );
    assert!(context.comment_action(Right, 1, 1).is_none());
}

/// A mixed unified selection comments on whichever side carries more of the
/// selected lines (preferring the new side on a tie), instead of dropping
/// removed lines for a single new line.
#[test]
fn mixed_unified_selection_comments_on_the_predominant_side() {
    use crate::github::ReviewDiffSide::{Left, Right};
    // 3 deleted rows (old lines 2..=4) + 1 added row (new line 2),
    // surrounded by context rows (old 1 / new 1 and old 5 / new 3).
    const THREE_DELETED: &str = "line 1\nold 2\nold 3\nold 4\nline 5\n";
    const ONE_ADDED: &str = "line 1\nnew 2\nline 5\n";
    let pane = Pane::new(THREE_DELETED, ONE_ADDED);
    for ((from, to), expected) in [
        ((1, 4), (Left, 2, 4)),  // 3 deleted + 1 added -> Left
        ((0, 3), (Left, 1, 4)),  // 1 context + 3 deleted -> Left covers all 4
        ((3, 5), (Right, 2, 3)), // 1 deleted + 1 added + 1 context (tie) -> Right
        ((4, 5), (Right, 2, 3)), // 1 added + 1 context -> Right
    ] {
        pane.runtime.select(Some(Selection {
            side: UNIFIED,
            anchor: At { row: from, byte: 0 },
            head: At { row: to, byte: 4 },
        }));
        assert_eq!(
            pane.runtime.commented_lines(),
            Some(expected),
            "rows {from}..={to}"
        );
    }

    let split = Pane::new(THREE_DELETED, ONE_ADDED).split();
    for (side, (from, to), expected) in [(OLD, (0, 3), (Left, 1, 4)), (NEW, (0, 3), (Right, 1, 2))]
    {
        split.runtime.select(Some(Selection {
            side,
            anchor: At { row: from, byte: 0 },
            head: At { row: to, byte: 4 },
        }));
        assert_eq!(
            split.runtime.commented_lines(),
            Some(expected),
            "split {side:?} rows {from}..={to}"
        );
    }
}

/// Tab passes the numbers a pointer comments with, which still say what they
/// are for.
#[test]
fn line_numbers_are_no_tab_stops() {
    use cosmic::iced::advanced::widget::{Tree, operation};
    use cosmic::iced::advanced::{Layout, layout};

    /// The controls Tab stops at.
    struct Stops(usize);
    impl Operation for Stops {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.0 += usize::from(state.is_focus_stop());
        }
    }

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let model = build_diff(BEFORE, AFTER);
    let typography = DiffTypography::default();
    let mut row = inline_diff_row_with_review(
        &model,
        &model.inline_rows[1],
        None,
        &DiffPalette::new(&cosmic::theme::active()),
        40.0,
        DrawnCode::one_line(300.0, 0.0),
        Some(RepositoryAction::RefreshFiles {
            card: CardId::new(),
        }),
        typography,
    );
    let mut tree = Tree::new(row.as_widget());
    let node =
        row.as_widget_mut()
            .layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, SIZE));
    let mut stops = Stops(0);
    row.as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut stops);
    assert_eq!(stops.0, 0);
    let nodes = row
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(nodes.root().iter().chain(nodes.children()).any(|node| {
        node.node().label() == Some("Comment on line 2")
            && node
                .node()
                .supports_action(iced_accessibility::accesskit::Action::Click)
    }));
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

/// An agent's edit to the line under the caret is no step the person took, so
/// the caret stays by it and the view where it is.
#[test]
fn an_agents_edit_under_the_caret_leaves_it_there() {
    let before = "a\nb\nc\nd\n";
    for split in [false, true] {
        let mut pane = Pane::new(before, "A\nb\nc\nD\n");
        if split {
            pane = pane.split();
        }
        let mode = pane.runtime.diff_mode;
        let model = pane.runtime.diff_model().unwrap().clone();
        let last = model.row_count(mode) - 1;
        pane.runtime.set_keyboard(true);
        pane.runtime.select(Some(caret_on(&model, mode, last)));
        show(&mut pane.runtime, before, "AA\nb\nc\nDD\n");
        assert_eq!(pane.runtime.selection().unwrap().head.row, last, "{split}");
        assert!(!pane.runtime.take_reveal());
    }
}

/// Reverting the first of two added blank lines selects neither the other,
/// which takes its place, nor anything else, so a second Delete does nothing.
/// Nor does it once Git is given something else to do meanwhile.
#[test]
fn reverting_one_of_two_lines_that_say_the_same_leaves_the_other() {
    let before = "a\nb\n";
    for (split, mutates) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut pane = Pane::new(before, "a\n\n\nb\n");
        if split {
            pane = pane.split();
        }
        let side = if split { NEW } else { UNIFIED };
        let (from, to) = (pane.at(side, 1, 0.0), pane.at(side, 2, 0.0));
        pane.drag(from, to);
        assert_eq!(pane.runtime.selection().unwrap().rows(), 1..2);
        let delete = |pane: &mut Pane| {
            let key = keyboard::Key::Named(Named::Delete);
            pane.pressed(key, keyboard::Modifiers::empty(), false)
        };
        let action = delete(&mut pane).pop().expect("Delete reverts");
        drop(pane.runtime.update(action));
        let left = "a\n\nb\n";
        assert_eq!(pane.runtime.editor_text().unwrap(), left);
        if mutates {
            pane.runtime.index_mutation_started();
        }
        assert!(delete(&mut pane).is_empty(), "nothing replaces the notice");

        show(&mut pane.runtime, before, left);
        pane.frame();
        let caret = pane.runtime.selection().expect("a caret to go on from");
        assert!(caret.is_empty());
        assert_eq!(caret.head.row, 1, "on the line that is left");
        assert!(delete(&mut pane).is_empty());
        assert_eq!(pane.runtime.editor_text().unwrap(), left);
    }
}

/// While a comparison is read again, Space and Delete say so alike.
#[test]
fn both_keys_say_that_the_changes_are_still_being_read() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 3, 0.0), pane.at(UNIFIED, 3, 8.0));
    pane.drag(from, to);
    pane.runtime.retain_displayed_diff();
    assert!(pane.runtime.current_diff_model().is_none());
    let said = |key| match pane.runtime.diff_text_key(pane.card, &key) {
        Some(RepositoryAction::LinesRefused { reason, .. }) => reason,
        other => panic!("{other:?}"),
    };
    let space = said(keyboard::Key::Character(" ".into()));
    assert_eq!(space, "The changes are still being read");
    assert_eq!(said(keyboard::Key::Named(Named::Delete)), space);
}

/// After a stage or a revert only a second press on its lines is ignored, and
/// only they give way to a caret. Others stay selected, and the keys say why
/// they do nothing yet.
#[test]
fn only_a_second_press_on_the_same_lines_is_ignored() {
    const READING: Option<&str> = Some("The changes are still being read");
    let (before, after) = ("a\nb\nc\n", "a\nx\nb\ny\nc\n");
    let select = |pane: &Pane, row: usize| {
        let at = |row| At { row, byte: 0 };
        pane.runtime.select(Some(Selection {
            head: at(row + 1),
            ..Selection::caret(UNIFIED, at(row))
        }));
        assert_eq!(pane.runtime.selection().unwrap().rows(), row..row + 1);
    };
    let said = |pane: &Pane| {
        [
            keyboard::Key::Character(" ".into()),
            keyboard::Key::Named(Named::Delete),
        ]
        .map(|key| match pane.runtime.diff_text_key(pane.card, &key) {
            None => None,
            Some(RepositoryAction::LinesRefused { reason, .. }) => Some(reason),
            other => panic!("{other:?}"),
        })
    };
    for (reverts, other) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("reverts {reverts}, other {other}");
        let mut pane = Pane::new(before, after);
        pane.runtime.set_keyboard(true);
        select(&pane, 1);
        // What Space is refused for: a revert is still to be saved.
        let space = if reverts {
            let delete = keyboard::Key::Named(Named::Delete);
            let revert = pane.runtime.diff_text_key(pane.card, &delete);
            drop(pane.runtime.update(revert.expect("Delete reverts")));
            assert_eq!(pane.runtime.editor_text().unwrap(), "a\nb\ny\nc\n");
            Some("Save the file first")
        } else {
            pane.runtime.index_mutation_started();
            pane.runtime.index_mutation_finished();
            pane.runtime.mutation_refresh_pending = true;
            READING
        };
        assert_eq!(said(&pane), [None; 2], "{case}");
        // With no list of files, nothing newer comes.
        let failed = FileListState::Failed("Git failed".into());
        let files = std::mem::replace(&mut pane.runtime.files, failed);
        assert_eq!(said(&pane), [space, READING], "{case}");
        pane.runtime.files = files;
        if other {
            select(&pane, 3);
            assert_eq!(said(&pane), [space, READING], "{case}");
        }

        pane.runtime.mutation_refresh_pending = false;
        let (before, after, row) = if reverts {
            (before, "a\nb\ny\nc\n", 2)
        } else {
            ("a\nx\nb\nc\n", after, 3)
        };
        show(&mut pane.runtime, before, after);
        let selection = pane.runtime.selection().expect("a place to go on from");
        assert_eq!(selection.is_empty(), !other, "{case}");
        assert_eq!(selection.rows(), row..row + 1, "{case}");
    }
}

/// Staging or unstaging either of two added lines that say the same leaves only
/// a caret, so a second Space does nothing to the other. One that failed keeps
/// the line selected, to be tried again.
#[test]
fn staging_one_of_two_lines_that_say_the_same_leaves_the_other() {
    let (none, two) = ("a\nb\n", "a\n\n\nb\n");
    let one = "a\n\nb\n";
    // Shows a comparison, as current.
    let compare = |pane: &mut Pane, before: &str, after: &str| {
        let runtime = &mut pane.runtime;
        show(runtime, before, after);
        runtime.working_diff.applied = runtime.wanted_working_diff();
        pane.frame();
    };
    let space = |pane: &mut Pane| {
        let key = keyboard::Key::Character(" ".into());
        pane.pressed(key, keyboard::Modifiers::empty(), false)
    };
    for (stages, split, row) in [
        (true, false, 1),
        (true, false, 2),
        (true, true, 1),
        (true, true, 2),
        (false, false, 1),
        (false, false, 2),
        (false, true, 1),
        (false, true, 2),
    ] {
        let case = format!("stages {stages}, split {split}, row {row}");
        let mut pane = Pane::new(none, two);
        if !stages {
            pane.runtime.diff_basis = DiffBasis::HeadToIndex;
            compare(&mut pane, none, two);
        }
        if split {
            pane = pane.split();
        }
        let side = if split { NEW } else { UNIFIED };
        let (from, to) = (pane.at(side, row, 0.0), pane.at(side, row + 1, 0.0));
        pane.drag(from, to);

        for fails in [true, false] {
            let pressed = space(&mut pane);
            assert!(
                matches!(
                    pressed[..],
                    [RepositoryAction::StageLines { stage, .. }] if stage == stages
                ),
                "{case}: {pressed:?}"
            );
            pane.runtime.index_mutation_started();
            // Before Git is done.
            assert!(
                matches!(
                    space(&mut pane)[..],
                    [RepositoryAction::LinesRefused { .. }]
                ),
                "{case}"
            );
            pane.runtime.index_mutation_finished();
            if fails {
                compare(&mut pane, none, two);
                let selection = pane.runtime.selection().unwrap();
                assert!(!selection.is_empty(), "{case}");
                assert_eq!(selection.rows(), row..row + 1, "{case}");
            }
        }
        // Git is done, and what it did is being read.
        pane.runtime.mutation_refresh_pending = true;
        assert!(space(&mut pane).is_empty(), "{case}");
        let delete = keyboard::Key::Named(Named::Delete);
        assert!(pane.runtime.diff_text_key(pane.card, &delete).is_none());
        pane.runtime.mutation_refresh_pending = false;
        // The same line, chosen again before it is shown.
        pane.drag(from, to);
        assert!(!pane.runtime.selection().unwrap().is_empty());
        let (before, after) = if stages { (one, two) } else { (none, one) };
        compare(&mut pane, before, after);
        let caret = pane.runtime.selection().expect("a caret to go on from");
        assert!(caret.is_empty(), "{case}");
        let left = pane.runtime.diff_model().unwrap();
        let left = left.change_starts(pane.runtime.diff_mode);
        assert_eq!(left, [caret.head.row], "{case}");
        assert!(space(&mut pane).is_empty(), "{case}");
    }
}

/// The menu shows Space and Delete beside what they would do, which is
/// nothing while there is only a caret.
#[test]
fn the_menu_shows_the_keys_of_selected_lines_only() {
    let pane = Pane::new("a\nb\n", "a\n1\n2\nb\n");
    // An entry is as wide as its name and its key.
    let widths = |byte| {
        pane.runtime.select(Some(Selection {
            side: UNIFIED,
            anchor: At { row: 1, byte: 0 },
            head: At { row: 1, byte },
        }));
        let entries = pane.runtime.change_entries();
        assert_eq!(entries[0].0, "Stage 1 added line");
        assert_eq!(entries[1].0, "Revert 1 added line");
        let menu = pane.runtime.diff_text_menu::<view::NoReview, _>(
            pane.card,
            None,
            std::convert::identity,
        );
        [0, 1].map(|entry| menu[entry].preferred_width())
    };
    let (caret, selected) = (widths(0), widths(1));
    assert!(caret[0] < selected[0] && caret[1] < selected[1]);
}

/// Once the selected lines are staged, the keyboard goes on with what is left
/// of the change they were in.
#[test]
fn the_caret_goes_on_from_where_staged_lines_were() {
    let mut pane = Pane::new(BEFORE, AFTER);
    let (from, to) = (pane.at(UNIFIED, 4, 0.0), pane.at(UNIFIED, 4, 8.0));
    pane.drag(from, to);
    pane.runtime.index_mutation_started();
    pane.runtime.index_mutation_finished();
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
    // "let new" is still to be staged, between "let old" and "print(new)".
    assert_eq!(selection.head, At { row: 2, byte: 0 });
    assert!(pane.runtime.take_reveal());
}

/// Lines staged from the middle of a change leave the caret on the next one
/// below them, in either layout, not back at the change's start. With none
/// below, it goes to what is left above.
#[test]
fn staging_some_lines_goes_on_below_them() {
    let after = "a\n1\n2\n3\n4\nb\n";
    for split in [false, true] {
        let mut pane = Pane::new("a\nb\n", after);
        if split {
            pane = pane.split();
        }
        let side = if split { NEW } else { UNIFIED };
        pane.runtime.set_keyboard(true);
        for (rows, index, next) in [((2, 3), "a\n2\n3\nb\n", 4), ((4, 4), "a\n2\n3\n4\nb\n", 1)] {
            pane.runtime.select(Some(Selection {
                side,
                anchor: At {
                    row: rows.0,
                    byte: 0,
                },
                head: At {
                    row: rows.1,
                    byte: 1,
                },
            }));
            pane.runtime.index_mutation_started();
            pane.runtime.index_mutation_finished();
            show(&mut pane.runtime, index, after);
            let caret = pane.runtime.selection().expect("a caret to go on from");
            assert!(caret.is_empty());
            assert_eq!(caret.head.row, next, "{split}");
        }
    }
}

/// The menu offers the selected lines, and the whole change beside them only
/// when they are part of one, so that no two entries do the same.
#[test]
fn the_menu_offers_a_change_beside_some_of_its_lines() {
    let mut pane = Pane::new("a\nb\nc\n", "A\nb\nc\nd\ne\n");
    let card = pane.card;
    // The rows are -a, +A, b, c, +d and +e.
    for (first, last, expected) in [
        (0, 1, vec!["Stage this change", "Revert this change"]),
        (
            2,
            4,
            vec![
                "Stage 1 added line",
                "Revert 1 added line",
                "Stage this change",
                "Revert this change",
            ],
        ),
        (1, 4, vec!["Stage 2 added lines", "Revert 2 added lines"]),
    ] {
        pane.runtime.select(Some(Selection {
            side: UNIFIED,
            anchor: At {
                row: first,
                byte: 0,
            },
            head: At { row: last, byte: 1 },
        }));
        let entries = pane.runtime.change_entries();
        let labels: Vec<&str> = entries.iter().map(|(label, ..)| &**label).collect();
        assert_eq!(labels, expected);
        assert!(entries.iter().all(|(_, _, refusal)| refusal.is_none()));
    }

    // Reverted lines are named as the menu named them.
    let action = pane.runtime.text_action(card, DiffTextCommand::RevertLines);
    drop(pane.runtime.update(action));
    assert_eq!(
        pane.runtime.take_reverted().as_deref(),
        Some("2 added lines")
    );
    let mut pane = Pane::new("a\nb\nc\n", "a\nB\nc\n");
    pane.runtime.select(Some(Selection {
        side: UNIFIED,
        anchor: At { row: 1, byte: 0 },
        head: At { row: 2, byte: 1 },
    }));
    assert_eq!(pane.runtime.change_entries()[1].0, "Revert this change");
    let action = pane
        .runtime
        .text_action(pane.card, DiffTextCommand::RevertLines);
    drop(pane.runtime.update(action));
    assert_eq!(
        pane.runtime.take_reverted().as_deref(),
        Some("the change at line 2")
    );
}
