//! Where the reader has been in this pane, for going back and forward.
//!
//! A jump, to a definition, a line or another file, leaves the place before
//! it on the trail. Moving the caret by hand or typing does not: going back
//! undoes a jump, not each step taken since.
use super::*;
use crate::model::{EditorNavigation, RepositoryView};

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
    /// The file itself, with the caret and view where it has text, and how
    /// far down its preview was where that is what showed.
    File {
        editor: Option<EditorNavigation>,
        preview: Option<f32>,
    },
    /// Its staged or unstaged changes, or the branch's or last commit's
    /// chosen in their place, with the file itself at hand.
    Changes(DiffBasis),
    /// Its changes in a commit or on a branch, and the path they are from.
    Committed(DiffBasis, Option<PathBuf>),
}

/// Where the reader was in a comparison of commits, whose rows are the same
/// for as long as they are shown the same way.
#[derive(Debug, Clone, Copy)]
struct ReadTo {
    mode: DiffMode,
    ignore_whitespace: bool,
    anchor: DiffViewportAnchor,
}

#[derive(Debug, Clone)]
pub(super) struct Place {
    /// What the pane was on. One that holds a single file is given others,
    /// from other worktrees too, by the links that open in it.
    pane: RepositoryView,
    path: PathBuf,
    view: View,
    /// How the pane came to show the comparison, if it went there by itself.
    followed: Option<Followed>,
    read_to: Option<ReadTo>,
}

impl Place {
    /// The comparison of commits chosen for the file in the toolbar.
    fn chosen(&self) -> Option<&DiffBasis> {
        match &self.view {
            View::Changes(basis) if basis.is_immutable() => Some(basis),
            _ => None,
        }
    }

    fn is_preview(&self) -> bool {
        matches!(
            self.view,
            View::File {
                preview: Some(_),
                ..
            }
        )
    }

    fn same_file(&self, other: &Self) -> bool {
        self.pane.worktree == other.pane.worktree && self.path == other.path
    }

