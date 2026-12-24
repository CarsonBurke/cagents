//! Where the reader has been in this pane, for going back and forward.
//!
//! A jump, to a definition, a line or another file, leaves the place before
//! it on the trail. Moving the caret by hand or typing does not: going back
//! undoes a jump, not each step taken since.
use super::*;
use crate::model::EditorNavigation;

const LIMIT: usize = 64;

/// Which way along the trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Travel {
    Back,
    Forward,
}

/// What was on screen at a [`Place`].
#[derive(Debug, Clone, PartialEq)]
enum View {
    /// The file itself, with the caret and view where it has text.
    File(Option<EditorNavigation>),
    /// Its staged or unstaged changes.
    Changes(DiffBasis),
    /// Its changes in a commit or on a branch, and the path they are from.
    Committed(DiffBasis, Option<PathBuf>),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Place {
    path: PathBuf,
    view: View,
}

impl Place {
    /// Whether nothing lies between the two to go back over: the same line
    /// of the same file, or the same comparison.
    fn same_as(&self, other: &Self) -> bool {
        self.path == other.path
            && match (&self.view, &other.view) {
                (View::File(a), View::File(b)) => {
                    a.map(|editor| editor.caret.line) == b.map(|editor| editor.caret.line)
                }
                (a, b) => a == b,
            }
    }
}

#[derive(Debug, Default)]
pub(super) struct Trail {
    back: Vec<Place>,
    forward: Vec<Place>,
    /// The file being opened is one the reader is going back or forward to,
    /// so opening it is not a jump of its own.
    travelling: bool,
    /// What is on screen is a match shown to a reader moving through a list
    /// of them, who left the place on the trail to look. The next match
    /// replaces it, and going to one is the end of that same jump.
    showing_match: bool,
}

impl Trail {
    fn stack(&mut self, travel: Travel) -> &mut Vec<Place> {
        match travel {
            Travel::Back => &mut self.back,
            Travel::Forward => &mut self.forward,
        }
    }

    /// Leaves `from` behind by a jump, which ends whatever was forward.
    fn jumped(&mut self, from: Place) {
        self.forward.clear();
        push(&mut self.back, from);
    }
}

fn push(stack: &mut Vec<Place>, place: Place) {
    if stack.last().is_some_and(|last| last.same_as(&place)) {
        return;
    }
    if stack.len() == LIMIT {
        stack.remove(0);
    }
    stack.push(place);
}

impl RepositoryRuntime {
    /// The place on screen now, if a file is.
    pub(super) fn place(&self) -> Option<Place> {
        let view = if let Some((basis, old_path)) = &self.committed_selection {
            View::Committed(basis.clone(), old_path.clone())
        } else if self.shows_diff()
            && matches!(
                self.diff_basis,
                DiffBasis::HeadToIndex | DiffBasis::IndexToWorktree
            )
        {
            View::Changes(self.diff_basis.clone())
        } else {
            View::File(self.navigation().and_then(|navigation| navigation.editor))
        };
        Some(Place {
            path: self.selected.as_ref()?.path.clone(),
            view,
        })
    }

    /// Records that another file or comparison is about to take the place of
    /// this one, unless the reader is only going back or forward.
    pub(super) fn leave_place(&mut self) {
        if self.trail.travelling {
            return;
        }
        self.trail.showing_match = false;
        if let Some(from) = self.place() {
            self.trail.jumped(from);
        }
    }

    /// Records that a jump left `from`, unless it went nowhere.
    pub(super) fn left(&mut self, from: Option<Place>) {
        if self.trail.travelling {
            return;
        }
        self.trail.showing_match = false;
        if let Some(from) = from
            && !self.place().is_some_and(|now| now.same_as(&from))
        {
            self.trail.jumped(from);
        }
    }

    /// Runs `open`, a jump to a match, leaving the trail alone if the last
    /// one was only shown.
    pub(super) fn jump_to_match<T>(&mut self, focus: bool, open: impl FnOnce(&mut Self) -> T) -> T {
        self.trail.travelling = self.trail.showing_match;
        let opened = open(self);
        self.trail.travelling = false;
        self.trail.showing_match = !focus;
        opened
    }

