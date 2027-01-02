use super::*;
use crate::github::ReviewDiffSide;

/// How often a comparison has moved, by what moved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffMoves {
    /// Measurements of its comments, each of which may have.
    pub measures: u64,
    /// The person scrolling it up or down.
    pub by_hand: u64,
}

impl RepositoryRuntime {
    /// The state of one comparison, or `None` when it has never been asked for.
    pub(super) fn diff_state(&self, basis: &DiffBasis) -> Option<&DiffState> {
        self.diffs
            .iter()
            .find(|(candidate, _)| candidate == basis)
            .map(|(_, state)| state)
    }

    pub(super) fn set_diff_state(&mut self, basis: DiffBasis, mut state: DiffState) {
        if let DiffState::Ready(_, layout) = &mut state {
            layout.set_row_height(self.diff_typography().line_height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        let restores_current = basis == self.diff_basis && matches!(&state, DiffState::Ready(_, _));
        // The rows on screen before a rebuild, which a rebuild must not move:
        // display rows and pixel offsets both change meaning with the model.
        // They may be a stale comparison kept on screen while this one loaded.
        let mut rebuilt = None;
        let rests = self.rests_where_opened();
        let mut reveal = None;
        let mut emptied = None;
        if restores_current
            && let Some(DiffState::Ready(
                RenderedDiff::Text {
                    model: previous, ..
                },
                previous_layout,
            )) = self.displayed_diff_state()
            && let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state
        {
            // What the reader unfolded survives whatever the viewport awaits.
            layout.carry_reveals(model, (previous, previous_layout));
            if self.wraps_diff() {
                layout.carry_wrapping(model, (previous, previous_layout));
            }
            self.carry_diff_selection(previous, model);
            if model.sides_match() && !previous.sides_match() {
                emptied = self.selected_path().map(|path| EmptiedDiff {
                    path: path.to_path_buf(),
                    basis: basis.clone(),
                    model: Arc::clone(previous),
                });
            }
            // A pending anchor is logical and is applied below as it stands.
            if self.pending_diff_anchor.is_none() {
                let mut anchor = self.current_diff_viewport();
                if let Some(diff_layout::Anchor::Row { row, fraction }) = anchor.row {
                    let folded = previous_layout.folded(self.diff_mode);
                    let hidden = matches!(folded.row(folded.display(row)), DisplayRow::Fold { .. });
                    let row = followed_row(previous, model, self.diff_mode, row);
                    anchor.row = Some(diff_layout::Anchor::Row { row, fraction });
                    // Against another old side it may have come to be in a fold.
                    reveal = (!hidden
                        && previous.before != model.before
                        && row < model.row_count(self.diff_mode))
                    .then_some(row);
                }
                let whitespace =
                    previous.ignored_whitespace.is_some() != model.ignored_whitespace.is_some();
                if previous.is_empty()
                    && !self.shows_unchanged_lines(previous)
                    && (whitespace || rests)
                {
                    // No row was on screen to keep, nor is there one the
                    // reader was at before the changes went.
                    anchor = DiffViewportAnchor::FIRST_CHANGE;
                    reveal = None;
                } else if previous.before == model.before {
                    if whitespace {
                        anchor.change =
                            corresponding_change(previous, anchor.change, model, self.diff_mode);
                    }
                } else if let Some(&start) =
                    previous.change_starts(self.diff_mode).get(anchor.change)
                {
                    // Against another old side, changes start and end elsewhere.
                    let start = followed_row(previous, model, self.diff_mode, start);
                    anchor.change = model
                        .change_starts(self.diff_mode)
                        .partition_point(|row| *row <= start)
                        .saturating_sub(1);
                }
                rebuilt = Some(anchor);
            }
        }
        if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state {
            layout.set_folding(model, self.diff_hide_unchanged);
        }
        if restores_current {
            self.stale_diff = None;
        }
        if emptied.is_some() {
            self.emptied = emptied;
        }
        match self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        {
            Some(entry) => entry.1 = state,
            None => {
                self.diffs.push((basis, state));
                self.prune_committed_diffs();
            }
        }
        if let Some(row) = reveal {
            self.reveal_diff_row(row);
        }
        if let Some(mut anchor) = rebuilt {
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.move_diff_viewport(anchor, rests);
        } else if restores_current && let Some(mut anchor) = self.pending_diff_anchor {
            if !anchor.first_change {
                self.find_left_line(&mut anchor);
            }
            // A retained anchor whose row no longer exists (for example after a
            // push shrank the file) cannot name a place in the new diff.
            if let Some(diff_layout::Anchor::Row { row, .. }) = anchor.row
                && self
                    .diff_model()
                    .is_some_and(|model| row >= model.row_count(self.diff_mode))
            {
                self.viewports.clear_diff();
                anchor = DiffViewportAnchor::FIRST_CHANGE;
            }
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.apply_diff_viewport(anchor);
            // Leading threads may not be measured yet; retain their logical
            // anchor until the first annotation projection or actual scroll.
            // A first visit resolves itself, and is only held while it sits
            // at the top, above which file-level threads may still appear.
            if !anchor.first_change {
                self.pending_diff_anchor = Some(anchor);
            }
        }
        if restores_current && self.source_surface == SourceSurface::Diff {
            self.settle_pending_diff_source();
        }
        if restores_current {
            self.settle_pending_start();
        }
        if restores_current && self.source_surface == SourceSurface::Diff {
            self.settle_pending_reviewed_line();
        }
    }

    /// Has the comparison of `path` the pane is about to be told to open
    /// start at `start`.
    pub fn open_at(&mut self, path: PathBuf, start: DiffStart) {
        self.opens_at = Some((path, start));
    }

    /// Starts the comparison being opened where [`Self::open_at`] said, if
    /// that was about its file.
    pub(super) fn start_opened_comparison(&mut self) {
        self.pending_start = None;
        if let Some((path, start)) = self.opens_at.take()
            && self.selected_path() == Some(path.as_path())
        {
            self.reset_diff_viewports();
            self.pending_start = Some(start);
            self.settle_pending_start();
        }
    }

    /// Goes to where the comparison starts, once it has rows.
    fn settle_pending_start(&mut self) {
        if self.pending_start.is_none()
            || !matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(..))
            )
        {
            return;
        }
        let start = self.pending_start.take();
        let Some(model) = self.diff_model() else {
            return;
        };
        let changes = model.change_starts(self.diff_mode);
        let (row, last) = match start {
            // A first visit starts there.
            Some(DiffStart::FirstChange) | None => return,
            Some(DiffStart::LastChange) if changes.len() < 2 => return,
            Some(DiffStart::LastChange) => (changes.last().copied(), true),
            Some(DiffStart::Line(line)) => (model.row_at_new_line(self.diff_mode, line), false),
        };
        let Some(row) = row else {
            return;
        };
        let change = changes
            .partition_point(|start| *start <= row)
            .saturating_sub(1);
        self.reveal_diff_row(row);
        let Some(layout) = self.diff_layout() else {
            return;
        };
        // As a first visit does, with the lines before it.
        let above = (layout.folded(self.diff_mode).display(row))
            .saturating_sub(diff_layout::FOLD_CONTEXT + 1);
        let rows = layout.rows(self.diff_mode);
        let offset = self.reachable_diff_offset(rows, rows.offset(above));
        self.viewports.clear_diff();
        self.apply_diff_viewport(DiffViewportAnchor {
            offset,
            row: None,
            horizontal: 0.0,
            change,
            first_change: false,
        });
        self.opened_diff_offset = last.then_some(offset);
    }

    /// Goes on to `basis`, what the committed comparison `shown` has become,
    /// if the pane shows that. The reader keeps their line, and nothing is
    /// added to where Back goes.
    pub fn follow_committed(
        &mut self,
        card: CardId,
        shown: &DiffBasis,
        basis: DiffBasis,
        old_path: Option<PathBuf>,
    ) -> Option<Task<RepositoryAction>> {
        let opened = self
            .committed_selection
            .as_ref()
            .is_some_and(|(selected, _)| selected == shown);
        if self.diff_basis != *shown || !opened || !basis.is_immutable() || self.is_saving() {
            return None;
        }
        let follows = self.hand_over_rows(&basis);
        self.diffs.retain(|(candidate, _)| candidate != shown);
        self.diff_basis = basis.clone();
        if !follows {
            self.reset_diff_viewports();
        }
        self.committed_selection = Some((basis, old_path));
        Some(self.ensure_current_diff(card))
    }