    /// Whether nothing lies between the two to go back over: the same line
    /// of the same file, the same part of its preview, or the same
    /// comparison.
    fn same_as(&self, other: &Self) -> bool {
        self.same_file(other)
            && match (&self.view, &other.view) {
                (
                    View::File {
                        preview: Some(a), ..
                    },
                    View::File {
                        preview: Some(b), ..
                    },
                ) => (a - b).abs() < 1.0,
                (
                    View::File {
                        editor: a,
                        preview: None,
                    },
                    View::File {
                        editor: b,
                        preview: None,
                    },
                ) => a.map(|editor| editor.caret.line) == b.map(|editor| editor.caret.line),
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
    /// How far down its preview the file being opened is to show.
    pub(super) opening_preview: Option<f32>,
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
        } else if let Some(followed) = self.followed()
            && self.shows_diff()
            && followed.basis.is_immutable()
        {
            View::Committed(followed.basis.clone(), followed.old_path.clone())
        } else if self.shows_diff() {
            View::Changes(self.diff_basis.clone())
        } else {
            View::File {
                editor: self.navigation().and_then(|navigation| navigation.editor),
                // One still loading is on its way to where it was.
                preview: self.trail.opening_preview.or_else(|| {
                    self.preview_surface_visible()
                        .then(|| self.preview_scroll().unwrap_or(0.0))
                }),
            }
        };
        let mut place = Place {
            pane: self.descriptor.clone(),
            path: self.selected.as_ref()?.path.clone(),
            view,
            followed: self.followed().cloned(),
            read_to: None,
        };
        if place.chosen().is_some() {
            place.read_to = self.lasting_diff_viewport().map(|anchor| ReadTo {
                mode: self.diff_mode,
                ignore_whitespace: self.diff_ignore_whitespace,
                anchor,
            });
        }
        Some(place)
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
        // A preview reaches the heading it was sent to only once drawn. One
        // that was there already is passed over on the way back.
        if let Some(from) = from
            && (from.is_preview() || !self.place().is_some_and(|now| now.same_as(&from)))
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

    /// Whether `place` is in the buffer that is open, or a comparison of
    /// commits beside it, so going there keeps the buffer.
    fn has_open(&self, place: &Place) -> bool {
        (matches!(place.view, View::File { .. }) || place.chosen().is_some())
            && self.committed_selection.is_none()
            && self.descriptor.worktree == place.pane.worktree
            && self.selected_path() == Some(place.path.as_path())
    }

    /// Goes to the next place that way, and leaves this one the other way.
    pub(super) fn travel(&mut self, card: CardId, travel: Travel) -> Task<RepositoryAction> {
        let here = self.place();
        while let Some(target) = self.next_place(travel).cloned() {
            let task = if here.as_ref().is_some_and(|here| here.same_as(&target)) {
                None
            } else if self.has_open(&target) {
                match self.return_to(card, &target) {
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
            // One there is no going to, such as the place on screen, gives
            // way to the one beyond it.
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

    /// Opens the file or comparison of `place`. A file that is gone by now
    /// opens too, and the pane says so: what a pane lists is only what has
    /// changed, or what has been read so far, and can't tell.
    fn open_place(&mut self, card: CardId, place: Place) -> Option<Task<RepositoryAction>> {
        if self.descriptor.worktree != place.pane.worktree {
            self.descriptor.selected_file.as_ref()?;
            let task = self.retarget_file(
                card,
                RepositoryView {
                    selected_file: Some(place.path.clone()),
                    reveal: None,
                    ..place.pane.clone()
                },
            );
            self.land_on(&place.view);
            if let Some(basis) = place.chosen()
                && self.selected_path() == Some(place.path.as_path())
            {
                let shown = self.show_chosen(card, basis, place.read_to);
                return Some(Task::batch([task, shown]));
            }
            return Some(task);
        }
        if let View::Committed(basis, old_path) = &place.view
            && place.followed.is_none()
        {
            let old_path = match old_path {
                Some(path) => Some(RepoPath::parse(path).ok()?),
                None => None,
            };
            let path = RepoPath::parse(&place.path).ok()?;
            return Some(self.open_committed_file(card, path, old_path, basis.clone()));
        }
        let mut file = self
            .file(&place.path)
            .cloned()
            .unwrap_or_else(|| RepositoryFile {
                path: place.path.clone(),
                ..RepositoryFile::default()
            });
        if let View::Committed(basis, _) = &place.view {
            return Some(self.open_comparison(card, file, basis.clone(), place.followed));
        }
        if let Some(basis) = place.chosen() {
            let task = self.open_file_entry(card, file);
            let shown = self.show_chosen(card, basis, place.read_to);
            return Some(Task::batch([task, shown]));
        }
        if let View::Changes(basis) = &place.view {
            // Staging or unstaging a file moves its changes to the other
            // comparison, which is then the one to go back to.
            let other = match basis {
                DiffBasis::HeadToIndex => DiffBasis::IndexToWorktree,
                _ => DiffBasis::HeadToIndex,
            };
            let basis = if matches!(self.files, FileListState::Loading) {
                // What has changed is being read, as it is just after
                // staging. The list puts the comparison right once it's in.
                self.mutation_refresh_pending = true;
                file.staged = *basis == DiffBasis::HeadToIndex;
                file.unstaged = !file.staged;
                Some(basis.clone())
            } else {
                [basis.clone(), other]
                    .into_iter()
                    .find(|basis| self.file_has_basis(&file, basis))
            };
            if let Some(basis) = basis {
                let place = Place {
                    view: View::Changes(basis.clone()),
                    ..place
                };
                if self.place().is_some_and(|here| here.same_as(&place)) {
                    return None;
                }
                return Some(self.open_comparison(card, file, basis, place.followed));
            }
        }
        let task = self.open_file_entry(card, file);
        self.land_on(&place.view);
        Some(task)
    }

    /// Has the file now loading show as it did in `view`.
    fn land_on(&mut self, view: &View) {
        let View::File { editor, preview } = view else {
            return;
        };
        if let Some(editor) = editor {
            self.restore_opening_editor(EditorNavigation {
                selection: None,
                ..*editor
            });
        }
        self.trail.opening_preview = *preview;
    }

    /// Shows the comparison of commits that was chosen for the open file,
    /// where the reader was in it. One taken at a `HEAD` that has moved since
    /// is named again, as one on screen is, once its rows are in.
    fn show_chosen(
        &mut self,
        card: CardId,
        basis: &DiffBasis,
        read_to: Option<ReadTo>,
    ) -> Task<RepositoryAction> {
        self.capture_native_viewport();
        self.basis_resolution = None;
        self.followed = None;
        self.departed = None;
        self.pending_start = None;
        self.pending_diff_source = None;
        self.set_source_surface(SourceSurface::Diff);
        if self.diff_basis != *basis {
            self.diff_basis = basis.clone();
            self.reset_diff_viewports();
        }
        if let Some(read_to) = read_to
            && read_to.mode == self.diff_mode
            && read_to.ignore_whitespace == self.diff_ignore_whitespace
        {
            self.apply_diff_viewport(read_to.anchor);
        }
        Task::batch([
            self.ensure_current_diff(card),
            self.restore_visible_scroll(),
            self.refresh_head_basis(card),
        ])
    }

    /// Goes to a place in the buffer that is open, or beside it.
    fn return_to(
        &mut self,
        card: CardId,
        place: &Place,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        if let Some(basis) = place.chosen() {
            if self.is_saving() || self.current_disk_comparison().is_some() {
                return Err(RevealRefusal::Busy);
            }
            return Ok(self.show_chosen(card, basis, place.read_to));
        }
        let View::File { editor, preview } = &place.view else {
            return Err(RevealRefusal::NotInBuffer);
        };
        if let Some(scroll) = preview {
            return self.return_to_preview(card, *scroll);
        }
        self.return_to_editor(card, editor.ok_or(RevealRefusal::NotInBuffer)?)
    }

    /// Shows the open buffer's Markdown preview `scroll` pixels down, keeping
    /// where the buffer itself was scrolled to.
    pub fn return_to_preview(
        &mut self,
        card: CardId,
        scroll: f32,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        let DocumentState::Editable(document) = &mut self.document else {
            return Err(RevealRefusal::NotInBuffer);
        };
        // Its language may have been changed to one without a preview.
        document.sync_language();
        if !document.markdown {
            return Err(RevealRefusal::NotInBuffer);
        }
        if self.current_disk_comparison().is_some() {
            return Err(RevealRefusal::Busy);
        }
        self.capture_native_viewport();
        Ok(Task::batch([
            self.preview_at(card, scroll),
            iced::widget::operation::focus(preview_focus_id(card)),
        ]))
    }

    /// Puts the caret and view of the open buffer back where `editor` has
    /// them, showing the buffer first and keeping what was typed since.
    pub fn return_to_editor(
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
        load_from(runtime, card, path, path);
    }

    /// Reads the file at `path`, a link where that is not `source`.
    fn load_from(runtime: &mut RepositoryRuntime, card: CardId, path: &str, source: &str) {
        let identity = runtime.current_identity(card, path.into());
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity,
            result: Ok(LoadedFile {
                source: source.into(),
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

    /// What a pane lists says nothing of whether a file can be opened: it
    /// may be read again just now, and holds no file without changes.
    #[test]
    fn a_file_the_pane_does_not_list_is_still_gone_back_to() {
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs", "committed.rs", "c.rs"]);
        open(&mut runtime, card, "committed.rs");
        open(&mut runtime, card, "c.rs");
        let FileListState::Ready(files) = &mut runtime.files else {
            panic!("the list is ready");
        };
        files.retain(|file| file.path != Path::new("committed.rs"));
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "committed.rs");
        assert_eq!(at(&runtime).0, "committed.rs");
        runtime.files = FileListState::Loading;
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(at(&runtime).0, "a.rs");
        assert!(!runtime.can_travel(Travel::Back));
    }

    /// Reviewing goes file by file, staging each: back is for another look
    /// at the changes just staged, not for the file without them.
    #[test]
    fn back_shows_changes_where_staging_moved_them() {
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs", "b.rs"]);
        for path in ["a.rs", "b.rs"] {
            let file = runtime.file(Path::new(path)).unwrap().clone();
            drop(runtime.update(RepositoryAction::OpenWorkingDiff {
                card,
                file,
                basis: DiffBasis::IndexToWorktree,
            }));
            load(&mut runtime, card, path);
        }
        let set = |runtime: &mut RepositoryRuntime, staged, unstaged| {
            let FileListState::Ready(files) = &mut runtime.files else {
                panic!("the list is ready");
            };
            (files[0].staged, files[0].unstaged) = (staged, unstaged);
        };
        let shown = |runtime: &RepositoryRuntime| {
            let place = runtime.place().unwrap();
            (place.path.display().to_string(), place.view)
        };
        set(&mut runtime, true, false);
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(
            shown(&runtime),
            ("a.rs".into(), View::Changes(DiffBasis::HeadToIndex))
        );
        travel(&mut runtime, card, Travel::Forward);
        load(&mut runtime, card, "b.rs");
        assert_eq!(
            shown(&runtime),
            ("b.rs".into(), View::Changes(DiffBasis::IndexToWorktree))
        );
        // Its changes on screen already, back goes past them.
        let file = runtime.file(Path::new("a.rs")).unwrap().clone();
        runtime.trail.travelling = true;
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file,
            basis: DiffBasis::HeadToIndex,
        }));
        runtime.trail.travelling = false;
        load(&mut runtime, card, "a.rs");
        runtime.trail.stack(Travel::Back).clear();
        let (mut before, shown_now) = (runtime.place().unwrap(), shown(&runtime));
        before.view = View::Changes(DiffBasis::IndexToWorktree);
        runtime.trail.stack(Travel::Back).push(before);
        travel(&mut runtime, card, Travel::Back);
        assert_eq!(shown(&runtime), shown_now);
        assert!(!runtime.can_travel(Travel::Back));
        assert!(!runtime.can_travel(Travel::Forward), "it went nowhere");

        // Its status still being read, it opens as it was left, and follows
        // the status when that comes.
        open(&mut runtime, card, "b.rs");
        set(&mut runtime, false, true);
        let FileListState::Ready(files) =
            std::mem::replace(&mut runtime.files, FileListState::Loading)
        else {
            panic!("the list is ready");
        };
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(shown(&runtime), shown_now);
        runtime.file_list_loading = true;
        let identity = AsyncIdentity {
            path: ".".into(),
            generation: runtime.file_list_generation,
            ..runtime.current_identity(card, PathBuf::new())
        };
        drop(runtime.update(RepositoryAction::FilesLoaded {
            identity,
            result: Ok(files),
        }));
        assert_eq!(
            shown(&runtime),
            ("a.rs".into(), View::Changes(DiffBasis::IndexToWorktree))
        );

        // Committed meanwhile, it has no changes left to show.
        open(&mut runtime, card, "b.rs");
        set(&mut runtime, false, false);
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert_eq!(at(&runtime).0, "a.rs");
        assert!(!runtime.shows_diff());
    }

    /// The branch's changes to a file, as far as `head`.
    fn branch(head: u8) -> DiffBasis {
        DiffBasis::MergeBaseToHead {
            base_ref: crate::repository::ValidatedRefName::parse("refs/heads/main").unwrap(),
            head: super::super::tests::fixture_oid(head),
            merge_base: super::super::tests::fixture_oid(9),
        }
    }

    fn changes(above: &str) -> RenderedDiff {
        let new = super::super::tests::numbered(1..=200);
        let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
            old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
        });
        let model = crate::diff_view::build_diff(&old, &format!("{above}{new}"));
        super::super::tests::staged_text_diff(model)
    }

    fn read_changes(runtime: &mut RepositoryRuntime, basis: DiffBasis, above: &str) {
        runtime.set_diff_state(basis, DiffState::ready(changes(above)));
    }

    /// Answers the comparison being read, as Git does.
    fn answer_changes(runtime: &mut RepositoryRuntime, card: CardId, above: &str) {
        let basis = runtime.diff_basis.clone();
        let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&basis) else {
            panic!("the comparison is being read");
        };
        let request = *request;
        let path = runtime.selected_path().unwrap().to_path_buf();
        let identity = runtime.current_identity(card, path);
        drop(runtime.update(RepositoryAction::DiffLoaded {
            identity,
            basis,
            request,
            content: Box::new(changes(above)),
        }));
    }

    /// Answers that the branch compared at `previous` is now at `head`.
    fn answer_head(runtime: &mut RepositoryRuntime, card: CardId, previous: u8, head: u8) {
        let path = runtime.selected_path().unwrap().to_path_buf();
        let identity = runtime.current_identity(card, path);
        drop(runtime.update(RepositoryAction::DiffBasisRefreshed {
            identity,
            previous: branch(previous),
            result: Ok(ResolvedBasis::Ready(branch(head))),
        }));
    }

    fn choose(runtime: &mut RepositoryRuntime, card: CardId, basis: DiffBasis) {
        drop(runtime.update(RepositoryAction::ApplyDiffBasis {
            card,
            basis: basis.clone(),
        }));
        read_changes(runtime, basis, "");
    }

    /// The comparison is beside the file, so text not saved yet holds nobody
    /// back from it.
    #[test]
    fn back_returns_to_a_comparison_chosen_in_the_toolbar() {
        use super::super::{test_support::read_line, tests::top_text};
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs"]);
        choose(&mut runtime, card, branch(1));
        read_line(&mut runtime, card, 120);
        drop(runtime.go_to_line(card, 4, None));
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        assert!(!runtime.shows_diff());
        assert!(runtime.is_dirty());

        assert!(!runtime.travel_needs_reader(Travel::Back));
        travel(&mut runtime, card, Travel::Back);
        assert!(runtime.shows_diff());
        assert_eq!(runtime.diff_basis, branch(1));
        assert_eq!(top_text(&runtime), "line 120");
        assert!(runtime.is_dirty(), "the text is still there");
        travel(&mut runtime, card, Travel::Forward);
        assert!(!runtime.shows_diff());
        assert_eq!(at(&runtime), ("a.rs".into(), 4));

        // Another one looked at since does not lose the place in the first.
        choose(
            &mut runtime,
            card,
            DiffBasis::CommitToParent {
                oid: super::super::tests::fixture_oid(1),
                parent: None,
            },
        );
        travel(&mut runtime, card, Travel::Back);
        assert_eq!(runtime.diff_basis, branch(1));
        assert_eq!(top_text(&runtime), "line 120");
    }

    /// From another file, the file itself is opened too, to edit. A commit
    /// made meanwhile is in the branch's changes.
    #[test]
    fn back_from_another_file_returns_to_the_comparison_chosen() {
        use super::super::{test_support::read_line, tests::top_text};
        let card = CardId::new();
        let mut runtime = browser(card, &["a.rs", "b.rs"]);
        choose(&mut runtime, card, branch(1));
        read_line(&mut runtime, card, 120);
        open(&mut runtime, card, "b.rs");
        assert!(!runtime.shows_diff());

        runtime.list_head = Some(Some(
            super::super::tests::fixture_oid(2).as_str().to_owned(),
        ));
        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "a.rs");
        assert!(runtime.shows_diff());
        assert_eq!(runtime.diff_basis, branch(1));
        assert_eq!(at(&runtime).0, "a.rs");
        assert!(runtime.committed_selection.is_none());
        assert!(
            runtime.head_refresh.is_none(),
            "the line is not known before the rows are"
        );
        // An answer to an earlier question does not take them away either.
        answer_head(&mut runtime, card, 1, 2);
        assert_eq!(runtime.diff_basis, branch(1));
        answer_changes(&mut runtime, card, "");
        assert_eq!(top_text(&runtime), "line 120");

        assert!(
            (runtime.head_refresh.as_ref()).is_some_and(|refresh| refresh.running),
            "the branch as it is now is asked for"
        );
        answer_head(&mut runtime, card, 1, 2);
        assert_eq!(runtime.diff_basis, branch(2));
        answer_changes(&mut runtime, card, "new\nnew\n");
        assert_eq!(top_text(&runtime), "line 120");
    }