    /// The reader is in the file now, so a match shown there is a place of
    /// its own to leave.
    pub(super) fn settle_on_match(&mut self) {
        self.trail.showing_match = false;
    }

    fn next_place(&self, travel: Travel) -> Option<&Place> {
        match travel {
            Travel::Back => &self.trail.back,
            Travel::Forward => &self.trail.forward,
        }
        .last()
    }

    /// Whether there is a place to go that way.
    pub fn can_travel(&self, travel: Travel) -> bool {
        self.next_place(travel).is_some()
    }

    /// Whether unsaved text here holds the reader back from the next place
    /// that way, as saving on its own won't resolve.
    pub fn travel_needs_reader(&self, travel: Travel) -> bool {
        self.blocks_navigation()
            && !self.save_releases_navigation()
            && self
                .next_place(travel)
                .is_some_and(|place| !self.has_open(place))
    }

    /// Whether `place` is in the buffer that is open, so going there only
    /// moves in it.
    fn has_open(&self, place: &Place) -> bool {
        matches!(place.view, View::File(_))
            && self.committed_selection.is_none()
            && self.selected_path() == Some(place.path.as_path())
    }

    /// Goes to the next place that way, and leaves this one the other way.
    pub(super) fn travel(&mut self, card: CardId, travel: Travel) -> Task<RepositoryAction> {
        let here = self.place();
        while let Some(target) = self.next_place(travel).cloned() {
            let task = if here.as_ref().is_some_and(|here| here.same_as(&target)) {
                None
            } else if self.has_open(&target) {
                let View::File(Some(editor)) = target.view else {
                    self.trail.stack(travel).pop();
                    continue;
                };
                match self.return_to(card, editor) {
                    Ok(task) => Some(task),
                    // A save or a comparison with the disk holds the view.
                    Err(RevealRefusal::Busy) => return Task::none(),
                    // Its text is on the way. The place waits for it, as one
                    // passed over by a held key would be lost.
                    Err(RevealRefusal::NotInBuffer)
                        if matches!(self.document, DocumentState::Loading { .. }) =>
                    {
                        return Task::none();
                    }
                    Err(RevealRefusal::NotInBuffer) => None,
                }
            } else if self.blocks_navigation() {
                return self.defer_open(RepositoryAction::Travel { card, travel });
            } else {
                self.trail.travelling = true;
                let task = self.open_place(card, target);
                self.trail.travelling = false;
                task
            };
            self.trail.stack(travel).pop();
            // One there is no going to, such as a file that is gone from the
            // list, gives way to the one beyond it.
            let Some(task) = task else { continue };
            if let Some(here) = here {
                push(
                    self.trail.stack(match travel {
                        Travel::Back => Travel::Forward,
                        Travel::Forward => Travel::Back,
                    }),
                    here,
                );
            }
            return task;
        }
        Task::none()
    }

    /// Opens the file or comparison of `place`; `None` if it isn't there.
    fn open_place(&mut self, card: CardId, place: Place) -> Option<Task<RepositoryAction>> {
        if let View::Committed(basis, old_path) = place.view {
            let old_path = match old_path {
                Some(path) => Some(RepoPath::parse(&path).ok()?),
                None => None,
            };
            let path = RepoPath::parse(&place.path).ok()?;
            return Some(self.open_committed_file(card, path, old_path, basis));
        }
        if let View::Changes(basis) = &place.view
            && let Some(file) = self.file(&place.path).cloned()
            && self.file_has_basis(&file, basis)
        {
            return Some(self.update_inner(RepositoryAction::OpenWorkingDiff {
                card,
                file,
                basis: basis.clone(),
            }));
        }
        let before = self.generation;
        let task = self.open_file(card, place.path);
        // Nothing opened: the pane no longer lists the file.
        if self.generation == before {
            return None;
        }
        if let View::File(Some(editor)) = place.view {
            self.restore_opening_editor(EditorNavigation {
                selection: None,
                ..editor
            });
        }
        Some(task)
    }

