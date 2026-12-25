//! Showing a match a search of the worktree's files found.
//!
//! The search read the file some time before the reader goes to the match,
//! and the file, or the buffer it is open in, may have changed since. So a
//! match is found again by its text and the lines around it. One that can't be
//! told from others like it is said to be a guess, and one no longer there to
//! be gone, rather than another line passed off as it.
use super::*;
use crate::project_search;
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
    /// Whether that text runs to the line's end.
    pub to_line_end: bool,
    /// The lines before and after it; see [`project_search::neighbours`].
    pub neighbours: u64,
}

/// Where a match is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    At(usize),
    /// The nearest line with its text, which may be another's: the lines
    /// around it are not those it had.
    Perhaps(usize),
    Gone,
}

/// Why what is on screen may not be the match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMiss {
    /// Its text is no longer there; the line it was on is shown instead.
    Changed,
    /// The file changed, and the nearest line with its text is shown.
    Moved,
    /// A save or a comparison with the file on disk holds the view.
    Busy,
    /// The file is shown as something other than its text, such as a picture.
    NotText,
    /// The file isn't in the list, as when it was deleted since it was found.
    Missing,
}

impl MatchTarget {
    fn is_on(&self, line: &str) -> bool {
        line.get(self.text_start..).is_some_and(|rest| {
            if self.to_line_end {
                rest == self.text
            } else {
                rest.starts_with(self.text.as_str())
            }
        })
    }

