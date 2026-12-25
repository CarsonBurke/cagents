//! The conflicts Git marked in a file's text, and choosing between their sides
//! there. Every choice is an edit of the buffer, which Undo takes back.

use super::*;

/// What a conflict's lines are replaced with. Upper and lower rather than ours
/// and theirs, which a rebase swaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptLines {
    Upper,
    Lower,
    /// The upper lines and then the lower ones.
    Both,
}

/// One conflict, by lines of the buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Conflicted {
    /// With its markers.
    pub(super) lines: Range<usize>,
    upper: Range<usize>,
    lower: Range<usize>,
    /// What the markers call the two sides, which may be nothing.
    pub(super) names: [String; 2],
}

/// The conflicts in a text.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Conflicts {
    pub(super) whole: Vec<Conflicted>,
    /// The markers that aren't part of a whole conflict, whose sides only the
    /// person can tell apart: where each such stretch starts.
    pub(super) broken: Vec<usize>,
}

struct Open {
    start: usize,
    /// How long its markers are, which an attribute can change.
    width: usize,
    upper: String,
    base: Option<usize>,
    separator: Option<usize>,
    /// A line could be a marker or belong to the text, so no line is sure to
    /// be on either side.
    unclear: bool,
}

/// The length of Git's markers where nothing sets another.
const USUAL_WIDTH: usize = 7;

/// Whether a porcelain `XY` status represents a two-sided content conflict
/// where Git writes conflict markers into the working-tree file.
pub(super) fn is_text_conflict_status(status: Option<&str>) -> bool {
    matches!(status, Some("UU" | "AA" | "AU" | "UA"))
}

/// How long the marker of `mark`s that `line` starts with is, and what follows
/// it.
fn marker(line: &str, mark: char) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(mark);
    let width = line.len() - rest.len();
    (width >= USUAL_WIDTH && (rest.is_empty() || rest.starts_with([' ', '\t'])))
        .then(|| (width, rest.trim()))
}

impl Conflicts {
    fn read(content: &text_editor::Content) -> Self {
        let mut conflicts = Self::default();
        let mut open: Option<Open> = None;
        for number in 0..content.line_count() {
            content.with_line(number, |line, _| {
                conflicts.read_line(&mut open, number, line);
            });
        }
        conflicts.broken.extend(open.map(|open| open.start));
        conflicts
    }