    /// Drops the committed comparisons added longest ago, beyond the cap.
    ///
    /// Never the one on screen, and never a working basis. Dropping a loading
    /// slot cancels its worker; the completion fence also prevents an already
    /// queued answer from recreating that abandoned slot.
    pub(super) fn prune_committed_diffs(&mut self) {
        let committed = is_committed_choice;
        let mut excess = self
            .diffs
            .iter()
            .filter(|(basis, _)| committed(basis))
            .count()
            .saturating_sub(MAX_RETAINED_COMMITTED_DIFFS);
        if excess == 0 {
            return;
        }
        let current = self.diff_basis.clone();
        // `retain` visits in insertion order, so the oldest go first.
        self.diffs.retain(|(basis, _)| {
            if excess == 0 || *basis == current || !committed(basis) {
                return true;
            }
            excess -= 1;
            false
        });
    }

    /// Names the chosen Branch or Last commit comparison again after `HEAD`
    /// moved, off the update thread. Both were resolved against the old
    /// `HEAD` and would otherwise keep showing it: a commit made since would
    /// be missing from the branch, and Last commit would name the one
    /// before. A commit opened from History, or a pull request, names its
    /// own commits and stays as it is.
    ///
    /// Each comparison names the commit it was taken at, so this compares
    /// that with the `HEAD` the installed list last read rather than
    /// remembering moves: one skipped while a save or a choice was in
    /// progress is caught on the next read.
    pub(super) fn refresh_head_basis(&mut self, card: CardId) -> Task<RepositoryAction> {
        let previous = self.diff_basis.clone();
        let Some(Some(head)) = self.list_head.clone() else {
            return Task::none();
        };
        let named = match &previous {
            DiffBasis::MergeBaseToHead { head, .. }
            | DiffBasis::CommitToParent { oid: head, .. } => head.as_str(),
            _ => return Task::none(),
        };
        let opened_directly = self
            .committed_selection
            .as_ref()
            .is_some_and(|(basis, _)| *basis == previous);
        if self.basis_resolution.is_some() || self.is_saving() {
            return Task::none();
        }
        if let Some(followed) = self.followed() {
            // The change being read is in that commit, not in a later one, for
            // as long as `HEAD`'s history has it.
            let waits = (self.departed.as_ref()).is_some_and(|departed| match departed.search {
                Search::Running(_) => true,
                Search::Failed { retry_at } => {
                    departed.head.as_ref() == Some(&head) && Instant::now() < retry_at
                }
                Search::Nothing => false,
            });
            if waits || followed.head.as_ref() == Some(&head) {
                return Task::none();
            }
            let old_path = followed.old_path.clone();
            return self
                .find_committed_change(card, old_path)
                .unwrap_or_else(Task::none);
        }
        // A commit opened beside the file's open buffer is no selection of its
        // own, and is still the one meant.
        let opened_by_name = opened_directly
            || (matches!(previous, DiffBasis::CommitToParent { .. })
                && self.last_commit.as_ref() != Some(&previous));
        if named == head
            || opened_by_name
            || self.head_refresh.as_ref().is_some_and(|attempt| {
                attempt.head == head && (attempt.running || attempt.basis == previous)
            })
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let identity = self.current_identity(card, selected.path.clone());
        // Running, or failed for this `HEAD` and this comparison: either
        // way not asked again until one of them changes.
        self.head_refresh = Some(HeadRefresh {
            head,
            basis: previous.clone(),
            running: true,
        });
        let worktree = identity.worktree.clone();
        let host = self.host.clone();
        let resolve: Box<dyn FnOnce() -> Result<ResolvedBasis, String> + Send> = match &previous {
            // The base the reader chose, or the default one, stays the base.
            DiffBasis::MergeBaseToHead { base_ref, .. } => {
                let base_ref = base_ref.clone();
                Box::new(move || host.resolved_branch_basis(&worktree, base_ref))
            }
            DiffBasis::CommitToParent { .. } => {
                Box::new(move || host.resolve_basis(&worktree, CommittedChoice::LastCommit))
            }
            _ => return Task::none(),
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(resolve)
                .await
                .unwrap_or_else(|error| Err(format!("basis worker failed: {error}")));
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            }
        })
    }

    /// Whether the selected comparison is wanted now. Diff renders whichever
    /// comparison is selected. Edit marks an editable buffer's uncommitted
    /// lines against the working-tree comparison, however the pane appeared:
    /// from source control, the file tree, a link or a restored workspace.
    /// Markdown's Preview counts as Edit, so the comparison keeps loading and
    /// is there when the reader switches back.
    pub(super) fn wants_current_diff(&self) -> bool {
        match self.source_surface {
            SourceSurface::Diff => self.basis_resolution.is_none(),
            SourceSurface::Editor => self.editable_working_tree(),
        }
    }

    /// Only a comparison read on screen earns a worker. Completed comparisons
    /// remain cached, but navigating away cancels unfinished work rather than
    /// merely discarding its expensive result later.
    pub(super) fn ensure_current_diff(&mut self, card: CardId) -> Task<RepositoryAction> {
        let wanted = self.wants_current_diff();
        self.diffs.retain(|(basis, state)| {
            !matches!(state, DiffState::Loading { .. }) || (wanted && *basis == self.diff_basis)
        });
        if !wanted || self.diff_state(&self.diff_basis).is_some() {
            return Task::none();
        }
        // A comparison retained for a presentation change is rebuilt from
        // the live buffer. Git compares the file on disk instead, so its rows
        // could replace the retained ones before the buffer's arrive. A buffer
        // the live comparison could not cover still asks Git.
        if self
            .retained_diff()
            .is_some_and(|retained| retained.restyle)
            && self.wanted_working_diff().is_some()
            && self.working_diff.error.is_none()
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        if !self.file_has_basis(&subject, &self.diff_basis) {
            return Task::none();
        }
        let old_path = self.comparison_old_path();
        // The result is matched to the row. Git reads the file the buffer is.
        let identity = self.current_identity(card, selected.path.clone());
        self.request_diff(identity, self.diff_basis.clone(), old_path)
    }

    pub(super) fn request_diff(
        &mut self,
        identity: AsyncIdentity,
        basis: DiffBasis,
        old_path: Option<PathBuf>,
    ) -> Task<RepositoryAction> {
        if self.mutation_refresh_pending && !basis.is_immutable() {
            return Task::none();
        }
        self.next_diff_request = self.next_diff_request.wrapping_add(1).max(1);
        let request = self.next_diff_request;
        let cancellation = CancellationToken::new();
        let pathspec = self
            .diff_pathspec()
            .unwrap_or_else(|| identity.path.clone());
        self.set_diff_state(
            basis.clone(),
            DiffState::Loading {
                request,
                cancellation: cancellation.clone(),
            },
        );
        // Rows that are on screen in colour stay until these have theirs.
        let plain_first = !matches!(
            self.displayed_diff_state(),
            Some(DiffState::Ready(RenderedDiff::Text { .. }, _))
        );
        diff_task(
            self.host.clone(),
            self.git.clone(),
            identity,
            basis,
            request,
            old_path,
            pathspec,
            self.syntax_theme,
            self.editor_font,
            self.diff_ignore_whitespace,
            plain_first,
            cancellation,
        )
    }

    /// The rename or copy source the old side of the visible comparison reads.
    pub fn comparison_old_path(&self) -> Option<PathBuf> {
        if let Some((basis, old_path)) = &self.committed_selection
            && *basis == self.diff_basis
        {
            return old_path.clone();
        }
        if let Some(followed) = self.followed()
            && followed.basis.is_immutable()
        {
            return followed.old_path.clone();
        }
        self.subject_file()?.previous_path(&self.diff_basis)
    }

    pub(super) fn open_committed_file(
        &mut self,
        card: CardId,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
    ) -> Task<RepositoryAction> {
        if self.blocks_navigation() || self.directory_only || !basis.is_immutable() {
            return Task::none();
        }
        self.leave_place();
        let path = path.as_path().to_path_buf();
        let old_path = old_path.map(|path| path.as_path().to_path_buf());
        // A push can come before the file it was asked for has any rows.
        let unsettled =
            (self.pending_start).filter(|_| self.selected_path() == Some(path.as_path()));
        // The file on screen compared with something else, as after a push:
        // the reader stays on the line they are on.
        let follows = self.selected_path() == Some(path.as_path())
            && self.source_surface == SourceSurface::Diff
            && self.basis_resolution.is_none()
            && self.diff_basis.is_immutable()
            && self.diff_basis != basis
            && follows_same_subject(&self.diff_basis, &basis);
        let retained = self
            .retained_viewports
            .iter()
            .position(|(candidate, _)| *candidate == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, mut anchors)| {
                anchors.retain_diff_for_basis(&basis);
                anchors
            });
        self.retain_viewports();
        let follows = follows && self.hand_over_rows(&basis);
        self.retain_current_file_history();
        if self.selected_path() != Some(path.as_path()) {
            self.leave_diff_text();
        }
        // What the reader looks for in one file of a review they look for in
        // the next.
        let find = self.find_carried_to_next_diff();
        self.push_lsp_close();
        if let Some(find) = find {
            self.carry_diff_find(find);
        }
        if !follows {
            self.viewports = retained.unwrap_or_default();
        }
        self.preview_scroll_seen.set(None);
        self.preview_user_scrolled.set(false);
        self.pending_preview_scroll = None;
        self.pending_conflict_open = None;
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        self.document = DocumentState::None;
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.diffs.clear();
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Diff;
        self.diff_basis = basis.clone();
        self.committed_selection = Some((basis.clone(), old_path.clone()));
        // Opened by name, it stays where it is as `HEAD` goes on, even if Last
        // commit meant this one.
        self.last_commit = None;
        self.pending_basis_choice = None;
        self.followed = None;
        self.departed = None;
        if !follows {
            self.apply_diff_viewport(
                self.viewports.diff[self.diff_mode_index()]
                    .unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
            );
        }
        self.start_opened_comparison();
        self.pending_start = self.pending_start.or(unsettled);
        let identity = self.next_identity(card, path);
        self.request_diff(identity, basis, old_path)
    }

    /// Keeps the rows on screen while `basis`, another comparison of the same
    /// file, is read. It then opens on the line the reader is on by then. False
    /// when no rows are on screen.
    pub(super) fn hand_over_rows(&mut self, basis: &DiffBasis) -> bool {
        let Some(path) = self.selected_path().map(Path::to_path_buf) else {
            return false;
        };
        let has_rows =
            |state: &DiffState| matches!(state, DiffState::Ready(RenderedDiff::Text { .. }, _));
        let shown = self
            .diffs
            .iter()
            .position(|(candidate, state)| *candidate == self.diff_basis && has_rows(state));
        let state = if let Some(index) = shown {
            self.diffs.remove(index).1
        } else if let Some(kept) = self.stale_diff.take_if(|kept| {
            kept.basis == self.diff_basis && kept.path == path && has_rows(&kept.state)
        }) {
            kept.state
        } else {
            return false;
        };
        self.stale_diff = Some(RetainedDiff {
            path,
            basis: basis.clone(),
            state,
            restyle: false,
        });
        // These name rows of the comparison that is going.
        self.pending_diff_anchor = None;
        self.viewports.clear_diff();
        true
    }

    pub(super) fn open_file(&mut self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        let file = match self.file(&path).cloned() {
            Some(file) => file,
            None if (self.standalone
                || self.directory_only
                || self.descriptor.selected_file.is_some())
                && crate::repository::RepoPath::parse(&path).is_ok() =>
            {
                RepositoryFile {
                    path: path.clone(),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: false,
                    status: None,
                    directory: false,
                    index_oid: None,
                    conflicted: false,
                }
            }
            None => return Task::none(),
        };
        self.open_file_entry(card, file)
    }

    pub(super) fn retain_current_file_history(&mut self) {
        // A clean buffer left while a Reload reads it is still the buffer
        // its first read attested.
        let (document, attested) = match &mut self.document {
            DocumentState::Editable(document) => (document, self.original_read_attested),
            DocumentState::Loading {
                predecessor: Some(document),
            } => (document, self.kept_read_attested),
            _ => return,
        };
        if !attested
            || document.dirty
            || document.conflict
            || document.active_save.is_some()
            || !document.device_unconfirmed.is_empty()
            || document.error.is_some()
            || document.durability_warning().is_some()
            || document
                .local_history_revision
                .or(document.device_revision)
                .is_none()
            || (!document.history.can_undo() && !document.history.can_redo())
        {
            return;
        }
        self.file_histories.insert(
            document.path.clone(),
            document.disk_revision(),
            FileHistory {
                history: std::mem::take(&mut document.history),
                file_basis: document.file_basis.clone(),
                line_layout: document.history_line_layout(),
            },
        );
    }

    /// Opens `file` on its `basis` comparison, beside its buffer. `followed`
    /// says how the pane came to show that, if it went there by itself.
    pub(super) fn open_comparison(
        &mut self,
        card: CardId,
        file: RepositoryFile,
        basis: DiffBasis,
        followed: Option<Followed>,
    ) -> Task<RepositoryAction> {
        let task = self.open_file_entry_with_basis(card, file, Some(basis.clone()));
        self.set_source_surface(SourceSurface::Diff);
        self.diff_basis = basis;
        self.followed = followed;
        self.start_opened_comparison();
        Task::batch([
            task,
            self.ensure_current_diff(card),
            self.trigger_diff_surface_working_diff(card),
        ])
    }

    pub(super) fn open_file_entry(
        &mut self,
        card: CardId,
        file: RepositoryFile,
    ) -> Task<RepositoryAction> {
        self.open_file_entry_with_basis(card, file, None)
    }

    fn open_file_entry_with_basis(
        &mut self,
        card: CardId,
        file: RepositoryFile,
        basis: Option<DiffBasis>,
    ) -> Task<RepositoryAction> {
        if let Err(error) = self.protect_editor_worktree(&self.descriptor.worktree.clone()) {
            self.fail_file_open(card, file.path, &error);
            return Task::none();
        }
        let diff_basis = basis.unwrap_or(if file.unstaged {
            DiffBasis::IndexToWorktree
        } else {
            DiffBasis::HeadToIndex
        });
        let path = file.path.clone();
        let reopening = self.selected.as_ref().is_some_and(|file| file.path == path);
        if !reopening || self.committed_selection.is_some() {
            self.leave_place();
        }
        if !reopening {
            // Coming back to the file is a fresh choice of what to compare.
            self.kept_comparison = None;
            self.emptied = None;
        }
        // The file actions are the file's: another file's may have no More to
        // hold them, which would keep it open unseen until one does.
        if !reopening {
            self.toolbar_overflow_open = false;
            self.leave_diff_text();
        }
        // Reading the open file again keeps the reader's place in it, the
        // way a change on disk does.
        let place = reopening
            .then(|| self.navigation())
            .flatten()
            .and_then(|navigation| navigation.editor)
            .map(|editor| (path.clone(), editor));
        self.pending_fragment = None;
        self.trail.opening_preview = None;
        self.pending_editor_navigation = place;
        self.pending_line = None;
        self.pending_conflict_open = None;
        self.pending_match = None;
        self.pending_editor_focus = None;
        self.pending_start = None;
        self.pending_reviewed_line = None;
        if self.descriptor.selected_file.is_some() {
            // A line asked of the file before belongs to that file.
            if self.descriptor.selected_file.as_ref() != Some(&file.path) {
                self.descriptor.reveal = None;
            }
            self.descriptor.selected_file = Some(file.path.clone());
        }
        // Take the destination before retaining the departing file, which may
        // evict the oldest anchor when the cache is full.
        let retained = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, anchors)| anchors);
        self.retain_viewports();
        if !reopening {
            self.viewports = retained.unwrap_or_default();
            self.file_histories.touch(&path);
            self.retain_current_file_history();
        }
        self.viewports.retain_diff_for_basis(&diff_basis);
        self.preview_scroll_seen.set(None);
        self.preview_user_scrolled.set(false);
        self.pending_preview_scroll = None;
        // Every Reload of an open buffer keeps it on screen while the file
        // is read, and takes the read as an edit of it, so the caret,
        // selection, view and history stay with their text. Only one that
        // holds edits also survives a read that cannot replace it.
        let retain_buffer = reopening
            && matches!(
                &self.document,
                DocumentState::Editable(_)
                    | DocumentState::Loading {
                        predecessor: Some(_)
                    }
            );
        if retain_buffer {
            // The kept buffer already shows the reader's place.
            self.pending_editor_navigation = None;
        }
        self.kept_read_attested = match &self.document {
            DocumentState::Editable(_) => retain_buffer && self.original_read_attested,
            // Read again while being read: the first read's attestation.
            _ => retain_buffer && self.kept_read_attested,
        };
        // A retained Reload proposes replacement; its Find state still belongs
        // to the predecessor if the disk read fails. Close only the protocol.
        if retain_buffer {
            self.push_lsp_close_notification();
        } else {
            self.push_lsp_close();
        }
        self.committed_selection = None;
        self.last_commit = None;
        self.pending_basis_choice = None;
        self.followed = None;
        self.departed = None;
        self.selected = Some(file.clone());
        self.original_read_attested = false;
        self.reload_input = retain_buffer.then_some(self.last_editor_input);
        let predecessor = match std::mem::replace(&mut self.document, DocumentState::None) {
            DocumentState::Loading {
                predecessor: Some(document),
            } if retain_buffer => Some(document),
            DocumentState::Editable(mut document) if retain_buffer => {
                // Its old-generation callback can never be admitted after
                // Reload. Retain finished previews, not a permanently busy slot.
                if let Some(cancel) = document.diagram_cancel.take() {
                    cancel.0.cancel();
                }
                document.diagram_pending = None;
                Some(document)
            }
            _ => None,
        };
        let retained_source = predecessor.as_ref().map(|document| document.source.clone());
        let kept = predecessor.is_some();
        // A kept buffer keeps the comparison it shows until Git answers again.
        if kept {
            self.retain_displayed_diff();
        }
        self.reading_shown = false;
        self.document = DocumentState::Loading { predecessor };
        self.disk_comparison = None;
        self.diffs.clear();
        self.expect_git_comparison();
        self.basis_resolution = None;
        self.diff_basis = diff_basis;
        self.apply_diff_viewport(
            self.viewports.diff[self.diff_mode_index()].unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
        );
        self.source_surface = SourceSurface::Editor;
        // A Reload keeps the reader in the mode they read the file in.
        if !retain_buffer {
            self.markdown_mode = MarkdownMode::Edit;
        }
        self.document_tone = pdf_tone(&cosmic::theme::active());
        let identity = self.next_identity(card, path);
        let watch = self.host.watch();
        self.document_watch = watch.clone();
        self.end_document_rest();
        self.document_read_starts();
        self.document_reload_pending = false;
        self.document_discards = 0;
        let reading_due = if kept {
            let identity = identity.clone();
            cosmic::task::future(async move {
                tokio::time::sleep(READING_LABEL_DELAY).await;
                RepositoryAction::ReadingDue { identity }
            })
        } else {
            Task::none()
        };
        let read = file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            false,
        );
        Task::batch([read, reading_due])
    }

    /// A refused explicit read is a failure of that file, even when acquiring
    /// its directory lease failed before the read could start. Replace the
    /// departing pixels and fence their callbacks without releasing its lease.
    pub(super) fn fail_file_open(&mut self, card: CardId, path: PathBuf, error: &std::io::Error) {
        let absolute = self.descriptor.worktree.join(&path);
        let message = local_file_error_detail(&absolute, error);
        self.files = FileListState::Failed(message.clone());
        // A refresh must never abandon a dirty buffer, recovery, or an
        // outstanding save merely because its directory became unavailable.
        if self.blocks_navigation() {
            return;
        }
        // A refused destination owns no document watch. A queued event from
        // the departed buffer must not reopen it without the protection that
        // just failed (nor reuse its cleared original-root attestation).
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.push_lsp_close();
        self.pending_fragment = None;
        self.pending_editor_navigation = None;
        self.pending_line = None;
        self.pending_conflict_open = None;
        self.pending_match = None;
        self.pending_editor_focus = None;
        self.restored_navigation = None;
        self.committed_selection = None;
        self.last_commit = None;
        self.pending_basis_choice = None;
        self.original_editor_root = None;
        self.original_read_attested = false;
        self.file_histories.clear();
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        if self.descriptor.selected_file.is_some() {
            if self.descriptor.selected_file.as_ref() != Some(&path) {
                self.descriptor.reveal = None;
            }
            self.descriptor.selected_file = Some(path.clone());
        }
        self.document = DocumentState::Failed {
            path: absolute,
            message,
        };
        self.diffs.clear();
        self.stale_diff = None;
        self.leave_diff_text();
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Editor;
        self.markdown_mode = MarkdownMode::Edit;
        self.preview_scroll_seen.set(None);
        self.preview_user_scrolled.set(false);
        self.pending_preview_scroll = None;
        self.diff_scroll_seen.set(None);
        self.next_identity(card, path);
        self.file_list_generation = self.file_list_generation.wrapping_add(1).max(1);
        self.file_list_loading = false;
        self.file_list_started = None;
        self.file_list_refresh_queued = false;
        self.background_file_refresh = false;
        self.file_list_digest = None;
        self.file_list_read = None;
    }

    pub(super) fn diff_mode_index(&self) -> usize {
        match self.diff_mode {
            DiffMode::Inline => 0,
            DiffMode::Split => 1,
        }
    }

    pub(super) fn live_diff_viewport(&self) -> ListViewport {
        let fallback_height = {
            let observed = self.diff_viewport_height.get();
            if observed.is_finite() && observed > 0.0 {
                observed
            } else {
                self.diff_viewport.height
            }
        };
        self.diff_scroll_seen.get().map_or(
            ListViewport {
                offset: self.diff_viewport.offset,
                height: fallback_height,
            },
            |seen| ListViewport {
                offset: seen.offset,
                height: if seen.height.is_finite() && seen.height > 0.0 {
                    seen.height
                } else {
                    fallback_height
                },
            },
        )
    }

    pub(super) fn live_diff_horizontal(&self) -> f32 {
        self.diff_scroll_seen
            .get()
            .map_or(self.diff_horizontal, |seen| seen.horizontal)
    }

    pub(super) fn current_diff_viewport(&self) -> DiffViewportAnchor {
        if let Some(anchor) = self.pending_diff_anchor {
            return anchor;
        }
        let mode = self.diff_mode;
        let offset = self.live_diff_viewport().offset;
        DiffViewportAnchor {
            offset,
            row: self.diff_layout().map(|layout| {
                layout
                    .folded(mode)
                    .to_model(layout.rows(mode).anchor(offset))
            }),
            horizontal: self.live_diff_horizontal(),
            change: self.diff_change,
            first_change: false,
        }
    }

    pub(super) fn capture_diff_viewport(&mut self) {
        let index = self.diff_mode_index();
        let anchor = self.current_diff_viewport();
        // Rows still on screen from before whitespace was ignored, or shown
        // again, are not those of the comparison this place is for.
        let lasts = anchor.first_change
            || self.diff_model().is_none_or(|model| {
                model.ignored_whitespace.is_some() == self.diff_ignore_whitespace
            });
        self.viewports.retain_diff_for_basis(&self.diff_basis);
        if lasts {
            self.viewports.diff_basis = Some(self.diff_basis.clone());
            self.viewports.diff[index] = Some(anchor);
        } else {
            self.viewports.diff[index] = None;
            if self.viewports.diff.iter().all(Option::is_none) {
                self.viewports.diff_basis = None;
            }
        }
    }

    pub(super) fn apply_diff_viewport(&mut self, anchor: DiffViewportAnchor) {
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_scroll_seen.set(None);
        self.opened_diff_offset = None;
        if anchor.first_change {
            self.diff_horizontal = anchor.horizontal;
            self.diff_change = 0;
            let offset = self.first_change_offset();
            // Until the comparison has rows, the first change has no place;
            // at the top, file-level threads measured later belong above it.
            self.pending_diff_anchor = offset.is_none_or(|offset| offset == 0.0).then_some(anchor);
            self.diff_viewport.offset = offset.unwrap_or(0.0);
            self.opened_diff_offset = offset;
            return;
        }
        let awaiting_geometry = anchor.row.is_some()
            && self.diff_rows().is_none_or(|rows| {
                matches!(anchor.row, Some(diff_layout::Anchor::Leading(_)))
                    && rows.leading_height() == 0.0
            });
        self.pending_diff_anchor = awaiting_geometry.then_some(anchor);
        let mode = self.diff_mode;
        self.diff_viewport.offset =
            anchor
                .row
                .zip(self.diff_layout())
                .map_or(anchor.offset, |(anchor, layout)| {
                    let offset = layout
                        .rows(mode)
                        .restore(layout.folded(mode).to_display(anchor));
                    self.reachable_diff_offset(layout.rows(mode), offset)
                });
        self.diff_horizontal = anchor.horizontal;
        self.diff_change = anchor.change;
    }

    /// Goes to `anchor` after the rows changed or moved. A comparison that
    /// `rests` where it opened still does.
    pub(super) fn move_diff_viewport(&mut self, anchor: DiffViewportAnchor, rests: bool) {
        self.apply_diff_viewport(anchor);
        // One that starts at its first change has just noted where that is.
        if !anchor.first_change {
            self.opened_diff_offset = rests.then_some(self.diff_viewport.offset);
        }
    }

    /// Whether the comparison is still where a first visit put it.
    pub(super) fn rests_on_first_change(&self) -> bool {
        self.diff_change == 0 && self.rests_where_opened()
    }

    /// Whether the comparison is still where opening it put it, which is at
    /// its current change.
    pub(super) fn rests_where_opened(&self) -> bool {
        self.opened_diff_offset
            .is_some_and(|opened| (opened - self.live_diff_viewport().offset).abs() < 1.0)
    }

    /// Where a first visit to the current comparison starts: its first
    /// change, below its [`diff_layout::FOLD_CONTEXT`] rows of context and
    /// the row before them, which is the fold when one precedes the context,
    /// so the reader sees what was folded away. A change that close to the
    /// top starts at the top, which keeps any file-level review threads above
    /// the first row in view. Context that wraps gives way where it would push
    /// the change down the screen. `None` while the comparison is still loading.
    pub(super) fn first_change_offset(&self) -> Option<f32> {
        let (model, layout) = match self.diff_state(&self.diff_basis)? {
            DiffState::Ready(RenderedDiff::Text { model, .. }, layout) => (model, layout),
            DiffState::Ready(..) => return Some(0.0),
            DiffState::Loading { .. } => return None,
        };
        let Some(&first) = model.change_starts(self.diff_mode).first() else {
            return Some(0.0);
        };
        let change = layout.folded(self.diff_mode).display(first);
        let row = change.saturating_sub(diff_layout::FOLD_CONTEXT + 1);
        let rows = layout.rows(self.diff_mode);
        let offset = if row == 0 { 0.0 } else { rows.offset(row) };
        let wraps = (row..change).any(|row| rows.lines(row) > 1);
        let half = self.live_diff_viewport().height / 2.0;
        let offset = if wraps && half > 0.0 {
            offset.max(rows.offset(change) - half)
        } else {
            offset
        };
        Some(if offset == 0.0 {
            0.0
        } else {
            self.reachable_diff_offset(rows, offset)
        })
    }

    pub(super) fn reset_diff_viewports(&mut self) {
        self.pending_diff_source = None;
        self.pending_reviewed_line = None;
        self.viewports.clear_diff();
        self.apply_diff_viewport(DiffViewportAnchor::FIRST_CHANGE);
    }

    /// Moves `anchor`, kept from when the reader left the file, to the row
    /// that shows the same line now, if the comparison is no longer the one
    /// its rows were counted in.
    fn find_left_line(&mut self, anchor: &mut DiffViewportAnchor) {
        let mode = self.diff_mode;
        let (Some(left), Some(diff_layout::Anchor::Row { fraction, .. }), Some(model)) =
            (self.viewports.left_line, anchor.row, self.diff_model())
        else {
            return;
        };
        if left.rows == model.rows_digest {
            return;
        }
        let Some(line) = left.find(&model.after) else {
            self.viewports.clear_diff();
            *anchor = DiffViewportAnchor::FIRST_CHANGE;
            return;
        };
        let found = if left.deleted {
            model.row_at_new_line(mode, line)
        } else {
            model.exact_row_at_new_line(mode, line)
        };
        let Some(row) = found else {
            return;
        };
        // Deleted rows shown above the line start at their top.
        let shown = diff_row_lines(model, mode, row).1 == Some(line);
        anchor.row = Some(diff_layout::Anchor::Row {
            row,
            fraction: if shown { fraction } else { 0.0 },
        });
        anchor.change = model
            .change_starts(mode)
            .partition_point(|start| *start <= row)
            .saturating_sub(1);
        let found = LeftLine::at(model, mode, row, left.folded);
        // The other layout's place was counted in the old rows too.
        self.viewports.diff = [None; 2];
        self.viewports.left_line = found;
        if !left.folded {
            self.reveal_diff_row(row);
        }
    }

    fn capture_left_line(&mut self) {
        // Until there are rows, what was kept before still says it.
        let (Some(model), Some(layout)) = (self.diff_model(), self.diff_layout()) else {
            return;
        };
        let mode = self.diff_mode;
        let left = match self.current_diff_viewport().row {
            Some(diff_layout::Anchor::Row { row, .. }) => {
                let shown = layout.folded(mode);
                let folded = matches!(shown.row(shown.display(row)), DisplayRow::Fold { .. });
                LeftLine::at(model, mode, row, folded)
            }
            _ => None,
        };
        self.viewports.left_line = left;
    }

    /// The editable buffer's scroll position, retained while a surface that
    /// does not mount it is on screen.
    pub(super) fn capture_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        if let DocumentState::Editable(document) = &self.document {
            let position = document.content.scroll_position();
            self.viewports.editor_moved |= position != self.viewports.editor;
            self.viewports.editor = position;
        }
    }

    pub(super) fn restore_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        let position = self.viewports.editor;
        if let DocumentState::Editable(document) = &mut self.document {
            document.content.restore_scroll_position(position);
        }
    }

    /// The editor line `source` (one-based) starts on. The native buffer
    /// also breaks lines at a bare CR, which the comparison's rows do not.
    pub(super) fn editor_line_for_source(&self, source: u32) -> usize {
        let line = source.saturating_sub(1) as usize;
        let DocumentState::Editable(document) = &self.document else {
            return line;
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return line;
        }
        document.content.source_line_ranges().get(line).map_or_else(
            || document.content.line_count().saturating_sub(1),
            |range| range.start,
        )
    }

    /// The one-based source line holding editor line `line`.
    pub(super) fn source_for_editor_line(&self, line: usize) -> u32 {
        let source = |line: usize| u32::try_from(line.saturating_add(1)).unwrap_or(u32::MAX);
        let DocumentState::Editable(document) = &self.document else {
            return source(line);
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return source(line);
        }
        let ranges = document.content.source_line_ranges();
        source(
            ranges
                .partition_point(|range| range.end <= line)
                .min(ranges.len().saturating_sub(1)),
        )
    }

    pub(super) fn editor_line_height(&self) -> f32 {
        self.editor_font_size * self.line_height
    }

    pub(super) fn align_editor_to_diff(&mut self) {
        if self.source_surface != SourceSurface::Diff {
            return;
        }
        // Rows have not yet placed the line Diff was entered from: return
        // to exactly that line. The editor has no lines of the old side.
        self.pending_reviewed_line = None;
        let pending = self.pending_diff_source.take();
        let source = pending
            .filter(|source| source.side == ReviewDiffSide::Right)
            .or_else(|| {
                let Some(diff_layout::Anchor::Row { row, fraction }) =
                    self.current_diff_viewport().row
                else {
                    return None;
                };
                let line = self.diff_model()?.new_line_at_row(self.diff_mode, row)?;
                Some(SourceLineAnchor {
                    side: ReviewDiffSide::Right,
                    line,
                    fraction,
                    horizontal: self.live_diff_horizontal(),
                    exact: false,
                })
            });
        if let Some(source) = source {
            self.viewports.editor = text_editor::ScrollPosition {
                line: self.editor_line_for_source(source.line),
                vertical: source.fraction as f32 * self.editor_line_height(),
                horizontal: source.horizontal,
            };
            self.viewports.editor_moved = false;
        }
    }

    /// Entering Diff from the editor shows the line the reader was on.
    ///
    /// An editor nobody has moved since it was placed says nothing about
    /// where to read: a freshly opened file keeps the first change, and a
    /// return from Diff keeps the comparison where it was left.
    pub(super) fn align_diff_to_editor(&mut self) {
        if !self.editable_surface_visible() || !self.viewports.editor_moved {
            return;
        }
        let position = self.viewports.editor;
        self.pending_reviewed_line = None;
        self.pending_diff_source = Some(SourceLineAnchor {
            side: ReviewDiffSide::Right,
            line: self.source_for_editor_line(position.line),
            fraction: f64::from((position.vertical / self.editor_line_height()).clamp(0.0, 1.0)),
            horizontal: position.horizontal,
            exact: false,
        });
        self.settle_pending_diff_source();
    }

    /// Places the pending source line, and lets it go once the rows it was
    /// placed in describe the current buffer. A working comparison behind
    /// the buffer keeps it until the rebuild for the current revision.
    pub(super) fn settle_pending_diff_source(&mut self) {
        let current = self.diff_basis != DiffBasis::IndexToWorktree
            || !matches!(self.document, DocumentState::Editable(_))
            || self.working_model_current();
        if self.place_pending_diff_source() && current {
            self.pending_diff_source = None;
        }
    }

    /// Scrolls the comparison to the pending source line, unfolding it if
    /// it is hidden. False while there are no rows to place it in.
    pub(super) fn place_pending_diff_source(&mut self) -> bool {
        let Some(source) = self.pending_diff_source else {
            return false;
        };
        let Some(row) = self.diff_model().and_then(|model| match source.side {
            ReviewDiffSide::Left => model.row_at_old_line(self.diff_mode, source.line),
            ReviewDiffSide::Right if source.exact => {
                model.exact_row_at_new_line(self.diff_mode, source.line)
            }
            ReviewDiffSide::Right => model.row_at_new_line(self.diff_mode, source.line),
        }) else {
            return false;
        };
        self.reveal_diff_row(row);
        // A deleted row shown above the line starts at its top; only the
        // line itself carries the editor's offset within it.
        let own_line = self.diff_model().is_some_and(|model| {
            let (old, new) = diff_row_lines(model, self.diff_mode, row);
            let line = match source.side {
                ReviewDiffSide::Left => old,
                ReviewDiffSide::Right => new,
            };
            line == Some(source.line)
        });
        let fraction = if own_line {
            source.fraction
        } else {
            Default::default()
        };
        // The other layout's saved place predates this line; switching
        // layouts now keeps the line on screen.
        self.viewports.clear_diff();
        self.apply_diff_viewport(DiffViewportAnchor {
            row: Some(diff_layout::Anchor::Row { row, fraction }),
            horizontal: source.horizontal,
            first_change: false,
            ..self.current_diff_viewport()
        });
        true
    }

    pub(super) fn capture_preview_viewport(&mut self) {
        if self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && let Some(offset) = self.preview_scroll_seen.get()
        {
            self.viewports.preview = offset;
        }
    }

    /// Maps the top visible editor source line to the corresponding rendered
    /// Markdown preview block and fraction within it, returning a scroll task
    /// and whether the target is at the top of the preview (`index == 0` and
    /// `fraction == 0.0`) when a matching block exists (#7819).
    pub(super) fn align_preview_to_editor(
        &self,
        card: CardId,
    ) -> Option<(Task<RepositoryAction>, bool)> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        if !document.markdown || document.markdown_item_lines.is_empty() {
            return None;
        }
        let source_line = self.source_for_editor_line(self.viewports.editor.line);
        let (index, fraction) =
            preview_block_for_source_line(&document.markdown_item_lines, source_line)?;
        let at_top = index == 0 && fraction == 0.0;
        Some((
            crate::markdown_links::scroll_to_item_fraction(
                self.preview_scroll_id.clone(),
                crate::markdown_links::heading_id(card, index),
                fraction,
            ),
            at_top,
        ))
    }

    /// Aligns the editor viewport (and moves an off-screen caret on screen) to
    /// the top visible rendered Markdown preview block when returning from a
    /// laid-out, scrolled Preview (#7819). Returns `true` when aligned.
    pub(super) fn align_editor_to_preview(&mut self) -> bool {
        let Some(scroll_y) = self.preview_scroll_seen.get() else {
            return false;
        };
        let source_line = {
            let DocumentState::Editable(document) = &self.document else {
                return false;
            };
            if !document.markdown || document.markdown_item_lines.is_empty() {
                return false;
            }
            let bounds = self.preview_block_bounds.borrow();
            let Some((index, fraction)) = preview_block_at_offset(&bounds, scroll_y) else {
                return false;
            };
            source_line_for_preview_block(&document.markdown_item_lines, index, fraction)
        };
        let Some(source_line) = source_line else {
            return false;
        };
        let editor_line = self.editor_line_for_source(source_line);
        self.viewports.editor = text_editor::ScrollPosition {
            line: editor_line,
            vertical: 0.0,
            horizontal: 0.0,
        };
        self.viewports.editor_moved = false;
        self.move_cursor_to(LspPosition::new(source_line.saturating_sub(1), 0));
        true
    }

    /// Ensures the editor caret is not stranded above the visible viewport
    /// after switching into Edit mode (#7819).
    pub(super) fn ensure_caret_on_screen(&mut self) {
        let top_line = self.viewports.editor.line;
        let caret_above = match &self.document {
            DocumentState::Editable(document) => document.content.cursor().position.line < top_line,
            _ => false,
        };
        if caret_above {
            let source_line = self.source_for_editor_line(top_line);
            self.move_cursor_to(LspPosition::new(source_line.saturating_sub(1), 0));
        }
    }

    pub(super) fn set_surface_mode(&mut self, surface: SourceSurface, mode: MarkdownMode) {
        let was_preview = self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview;
        let will_be_preview = surface == SourceSurface::Editor && mode == MarkdownMode::Preview;
        if was_preview {
            self.capture_preview_viewport();
        }
        if was_preview != will_be_preview {
            self.preview_scroll_seen.set(None);
            self.preview_user_scrolled.set(false);
            self.pending_preview_scroll = None;
            if !will_be_preview {
                self.preview_block_bounds.borrow_mut().clear();
            }
        }
        let was_diff = self.source_surface == SourceSurface::Diff;
        let will_be_diff = surface == SourceSurface::Diff;
        if was_diff {
            self.diff_viewport = self.live_diff_viewport();
            self.diff_horizontal = self.live_diff_horizontal();
        }
        if was_diff != will_be_diff {
            self.diff_viewport.height = self.live_diff_viewport().height;
            self.diff_scroll_seen.set(None);
        }
        self.source_surface = surface;
        self.markdown_mode = mode;
    }

    pub(super) fn set_source_surface(&mut self, surface: SourceSurface) {
        self.set_surface_mode(surface, self.markdown_mode);
    }

    pub(super) fn retain_viewports(&mut self) {
        if self.selected.is_none() {
            return;
        }
        self.capture_native_viewport();
        self.capture_preview_viewport();
        self.capture_diff_viewport();
        self.capture_left_line();
        let mut left = self.viewports.clone();
        // Never read past its first change, it opens there again.
        if self.rests_on_first_change() {
            left.clear_diff();
        }
        let path = self.selected.as_ref().expect("selected file").path.clone();
        if let Some(index) = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
        {
            self.retained_viewports.remove(index);
        }
        if self.retained_viewports.len() == MAX_RETAINED_FILE_VIEWPORTS {
            self.retained_viewports.pop_front();
        }
        self.retained_viewports.push_back((path, left));
    }

    /// Run after the new surface has been mounted. Restoring virtual diff
    /// rows also requires the runtime offset, set before building that surface.
    pub(super) fn restore_visible_scroll(&self) -> Task<RepositoryAction> {
        let (id, x, y) = match self.source_surface {
            SourceSurface::Diff if self.diff_model().is_some() => (
                &self.diff_scroll_id,
                self.live_diff_horizontal(),
                self.live_diff_viewport().offset,
            ),
            SourceSurface::Editor
                if self.markdown_mode == MarkdownMode::Preview
                    && matches!(&self.document, DocumentState::Editable(_)) =>
            {
                (
                    &self.preview_scroll_id,
                    0.0,
                    self.preview_scroll_seen
                        .get()
                        .unwrap_or(self.viewports.preview),
                )
            }
            _ => return Task::none(),
        };
        iced::widget::scrollable::scroll_to(
            id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: Some(x),
                y: Some(y),
            },
        )
    }

    pub(super) fn file(&self, path: &Path) -> Option<&RepositoryFile> {
        match &self.files {
            FileListState::Ready(files) => files.iter().find(|file| file.path == path),
            _ => None,
        }
    }

    pub(super) fn rejects_reload_replacement(
        &self,
        result: &Result<LoadedFile, FileIoError>,
    ) -> bool {
        self.reload_holds_edits()
            && !matches!(
                result,
                Ok(LoadedFile {
                    content: FileContent::Editable { .. },
                    ..
                })
            )
    }

    pub(super) fn next_identity(&mut self, card: CardId, path: PathBuf) -> AsyncIdentity {
        self.generation = self.generation.wrapping_add(1).max(1);
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    pub(super) fn current_identity(&self, card: CardId, path: PathBuf) -> AsyncIdentity {
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    pub(super) fn accepts(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree && identity.generation == self.generation
    }

    pub fn accepts_file_list(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree
            && identity.generation == self.file_list_generation
    }

    pub fn file_list_loading(&self) -> bool {
        self.file_list_loading
    }

    pub fn accepts_selected(&self, identity: &AsyncIdentity) -> bool {
        self.accepts(identity)
            && self
                .selected
                .as_ref()
                .is_some_and(|file| file.path == identity.path)
    }

    pub(super) fn diff_model(&self) -> Option<&DiffModel> {
        self.shared_diff_model().map(Arc::as_ref)
    }

    /// The comparison on screen, for a worker to read as well.
    pub(super) fn shared_diff_model(&self) -> Option<&Arc<DiffModel>> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
            _ => None,
        }
    }

    pub(super) fn diff_layout(&self) -> Option<&DiffLayout> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(_, layout)) => Some(layout),
            _ => None,
        }
    }

    /// The retained comparison, while it belongs to the selected file and
    /// basis.
    pub(super) fn retained_diff(&self) -> Option<&RetainedDiff> {
        self.stale_diff.as_ref().filter(|retained| {
            retained.basis == self.diff_basis
                && self
                    .selected
                    .as_ref()
                    .is_some_and(|file| file.path == retained.path)
        })
    }

    /// Whether the rows on screen are still those of the comparison before
    /// this one, whose line numbers may name other lines here.
    pub fn shows_earlier_rows(&self) -> bool {
        !matches!(
            self.diff_state(&self.diff_basis),
            Some(DiffState::Ready(..))
        ) && self.retained_diff().is_some_and(|kept| !kept.restyle)
    }

    pub(super) fn displayed_diff_state(&self) -> Option<&DiffState> {
        let current = self.diff_state(&self.diff_basis);
        if matches!(current, Some(DiffState::Ready(..))) {
            return current;
        }
        self.retained_diff()
            .map(|retained| &retained.state)
            .or(current)
    }

    pub(super) fn diff_rows(&self) -> Option<&RowOffsets> {
        self.diff_layout().map(|layout| layout.rows(self.diff_mode))
    }

    /// Installs measured review blocks for the active comparison. The caller
    /// fences document/request identity before applying asynchronous layout
    /// measurements. Heights exclude the code row itself; `leading` precedes
    /// the first row and holds discussions without a live line anchor.
    pub fn set_diff_annotation_heights(
        &mut self,
        mode: DiffMode,
        leading: f32,
        measurements: &[(usize, f32)],
    ) -> Task<RepositoryAction> {
        let anchor = self.current_diff_viewport();
        let rests = self.rests_where_opened();
        let Some((_, DiffState::Ready(_, layout))) = self
            .diffs
            .iter_mut()
            .find(|(basis, _)| *basis == self.diff_basis)
        else {
            return Task::none();
        };
        let changed = layout.rows_mut(mode).annotate(leading, measurements);
        if mode != self.diff_mode || (!changed && self.pending_diff_anchor.is_none()) {
            return Task::none();
        }
        self.annotation_measures += 1;
        self.move_diff_viewport(anchor, rests);
        self.pending_diff_anchor = None;
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    /// Tells whether the comparison has moved under its comments since.
    pub fn diff_moves(&self) -> DiffMoves {
        DiffMoves {
            measures: self.annotation_measures,
            by_hand: self.diff_scrolls.get(),
        }
    }

    /// How high the comparison was when it was last drawn.
    pub fn diff_height(&self) -> f32 {
        self.live_diff_viewport().height
    }

    /// Counts a scroll as the comparison's own widget does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scrolled_by_hand(&self) {
        self.diff_scrolls.set(self.diff_scrolls.get() + 1);
    }

    pub(super) fn change_count(&self) -> usize {
        self.diff_model()
            .map_or(0, |model| model.change_starts(self.diff_mode).len())
    }

    pub(super) fn change_target(&self, next: bool) -> Option<usize> {
        let (model, layout) = (self.diff_model()?, self.diff_layout()?);
        let rows = layout.rows(self.diff_mode);
        let starts = model.change_starts(self.diff_mode);
        let offset = self.live_diff_viewport().offset;
        // A short folded comparison may clamp multiple changes to the same
        // reachable scroll offset. Keep explicit stepping exact there, and
        // where the comparison opened, a few rows above its change.
        if self.rests_where_opened()
            || self
                .current_change_offset()
                .is_some_and(|current| (current - offset).abs() < 0.5)
        {
            return if next {
                (self.diff_change + 1 < starts.len()).then_some(self.diff_change + 1)
            } else {
                self.diff_change.checked_sub(1)
            };
        }
        let position = |row: &usize| rows.offset(layout.folded(self.diff_mode).display(*row));
        if next {
            let target = starts.partition_point(|row| position(row) <= offset + 0.5);
            (target < starts.len()).then_some(target)
        } else {
            starts
                .partition_point(|row| position(row) < offset - 0.5)
                .checked_sub(1)
        }
    }

    pub(super) fn navigate_change(&mut self, next: bool) -> bool {
        let Some(target) = self.change_target(next) else {
            return false;
        };
        self.diff_change = target;
        self.opened_diff_offset = None;
        if let Some(row) = self
            .diff_model()
            .and_then(|model| model.change_starts(self.diff_mode).get(target).copied())
        {
            self.bring_diff_caret(row);
        }
        true
    }

    /// The offset that puts the current change at the top of the viewport.
    /// Changes are never folded, so the change's own row is always drawn.
    pub(super) fn current_change_offset(&self) -> Option<f32> {
        let row = *self
            .diff_model()?
            .change_starts(self.diff_mode)
            .get(self.diff_change)?;
        let layout = self.diff_layout()?;
        let rows = layout.rows(self.diff_mode);
        Some(self.reachable_diff_offset(
            rows,
            rows.offset(layout.folded(self.diff_mode).display(row)),
        ))
    }

    /// `offset` limited to what the scrollable can actually reach. Folding
    /// makes comparisons short, so a change near the end is often less than
    /// a viewport from the bottom. The scrollable clamps a jump there on its
    /// own, but virtualization reads this runtime offset: left unclamped, it
    /// mounts rows below the ones on screen and the viewport draws blank.
    pub(super) fn reachable_diff_offset(&self, rows: &RowOffsets, offset: f32) -> f32 {
        let height = self.live_diff_viewport().height;
        if !(height.is_finite() && height > 0.0) {
            return offset;
        }
        // The column ends with the horizontal thumb's rail.
        let content = rows.total_height() + crate::design::SCROLLBAR_GUTTER;
        offset.min((content - height).max(0.0))
    }

    pub(super) fn realize_current_change(&mut self) {
        // An explicit step supersedes whatever position was still waiting for
        // geometry; measuring review threads later must not undo it.
        self.pending_diff_anchor = None;
        // Persist live viewport height and horizontal scroll before clearing
        // `diff_scroll_seen` so `scroll_to_change` (which keeps X unchanged)
        // and `reachable_diff_offset` retain accurate geometry.
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_horizontal = self.live_diff_horizontal();
        if let Some(offset) = self.current_change_offset() {
            self.diff_viewport.offset = offset;
            self.diff_scroll_seen.set(None);
        }
    }

    pub(super) fn scroll_to_change(&self) -> Task<RepositoryAction> {
        let Some(offset) = self.current_change_offset() else {
            return Task::none();
        };
        iced::widget::scrollable::scroll_to(
            self.diff_scroll_id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        )
    }

    /// Opens just enough of the fold hiding model `row` to show it.
    pub(super) fn reveal_diff_row(&mut self, row: usize) {
        let (basis, mode) = (self.diff_basis.clone(), self.diff_mode);
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return;
        };
        if layout.reveal_row(model, mode, row) {
            self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        }
    }

    /// Reveals rows of fold `fold` while keeping the rows on screen where
    /// they are: the viewport is anchored in model rows across the change.
    pub(super) fn expand_diff_fold(
        &mut self,
        fold: usize,
        expansion: FoldExpansion,
    ) -> Task<RepositoryAction> {
        // The reader is acting on what is on screen, not on a position that
        // was still waiting to be placed.
        self.pending_diff_anchor = None;
        self.pending_diff_source = None;
        self.pending_reviewed_line = None;
        let anchor = self.current_diff_viewport();
        let basis = self.diff_basis.clone();
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return Task::none();
        };
        if !layout.expand(model, fold, expansion) {
            return Task::none();
        }
        // Display rows moved: annotation measurements taken against the old
        // rows no longer name the rows they measured.
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }
}

