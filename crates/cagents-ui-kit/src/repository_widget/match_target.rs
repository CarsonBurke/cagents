//! Showing a match a search of the worktree's files found.
//!
//! The search read the file some time before the reader goes to the match,
//! and the file, or the buffer it is open in, may have changed since. So a
//! match is found again by its text, near where it was, and one that is no
//! longer there is said to be gone rather than another line passed off as it.
use super::*;
use std::ops::Range;

/// A match as the search read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTarget {
    /// The line it is on, counted from zero.
    pub line: usize,
    /// Its bytes on that line.
    pub range: Range<usize>,
    /// The text around it on that line, and the byte it starts at.
    pub text: String,
    pub text_start: usize,
}

/// Why a match isn't what is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMiss {
    /// Its text is no longer there; the line it was on is shown instead.
    Changed,
    /// A save or a comparison with the file on disk holds the view.
    Busy,
}

impl MatchTarget {
    fn is_on(&self, line: &str) -> bool {
        line.get(self.text_start..)
            .is_some_and(|rest| rest.starts_with(self.text.as_str()))
    }

    /// The line of `content` the match is on now, nearest where it was.
    fn find(&self, content: &text_editor::Content) -> Option<usize> {
        let is_on = |line: usize| {
            content
                .with_line(line, |text, _| self.is_on(text))
                .unwrap_or(false)
        };
        let lines = content.line_count();
        if self.line < lines && is_on(self.line) {
            return Some(self.line);
        }
        (1..lines.max(self.line + 1)).find_map(|away| {
            let before = self.line.checked_sub(away);
            let after = Some(self.line + away);
            [before, after]
                .into_iter()
                .flatten()
                .find(|&line| line < lines && is_on(line))
        })
    }
}

impl RepositoryRuntime {
    /// Whether `path` is the file in the buffer that is open.
    pub(super) fn has_open_file(&self, path: &Path) -> bool {
        self.committed_selection.is_none()
            && self.selected_path() == Some(path)
            && matches!(self.document, DocumentState::Editable(_))
    }

    /// Shows `target` in `path`, opening the file first if it isn't.
    pub(super) fn open_match(
        &mut self,
        card: CardId,
        path: PathBuf,
        target: Box<MatchTarget>,
        focus: bool,
    ) -> Task<RepositoryAction> {
        if self.has_open_file(&path) {
            return self.jump_to_match(focus, |runtime| {
                let from = runtime.place();
                let task = runtime.show_match(card, &target, focus);
                runtime.left(from);
                task
            });
        }
        // The search reads files the list may lack, such as ignored ones.
        let file = self.file(&path).cloned().unwrap_or(RepositoryFile {
            path,
            ..RepositoryFile::default()
        });
        if file.directory {
            return Task::none();
        }
        let path = file.path.clone();
        let opened = self.jump_to_match(focus, |runtime| runtime.open_file_entry(card, file));
        if matches!(self.document, DocumentState::Loading { .. }) {
            self.pending_match = Some((path, target, focus));
        }
        opened
    }

    /// Shows the match asked for with the file that has just loaded, if it is
    /// that file.
    pub(super) fn land_pending_match(&mut self, card: CardId) -> Option<Task<RepositoryAction>> {
        let (path, target, focus) = self.pending_match.take()?;
        if !self.has_open_file(&path) {
            return None;
        }
        // As for a line asked of a loading file: nothing is mounted yet, so
        // the surface that shows the source is simply chosen.
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
        if !focus {
            self.pending_editor_focus = None;
        }
        Some(self.show_match(card, &target, focus))
    }

    fn show_match(
        &mut self,
        card: CardId,
        target: &MatchTarget,
        focus: bool,
    ) -> Task<RepositoryAction> {
        let missed = |miss| cosmic::Task::done(RepositoryAction::MatchMissed { card, miss });
        let Ok(shown) = self.show_buffer_for_jump(card) else {
            return missed(MatchMiss::Busy);
        };
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let found = target.find(&document.content);
        let line = found
            .unwrap_or(target.line)
            .min(document.content.line_count().saturating_sub(1));
        let at = |column| text_editor::Position { line, column };
        let cursor = match found {
            Some(_) => text_editor::Cursor {
                position: at(target.range.end),
                selection: Some(at(target.range.start)),
            },
            None => text_editor::Cursor {
                position: at(0),
                selection: None,
            },
        };
        // Typing after the jump is a new undo step, as after a click.
        document.history.seal();
        document.content.set_cursor(cursor);
        document.content.center_caret();
        let mut tasks = vec![shown];
        if focus {
            tasks.push(self.focus_editor(card));
        }
        if found.is_none() {
            tasks.push(missed(MatchMiss::Changed));
        }
        Task::batch(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(line: usize, text: &str, range: Range<usize>) -> MatchTarget {
        MatchTarget {
            line,
            range,
            text: text.into(),
            text_start: 0,
        }
    }

    #[test]
    fn a_match_that_moved_is_found_nearest_where_it_was() {
        let content = text_editor::Content::with_text("a\nneedle\nb\nc\nneedle\nd\n");
        let needle = |line| target(line, "needle", 0..6).find(&content);
        assert_eq!(needle(1), Some(1));
        assert_eq!(needle(2), Some(1));
        assert_eq!(needle(3), Some(4));
        assert_eq!(needle(90), Some(4), "the file got shorter");
        assert_eq!(target(1, "needles", 0..7).find(&content), None);
    }

    #[test]
    fn a_match_is_selected_and_one_that_is_gone_is_said_to_be() {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
        runtime.document = DocumentState::Editable(EditorDocument::unlinked(
            "notes.txt".into(),
            "one\ntwo needle\nthree\n".into(),
            blake3::hash(b"one\ntwo needle\nthree\n"),
            false,
        ));
        let open = |runtime: &mut RepositoryRuntime, target| {
            runtime.update(RepositoryAction::OpenMatch {
                card,
                path: "notes.txt".into(),
                target: Box::new(target),
                focus: false,
            })
        };
        drop(open(&mut runtime, target(1, "two needle", 4..10)));
        let cursor = |runtime: &RepositoryRuntime| match &runtime.document {
            DocumentState::Editable(document) => document.content.cursor(),
            _ => panic!("the buffer stays open"),
        };
        let selected = cursor(&runtime);
        assert_eq!((selected.position.line, selected.position.column), (1, 10));
        assert_eq!(
            selected.selection.map(|start| (start.line, start.column)),
            Some((1, 4))
        );
        drop(open(&mut runtime, target(2, "gone", 0..4)));
        let gone = cursor(&runtime);
        assert_eq!((gone.position.line, gone.position.column), (2, 0));
        assert!(gone.selection.is_none(), "another line isn't the match");
        // Looking through matches is one jump, however many were shown.
        assert!(runtime.can_travel(Travel::Back));
        drop(runtime.update(RepositoryAction::Travel {
            card,
            travel: Travel::Back,
        }));
        assert_eq!(cursor(&runtime).position.line, 0);
        assert!(!runtime.can_travel(Travel::Back));
    }
}