    /// Goes to a place in the buffer that is open.
    fn return_to(
        &mut self,
        card: CardId,
        editor: EditorNavigation,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        let shown = self.show_buffer_for_jump(card)?;
        let DocumentState::Editable(document) = &mut self.document else {
            return Err(RevealRefusal::NotInBuffer);
        };
        // Typing after the jump is a new undo step, as after a click.
        document.history.seal();
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position {
                line: editor.caret.line,
                column: editor.caret.column,
            },
            selection: None,
        });
        document
            .content
            .restore_scroll_position(text_editor::ScrollPosition {
                line: editor.scroll_line,
                vertical: editor.scroll_vertical,
                horizontal: editor.scroll_horizontal,
            });
        Ok(Task::batch([shown, self.focus_editor(card)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "one\ntwo\nthree\nfour\nfive\n";

    fn load(runtime: &mut RepositoryRuntime, card: CardId, path: &str) {
        let identity = runtime.current_identity(card, path.into());
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity,
            result: Ok(LoadedFile {
                source: path.into(),
                content: crate::editor::FileContent::Editable {
                    content_hash: blake3::hash(TEXT.as_bytes()),
                    text: TEXT.into(),
                    markdown: false,
                },
            }),
        }));
    }

    fn open(runtime: &mut RepositoryRuntime, card: CardId, path: &str) {
        drop(runtime.update(RepositoryAction::OpenFile {
            card,
            path: path.into(),
        }));
        load(runtime, card, path);
    }

    fn at(runtime: &RepositoryRuntime) -> (String, usize) {
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("a file is open");
        };
        (
            runtime.selected_path().unwrap().display().to_string(),
            document.content.cursor().position.line + 1,
        )
    }

    fn travel(runtime: &mut RepositoryRuntime, card: CardId, travel: Travel) {
        drop(runtime.update(RepositoryAction::Travel { card, travel }));
    }

    fn browser(card: CardId, paths: &[&str]) -> RepositoryRuntime {
        let worktree = PathBuf::from("/repo");
        let mut runtime = RepositoryRuntime::file_list_fixture(
            RepositoryView {
                project: crate::model::ProjectId::new(),
                repository: worktree.clone(),
                worktree,
                selected_file: None,
                reveal: None,
            },
            paths,
        );
        open(&mut runtime, card, paths[0]);
        runtime
    }

    #[test]
    fn back_and_forward_go_between_files_and_lines() {
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs", "b.rs"]);
        assert!(!runtime.can_travel(Travel::Back), "nothing was left yet");
        drop(runtime.go_to_line(card, 4, None));
        drop(runtime.go_to_line(card, 4, Some(2)));
        open(&mut runtime, card, "b.rs");
        drop(runtime.go_to_line(card, 3, None));

        travel(&mut runtime, card, Travel::Back);
        assert_eq!(at(&runtime), ("b.rs".into(), 1));
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(at(&runtime), ("a.rs".into(), 4));
        travel(&mut runtime, card, Travel::Back);
        assert_eq!(at(&runtime), ("a.rs".into(), 1), "line 4 was one place");
        assert!(!runtime.can_travel(Travel::Back));

        travel(&mut runtime, card, Travel::Forward);
        assert_eq!(at(&runtime), ("a.rs".into(), 4));
        travel(&mut runtime, card, Travel::Forward);
        load(&mut runtime, card, "b.rs");
        assert_eq!(at(&runtime), ("b.rs".into(), 1));
        // A jump from here ends what was forward.
        drop(runtime.go_to_line(card, 5, None));
        assert!(!runtime.can_travel(Travel::Forward));
    }

    #[test]
    fn a_file_that_is_gone_gives_way_to_the_place_before_it() {
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs", "gone.rs", "c.rs"]);
        open(&mut runtime, card, "gone.rs");
        open(&mut runtime, card, "c.rs");
        let FileListState::Ready(files) = &mut runtime.files else {
            panic!("the list is ready");
        };
        files.retain(|file| file.path != Path::new("gone.rs"));
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(at(&runtime).0, "a.rs");
        assert!(!runtime.can_travel(Travel::Back));
    }
}