/// Maps a 1-based source line to `(item_index, fraction_within_item)` in the
/// parsed top-level Markdown item ranges (#7819).
pub(super) fn preview_block_for_source_line(
    item_lines: &[std::ops::RangeInclusive<u32>],
    source_line: u32,
) -> Option<(usize, f32)> {
    if item_lines.is_empty() {
        return None;
    }
    for (index, range) in item_lines.iter().enumerate() {
        let start = *range.start();
        let end = *range.end();
        if source_line < start {
            // Blank line or gap right above this block: land at the block's top.
            return Some((index, 0.0));
        }
        if source_line <= end {
            let span = end.saturating_sub(start).saturating_add(1);
            let fraction = if span <= 1 {
                0.0
            } else {
                (source_line - start) as f32 / span as f32
            };
            return Some((index, fraction.clamp(0.0, 1.0)));
        }
    }
    // Past the last block (e.g. trailing blank lines): show the last block.
    Some((item_lines.len() - 1, 0.0))
}

/// Finds the top visible preview block and vertical fraction within it for a
/// scrollable content offset `scroll_y` (#7819).
pub(super) fn preview_block_at_offset(
    bounds: &[(f32, f32)],
    scroll_y: f32,
) -> Option<(usize, f32)> {
    if bounds.is_empty() {
        return None;
    }
    let index = bounds
        .iter()
        .position(|&(top, height)| top + height > scroll_y)
        .unwrap_or(bounds.len() - 1);
    let (top, height) = bounds[index];
    let fraction = if height > 0.0 {
        ((scroll_y - top) / height).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some((index, fraction))
}

/// Maps `(block_index, fraction_within_block)` back to a 1-based source line
/// (#7819).
pub(super) fn source_line_for_preview_block(
    item_lines: &[std::ops::RangeInclusive<u32>],
    block_index: usize,
    fraction: f32,
) -> Option<u32> {
    let range = item_lines.get(block_index)?;
    let start = *range.start();
    let span = range.end().saturating_sub(start);
    let offset = (span as f32 * fraction.clamp(0.0, 1.0)).round() as u32;
    Some(start.saturating_add(offset))
}

impl LeftLine {
    fn at(model: &DiffModel, mode: DiffMode, row: usize, folded: bool) -> Option<Self> {
        let line = model.new_line_at_row(mode, row)?;
        let mut lines = [0; 8];
        let below = model.after.lines().skip(line.saturating_sub(1) as usize);
        for (digest, text) in lines.iter_mut().zip(below) {
            *digest = line_digest(text);
        }
        Some(Self {
            rows: model.rows_digest,
            line,
            lines,
            deleted: diff_row_lines(model, mode, row).1.is_none(),
            folded,
        })
    }

    /// The number the line has in `text`, going by where most of the lines from
    /// it down are, in order, and by the nearest such place when there are
    /// several. Its old number when none of them are left, or `None` when the
    /// text now ends above that.
    fn find(&self, text: &str) -> Option<u32> {
        /// How far apart edits may have moved lines that were together.
        const REACH: usize = 24;
        let now: Vec<u64> = text.lines().map(line_digest).collect();
        (1..)
            .zip(0..now.len())
            .filter(|(_, start)| now[*start] != 0)
            .filter_map(|(line, start)| {
                let first = self.lines.iter().position(|seen| *seen == now[start])?;
                let mut rest = now[start..].iter().take(REACH);
                let mut kept = 0;
                for seen in self.lines[first..].iter().filter(|seen| **seen != 0) {
                    let mut after = rest.clone();
                    if after.any(|line| line == seen) {
                        rest = after;
                        kept += 1;
                    }
                }
                // Lines above it that are gone leave it where it was on screen.
                let line = u32::saturating_sub(line, first as u32).max(1);
                Some((kept, std::cmp::Reverse(self.line.abs_diff(line)), line))
            })
            .max()
            .map(|(.., line)| line)
            .or_else(|| (self.line as usize <= now.len()).then_some(self.line))
    }
}

/// Zero for a blank line, which looks like any other.
fn line_digest(line: &str) -> u64 {
    use std::hash::BuildHasher;
    match line.trim() {
        "" => 0,
        text => std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default()
            .hash_one(text)
            .max(1),
    }
}

/// The row of `to`, a newer comparison of the same file, that shows what `row`
/// of `from` does, or the first row after it when that line is gone. Rows are
/// followed by their old line while both compare against the same text, and
/// otherwise by their line in the file itself.
fn followed_row(from: &DiffModel, to: &DiffModel, mode: DiffMode, row: usize) -> usize {
    let (old, new) = diff_row_lines(from, mode, row);
    let line = if old.is_some() && from.before == to.before
        || row >= from.row_count(mode)
        || to.after.is_empty()
    {
        None
    } else {
        new.or_else(|| from.new_line_at_row(mode, row))
    };
    let Some(line) = line else {
        return corresponding_row((from, mode), row, (to, mode));
    };
    let line = moved_line(&from.after, &to.after, line);
    if new.is_none() {
        // A deleted line is shown above the line that follows it.
        return to.row_at_new_line(mode, line).unwrap_or(0);
    }
    let rows = to.row_count(mode);
    (0..rows)
        .position(|row| {
            diff_row_lines(to, mode, row)
                .1
                .is_some_and(|shown| shown >= line)
        })
        .unwrap_or(rows)
}

/// The number in `to` of the line that is `line` (one-based) in `from`. An edit
/// above or below only moves it. One around it leaves its number.
fn moved_line(from: &str, to: &str, line: u32) -> u32 {
    let above = line.saturating_sub(1) as usize;
    let same = |(old, new): &(&str, &str)| old == new;
    if from == to || from.lines().zip(to.lines()).take_while(same).count() > above {
        return line;
    }
    let (old, new) = (from.lines().count(), to.lines().count());
    let below = from
        .lines()
        .rev()
        .zip(to.lines().rev())
        .take_while(same)
        .count();
    if old.saturating_sub(above) <= below {
        u32::try_from(new + above + 1 - old).unwrap_or(line)
    } else {
        line
    }
}

/// Whether `next` is a new version of the same subject currently on screen
/// (e.g. a push to the same pull request, toggling changes-since-viewed on it,
/// a moved branch head on the same base ref, or the same commit against another
/// parent), rather than an unrelated comparison that happens to touch the same
/// path.
fn follows_same_subject(current: &DiffBasis, next: &DiffBasis) -> bool {
    match (current, next) {
        (
            DiffBasis::PullRequest { number: a, .. }
            | DiffBasis::PullRequestSince { number: a, .. },
            DiffBasis::PullRequest { number: b, .. }
            | DiffBasis::PullRequestSince { number: b, .. },
        ) => a == b,
        (
            DiffBasis::MergeBaseToHead { base_ref: a, .. },
            DiffBasis::MergeBaseToHead { base_ref: b, .. },
        ) => a == b,
        (DiffBasis::CommitToParent { oid: a, .. }, DiffBasis::CommitToParent { oid: b, .. }) => {
            a == b
        }
        _ => false,
    }
}