    /// Where a symbolic link leads is not known until it is read, and Git may
    /// have compared the link itself by then.
    #[test]
    fn a_link_shows_the_changes_of_its_target() {
        use super::super::{test_support::read_line, tests::top_text};
        let card = CardId::new();
        let mut runtime = browser(card, &["b.rs", "link.rs"]);
        let open_link = |runtime: &mut RepositoryRuntime| {
            drop(runtime.update(RepositoryAction::OpenFile {
                card,
                path: "link.rs".into(),
            }));
        };
        open_link(&mut runtime);
        load_from(&mut runtime, card, "link.rs", "real.rs");
        choose(&mut runtime, card, branch(1));
        read_line(&mut runtime, card, 120);
        open(&mut runtime, card, "b.rs");

        travel(&mut runtime, card, Travel::Back);
        assert_eq!(runtime.diff_pathspec(), Some("link.rs".into()));
        answer_changes(&mut runtime, card, "");
        load_from(&mut runtime, card, "link.rs", "real.rs");
        assert_eq!(runtime.diff_pathspec(), Some("real.rs".into()));
        // Panics unless the target is asked about.
        answer_changes(&mut runtime, card, "");
        assert_eq!(runtime.diff_basis, branch(1));
        assert_eq!(top_text(&runtime), "line 120");

        // Read again in place, the link is asked about as itself once more.
        open_link(&mut runtime);
        runtime.set_diff_state(branch(1), DiffState::ready(changes("")));
        load_from(&mut runtime, card, "link.rs", "real.rs");
        assert!(!matches!(
            runtime.diff_state(&branch(1)),
            Some(DiffState::Ready(..))
        ));
    }