    fn read_line(&mut self, open: &mut Option<Open>, number: usize, line: &str) {
        // Longer markers inside a conflict are those of one Git met while
        // merging the bases, and part of its text.
        let width = open.as_ref().map(|open| open.width);
        if let Some((width, name)) =
            marker(line, '<').filter(|(own, _)| width.is_none_or(|width| *own <= width))
        {
            let unclosed = open.replace(Open {
                start: number,
                width,
                upper: name.to_owned(),
                base: None,
                separator: None,
                unclear: false,
            });
            self.broken.extend(unclosed.map(|open| open.start));
        } else if let Some((_, name)) =
            marker(line, '>').filter(|(own, _)| *own == width.unwrap_or(USUAL_WIDTH))
        {
            match open.take() {
                Some(Open {
                    start,
                    upper,
                    base,
                    separator: Some(separator),
                    unclear: false,
                    ..
                }) => self.whole.push(Conflicted {
                    lines: start..number + 1,
                    upper: start + 1..base.unwrap_or(separator),
                    lower: separator + 1..number,
                    names: [upper, name.to_owned()],
                }),
                Some(open) => self.broken.push(open.start),
                None => self.broken.push(number),
            }
        } else if let Some(open) = open {
            if marker(line, '=') == Some((open.width, "")) {
                open.unclear |= open.separator.replace(number).is_some();
            } else if marker(line, '|').is_some_and(|(own, _)| own == open.width) {
                open.unclear |= open.separator.is_some() || open.base.replace(number).is_some();
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.whole.is_empty() && self.broken.is_empty()
    }

    /// The zero-based line of the first conflict marker in the buffer, whether
    /// part of a whole conflict or a broken marker.
    pub(super) fn first_line(&self) -> Option<usize> {
        self.whole
            .iter()
            .map(|conflict| conflict.lines.start)
            .chain(self.broken.iter().copied())
            .min()
    }

    /// The conflict `line` is in.
    pub(super) fn at(&self, line: usize) -> Option<usize> {
        self.whole
            .iter()
            .position(|conflict| conflict.lines.contains(&line))
    }

    /// Where the conflict after `line` starts, or with `forward` false the one
    /// before; after the last comes the first.
    fn beside(&self, line: usize, forward: bool) -> Option<usize> {
        let from = self
            .at(line)
            .map_or(line, |index| self.whole[index].lines.start);
        let mut starts = self
            .whole
            .iter()
            .map(|conflict| conflict.lines.start)
            .chain(self.broken.iter().copied())
            .collect::<Vec<_>>();
        starts.sort_unstable();
        if forward {
            starts
                .iter()
                .find(|start| **start > from)
                .or(starts.first())
                .copied()
        } else {
            starts
                .iter()
                .rfind(|start| **start < from)
                .or(starts.last())
                .copied()
        }
    }
}

impl Conflicted {
    fn kept(&self, content: &text_editor::Content, keep: KeptLines) -> String {
        let (upper, lower) = (self.upper.clone(), self.lower.clone());
        let (first, second) = match keep {
            KeptLines::Upper => (upper, 0..0),
            KeptLines::Lower => (lower, 0..0),
            KeptLines::Both => (upper, lower),
        };
        let mut kept = String::new();
        for number in first.chain(second) {
            content.with_line(number, |line, ending| {
                kept.push_str(line);
                // A marker follows each of these lines, so each has an ending.
                kept.push_str(match ending.as_str() {
                    "" => "\n",
                    ending => ending,
                });
            });
        }
        kept
    }
}

impl EditorDocument {
    /// The conflicts in the text, which is read again once it has changed.
    pub(super) fn conflicts(&self) -> Arc<Conflicts> {
        let mut read = self.conflicts.borrow_mut();
        match &*read {
            Some((revision, conflicts)) if *revision == self.revision => conflicts.clone(),
            _ => {
                let conflicts = Arc::new(Conflicts::read(&self.content));
                *read = Some((self.revision, conflicts.clone()));
                conflicts
            }
        }
    }

    /// Replaces one conflict of the text at `revision` with the lines kept of
    /// it, as one edit, and leaves the caret where they start.
    fn keep_lines(&mut self, revision: u64, index: usize, keep: KeptLines) -> Applied {
        if self.revision != revision {
            return Applied::Unchanged;
        }
        let conflicts = self.conflicts();
        let Some(conflict) = conflicts.whole.get(index) else {
            return Applied::Unchanged;
        };
        let mut kept = conflict.kept(&self.content, keep);
        let start = text_editor::Position {
            line: conflict.lines.start,
            column: 0,
        };
        let end = if conflict.lines.end < self.content.line_count() {
            text_editor::Position {
                line: conflict.lines.end,
                column: 0,
            }
        } else {
            // The text ended without a line break, as it goes on doing.
            if kept.ends_with('\n') {
                kept.pop();
            }
            if kept.ends_with('\r') {
                kept.pop();
            }
            let line = conflict.lines.end - 1;
            text_editor::Position {
                line,
                column: self
                    .content
                    .with_line(line, |line, _| line.len())
                    .unwrap_or(0),
            }
        };
        let applied = self.restore(start, end, &kept);
        self.content.set_cursor(text_editor::Cursor {
            position: start,
            selection: None,
        });
        applied
    }
}

impl RepositoryRuntime {
    /// The buffer of a file Git holds both sides' lines of in one text.
    fn conflicted_document(&self) -> Option<&EditorDocument> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        // Any other conflict is over the file and not its lines, and leaves no
        // markers in it.
        is_text_conflict_status(self.subject_file()?.status.as_deref()).then_some(document)
    }

    /// Whether the open file is an editable text conflict.
    pub fn has_conflicted_document(&self) -> bool {
        self.conflicted_document().is_some()
    }

    /// The conflicts of the text on screen, with the text's revision and the
    /// caret's line.
    pub(super) fn shown_conflicts(&self) -> Option<(Arc<Conflicts>, u64, usize)> {
        if !self.editable_surface_visible() || self.current_disk_comparison().is_some() {
            return None;
        }
        let document = self.conflicted_document()?;
        Some((
            document.conflicts(),
            document.revision,
            document.content.cursor().position.line,
        ))
    }

    /// Moves to the conflict beside the caret. `None` where the editor shows no
    /// conflicts to move between.
    pub(super) fn step_conflict(
        &mut self,
        card: CardId,
        forward: bool,
    ) -> Option<Task<RepositoryAction>> {
        let (conflicts, _, line) = self.shown_conflicts()?;
        let start = conflicts.beside(line, forward)?;
        self.go_to_line(card, start + 1, None)
    }

    /// Whether the open file's conflicts can be edited in its text.
    pub fn can_edit_conflicts(&self) -> bool {
        self.conflicted_document()
            .is_some_and(|document| !document.conflicts().is_empty())
    }

    /// Opens the text at its first conflict.
    pub(super) fn edit_conflicts(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(conflicts) = self.conflicted_document().map(EditorDocument::conflicts) else {
            return Task::none();
        };
        conflicts
            .first_line()
            .and_then(|line| self.go_to_line(card, line + 1, None))
            .unwrap_or_else(Task::none)
    }

    /// Lands a conflicted file opened from Source Control in the editable
    /// buffer at its first conflict marker (or focused on the buffer if a
    /// text conflict has no markers left), leaving binary or missing-file
    /// conflicts on the Diff conflict view.
    pub(super) fn land_pending_conflict(&mut self, card: CardId) -> Option<Task<RepositoryAction>> {
        let conflicts = self.conflicted_document()?.conflicts();
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
        match conflicts.first_line() {
            Some(first) => self.place_on_line(card, first + 1, None),
            None => Some(self.focus_editor(card)),
        }
    }

    /// Keeps lines of one conflict of the text on screen at `revision`.
    pub(super) fn keep_lines(
        &mut self,
        card: CardId,
        revision: u64,
        conflict: usize,
        keep: KeptLines,
    ) -> Task<RepositoryAction> {
        if self.shown_conflicts().is_none() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        self.language
            .retire_completions(&mut self.completion_intent);
        if let Applied::Changed(protocol) = document.keep_lines(revision, conflict, keep) {
            self.push_lsp_change(protocol);
        }
        Task::batch([
            self.markdown_task(card),
            self.working_diff_task(card),
            // The button had it.
            self.focus_editor(card),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflicted(card: CardId, text: &str) -> RepositoryRuntime {
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", text);
        runtime.source_surface = SourceSurface::Editor;
        runtime.selected.as_mut().unwrap().status = Some("UU".into());
        runtime
    }

    fn text(runtime: &RepositoryRuntime) -> String {
        runtime.editor_text().unwrap()
    }

    fn caret(runtime: &RepositoryRuntime) -> usize {
        runtime.shown_conflicts().unwrap().2
    }

    fn keep(runtime: &mut RepositoryRuntime, card: CardId, conflict: usize, keep: KeptLines) {
        let revision = runtime.shown_conflicts().unwrap().1;
        drop(runtime.update(RepositoryAction::KeepLines {
            card,
            revision,
            conflict,
            keep,
        }));
    }

    #[test]
    fn each_choice_leaves_exactly_the_lines_it_names() {
        let card = CardId::new();
        let marked = |end: &str| {
            format!(
                "a{end}<<<<<<< HEAD{end}up{end}{end}||||||| base{end}old{end}======={end}\
                 low{end}>>>>>>> topic{end}z"
            )
        };
        for end in ["\n", "\r\n"] {
            for (choice, expected) in [
                (KeptLines::Upper, format!("a{end}up{end}{end}z")),
                (KeptLines::Lower, format!("a{end}low{end}z")),
                (KeptLines::Both, format!("a{end}up{end}{end}low{end}z")),
            ] {
                let mut runtime = conflicted(card, &marked(end));
                keep(&mut runtime, card, 0, choice);
                assert_eq!(text(&runtime), expected);
                assert_eq!(caret(&runtime), 1);
                assert!(runtime.shown_conflicts().unwrap().0.is_empty());
                drop(runtime.update(RepositoryAction::Undo { card }));
                assert_eq!(text(&runtime), marked(end));
                assert_eq!(runtime.shown_conflicts().unwrap().0.whole.len(), 1);
            }
        }
        // A side with no lines, at the end of a text without a line break.
        let mut runtime = conflicted(card, "a\n<<<<<<< HEAD\n=======\nlow\n>>>>>>> topic");
        keep(&mut runtime, card, 0, KeptLines::Lower);
        assert_eq!(text(&runtime), "a\nlow");
        drop(runtime.update(RepositoryAction::Undo { card }));
        keep(&mut runtime, card, 0, KeptLines::Upper);
        assert_eq!(text(&runtime), "a\n");
    }

    #[test]
    fn a_choice_made_for_an_earlier_text_changes_nothing() {
        let card = CardId::new();
        let conflict = "<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n";
        let both = format!("{conflict}{conflict}");
        let mut runtime = conflicted(card, &both);
        let revision = runtime.shown_conflicts().unwrap().1;
        keep(&mut runtime, card, 0, KeptLines::Upper);
        let kept = format!("1\n{conflict}");
        assert_eq!(text(&runtime), kept);
        drop(runtime.update(RepositoryAction::KeepLines {
            card,
            revision,
            conflict: 0,
            keep: KeptLines::Upper,
        }));
        assert_eq!(text(&runtime), kept);
    }

    /// Guessing at the sides of a half-edited conflict would lose lines.
    #[test]
    fn markers_that_make_no_whole_conflict_are_left_to_the_person() {
        let read = |text: &str| Conflicts::read(&text_editor::Content::with_text(text));
        for (text, broken) in [
            ("<<<<<<< a\n1\n=======\n2\n", vec![0]),
            ("1\n>>>>>>> b\n", vec![1]),
            ("<<<<<<< a\n1\n>>>>>>> b\n", vec![0]),
            ("<<<<<<< a\n1\n=======\n2\n=======\n3\n>>>>>>> b\n", vec![0]),
            ("<<<<<<< a\n=======\n||||||| c\n>>>>>>> b\n", vec![0]),
        ] {
            let conflicts = read(text);
            assert_eq!(conflicts.broken, broken, "{text}");
            assert!(conflicts.whole.is_empty(), "{text}");
        }
        let nested = read("<<<<<<< a\n<<<<<<< b\n1\n=======\n2\n>>>>>>> c\n");
        assert_eq!(
            (nested.broken.as_slice(), nested.whole.len()),
            (&[0][..], 1)
        );
        // A heading's underline, quotes, and shorter runs are text.
        assert!(read("Title\n=======\n>>>>>>>> said\n<<<<<<\n>>>>>>>x\n").is_empty());
        // Markers of another length, around ones of the usual length.
        let wide = read("<<<<<<<<< a\n1\n=======\n2\n=========\n3\n>>>>>>> x\n>>>>>>>>> b\n");
        assert_eq!(wide.broken, Vec::<usize>::new());
        assert_eq!(
            (&wide.whole[0].upper, &wide.whole[0].lower),
            (&(1..4), &(5..7))
        );
        // A conflict met while merging the bases is text of this one's base.
        let base = read(
            "<<<<<<< a\n1\n||||||| base\n<<<<<<<<< x\n2\n=========\n3\n>>>>>>>>> y\n=======\n4\n>>>>>>> b\n",
        );
        assert_eq!(base.broken, Vec::<usize>::new());
        assert_eq!(
            (&base.whole[0].upper, &base.whole[0].lower),
            (&(1..2), &(9..10))
        );
    }

    #[test]
    fn stepping_visits_every_conflict_and_shows_what_is_left() {
        let card = CardId::new();
        let conflict = "<<<<<<< HEAD\n1\n=======\n2\n>>>>>>> topic\n";
        let mut runtime = conflicted(card, &format!("a\n{conflict}b\n{conflict}"));
        let step = |runtime: &mut RepositoryRuntime, forward| {
            drop(runtime.update(if forward {
                RepositoryAction::NextChange { card }
            } else {
                RepositoryAction::PreviousChange { card }
            }));
            caret(runtime)
        };
        let said = |runtime: &RepositoryRuntime| {
            super::super::tests::element_labels(
                super::super::view::conflict_strip(card, runtime).unwrap(),
            )
        };
        // Nothing can be chosen for a conflict the caret isn't in.
        assert!(!said(&runtime).iter().any(|label| label == "Keep HEAD"));
        assert_eq!(step(&mut runtime, true), 1);
        for label in ["Keep HEAD", "Keep topic", "Keep both"] {
            assert!(said(&runtime).iter().any(|said| said == label), "{label}");
        }
        assert_eq!(step(&mut runtime, true), 7);
        assert_eq!(step(&mut runtime, true), 1);
        assert_eq!(step(&mut runtime, false), 7);

        keep(&mut runtime, card, 1, KeptLines::Both);
        keep(&mut runtime, card, 0, KeptLines::Both);
        assert_eq!(text(&runtime), "a\n1\n2\nb\n1\n2\n");
        assert!(said(&runtime).iter().any(|label| label == "Save"));

        runtime.selected.as_mut().unwrap().status = Some("M ".into());
        assert!(runtime.shown_conflicts().is_none());
    }

    fn open_conflict_via_working_diff(
        card: CardId,
        status: &str,
        content: FileContent,
    ) -> RepositoryRuntime {
        let mut runtime = RepositoryRuntime::new(RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
            selected_file: None,
            reveal: None,
        });
        let file = RepositoryFile {
            path: PathBuf::from("cfg.txt"),
            staged: true,
            unstaged: true,
            status: Some(status.into()),
            conflicted: true,
            ..RepositoryFile::default()
        };
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file,
            basis: DiffBasis::IndexToWorktree,
        }));
        let identity = runtime.current_identity(card, PathBuf::from("cfg.txt"));
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity,
            result: Ok(LoadedFile {
                source: PathBuf::from("cfg.txt"),
                content,
            }),
        }));
        runtime
    }

    #[test]
    fn opening_a_conflicted_file_lands_in_editor_at_first_conflict_marker() {
        let card = CardId::new();
        let body = "line 1\nline 2\nline 3\n<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> side\n";
        let runtime = open_conflict_via_working_diff(
            card,
            "UU",
            FileContent::Editable {
                text: body.into(),
                content_hash: blake3::hash(body.as_bytes()),
                markdown: false,
            },
        );
        assert_eq!(runtime.source_surface, SourceSurface::Editor);
        assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
        assert_eq!(caret(&runtime), 3, "caret lands on the first <<<<<<< line");
        let labels = super::super::tests::element_labels(
            super::super::view::conflict_strip(card, &runtime).unwrap(),
        );
        assert!(
            labels.iter().any(|label| label == "Mark resolved"),
            "Mark resolved stays accessible while markers remain: {labels:?}"
        );
    }

    #[test]
    fn opening_a_clean_text_conflict_lands_in_editor_with_mark_resolved() {
        let card = CardId::new();
        let body = "already resolved\n";
        let runtime = open_conflict_via_working_diff(
            card,
            "UU",
            FileContent::Editable {
                text: body.into(),
                content_hash: blake3::hash(body.as_bytes()),
                markdown: false,
            },
        );
        assert_eq!(runtime.source_surface, SourceSurface::Editor);
        assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
        let labels = super::super::tests::element_labels(
            super::super::view::conflict_strip(card, &runtime).unwrap(),
        );
        assert!(labels.iter().any(|label| label == "Mark resolved"));
    }

    #[test]
    fn opening_a_binary_or_delete_conflict_stays_on_diff_conflict_view() {
        let card = CardId::new();
        let binary = open_conflict_via_working_diff(
            card,
            "UU",
            FileContent::ReadOnly(ReadOnlyReason::Binary),
        );
        assert_eq!(binary.source_surface, SourceSurface::Diff);

        let body = "kept on our side\n";
        let delete_conflict = open_conflict_via_working_diff(
            card,
            "UD",
            FileContent::Editable {
                text: body.into(),
                content_hash: blake3::hash(body.as_bytes()),
                markdown: false,
            },
        );
        assert_eq!(delete_conflict.source_surface, SourceSurface::Diff);
    }

    fn press_conflict_strip_button(
        mut element: Element<'_, RepositoryAction>,
        label: &str,
    ) -> (bool, Option<String>, Vec<RepositoryAction>) {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size};
        use iced_accessibility::accesskit::Role;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(1200.0, 800.0));
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let found = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find(|node| node.node().role() == Role::Button && node.node().label() == Some(label))
            .unwrap_or_else(|| panic!("expected button labeled {label:?}"));
        let disabled = found.node().is_disabled();
        let description = found.node().description().map(str::to_owned);
        let bounds = found
            .node()
            .bounds()
            .unwrap_or_else(|| panic!("expected bounds for button labeled {label:?}"));
        let center = Point::new(
            ((bounds.x0 + bounds.x1) * 0.5) as f32,
            ((bounds.y0 + bounds.y1) * 0.5) as f32,
        );
        let cursor = mouse::Cursor::Available(center);
        let mut messages = Vec::new();
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        (disabled, description, messages)
    }

    fn save_clean(runtime: &mut RepositoryRuntime, card: CardId) {
        let identity = runtime.current_identity(card, PathBuf::from("notes.txt"));
        let (revision, snapshot) = {
            let DocumentState::Editable(document) = &mut runtime.document else {
                panic!("editable document expected");
            };
            let snapshot = document.content.text();
            let revision = document.revision;
            document.active_save = Some(SaveTicket {
                id: 1,
                identity: identity.clone(),
                revision,
                history_revision: document.history.revision(),
                basis: document.history.basis().cloned(),
                snapshot_source: document.content.text_snapshot(),
                snapshot: snapshot.clone(),
            });
            (revision, snapshot)
        };
        let content_hash = blake3::hash(snapshot.as_bytes());
        drop(runtime.update(RepositoryAction::SaveFinished {
            identity,
            ticket: 1,
            revision,
            saved_text: snapshot,
            result: Ok(SaveOutcome::Saved {
                content_hash,
                durability: SaveDurability::Durable,
            }),
        }));
    }

    #[test]
    fn conflict_strip_keeps_mark_resolved_accessible_when_markers_remain() {
        let card = CardId::new();
        let text = "<<<<<<< HEAD\n1\n=======\n2\n>>>>>>> topic\n<<<<<<< HEAD\n3\n=======\n4\n>>>>>>> topic\n";
        let mut runtime = conflicted(card, text);
        let labels = |runtime: &RepositoryRuntime| {
            super::super::tests::element_labels(
                super::super::view::conflict_strip(card, runtime).unwrap(),
            )
        };
        assert!(
            labels(&runtime)
                .iter()
                .any(|label| label == "Mark resolved")
        );
        assert!(runtime.selected_staging_selection(true).is_some());

        // Clean with markers remaining: Mark resolved is pressable and emits
        // StageSelected (staging still confirms once when markers remain).
        let (disabled, description, messages) = press_conflict_strip_button(
            super::super::view::conflict_strip(card, &runtime).unwrap(),
            "Mark resolved",
        );
        assert!(!disabled);
        assert_eq!(description.as_deref(), Some("Stage the file as it is now"));
        assert!(
            matches!(
                &messages[..],
                [RepositoryAction::StageSelected {
                    card: pressed,
                    stage: true,
                }] if *pressed == card
            ),
            "{messages:?}"
        );

        // Editing one conflict makes the buffer dirty while another remains:
        // the strip does not add a duplicate Save button (Ctrl+S and the
        // header Save already save), and Mark resolved stays disabled until
        // the edits are saved.
        keep(&mut runtime, card, 0, KeptLines::Upper);
        assert!(runtime.is_dirty());
        assert!(runtime.selected_staging_selection(true).is_none());
        let dirty_labels = labels(&runtime);
        assert!(
            !dirty_labels.iter().any(|label| label == "Save"),
            "markers-remaining conflict strip must not add a duplicate Save button: {dirty_labels:?}"
        );
        assert!(dirty_labels.iter().any(|label| label == "Mark resolved"));
        let (disabled, description, messages) = press_conflict_strip_button(
            super::super::view::conflict_strip(card, &runtime).unwrap(),
            "Mark resolved",
        );
        assert!(disabled);
        assert_eq!(
            description.as_deref(),
            Some("Save your edits before marking resolved")
        );
        assert!(messages.is_empty(), "{messages:?}");

        // Once saved (with markers still remaining), Mark resolved becomes
        // pressable again.
        save_clean(&mut runtime, card);
        assert!(!runtime.is_dirty());
        assert!(runtime.selected_staging_selection(true).is_some());
        let saved_labels = labels(&runtime);
        assert!(!saved_labels.iter().any(|label| label == "Save"));
        assert!(saved_labels.iter().any(|label| label == "Mark resolved"));
        let (disabled, description, messages) = press_conflict_strip_button(
            super::super::view::conflict_strip(card, &runtime).unwrap(),
            "Mark resolved",
        );
        assert!(!disabled);
        assert_eq!(description.as_deref(), Some("Stage the file as it is now"));
        assert!(
            matches!(
                &messages[..],
                [RepositoryAction::StageSelected {
                    card: pressed,
                    stage: true,
                }] if *pressed == card
            ),
            "{messages:?}"
        );
    }

    #[test]
    fn trail_back_and_failed_open_do_not_arm_pending_conflict_open() {
        let card = CardId::new();
        let body = "line 1\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n";
        let cfg_file = RepositoryFile {
            path: PathBuf::from("cfg.txt"),
            staged: true,
            unstaged: true,
            status: Some("UU".into()),
            conflicted: true,
            ..RepositoryFile::default()
        };
        let other_file = RepositoryFile {
            path: PathBuf::from("other.txt"),
            ..RepositoryFile::default()
        };
        let mut runtime = open_conflict_via_working_diff(
            card,
            "UU",
            FileContent::Editable {
                text: body.into(),
                content_hash: blake3::hash(body.as_bytes()),
                markdown: false,
            },
        );
        runtime.files = FileListState::Ready(vec![cfg_file.clone(), other_file]);

        // Switching to Diff explicitly and navigating away puts the Diff view
        // on the Back stack; returning via Travel::Back must restore Diff
        // rather than hijacking back into the Editor.
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert_eq!(runtime.source_surface, SourceSurface::Diff);

        drop(runtime.update(RepositoryAction::OpenFile {
            card,
            path: PathBuf::from("other.txt"),
        }));
        let other_id = runtime.current_identity(card, PathBuf::from("other.txt"));
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: other_id,
            result: Ok(LoadedFile {
                source: PathBuf::from("other.txt"),
                content: FileContent::Editable {
                    text: "other\n".into(),
                    content_hash: blake3::hash(b"other\n"),
                    markdown: false,
                },
            }),
        }));

        drop(runtime.travel(card, Travel::Back));
        assert!(
            runtime.pending_conflict_open.is_none(),
            "Travel::Back must not arm pending_conflict_open"
        );
        let cfg_id = runtime.current_identity(card, PathBuf::from("cfg.txt"));
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: cfg_id,
            result: Ok(LoadedFile {
                source: PathBuf::from("cfg.txt"),
                content: FileContent::Editable {
                    text: body.into(),
                    content_hash: blake3::hash(body.as_bytes()),
                    markdown: false,
                },
            }),
        }));
        assert_eq!(runtime.source_surface, SourceSurface::Diff);
        assert!(runtime.pending_conflict_open.is_none());

        // OpenWorkingDiff while travelling also must not arm pending_conflict_open.
        runtime.trail.travelling = true;
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file: cfg_file,
            basis: DiffBasis::IndexToWorktree,
        }));
        runtime.trail.travelling = false;
        assert!(runtime.pending_conflict_open.is_none());

        // fail_file_open clears pending_conflict_open.
        runtime.pending_conflict_open = Some(PathBuf::from("cfg.txt"));
        let error = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        runtime.fail_file_open(card, PathBuf::from("cfg.txt"), &error);
        assert!(runtime.pending_conflict_open.is_none());
    }
}