    fn find(&self, content: &text_editor::Content) -> Found {
        let text = |line: Option<usize>| {
            line.and_then(|line| content.with_line(line, |text, _| text.to_owned()))
                .unwrap_or_default()
        };
        let is_on = |line: usize| {
            content
                .with_line(line, |text, _| self.is_on(text))
                .unwrap_or(false)
        };
        let same_neighbours = |line: usize| {
            project_search::neighbours(&text(line.checked_sub(1)), &text(Some(line + 1)))
                == self.neighbours
        };
        if is_on(self.line) && same_neighbours(self.line) {
            return Found::At(self.line);
        }
        let mut alike: Vec<usize> = (0..content.line_count())
            .filter(|&line| is_on(line))
            .collect();
        // Nearest first, and the one above of two as near.
        alike.sort_by_key(|&line| line.abs_diff(self.line));
        let mut unmoved = alike.iter().copied().filter(|&line| same_neighbours(line));
        match (unmoved.next(), unmoved.next()) {
            (Some(line), None) => Found::At(line),
            (Some(line), Some(_)) => Found::Perhaps(line),
            (None, _) => alike
                .first()
                .map_or(Found::Gone, |&line| Found::Perhaps(line)),
        }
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
            // Moving through the matches passes over it without a word, and
            // a file that couldn't be read says why in its place.
            let shown = focus
                && self.committed_selection.is_none()
                && self.selected_path() == Some(path.as_path())
                && !matches!(
                    self.document,
                    DocumentState::Loading { .. } | DocumentState::Failed { .. }
                );
            return shown.then(|| {
                cosmic::Task::done(RepositoryAction::MatchMissed {
                    card,
                    miss: MatchMiss::NotText,
                })
            });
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
        let last = document.content.line_count().saturating_sub(1);
        let cursor = match found {
            Found::At(line) | Found::Perhaps(line) => {
                // The line may go on differently past the text compared.
                let within = |column| {
                    document
                        .content
                        .with_line(line, |text, _| text.floor_char_boundary(column))
                        .unwrap_or(0)
                };
                let at = |column| text_editor::Position {
                    line,
                    column: within(column),
                };
                text_editor::Cursor {
                    position: at(target.range.end),
                    selection: Some(at(target.range.start)),
                }
            }
            Found::Gone => text_editor::Cursor {
                position: text_editor::Position {
                    line: target.line.min(last),
                    column: 0,
                },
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
        match found {
            Found::At(_) => {}
            Found::Perhaps(_) => tasks.push(missed(MatchMiss::Moved)),
            Found::Gone => tasks.push(missed(MatchMiss::Changed)),
        }
        Task::batch(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The match of `range` on `line` of `text`, as a search reads it.
    fn target(text: &str, line: usize, range: Range<usize>) -> MatchTarget {
        let lines: Vec<&str> = text.split('\n').collect();
        let around = |line: Option<usize>| {
            line.and_then(|line| lines.get(line))
                .copied()
                .unwrap_or_default()
        };
        MatchTarget {
            line,
            range,
            text: lines[line].into(),
            text_start: 0,
            to_line_end: true,
            neighbours: project_search::neighbours(
                around(line.checked_sub(1)),
                around(Some(line + 1)),
            ),
        }
    }

    #[test]
    fn a_match_that_moved_is_found_and_a_guess_is_told_from_it() {
        let searched = "a\n}\nb\nc\n}\nd\n";
        let now = |text: &str, line| {
            target(searched, line, 0..1).find(&text_editor::Content::with_text(text))
        };
        assert_eq!(now(searched, 1), Found::At(1));
        assert_eq!(now(searched, 4), Found::At(4));
        // Lines above it came or went, and the lines around it tell which.
        assert_eq!(now("new\na\n}\nb\nc\n}\nd\n", 1), Found::At(2));
        assert_eq!(now("b\nc\n}\nd\n", 4), Found::At(2));
        // It is gone, and the other line like it is not passed off as it.
        assert_eq!(now("a\nb\nc\n}\nd\n", 1), Found::Perhaps(3));
        assert_eq!(now("a\n}\nb\na\n}\nb\n", 4), Found::Perhaps(4));
        // A line that only starts the same is another line.
        assert_eq!(now("a\n} else {\nb\n", 1), Found::Gone);
        let empty = target("a\n\nb\n", 1, 0..0);
        assert_eq!(
            empty.find(&text_editor::Content::with_text("a\nx\nb")),
            Found::Gone
        );
    }

    #[test]
    fn a_file_opens_at_a_line_and_one_already_open_goes_there() {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
        runtime.document = DocumentState::Editable(EditorDocument::unlinked(
            "notes.txt".into(),
            "one\ntwo\nthree\n".into(),
            blake3::hash(b"one\ntwo\nthree\n"),
            false,
        ));
        let open = |runtime: &mut RepositoryRuntime, path: &str| {
            drop(runtime.update(RepositoryAction::OpenFileAt {
                card,
                path: path.into(),
                target: LineTarget {
                    line: 2,
                    column: Some(3),
                },
            }));
        };
        open(&mut runtime, "notes.txt");
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("the open buffer is not read again");
        };
        let cursor = document.content.cursor();
        assert_eq!((cursor.position.line, cursor.position.column), (1, 2));
        // The line waits for the text of a file that isn't open yet.
        open(&mut runtime, "other.txt");
        assert_eq!(runtime.pending_line, Some(("other.txt".into(), 2, Some(3))));
        // One the list doesn't hold leaves the other's line alone.
        open(&mut runtime, "missing.txt");
        assert_eq!(runtime.selected_path(), Some(Path::new("other.txt")));

        // It says so rather than doing nothing.
        let missed = runtime.open_file(card, "missing.txt".into());
        let mut stream = iced::runtime::task::into_stream(missed).expect("the miss is said");
        let said = iced::futures::executor::block_on(iced::futures::StreamExt::next(&mut stream));
        assert!(matches!(
            said,
            Some(iced::runtime::Action::Output(
                RepositoryAction::MatchMissed {
                    miss: MatchMiss::Missing,
                    ..
                }
            ))
        ));
    }

    /// An ignored file is open though the list doesn't hold it.
    #[test]
    fn an_open_file_the_list_lacks_is_read_again() {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "one\n");
        runtime.files = FileListState::Ready(Vec::new());
        drop(runtime.update(RepositoryAction::Reload { card }));
        assert!(matches!(
            runtime.document,
            DocumentState::Loading {
                predecessor: Some(_)
            }
        ));
        assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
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
        let searched = "one\ntwo needle\ngone\n";
        let mut found = target(searched, 1, 4..10);
        found.neighbours = project_search::neighbours("one", "three");
        drop(open(&mut runtime, found));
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
        drop(open(&mut runtime, target(searched, 2, 0..4)));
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