    /// Links give a pane that holds one file others in its place, whose
    /// folders may hold files of the same name.
    #[test]
    fn back_returns_to_the_folder_a_link_left() {
        let card = CardId::new();
        let folders = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [first, second] = folders.each_ref().map(|folder| RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: folder.path().into(),
            worktree: folder.path().into(),
            selected_file: Some("README".into()),
            reveal: None,
        });
        let mut runtime = RepositoryRuntime::new_directory(first.clone());
        drop(runtime.retarget_file(card, first.clone()));
        load(&mut runtime, card, "README");
        drop(runtime.go_to_line(card, 4, None));
        drop(runtime.retarget_file(card, second.clone()));
        load(&mut runtime, card, "README");
        assert_eq!(at(&runtime), ("README".into(), 1));

        travel(&mut runtime, card, Travel::Back);
        load(&mut runtime, card, "README");
        assert_eq!(runtime.descriptor.worktree, first.worktree);
        assert_eq!(at(&runtime), ("README".into(), 4));
        travel(&mut runtime, card, Travel::Forward);
        load(&mut runtime, card, "README");
        assert_eq!(runtime.descriptor.worktree, second.worktree);
        assert_eq!(at(&runtime), ("README".into(), 1));
    }

    #[test]
    fn back_returns_to_the_preview_a_link_was_read_in() {
        let card = CardId::new();
        let mut runtime = browser(card, &["notes.md", "b.rs"]);
        let identity = runtime.current_identity(card, "notes.md".into());
        let read = |identity| RepositoryAction::FileLoaded {
            identity,
            result: Ok(LoadedFile {
                source: "notes.md".into(),
                content: crate::editor::FileContent::Editable {
                    content_hash: blake3::hash(b"# One\n\n## Two\n"),
                    text: "# One\n\n## Two\n".into(),
                    markdown: true,
                },
            }),
        };
        drop(runtime.update(read(identity)));
        drop(runtime.preview_at(card, 120.0));
        open(&mut runtime, card, "b.rs");
        assert!(!runtime.preview_surface_visible());

        travel(&mut runtime, card, Travel::Back);
        let identity = runtime.current_identity(card, "notes.md".into());
        drop(runtime.update(read(identity)));
        assert!(runtime.preview_surface_visible());
        assert_eq!(runtime.preview_scroll(), Some(120.0));

        // A heading, and then a line of the source, are jumps from there.
        drop(runtime.preview_fragment(card, "two"));
        drop(runtime.go_to_line(card, 3, None));
        assert!(!runtime.preview_surface_visible());
        travel(&mut runtime, card, Travel::Back);
        assert!(runtime.preview_surface_visible());
    }
}
