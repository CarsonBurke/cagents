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

/// How long the marker of `mark`s that `line` starts with is, and what follows
/// it.
fn marker(line: &str, mark: char) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(mark);
    let width = line.len() - rest.len();
    (width >= USUAL_WIDTH && (rest.is_empty() || rest.starts_with(' ')))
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
        matches!(
            self.subject_file()?.status.as_deref(),
            Some("UU" | "AA" | "AU" | "UA")
        )
        .then_some(document)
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
    pub(super) fn can_edit_conflicts(&self) -> bool {
        self.conflicted_document()
            .is_some_and(|document| !document.conflicts().is_empty())
    }

    /// Opens the text at its first conflict.
    pub(super) fn edit_conflicts(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(conflicts) = self.conflicted_document().map(EditorDocument::conflicts) else {
            return Task::none();
        };
        let first = conflicts
            .whole
            .iter()
            .map(|conflict| conflict.lines.start)
            .chain(conflicts.broken.iter().copied())
            .min();
        first
            .and_then(|line| self.go_to_line(card, line + 1, None))
            .unwrap_or_else(Task::none)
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
}
