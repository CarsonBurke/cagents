//! Applying source control results to the bound worktree: a loaded status
//! snapshot, a page of commit history, and the end of a staged mutation.
use super::source_control_binding::show_mutation_in;
use super::*;
use crate::device_folders::{DeviceFolders, DeviceSession};
use crate::repository::SnapshotDigest;
use std::ops::ControlFlow;

/// The initial interval while Changes or Files is visible on a device that
/// does not report its changes, or not yet.
const DEVICE_SOURCE_READ_FOCUSED: Duration = Duration::from_secs(3);
const DEVICE_SOURCE_READ_UNFOCUSED: Duration = Duration::from_secs(15);
const DEVICE_SOURCE_READ_IDLE: Duration = Duration::from_secs(30);
/// How often it tries again once reads keep failing.
const DEVICE_SOURCE_READ_FAILED: Duration = Duration::from_secs(30);
/// How often it reads what a device reports the changes of, for what no
/// watcher sees, such as a new ignored file.
const DEVICE_SOURCE_READ_WATCHED: Duration = Duration::from_secs(5 * 60);

/// Additional worktree source-control models kept live for open inspectors
/// viewing worktrees other than the window's primary bound worktree
/// (`sidebar_model.source_control`).
///
/// Keyed by [`ActiveWorktreeKey`] so multiple open inspectors viewing the same
/// worktree share a single model and snapshot read without redundant polling.
#[derive(Default)]
pub(super) struct InspectorSources {
    pub(super) entries: HashMap<ActiveWorktreeKey, SecondarySource>,
    next_generation: u64,
    /// The commit each worktree let go was showing, latest last, so going
    /// back to one finds it open.
    open_commits: VecDeque<(ActiveWorktreeKey, sidebar::CommitChanges)>,
}

pub(super) struct SecondarySource {
    pub(super) model: SourceControlModel,
    pub(super) generation: u64,
    pub(super) cancel: Option<CancellationToken>,
    pub(super) dirty: bool,
    /// The view its last read was made for, that of the worktree the panel
    /// was bound to. `None` until this entry is read.
    pub(super) read_for: Option<SourceView>,
}

/// What of the panel's view a read lists only when asked: untracked files,
/// the insides of open folders, and what a folder project's filter finds.
pub(super) struct SourceView {
    untracked: bool,
    expanded: BTreeSet<RepoPath>,
    files_query: String,
}

impl InspectorSources {
    pub(super) fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.next_generation
    }

    pub(super) fn take_model(
        &mut self,
        key: &ActiveWorktreeKey,
    ) -> Option<(SourceControlModel, bool)> {
        let entry = self.entries.remove(key)?;
        let had_inflight = entry.cancel.is_some();
        if let Some(cancel) = entry.cancel {
            cancel.cancel();
        }
        let needs_reload = entry.dirty
            || had_inflight
            || matches!(entry.model.data_state, sidebar::SidebarDataState::Loading)
            || entry.model.is_reloading();
        Some((entry.model, needs_reload))
    }

    pub(super) fn store_demoted(
        &mut self,
        key: ActiveWorktreeKey,
        model: SourceControlModel,
        had_inflight: bool,
    ) {
        if let Some(existing) = self.entries.remove(&key)
            && let Some(cancel) = existing.cancel
        {
            cancel.cancel();
        }
        let dirty = had_inflight
            || matches!(model.data_state, sidebar::SidebarDataState::Loading)
            || model.is_reloading();
        self.entries.insert(
            key,
            SecondarySource {
                model,
                generation: 0,
                cancel: None,
                dirty,
                read_for: None,
            },
        );
    }

    pub(super) fn retain_only(&mut self, needed: &HashSet<ActiveWorktreeKey>) {
        let drop_keys: Vec<ActiveWorktreeKey> = self
            .entries
            .keys()
            .filter(|key| !needed.contains(*key))
            .cloned()
            .collect();
        for key in drop_keys {
            if let Some(entry) = self.entries.remove(&key) {
                if let Some(cancel) = entry.cancel {
                    cancel.cancel();
                }
                self.park_open_commit(entry.model);
            }
        }
    }

    /// Keeps the commit `model` shows for when its worktree is shown again.
    /// One whose files are unread has nothing left to read them.
    fn park_open_commit(&mut self, model: SourceControlModel) {
        if let Some(commit) = model
            .commit_changes
            .filter(|commit| matches!(commit.result, Some(Ok(_))))
        {
            if self.open_commits.len() == PARKED_COMMITS {
                self.open_commits.pop_front();
            }
            self.open_commits.push_back((model.key, commit));
        }
    }

    fn take_open_commit(&mut self, key: &ActiveWorktreeKey) -> Option<sidebar::CommitChanges> {
        let index = self.open_commits.iter().position(|(of, _)| of == key)?;
        self.open_commits.remove(index).map(|(_, commit)| commit)
    }
}

/// How many worktrees keep the commit they were left showing.
const PARKED_COMMITS: usize = 16;

/// Only idle polls build up a streak. An explicit read or activity during a
/// poll starts fresh even if the older answer arrives afterward.
#[derive(Default)]
pub(super) struct DeviceSourcePoll {
    unchanged: u32,
    /// Reads that failed since one last answered.
    failed: u32,
    observing: bool,
}

impl DeviceSourcePoll {
    pub(super) fn started(&mut self) {
        self.observing = true;
    }

    /// A read ended; `changed` is `None` for one that failed.
    pub(super) fn finished(&mut self, changed: Option<bool>) {
        match changed {
            Some(false) if self.observing => self.unchanged = (self.unchanged + 1).min(5),
            Some(false) => {}
            Some(true) | None => self.unchanged = 0,
        }
        self.failed = if changed.is_none() {
            self.failed.saturating_add(1)
        } else {
            0
        };
        self.observing = false;
    }

    pub(super) fn delay(&self, focused: bool) -> Duration {
        // A device often answers again at once, so only the second failure
        // in a row slows the reads down.
        if self.failed > 1 {
            return DEVICE_SOURCE_READ_FAILED;
        }
        let base = if focused {
            DEVICE_SOURCE_READ_FOCUSED
        } else {
            DEVICE_SOURCE_READ_UNFOCUSED
        };
        (base * 2u32.pow(self.unchanged.saturating_sub(1))).min(DEVICE_SOURCE_READ_IDLE)
    }
}

/// Whether a read found its checkout other than `shown` was read from. The
/// same rows can carry a new digest, such as when a file that was already
/// modified is edited again, so only a matching digest says it did not move.
pub(super) fn checkout_moved(
    shown: Option<&SourceControlModel>,
    result: &Result<SourceControlRead, String>,
) -> bool {
    let digest = match result {
        Ok(SourceControlRead::Unchanged { digest }) => digest.as_ref(),
        Ok(SourceControlRead::Changed(model)) => model.source_digest(),
        Err(_) => return false,
    };
    digest.is_none() || shown.and_then(SourceControlModel::source_digest) != digest
}

/// Whose read of a worktree's changes arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceReader {
    /// The panel's own, of the worktree it is bound to.
    Panel,
    /// One for an inspector or a diff open on another worktree beside it.
    Beside,
}

impl Cagents {
    /// Takes in a read of a worktree's changes, then what waits for one:
    /// discards lost or kept, stashes, and changes someone asked to open
    /// before they were read. Also answers what the read projects.
    pub(super) fn take_source_read(
        &mut self,
        reader: SourceReader,
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    ) -> ControlFlow<Task<Message>, (Task<Message>, Projection)> {
        let read = key.clone();
        let answered = result.is_ok();
        let changed = matches!(result, Ok(SourceControlRead::Changed(_)));
        let rows = sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let opens = self.pull_request_inspector.awaited_review() == Some(&read);
        let loaded = match reader {
            SourceReader::Panel => self.source_control_loaded(key, request, result),
            SourceReader::Beside => self.secondary_source_control_loaded(key, request, result),
        };
        if loaded.is_break() {
            self.drop_unread_review(&read);
        }
        let loaded = loaded?;
        let found = if answered {
            self.find_lost_discards(&read)
        } else {
            Task::none()
        };
        let (stashes, kept) = if changed {
            (self.load_stashes(&read), self.find_kept_discards(&read))
        } else {
            (Task::none(), Task::none())
        };
        let reviewed = self.review_read_changes(&read);
        // Only the panel reads its rows. The rest of the workspace follows
        // when the worktree's own row changed, when a pane may have opened,
        // or when the end of this update may close one or commit a setting.
        let projection = if !opens
            && rows == sidebar::SharedRevisioned::revision(&self.sidebar_model.projects)
            && !self.update_tail_may_close_or_commit()
        {
            Projection::SourceControl
        } else {
            Projection::Full
        };
        ControlFlow::Continue((
            Task::batch([loaded, found, stashes, kept, reviewed]),
            projection,
        ))
    }

    pub(super) fn source_control_loaded(
        &mut self,
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    ) -> Handled {
        if request != self.refresh_ui.source_generation {
            return ControlFlow::Break(Task::none());
        }
        // The current read is over whatever became of its binding; left set,
        // it would hold back every later read.
        self.refresh_ui.source_cancel = None;
        let changed = !matches!(result, Ok(SourceControlRead::Unchanged { .. }));
        self.refresh_ui
            .source_reload
            .read_finished(Instant::now(), changed);
        if !self.source_control_is_bound(&key) {
            return ControlFlow::Break(Task::none());
        }
        let moved = checkout_moved(self.sidebar_model.source_control.as_ref(), &result);
        self.refresh_ui
            .device_source_poll
            .finished(result.is_ok().then_some(changed || moved));
        let panes = self.device_checkout_read(&key, moved);
        let model = match result {
            Ok(SourceControlRead::Changed(model)) => *model,
            Ok(SourceControlRead::Unchanged { digest }) => {
                let Some(source) = self.sidebar_model.source_control.as_mut() else {
                    return ControlFlow::Break(Task::none());
                };
                source.read_unchanged(digest);
                // The worker compared against the snapshot this model was
                // built from when the read began. A model that no longer
                // holds one was replaced or edited since, and the request
                // generation normally drops such an answer before here.
                let Some(snapshot) = source.source_snapshot().cloned() else {
                    return ControlFlow::Break(Task::none());
                };
                // The rows stand as built. The worktree row and the branch
                // comparison are kept current exactly as a rebuild would.
                self.apply_worktree_status(&key, &snapshot.status);
                return ControlFlow::Continue(Task::batch([
                    panes,
                    self.settle_bound_source(&key, &snapshot),
                ]));
            }
            Err(error) => {
                crate::ui_trace::forget("changes shown");
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.read_failed(error);
                }
                // A device that could not be read once is tried again later.
                return ControlFlow::Continue(if crate::device::is_remote() {
                    self.schedule_device_source_read()
                } else {
                    Task::none()
                });
            }
        };
        let Some(snapshot) = model.source_snapshot().cloned() else {
            return ControlFlow::Break(Task::none());
        };
        self.apply_worktree_status(&key, &snapshot.status);
        self.replace_source_control(model);
        crate::ui_trace::arrived("changes shown");
        ControlFlow::Continue(Task::batch([
            panes,
            self.settle_bound_source(&key, &snapshot),
        ]))
    }

    /// Settles what the panel takes from the rows it now shows for `key`,
    /// just read or found unchanged.
    fn settle_bound_source(
        &mut self,
        key: &ActiveWorktreeKey,
        snapshot: &RepositorySnapshot,
    ) -> Task<Message> {
        // A worktree's first rows decide which Git view it opens on.
        if let Some(source) = self.sidebar_model.source_control.as_ref() {
            self.sidebar_state.settle_changes_tab(source);
            self.sidebar_state.settle_pull_choice(source);
            self.sidebar_state.retain_picked_changes(source);
            self.sidebar_state.adopt_operation_message(source);
        }
        let branch = self.refresh_branch_changes(snapshot);
        self.leave_empty_branch();
        let amended = self.load_amended_message(key);
        Task::batch([branch, amended, self.load_deferred_files()])
    }

    /// A device's panes watch only the file they have open, and learn from
    /// the reads of its Changes that the rest of their checkout changed.
    fn device_checkout_read(&mut self, key: &ActiveWorktreeKey, moved: bool) -> Task<Message> {
        if moved && crate::device::is_remote() && self.mark_changed_panes(|pane| pane == key) {
            self.refresh_changed_panes()
        } else {
            Task::none()
        }
    }

    /// Reads the bound worktree again when Files is shown over rows whose
    /// Files tree a Changes-only read left unbuilt, and no read is running
    /// that could build it.
    ///
    /// Files comes into view by more than its own controls: an inspector
    /// opening or expanding, or a pane becoming the workspace's only one.
    /// The projection's rebind and each landed read call this, so whichever
    /// way Files appears, a read builds its tree and "Loading files…" is
    /// never left standing with nothing loading. A Files read always builds
    /// the tree, so this asks once.
    pub(super) fn load_deferred_files(&mut self) -> Task<Message> {
        if self.refresh_ui.source_cancel.is_none()
            && let Some(key) = self
                .sidebar_model
                .source_control
                .as_ref()
                .filter(|source| !source.files_built() && self.worktree_shows_files(&source.key))
                .map(|source| source.key.clone())
        {
            return self.reload_source_control(&key);
        }
        if crate::device::is_remote() {
            return self.schedule_device_source_read();
        }
        Task::none()
    }

    /// Settles a read of a folder project, which a device keeps current as
    /// it does its Changes. `changed` is `None` for a read that failed.
    pub(super) fn device_folder_read(&mut self, changed: Option<bool>) -> Task<Message> {
        if !crate::device::is_remote() {
            return Task::none();
        }
        self.refresh_ui
            .source_reload
            .read_finished(Instant::now(), changed != Some(false));
        self.refresh_ui.device_source_poll.finished(changed);
        self.schedule_device_source_read()
    }

    /// Whether anything on screen shows the changes or files of a worktree.
    pub(super) fn any_source_on_screen(&self) -> bool {
        self.source_control_on_screen() || !self.inspector_sources.entries.is_empty()
    }

    /// Has the device report changes to the shown Changes or Files, and owes
    /// them another read for when it doesn't: soon at first, then less often
    /// while nothing changes, and rarely once it reports.
    pub(super) fn schedule_device_source_read(&mut self) -> Task<Message> {
        if !self.any_source_on_screen() {
            self.reset_device_source_poll();
            self.refresh_ui.source_reload.forget();
            // Nothing says what changes from here on.
            self.refresh_ui.source_missed = true;
            self.refresh_ui.device_source_watch.release();
            return Task::none();
        }
        let watch = self.follow_device_sources();
        self.owe_device_source_read();
        watch
    }

    /// Unless a read or a change is under way that reads it anyway.
    fn owe_device_source_read(&mut self) {
        if self.refresh_ui.source_cancel.is_some() || self.refresh_ui.source_reload.due().is_some()
        {
            return;
        }
        let bound = self.sidebar_model.source_control.as_ref();
        let others = self.inspector_sources.entries.values();
        let mut shown = (bound
            .filter(|_| self.source_control_on_screen())
            .into_iter())
        .chain(others.map(|entry| &entry.model))
        .peekable();
        if shown.peek().is_none() || bound.is_some_and(SourceControlModel::busy) {
            return;
        }
        // A folder project's filter searches all of it. Its results stand
        // until the filter changes or the window regains focus rather than
        // being searched for again each time.
        if bound
            .and_then(SourceControlModel::folder_listing)
            .is_some_and(|listing| !listing.query.is_empty())
        {
            return;
        }
        // One that failed is tried again without waiting for a change.
        let failed = shown.any(|source| source.failure().is_some());
        let wait = if !failed && self.refresh_ui.device_source_watch.reports() {
            // No report tells when Git can be asked again for a change.
            self.device_search_wait()
                .unwrap_or(DEVICE_SOURCE_READ_WATCHED)
        } else {
            self.refresh_ui
                .device_source_poll
                .delay(self.refresh_ui.watching())
        };
        self.refresh_ui.source_reload.poll(Instant::now() + wait);
    }

    /// How long until a pane in view looks again for a change that Git
    /// couldn't be asked about, no sooner than a device is read anyway.
    fn device_search_wait(&self) -> Option<Duration> {
        let wait = (self.cards.iter())
            .filter_map(|(&card, runtime)| match runtime {
                CardRuntime::Repository(runtime) if self.workspace.stays_visible(card) => {
                    runtime.search_wait()
                }
                _ => None,
            })
            .min()?;
        let poll = self
            .refresh_ui
            .device_source_poll
            .delay(self.refresh_ui.watching());
        Some(wait.max(poll))
    }

    /// Brings a device's next read forward for a search that failed, or whose
    /// pane came into view, after it was owed.
    pub(super) fn expedite_device_search(&mut self) {
        if crate::device::is_remote()
            && let Some(wait) = self.device_search_wait()
        {
            self.refresh_ui
                .source_reload
                .expedite(Instant::now() + wait);
        }
    }

    /// Searches a device's folder once typing in its filter pauses, so that
    /// it isn't kept searching for queries already replaced. The panel shows
    /// it is searching meanwhile.
    pub(super) fn settle_device_folder_search(&mut self, key: &ActiveWorktreeKey) {
        if !self.source_control_is_bound(key) {
            return;
        }
        self.cancel_source_read();
        if let Some(source) = self.sidebar_model.source_control.as_mut() {
            source.set_reloading(true);
        }
        self.reset_device_source_poll();
        self.refresh_ui
            .source_reload
            .settle(Instant::now() + DEVICE_SEARCH_SETTLE);
    }

    pub(super) fn reset_device_source_poll(&mut self) {
        self.refresh_ui.device_source_poll = DeviceSourcePoll::default();
    }

    /// Returning to a device window catches up immediately. Actions in
    /// Changes, and a change found in another worktree on screen, restore the
    /// normal interval, without delaying a sooner read or interrupting one in
    /// flight.
    pub(super) fn device_source_activity(&mut self, regained_focus: bool) {
        if !crate::device::is_remote() || !self.any_source_on_screen() {
            return;
        }
        self.reset_device_source_poll();
        let now = Instant::now();
        // A folder's filter results are not polled, so nothing is owed to
        // bring forward: returning searches the device again.
        if regained_focus
            && self.refresh_ui.source_cancel.is_none()
            && self
                .sidebar_model
                .source_control
                .as_ref()
                .and_then(|source| source.folder_listing())
                .is_some_and(|listing| !listing.query.is_empty())
        {
            self.refresh_ui.source_reload.poll(now);
        } else if self.refresh_ui.device_source_watch.reports() {
            // What is shown is current, or its read is owed already.
            return;
        }
        let delay = if regained_focus {
            Duration::ZERO
        } else {
            self.refresh_ui
                .device_source_poll
                .delay(self.refresh_ui.watching())
        };
        self.refresh_ui.source_reload.expedite(now + delay);
    }

    /// Shows a read's status on the sidebar row of the worktree it read.
    fn apply_worktree_status(&mut self, key: &ActiveWorktreeKey, status: &StatusSnapshot) {
        self.refresh_ui.git.note_worktree_status(
            key.project_id,
            key.worktree_id,
            &key.canonical_path,
            status,
        );
        // Most reads find what the row already shows, and borrowing it to
        // change it copies the rows the list was drawn from.
        let projects = &self.sidebar_model.projects;
        let outdated = projects
            .iter()
            .position(|project| project.id == key.project_id)
            .and_then(|project| {
                let rows = &projects[project].worktrees;
                let row = rows.iter().position(|row| row.id == key.worktree_id)?;
                (!rows[row].shows_status(status)).then_some((project, row))
            });
        if let Some((project, row)) = outdated {
            self.sidebar_model.projects[project].worktrees[row].apply_status(status);
        }
    }

    /// Installs a model built from a fresh read in place of the bound one.
    fn replace_source_control(&mut self, mut next: SourceControlModel) {
        // The reload replaces the rows and nothing else: an in-flight
        // mutation, its last failure, and the history already walked
        // belong to the binding, not to the page of Git output.
        if let Some(previous) = self.sidebar_model.source_control.as_ref() {
            previous.carry_mutation_into(&mut next);
        }
        self.sidebar_model.source_control = Some(next);
    }

    pub(super) fn source_control_history(
        &mut self,
        generation: u64,
        key: ActiveWorktreeKey,
        page: u32,
        head: crate::repository::Oid,
        result: Result<Vec<CommitSummary>, String>,
    ) -> Handled {
        if !self.source_control_is_active(&key)
            || !self.history_ui.accepts_page_for(&key, generation)
        {
            return ControlFlow::Break(Task::none());
        }
        match result {
            Ok(commits) => {
                if let Some(source) = self.source_control_model_mut(&key) {
                    // A page that arrives out of order would append the
                    // same commits twice, so only the page the walk is
                    // waiting for is taken.
                    if source.head_oid.as_deref() == Some(head.as_str())
                        && source.next_history_page == page
                    {
                        source.append_history(&commits);
                    }
                }
            }
            Err(error) => {
                if let Some(source) = self.source_control_model_mut(&key)
                    && source.head_oid.as_deref() == Some(head.as_str())
                    && source.next_history_page == page
                    && source.history_loading
                {
                    source.history_failed(format!("Could not read history: {error}"));
                }
            }
        }
        ControlFlow::Continue(Task::none())
    }

    /// [`Self::source_control_mutated`] for a mutation that may have
    /// changed the index, first releasing the diff views of that worktree
    /// that held their hunk actions while it ran.
    pub(super) fn index_mutation_settled(
        &mut self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        mut report: Option<MutationReport>,
        committed: bool,
    ) -> Handled {
        if self
            .source_control_mutations
            .get(&key.canonical_path)
            .is_some_and(|mutation| mutation.id == operation)
        {
            report = match self.next_index_change(&key, report) {
                Ok(next) => return ControlFlow::Continue(next),
                Err(report) => report,
            };
            for runtime in self.cards.values_mut() {
                if let CardRuntime::Repository(runtime) = runtime
                    && runtime.descriptor.worktree == key.canonical_path
                {
                    runtime.index_mutation_finished();
                }
            }
        }
        self.source_control_mutated(key, operation, report, committed)
    }

    pub(super) fn source_control_mutated(
        &mut self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        report: Option<MutationReport>,
        committed: bool,
    ) -> Handled {
        let Some(mutation) = self
            .source_control_mutations
            .get(&key.canonical_path)
            .cloned()
            .filter(|mutation| mutation.id == operation)
        else {
            return ControlFlow::Break(Task::none());
        };
        let kind = mutation.queue.behind.unwrap_or(mutation.kind);
        // What it changed may be out of sight, or nothing at all.
        let done = match kind {
            _ if report.is_some() => None,
            MutationKind::Fetch => Some("Fetched the remote’s commits"),
            MutationKind::Commit if committed => Some("Committed your changes"),
            MutationKind::Push => Some("Pushed your branch"),
            MutationKind::Stash => Some("Stashed your changes"),
            MutationKind::RestoreStash => Some("Restored the stash"),
            MutationKind::DropStash => Some("Deleted the stash"),
            MutationKind::AddToGitignore => Some("Added to .gitignore"),
            // Git may have stopped again at a later step.
            MutationKind::Continue => Some("Continued past that step"),
            MutationKind::Skip => Some("Skipped that step"),
            _ => None,
        };
        // Git may keep the commits of the steps already done, so this says no
        // more than that.
        let aborted = (kind == MutationKind::Abort && report.is_none()).then(|| {
            mutation.during.map_or_else(
                || "Aborted".to_owned(),
                |operation| format!("Aborted the {}", operation.noun()),
            )
        });
        // Of several clicked in turn, the last.
        let indexed = match mutation.kind {
            _ if report.is_some() || mutation.queue.questioned => None,
            MutationKind::Stage => Some("Staged the changes"),
            MutationKind::Unstage => Some("Unstaged the changes"),
            _ => None,
        };
        // Otherwise "Cancelling…" would end as if it had been cancelled.
        let outran_cancel = match kind {
            _ if report.is_some() || !mutation.cancellation.is_cancelled() => None,
            MutationKind::Commit => Some("The commit finished before it could be cancelled"),
            MutationKind::Push => Some("The push finished before it could be cancelled"),
            // It may have stopped at a conflict rather than finished.
            MutationKind::Pull => Some("The pull was too far along to cancel"),
            MutationKind::Stash => Some("The changes were stashed before it could be cancelled"),
            MutationKind::RestoreStash => {
                Some("The stash was restored before it could be cancelled")
            }
            _ => None,
        };
        let notice_key = match kind {
            MutationKind::Commit => Some(NoticeKey::GitCommit(key.clone())),
            MutationKind::Push => Some(NoticeKey::GitPush(key.clone())),
            MutationKind::Fetch => Some(NoticeKey::GitFetch(key.clone())),
            MutationKind::Pull => Some(NoticeKey::GitPull(key.clone())),
            MutationKind::Stage
            | MutationKind::Unstage
            | MutationKind::Discard
            | MutationKind::RestoreDiscarded
            | MutationKind::ResolveConflict
            | MutationKind::Abort
            | MutationKind::Continue
            | MutationKind::Skip
            | MutationKind::Stash
            | MutationKind::RestoreStash
            | MutationKind::DropStash
            | MutationKind::AddToGitignore => None,
        };
        self.source_control_mutations.remove(&key.canonical_path);
        if committed && let Some(revision) = mutation.commit_revision {
            self.sidebar_state.clear_submitted_commit(&key, revision);
        }
        let mut refreshes = vec![self.save_unsent_text_soon()];
        for (&card, runtime) in &mut self.cards {
            if let CardRuntime::Repository(runtime) = runtime
                && runtime.descriptor.worktree == key.canonical_path
            {
                refreshes.push(repository_task(runtime.refresh_after_mutation(card)));
            }
        }
        let inline_error = report.as_ref().map(MutationReport::problem);
        let bound = self
            .sidebar_model
            .source_control
            .as_mut()
            .filter(|source| source.key.canonical_path == key.canonical_path)
            .map(|source| {
                source.set_mutation(None);
                source.settle_index_clicks();
                source.set_error(inline_error.clone());
                source.key.clone()
            });
        let secondary: Vec<ActiveWorktreeKey> = self
            .inspector_sources
            .entries
            .values_mut()
            .filter(|entry| entry.model.key.canonical_path == key.canonical_path)
            .map(|entry| {
                entry.model.set_mutation(None);
                entry.model.settle_index_clicks();
                entry.model.set_error(inline_error.clone());
                entry.model.key.clone()
            })
            .collect();
        if let Some(report) =
            report.filter(|report| report.outcome != sidebar::MutationReportOutcome::Cancelled)
        {
            let location = display_path(&key.canonical_path);
            let headline = report.headline_for(Some(&location));
            let cause = report.cause.trim();
            let notice = if report.is_error() {
                if cause.is_empty() {
                    TransientNotice::error(Raised::Asked, headline)
                } else {
                    TransientNotice::failure(Raised::Asked, headline, cause)
                }
            } else {
                let warning = TransientNotice::warning(Raised::Asked, headline);
                if cause.is_empty() {
                    warning
                } else {
                    warning.with_cause(cause)
                }
            };
            self.status = Some(match notice_key {
                Some(key) => notice.with_key(key),
                None => notice,
            });
        } else if let Some(notice_key) = notice_key {
            // The next attempt answers the last one's report, which would
            // otherwise keep calling for attention. Path selections are not
            // captured here, so the other Git actions keep their notices.
            self.resolve_notice(notice_key);
        }
        if let Some(notice) = outran_cancel {
            self.status = Some(TransientNotice::warning(Raised::Asked, notice));
        } else if let Some(done) = aborted.or_else(|| done.map(str::to_owned)) {
            self.status = Some(TransientNotice::success(Raised::Asked, done));
        } else if let Some(indexed) = indexed {
            self.status = Some(
                TransientNotice::success(Raised::Asked, indexed)
                    .with_key(NoticeKey::GitIndex(key.clone())),
            );
        }
        // Navigation does not cancel Git. Only this exact completion
        // releases the worktree, then the index is read afresh.
        let reloaded_in_panel = bound.is_some() || !secondary.is_empty();
        if let Some(bound) = bound {
            refreshes.push(self.reload_source_control(&bound));
        }
        for secondary_key in secondary {
            refreshes.push(self.reload_secondary_source_control(&secondary_key));
        }
        refreshes.push(self.refresh_git_after_mutation(&key, kind, reloaded_in_panel));
        ControlFlow::Continue(Task::batch(refreshes))
    }

    /// Whether `key` is currently loaded by either the primary bound panel or
    /// any open secondary inspector.
    pub(super) fn source_control_is_active(&self, key: &ActiveWorktreeKey) -> bool {
        self.source_control_is_bound(key) || self.inspector_sources.entries.contains_key(key)
    }

    /// Returns the source-control model for `key` from either the primary
    /// bound worktree or the shared secondary inspector cache.
    pub(super) fn source_control_model(
        &self,
        key: &ActiveWorktreeKey,
    ) -> Option<&SourceControlModel> {
        if let Some(primary) = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| &source.key == key)
        {
            return Some(primary);
        }
        self.inspector_sources
            .entries
            .get(key)
            .map(|entry| &entry.model)
    }

    /// Mutable counterpart to [`Self::source_control_model`].
    pub(super) fn source_control_model_mut(
        &mut self,
        key: &ActiveWorktreeKey,
    ) -> Option<&mut SourceControlModel> {
        if self
            .sidebar_model
            .source_control
            .as_ref()
            .is_some_and(|source| &source.key == key)
        {
            return self.sidebar_model.source_control.as_mut();
        }
        self.inspector_sources
            .entries
            .get_mut(key)
            .map(|entry| &mut entry.model)
    }

    /// The worktrees whose files the panes in view compare. A pane the camera
    /// only passes on its way to another is not worth a read, and one on
    /// another device has none here.
    fn visible_diff_worktrees(&self) -> impl Iterator<Item = ActiveWorktreeKey> + '_ {
        (self.workspace.mounted_visibility())
            .filter(|(card, _)| self.workspace.stays_visible(*card) && !self.pane_elsewhere(*card))
            .filter_map(|(card, _)| match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) if runtime.shows_diff() => {
                    self.sidebar_model.worktree_at(&runtime.descriptor.worktree)
                }
                _ => None,
            })
    }

    /// Whether `card` is on another device itself, or in a channel that is.
    fn pane_elsewhere(&self, card: CardId) -> bool {
        let channel = if self.slots_shown() {
            channels_holding(&self.durable.channels, card)
                .next()
                .map(|channel| channel.id)
        } else {
            self.durable.active_channel
        };
        self.card_elsewhere(card) || channel.is_some_and(|channel| self.channel_elsewhere(channel))
    }

    /// Whether the bound worktree's changes are on screen: its list in an
    /// inspector, or a diff that steps through it.
    pub(super) fn source_control_on_screen(&self) -> bool {
        self.workspace_shown()
            || self
                .sidebar_state
                .active_worktree()
                .is_some_and(|active| self.visible_diff_worktrees().any(|key| key == *active))
    }

    /// Deduplicated set of worktree keys required by open, visible inspectors
    /// and diffs, by an edit waiting to open as one, and by changes waiting
    /// to be read to open, other than the window's primary bound worktree.
    pub(super) fn needed_secondary_inspector_keys(&self) -> HashSet<ActiveWorktreeKey> {
        let primary = self.sidebar_state.active_worktree();
        let held = self.input_focus.held_edit.as_ref();
        let awaited = self.pull_request_inspector.awaited_review().cloned();
        let mut keys: HashSet<_> = self
            .visible_diff_worktrees()
            .chain(held.map(|held| held.worktree.clone()))
            .chain(awaited)
            .filter(|key| primary != Some(key))
            .collect();
        for (card, _) in self.workspace.mounted_visibility() {
            if !self.pane_inspectors.is_visible(card)
                || !self.workspace_open(card)
                || self.card_elsewhere(card)
            {
                continue;
            }
            let scope = self.work_summary(card).scope;
            if let Some(key) = self.pane_worktree_key(card, &scope)
                && primary != Some(&key)
            {
                keys.insert(key);
            }
        }
        keys
    }

    /// A worktree's model before its first read, with what outlasted the last
    /// one: the change being made to it and the commit it was left showing.
    pub(super) fn unread_source(&mut self, key: &ActiveWorktreeKey) -> SourceControlModel {
        let mut source = if self.folder_scope(key) {
            SourceControlModel::loading_folder(key.clone())
        } else {
            SourceControlModel::loading(key.clone())
        };
        source.commit_changes = self.inspector_sources.take_open_commit(key);
        show_mutation_in(
            self.source_control_mutations.get(&key.canonical_path),
            &mut source,
        );
        source
    }

    /// Ensures every worktree shown by a secondary inspector or diff has one
    /// shared `SourceControlModel`, evicting worktrees no longer shown.
    pub(super) fn sync_inspector_sources(&mut self) -> Task<Message> {
        let needed = self.needed_secondary_inspector_keys();
        self.inspector_sources.retain_only(&needed);
        self.sidebar_state.set_secondary_worktrees(needed.clone());
        // Changes seen since wait out their burst, as the bound worktree's do.
        let waits = self.refresh_ui.source_reload.due().is_some();
        let mut tasks = Vec::new();
        for key in needed {
            let browse_files = self.worktree_shows_files(&key);
            let needs_start = match self.inspector_sources.entries.get(&key) {
                None => {
                    let source = self.unread_source(&key);
                    self.inspector_sources.entries.insert(
                        key.clone(),
                        SecondarySource {
                            model: source,
                            generation: 0,
                            cancel: None,
                            dirty: false,
                            read_for: None,
                        },
                    );
                    true
                }
                Some(entry) => {
                    entry.cancel.is_none()
                        && (entry.dirty && !(waits && entry.generation > 0)
                            || browse_files && !entry.model.files_built())
                }
            };
            if needs_start {
                tasks.push(self.secondary_source_snapshot_task(key));
            }
        }
        self.retain_active_source_requests();
        Task::batch(tasks)
    }

    fn source_view(&self) -> SourceView {
        SourceView {
            untracked: self.sidebar_state.section_expanded(PanelSection::Untracked),
            expanded: self
                .sidebar_state
                .expanded_directory_paths()
                .cloned()
                .collect(),
            files_query: self.sidebar_state.files_query().to_owned(),
        }
    }

    /// Notes that `key`, on screen beside the bound worktree, is being read
    /// for the view the panel has now.
    pub(super) fn note_secondary_read_view(&mut self, key: &ActiveWorktreeKey) {
        let view = self.source_view();
        if let Some(entry) = self.inspector_sources.entries.get_mut(key) {
            entry.read_for = Some(view);
        }
    }

    /// Whether the panel, now showing `key` in its own view, draws open
    /// something that was left out when `key` was read for another
    /// worktree's: it would be drawn as empty.
    pub(super) fn secondary_read_lacks_view(&self, key: &ActiveWorktreeKey) -> bool {
        let Some(entry) = self.inspector_sources.entries.get(key) else {
            return false;
        };
        let Some(read) = &entry.read_for else {
            return false;
        };
        let view = self.source_view();
        let mut opened = view.expanded.difference(&read.expanded);
        if self.folder_scope(key) {
            return view.files_query != read.files_query || opened.next().is_some();
        }
        // Only the insides of ignored folders are read by request.
        view.untracked && !read.untracked
            || opened
                .any(|path| (entry.model.files.iter()).any(|row| row.ignored && row.path == *path))
    }

    /// Drops in-flight branch, commit, and history-page tracking for
    /// worktrees that are no longer shown by either the primary panel or any
    /// open secondary inspector.
    fn retain_active_source_requests(&mut self) {
        let mut active: HashSet<ActiveWorktreeKey> =
            self.inspector_sources.entries.keys().cloned().collect();
        if let Some(primary) = self.sidebar_state.active_worktree() {
            active.insert(primary.clone());
        }
        if let Some(bound) = self.sidebar_model.source_control.as_ref() {
            active.insert(bound.key.clone());
        }
        self.branch_ui.retain_only(&active);
        self.history_ui.retain_only(&active);
    }

    pub(super) fn reload_secondary_source_control(
        &mut self,
        key: &ActiveWorktreeKey,
    ) -> Task<Message> {
        let Some(entry) = self.inspector_sources.entries.get_mut(key) else {
            return Task::none();
        };
        entry.model.set_reloading(true);
        self.secondary_source_snapshot_task(key.clone())
    }

    pub(super) fn reload_dirty_secondary_sources(&mut self) -> Task<Message> {
        let dirty: Vec<ActiveWorktreeKey> = self
            .inspector_sources
            .entries
            .iter()
            .filter(|(_, entry)| entry.dirty && entry.cancel.is_none() && !entry.model.busy())
            .map(|(key, _)| key.clone())
            .collect();
        Task::batch(
            dirty
                .into_iter()
                .map(|key| self.secondary_source_snapshot_task(key)),
        )
    }

    pub(super) fn secondary_source_control_loaded(
        &mut self,
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    ) -> Handled {
        let Some(entry) = self.inspector_sources.entries.get_mut(&key) else {
            return ControlFlow::Break(Task::none());
        };
        if entry.generation != request {
            return ControlFlow::Break(Task::none());
        }
        entry.cancel = None;
        let dirty_during_read = entry.dirty;
        self.refresh_ui.source_reload.read_finished(
            Instant::now(),
            !matches!(result, Ok(SourceControlRead::Unchanged { .. })),
        );
        let moved = checkout_moved(Some(&entry.model), &result);
        let found = result.is_ok().then_some(moved);
        let snapshot = match result {
            Ok(SourceControlRead::Changed(model)) => {
                let mut next = *model;
                entry.model.carry_mutation_into(&mut next);
                let snapshot = next.source_snapshot().cloned();
                entry.model = next;
                snapshot
            }
            Ok(SourceControlRead::Unchanged { digest }) => {
                entry.model.read_unchanged(digest);
                entry.model.source_snapshot().cloned()
            }
            Err(error) => {
                entry.model.read_failed(error);
                None
            }
        };
        self.sidebar_state.retain_picked_changes(&entry.model);
        self.sidebar_state.adopt_operation_message(&entry.model);
        let branch = if let Some(snapshot) = snapshot {
            self.apply_worktree_status(&key, &snapshot.status);
            self.refresh_branch_changes_for(&key, &snapshot)
        } else {
            Task::none()
        };
        let panes = self.device_checkout_read(&key, moved);
        let amended = self.load_amended_message(&key);
        if found == Some(true) {
            self.device_source_activity(false);
        } else if !self.source_control_on_screen() {
            // Otherwise the bound worktree's reads set the pace.
            self.refresh_ui.device_source_poll.finished(found);
        }
        if dirty_during_read {
            self.refresh_ui
                .source_reload
                .owe_others(Instant::now(), false);
        }
        let history = self.load_pending_history();
        ControlFlow::Continue(Task::batch([panes, branch, amended, history]))
    }

    pub(super) fn secondary_directory_files_loaded(
        &mut self,
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<Option<Box<SourceControlModel>>, String>,
    ) -> Task<Message> {
        if !self.folder_scope(&key) {
            return Task::none();
        }
        let Some(entry) = self.inspector_sources.entries.get_mut(&key) else {
            return Task::none();
        };
        if entry.generation != request {
            return Task::none();
        }
        entry.cancel = None;
        let dirty_during_read = entry.dirty;
        self.refresh_ui
            .source_reload
            .read_finished(Instant::now(), !matches!(result, Ok(None)));
        match result {
            Ok(None) => entry.model.read_unchanged(None),
            Ok(Some(source)) => entry.model = *source,
            Err(error) => entry.model.read_failed(error),
        }
        if dirty_during_read {
            self.refresh_ui
                .source_reload
                .owe_others(Instant::now(), false);
        }
        Task::none()
    }
}

/// How long typing in a device folder's filter, or in the sidebar's search of
/// a device's projects, must pause before the device is asked about it.
pub(super) const DEVICE_SEARCH_SETTLE: Duration = Duration::from_millis(300);

/// Reads a folder project's panel on a worker, from this computer or the
/// window's device: the top folder and each expanded one or, with a filter,
/// a search beneath it. The panel is built there too, unless the read found
/// exactly what `previous` shows, so an unchanged poll costs the window
/// nothing.
#[allow(clippy::too_many_arguments)]
pub(super) fn folder_task(
    key: ActiveWorktreeKey,
    request: u64,
    query: String,
    expanded: Vec<PathBuf>,
    remote: bool,
    previous: Option<Arc<FolderListing>>,
    cancellation: CancellationToken,
) -> Task<Message> {
    let worker_key = key.clone();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let root = &worker_key.canonical_path;
            let read = if remote {
                read_device_folder(root, &query, &expanded, &cancellation)
            } else {
                read_local_folder(root, &query, &expanded, &cancellation)
            };
            folder_read(worker_key.clone(), previous.as_deref(), query, read)
        })
        .await
        .map_err(|error| format!("folder reader failed: {error}"))
        .and_then(|result| result);
        Message::DirectoryFilesLoaded {
            key,
            request,
            result,
        }
    })
}

/// The panel a folder read builds, or `None` when it lists what `previous`
/// already shows.
pub(super) fn folder_read(
    key: ActiveWorktreeKey,
    previous: Option<&FolderListing>,
    query: String,
    read: Result<repository_widget::FileMatches, String>,
) -> Result<Option<Box<SourceControlModel>>, String> {
    let repository_widget::FileMatches {
        files,
        hidden,
        coverage,
    } = read?;
    let listing = FolderListing {
        query,
        files,
        hidden,
        coverage,
    };
    if previous == Some(&listing) {
        return Ok(None);
    }
    Ok(Some(Box::new(SourceControlModel::directory_listing(
        key,
        Arc::new(listing),
    ))))
}

fn read_local_folder(
    root: &Path,
    query: &str,
    expanded: &[PathBuf],
    cancellation: &CancellationToken,
) -> Result<repository_widget::FileMatches, String> {
    if !query.is_empty() {
        return repository_widget::search_directory_files(root, query, cancellation);
    }
    let files = repository_widget::load_directory_files(root)?;
    with_expanded_folders(files, expanded, cancellation, |path| {
        repository_widget::load_directory_listing(root, path)
    })
    .map(repository_widget::FileMatches::listing)
}

fn read_device_folder(
    root: &Path,
    query: &str,
    expanded: &[PathBuf],
    cancellation: &CancellationToken,
) -> Result<repository_widget::FileMatches, String> {
    let mut folders = DeviceFolders::open()?;
    if !query.is_empty() {
        return folders.search(root, query, cancellation);
    }
    let files = folders.listing(root, Path::new(""), true)?;
    with_expanded_folders(files, expanded, cancellation, |path| {
        folders.listing(root, path, true)
    })
    .map(repository_widget::FileMatches::listing)
}

/// Adds each expanded folder's entries to a folder project's top listing.
/// A folder is read only while the listing still shows it, parents first,
/// so one removed while it was open, by an agent say, closes instead of
/// failing every later read.
fn with_expanded_folders(
    mut files: Vec<repository_widget::RepositoryFile>,
    expanded: &[PathBuf],
    cancellation: &CancellationToken,
    mut list: impl FnMut(&Path) -> Result<Vec<repository_widget::RepositoryFile>, String>,
) -> Result<Vec<repository_widget::RepositoryFile>, String> {
    let mut expanded = expanded.iter().collect::<Vec<_>>();
    expanded.sort_by_key(|path| path.components().count());
    let mut shown = files
        .iter()
        .filter(|file| file.directory)
        .map(|file| file.path.clone())
        .collect::<std::collections::HashSet<_>>();
    for path in expanded {
        if cancellation.is_cancelled() {
            return Err("folder read cancelled".into());
        }
        if !shown.contains(path.as_path()) {
            continue;
        }
        let entries = list(path)?;
        shown.extend(
            entries
                .iter()
                .filter(|file| file.directory)
                .map(|file| file.path.clone()),
        );
        files.extend(entries);
    }
    Ok(files)
}

/// [`repository_widget::expand_ignored_directories`] for a device's
/// checkout. Links inside an ignored folder are listed, not followed, as on
/// this computer.
pub(super) fn expand_device_ignored_directories(
    root: &Path,
    files: &mut crate::repository::WorkingFiles,
    expanded: &[RepoPath],
    previous_errors: &std::collections::BTreeMap<RepoPath, String>,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    // Most reads have no open ignored folder, and so ask the device nothing.
    let mut folders = None;
    repository_widget::expand_listed_ignored_directories(
        files,
        expanded,
        previous_errors,
        cancellation,
        |relative| {
            let folders = match &mut folders {
                Some(folders) => folders,
                None => folders.insert(DeviceFolders::open()?),
            };
            folders.listing(root, relative, false)
        },
    )
}

/// The device files dialog's folder listing, read as the Files panel reads
/// one, so it is not limited to one reply's entries. Folders come first, as
/// the device lists them.
pub(super) fn device_folder_reply(
    operation: crate::device_service::Operation,
) -> Result<crate::device_service::Reply, String> {
    use crate::device_service::{Operation, Reply};
    let Operation::List { path } = operation else {
        return crate::device_service::request(operation);
    };
    let (path, mut entries) = DeviceFolders::open()?.entries(&path)?;
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Reply::Directory { path, entries })
}

/// What a read that builds `tree` may compare with: the snapshot `source` was
/// built from and its digest, unless its rows cannot stand for that read.
pub(super) fn kept_source(
    source: Option<&SourceControlModel>,
    tree: FileTree,
) -> (Option<Arc<RepositorySnapshot>>, Option<SnapshotDigest>) {
    source
        .filter(|source| source.stands_for(tree))
        .map_or((None, None), |source| {
            (
                source.source_snapshot().cloned(),
                source.source_digest().copied(),
            )
        })
}

/// What the worker makes of Git's answer before any rows are built: the
/// snapshot to build from with its digest, or, when nothing changed and
/// the panel's rows can stand, the answer to send back as is.
///
/// With Files shown, an unchanged answer still rebuilds from the kept
/// snapshot: Git's part stands, but the caller lists ignored folders again
/// from the filesystem, which the digest does not cover, so the kept
/// listing is cleared for it rather than carried over.
pub(super) fn snapshot_to_build(
    read: SnapshotRead,
    previous: Option<&RepositorySnapshot>,
    previous_digest: Option<SnapshotDigest>,
    tree: FileTree,
) -> Result<ControlFlow<SourceControlRead, (RepositorySnapshot, Option<SnapshotDigest>)>, String> {
    match read {
        SnapshotRead::Changed { snapshot, digest } => {
            Ok(ControlFlow::Continue((*snapshot, digest)))
        }
        SnapshotRead::Unchanged if tree == FileTree::Deferred => {
            Ok(ControlFlow::Break(SourceControlRead::Unchanged {
                digest: previous_digest,
            }))
        }
        SnapshotRead::Unchanged => {
            let mut snapshot = previous
                .cloned()
                .ok_or("an unchanged read has no snapshot to keep")?;
            snapshot.files.ignored.clear();
            snapshot.files.ignored_directories.clear();
            snapshot.files.ignored_directory_errors.clear();
            Ok(ControlFlow::Continue((snapshot, previous_digest)))
        }
    }
}

/// Compares a finished read with the snapshot the panel was built from and,
/// when they differ, builds the model that replaces it. It runs on the
/// reader's blocking thread, so a reload costs the UI thread only installing
/// the answer, however many files the worktree holds.
pub(super) fn source_control_read(
    key: ActiveWorktreeKey,
    previous: Option<&RepositorySnapshot>,
    snapshot: RepositorySnapshot,
    digest: Option<SnapshotDigest>,
    tree: FileTree,
) -> SourceControlRead {
    if previous == Some(&snapshot) {
        return SourceControlRead::Unchanged { digest };
    }
    let snapshot = Arc::new(snapshot);
    SourceControlRead::Changed(Box::new(
        SourceControlModel::build(key, &snapshot, tree).built_from(Arc::clone(&snapshot), digest),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{ChangeKind, ChangedPath, WorkingFiles};

    fn repo_path(path: &str) -> RepoPath {
        RepoPath::parse(path).unwrap()
    }

    /// An unchanged folder poll builds nothing on the window's thread.
    #[test]
    fn a_folder_read_that_lists_what_the_panel_shows_builds_nothing() {
        let key = ActiveWorktreeKey {
            project_id: crate::model::ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: "/notes".into(),
        };
        let files = || {
            repository_widget::FileMatches::listing(vec![repository_widget::RepositoryFile {
                path: "todo.md".into(),
                ..Default::default()
            }])
        };
        let built = folder_read(key.clone(), None, String::new(), Ok(files()))
            .unwrap()
            .expect("a first read builds the panel");
        let listing = built.folder_listing().unwrap();
        assert!(
            folder_read(key.clone(), Some(listing), String::new(), Ok(files()))
                .unwrap()
                .is_none()
        );
        // A filter's answer is a different listing, even of the same files.
        let searched = folder_read(key, Some(listing), "todo".into(), Ok(files()))
            .unwrap()
            .expect("a filter builds its own panel");
        assert!(matches!(
            searched.file_search,
            crate::sidebar::FileSearch::Ready { ref query, .. } if query == "todo"
        ));
        // How far a search reached is part of what it found: the same
        // matches from a search that stopped early are a different panel,
        // which says so.
        let stopped = repository_widget::FileMatches {
            coverage: repository_widget::SearchCoverage {
                stopped: Some(repository_widget::SearchStop::Folders(500)),
                skipped_folders: false,
            },
            ..files()
        };
        let searched_listing = searched.folder_listing().unwrap();
        let partial = folder_read(
            searched.key.clone(),
            Some(searched_listing),
            "todo".into(),
            Ok(stopped),
        )
        .unwrap()
        .expect("a search that stopped early builds its own panel");
        assert!(matches!(
            partial.file_search,
            crate::sidebar::FileSearch::Ready {
                hidden: 0,
                coverage: repository_widget::SearchCoverage {
                    stopped: Some(repository_widget::SearchStop::Folders(500)),
                    skipped_folders: false,
                },
                ..
            }
        ));
    }

    /// An open folder removed while it was open closes rather than failing
    /// every later read, and a nested open folder is read after its parent.
    #[test]
    fn a_removed_open_folder_closes_instead_of_failing_the_read() {
        let entry = |path: &str, directory| repository_widget::RepositoryFile {
            path: path.into(),
            directory,
            ..Default::default()
        };
        let top = vec![entry("docs", true), entry("todo.md", false)];
        let expanded = [
            PathBuf::from("docs/guides"),
            PathBuf::from("gone"),
            PathBuf::from("docs"),
        ];
        let mut listed = Vec::new();
        let files = with_expanded_folders(top, &expanded, &CancellationToken::new(), |path| {
            listed.push(path.to_path_buf());
            match path.to_str().unwrap() {
                "docs" => Ok(vec![entry("docs/guides", true)]),
                "docs/guides" => Ok(vec![entry("docs/guides/start.md", false)]),
                other => Err(format!("{other} is gone")),
            }
        })
        .unwrap();
        assert_eq!(
            listed,
            [PathBuf::from("docs"), PathBuf::from("docs/guides")]
        );
        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>(),
            [
                Path::new("docs"),
                Path::new("todo.md"),
                Path::new("docs/guides"),
                Path::new("docs/guides/start.md"),
            ]
        );
    }

    fn unstaged(path: &str) -> ChangedPath {
        ChangedPath {
            path: repo_path(path),
            old_path: None,
            area: ChangeArea::Unstaged,
            kind: ChangeKind::Modified,
            conflict: None,
            submodule: false,
            added_lines: None,
            removed_lines: None,
            index_oid: None,
            link: Some(false),
        }
    }

    /// A worktree with one modified file and an ignored `build` folder.
    fn snapshot() -> RepositorySnapshot {
        RepositorySnapshot {
            status: StatusSnapshot {
                entries: vec![unstaged("src/main.rs")],
                ..StatusSnapshot::default()
            },
            files: WorkingFiles {
                paths: vec![repo_path("README.md"), repo_path("src/main.rs")],
                tracked_count: 2,
                ignored_directories: vec![repo_path("build")],
                ..WorkingFiles::default()
            },
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        }
    }

    /// The same worktree with the expanded `build` folder unreadable.
    fn unreadable_build() -> RepositorySnapshot {
        let mut snapshot = snapshot();
        snapshot
            .files
            .ignored_directory_errors
            .insert(repo_path("build"), "Permission denied".into());
        snapshot
    }

    fn bound() -> (Cagents, ActiveWorktreeKey) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let key = ActiveWorktreeKey {
            project_id: crate::model::ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: "/repo".into(),
        };
        app.sidebar_model.source_control = Some(SourceControlModel::loading(key.clone()));
        (app, key)
    }

    fn source(app: &Cagents) -> &SourceControlModel {
        app.sidebar_model.source_control.as_ref().unwrap()
    }

    fn bound_checkout() -> (Cagents, ActiveWorktreeKey, tempfile::TempDir) {
        let (mut app, mut key) = bound();
        let checkout = tempfile::tempdir().unwrap();
        key.canonical_path = checkout.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&key.canonical_path)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        let file = key.canonical_path.join("example.txt");
        std::fs::write(&file, "committed\n").unwrap();
        git(&["add", "example.txt"]);
        git(&["commit", "-qm", "Initial commit"]);
        // A branch off the remote's default, so it has a Branch view to
        // compare: the base itself has none.
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["checkout", "-qb", "feature"]);
        std::fs::write(file, "edited\n").unwrap();
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                key.project_id,
                crate::repository::RepositoryId::new(),
                "Checkout".into(),
                key.canonical_path.join(".git"),
                vec![sidebar::test_support::panel_worktree(&key, "feature")],
                Vec::new(),
            )],
        )
        .with_source_control(Some(SourceControlModel::loading(key.clone())));
        assert!(
            app.sidebar_state
                .sync_active_worktree(&app.sidebar_model, &sidebar::test_support::focus_on(&key))
        );
        (app, key, checkout)
    }

    async fn task_message(task: Task<Message>) -> Message {
        use iced::futures::StreamExt;

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = iced::runtime::task::into_stream(task).expect("read task");
            let action = stream.next().await.expect("one reply");
            assert!(stream.next().await.is_none());
            let iced::runtime::Action::Output(cosmic::Action::App(message)) = action else {
                panic!("expected an application message");
            };
            message
        })
        .await
        .expect("repository read finished")
    }

    async fn reload_reply(
        task: Task<Message>,
        key: &ActiveWorktreeKey,
    ) -> (u64, SourceControlRead) {
        let Message::SourceControlLoaded {
            key: read_key,
            request,
            result,
        } = task_message(task).await
        else {
            panic!("expected a source-control reply");
        };
        assert_eq!(&read_key, key);
        (request, result.expect("read the checkout"))
    }

    #[tokio::test]
    async fn unchanged_reload_keeps_the_rows_and_refreshes_worktree_status_and_branch() {
        let (mut app, key, _checkout) = bound_checkout();
        let (request, read) = reload_reply(app.reload_source_control(&key), &key).await;
        assert_eq!(changed_rows(&read), 1);
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        app.branch_ui.retain_only(&HashSet::new());

        let model = app.sidebar_model.source_control.as_mut().unwrap();
        // Without a kept digest, the worker has to compare the actual read
        // with the snapshot captured when the reload starts.
        model.read_unchanged(None);
        model.branch_changes = sidebar::BranchChanges::Unavailable("Waiting for a branch read");
        let snapshot = Arc::clone(model.source_snapshot().unwrap());
        assert!(snapshot.status.dirty.is_dirty());
        let rows = model.group(ChangeArea::Unstaged).unwrap().rows().as_ptr();
        app.sidebar_model.projects[0].worktrees[0].apply_status(&StatusSnapshot::default());
        assert_eq!(
            app.sidebar_model.projects[0].worktrees[0].dirty,
            Some(StatusSnapshot::default().dirty)
        );

        let task = app.reload_source_control(&key);
        assert_eq!(source(&app).progress_label(), Some("Refreshing…"));
        let (request, read) = reload_reply(task, &key).await;
        assert!(matches!(read, SourceControlRead::Unchanged { .. }));
        let ControlFlow::Continue(branch) = app.source_control_loaded(key, request, Ok(read))
        else {
            panic!("current reply should refresh the branch");
        };
        assert_eq!(source(&app).progress_label(), None);
        assert!(Arc::ptr_eq(
            source(&app).source_snapshot().unwrap(),
            &snapshot
        ));
        assert_eq!(
            source(&app)
                .group(ChangeArea::Unstaged)
                .unwrap()
                .rows()
                .as_ptr(),
            rows
        );
        assert_eq!(
            app.sidebar_model.projects[0].worktrees[0].dirty.as_ref(),
            Some(&snapshot.status.dirty)
        );
        assert!(matches!(
            source(&app).branch_changes,
            sidebar::BranchChanges::Loading(_)
        ));
        let Message::BranchUi(result) = task_message(branch).await else {
            panic!("expected a branch comparison reply");
        };
        drop(app.update_branch_ui(result));
        assert!(matches!(
            source(&app).branch_changes,
            sidebar::BranchChanges::Ready(_)
        ));
    }

    #[tokio::test]
    async fn an_unchanged_reply_cannot_finish_a_newer_reload() {
        let (mut app, key, _checkout) = bound_checkout();
        let (request, read) = reload_reply(app.reload_source_control(&key), &key).await;
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        let (older, unchanged) = reload_reply(app.reload_source_control(&key), &key).await;
        assert!(matches!(unchanged, SourceControlRead::Unchanged { .. }));

        std::fs::write(key.canonical_path.join("example.txt"), "committed\n").unwrap();
        let newer = app.reload_source_control(&key);
        assert_ne!(app.refresh_ui.source_generation, older);
        assert!(matches!(
            app.source_control_loaded(key.clone(), older, Ok(unchanged)),
            ControlFlow::Break(_)
        ));
        assert_eq!(source(&app).progress_label(), Some("Refreshing…"));
        assert!(app.refresh_ui.source_cancel.is_some());

        let (request, read) = reload_reply(newer, &key).await;
        assert_eq!(changed_rows(&read), 0);
        drop(app.source_control_loaded(key, request, Ok(read)));
        assert_eq!(source(&app).progress_label(), None);
    }

    /// What the worker makes of `read` for a panel showing Files.
    fn worker_read(
        key: &ActiveWorktreeKey,
        previous: Option<&RepositorySnapshot>,
        read: RepositorySnapshot,
    ) -> SourceControlRead {
        source_control_read(key.clone(), previous, read, None, FileTree::Built)
    }

    fn changed_rows(read: &SourceControlRead) -> usize {
        match read {
            SourceControlRead::Changed(model) => {
                model.source_snapshot().unwrap().status.entries.len()
            }
            SourceControlRead::Unchanged { .. } => panic!("the read should have changed"),
        }
    }

    /// Starts a reload and answers it with what the worker would make of
    /// `read`, given the snapshot the panel held when the reload began.
    fn reload(app: &mut Cagents, key: &ActiveWorktreeKey, read: RepositorySnapshot) {
        let previous = source(app).source_snapshot().cloned();
        drop(app.reload_source_control(key));
        let request = app.refresh_ui.source_generation;
        let read = worker_read(key, previous.as_deref(), read);
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
    }

    #[test]
    fn source_control_reload_with_an_identical_snapshot_keeps_the_built_model() {
        let (mut app, key) = bound();
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(
            key.clone(),
            request,
            Ok(worker_read(&key, None, snapshot())),
        ));
        let first = Arc::clone(source(&app).source_snapshot().unwrap());
        // A rebuild allocates its rows while the model it replaces still
        // holds the old ones, so the same allocation shows none was built.
        let rows = |app: &Cagents| {
            source(app)
                .group(ChangeArea::Unstaged)
                .unwrap()
                .rows()
                .as_ptr()
        };
        let built = rows(&app);

        drop(app.reload_source_control(&key));
        assert_eq!(source(&app).progress_label(), Some("Refreshing…"));
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(
            key.clone(),
            request,
            Ok(SourceControlRead::Unchanged { digest: None }),
        ));
        assert_eq!(source(&app).progress_label(), None);
        assert!(Arc::ptr_eq(source(&app).source_snapshot().unwrap(), &first));
        assert_eq!(rows(&app), built);

        let mut changed = snapshot();
        changed.status.entries.push(unstaged("src/lib.rs"));
        reload(&mut app, &key, changed);
        assert!(!Arc::ptr_eq(
            source(&app).source_snapshot().unwrap(),
            &first
        ));
        let unstaged = source(&app)
            .group(ChangeArea::Unstaged)
            .unwrap()
            .rows()
            .iter()
            .map(|row| row.entry.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            unstaged,
            [repo_path("src/main.rs"), repo_path("src/lib.rs")]
        );
    }

    #[test]
    fn source_control_worker_reports_unchanged_only_for_an_equal_snapshot() {
        let (_, key) = bound();
        let shown = snapshot();
        assert_eq!(changed_rows(&worker_read(&key, None, snapshot())), 1);
        assert!(matches!(
            worker_read(&key, Some(&shown), snapshot()),
            SourceControlRead::Unchanged { .. }
        ));
        let mut status = snapshot();
        status.status.entries.push(unstaged("src/lib.rs"));
        assert_eq!(changed_rows(&worker_read(&key, Some(&shown), status)), 2);
        let mut ignored = snapshot();
        ignored.files.ignored.push(repo_path("build/out.log"));
        assert!(matches!(
            worker_read(&key, Some(&shown), ignored),
            SourceControlRead::Changed(_)
        ));
    }

    /// Only a model built from a snapshot can be kept by an equal one; a
    /// folder listing or a failed read always takes the next answer.
    #[test]
    fn models_not_built_from_a_snapshot_never_match_a_read() {
        let (mut app, key) = bound();
        assert!(source(&app).source_snapshot().is_none());
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(key.clone(), request, Err("not a repository".into())));
        assert!(source(&app).source_snapshot().is_none());
        assert!(
            SourceControlModel::directory(key, &[repo_path("README.md")])
                .source_snapshot()
                .is_none()
        );
    }

    #[test]
    fn a_failed_read_keeps_the_rows_until_the_next_one() {
        let (mut app, key) = bound();
        reload(&mut app, &key, snapshot());
        let shown = source(&app).source_snapshot().unwrap().clone();
        drop(app.reload_source_control(&key));
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(key.clone(), request, Err("index.lock exists".into())));
        assert_eq!(source(&app).failure(), Some("index.lock exists"));
        assert!(!source(&app).is_reloading());
        assert!(Arc::ptr_eq(source(&app).source_snapshot().unwrap(), &shown));
        // The same rows again: they are kept, and no longer in doubt.
        reload(&mut app, &key, snapshot());
        assert_eq!(source(&app).failure(), None);
    }

    /// Retrying an unreadable ignored folder clears its error before the
    /// read. When that read fails the same way it is equal to the snapshot
    /// the panel was built from, and it must still put the error back.
    #[test]
    fn a_retried_ignored_folder_that_fails_again_still_shows_its_error() {
        let build = repo_path("build");
        let retries: [fn(&ActiveWorktreeKey) -> SidebarAction; 2] = [
            |key| SidebarAction::RefreshWorktree { key: key.clone() },
            |key| SidebarAction::ToggleDirectory {
                key: key.clone(),
                path: RepoPath::parse("build").unwrap(),
            },
        ];
        for retry in retries {
            let (mut app, key) = bound();
            reload(&mut app, &key, unreadable_build());
            assert!(source(&app).ignored_directory_errors().contains_key(&build));

            drop(app.update(Message::Sidebar(retry(&key))));
            assert!(!source(&app).ignored_directory_errors().contains_key(&build));
            let request = app.refresh_ui.source_generation;
            let read = worker_read(
                &key,
                source(&app).source_snapshot().map(|shown| &**shown),
                unreadable_build(),
            );
            assert!(matches!(read, SourceControlRead::Changed(_)));
            drop(app.source_control_loaded(key.clone(), request, Ok(read)));
            assert_eq!(
                source(&app)
                    .ignored_directory_errors()
                    .get(&build)
                    .map(String::as_str),
                Some("Permission denied"),
            );
        }
    }

    /// With only Changes showing, the reader leaves the Files tree unbuilt,
    /// and that model cannot stand for the read that showing Files starts,
    /// even when Git answers it identically.
    #[test]
    fn a_changes_only_read_defers_the_files_tree_until_files_is_shown() {
        let (mut app, key) = bound();
        let digest = Some(SnapshotDigest::fixture(1));
        let request = app.refresh_ui.source_generation;
        let read = source_control_read(key.clone(), None, snapshot(), digest, FileTree::Deferred);
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        let deferred = source(&app);
        assert!(deferred.files.is_empty());
        assert!(!deferred.files_built());
        assert!(deferred.stands_for(FileTree::Deferred));
        assert!(!deferred.stands_for(FileTree::Built));

        // The reader withholds the kept snapshot from a Files read, so an
        // equal answer is built rather than kept.
        let (kept, kept_digest) = kept_source(Some(deferred), FileTree::Built);
        assert_eq!((kept.as_ref(), kept_digest), (None, None));
        assert!(kept_source(Some(deferred), FileTree::Deferred).0.is_some());
        drop(app.reload_source_control(&key));
        let request = app.refresh_ui.source_generation;
        let read = source_control_read(
            key.clone(),
            kept.as_deref(),
            snapshot(),
            digest,
            FileTree::Built,
        );
        drop(app.source_control_loaded(key, request, Ok(read)));
        let built = source(&app);
        assert!(built.files_built());
        assert!(
            built
                .files
                .iter()
                .any(|row| row.path == repo_path("src/main.rs"))
        );
        assert!(built.stands_for(FileTree::Built) && built.stands_for(FileTree::Deferred));
        assert_eq!(built.source_digest(), digest.as_ref());
    }

    /// A touched but unedited file changes the digest and not the snapshot.
    /// The model keeps its rows and takes the new digest, or every later
    /// read would miss it and run in full.
    #[test]
    fn an_equal_read_with_a_new_digest_keeps_the_rows_and_takes_the_digest() {
        let (mut app, key) = bound();
        let request = app.refresh_ui.source_generation;
        let first = Some(SnapshotDigest::fixture(1));
        let read = source_control_read(key.clone(), None, snapshot(), first, FileTree::Deferred);
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        let shown = Arc::clone(source(&app).source_snapshot().unwrap());
        assert_eq!(source(&app).source_digest(), first.as_ref());

        let touched = Some(SnapshotDigest::fixture(2));
        drop(app.reload_source_control(&key));
        let request = app.refresh_ui.source_generation;
        let read = source_control_read(
            key.clone(),
            Some(&shown),
            snapshot(),
            touched,
            FileTree::Deferred,
        );
        assert!(matches!(read, SourceControlRead::Unchanged { .. }));
        drop(app.source_control_loaded(key, request, Ok(read)));
        assert!(Arc::ptr_eq(source(&app).source_snapshot().unwrap(), &shown));
        assert_eq!(source(&app).source_digest(), touched.as_ref());
    }

    /// Files can come into view without its own controls: here an
    /// inspector opens on a workspace section saved showing Files, over
    /// rows a Changes-only read built. Showing it reads the worktree again
    /// rather than leaving "Loading files…" with nothing loading, and a
    /// Changes-only read landing while Files shows does the same.
    #[test]
    fn files_shown_over_a_deferred_tree_reads_the_worktree_for_it() {
        use super::super::context_sections::{Section, WorkspaceView};

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.context_sections.workspace_view = WorkspaceView::Files;
        app.context_sections.set_open(Section::Workspace, true);
        drop(app.rebind_source_control());
        let key = app.sidebar_state.active_worktree().cloned().expect("bound");
        app.cancel_source_read();
        let deferred = |key: &ActiveWorktreeKey| {
            let snapshot = Arc::new(snapshot());
            SourceControlModel::build(key.clone(), &snapshot, FileTree::Deferred)
                .built_from(snapshot, Some(SnapshotDigest::fixture(1)))
        };
        app.sidebar_model.source_control = Some(deferred(&key));
        assert_eq!(app.workspace_view_shown(), None);
        // Nothing reads for Files while it is out of view.
        drop(app.rebind_source_control());
        assert!(app.refresh_ui.source_cancel.is_none());

        drop(app.update(Message::TogglePaneInspector(card)));
        app.settle_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.workspace_view_shown(), Some(WorkspaceView::Files));
        assert!(
            app.refresh_ui.source_cancel.is_some(),
            "showing Files reads"
        );
        // The rows stay up while the read builds the tree.
        assert!(
            source(&app).source_snapshot().is_some() && source(&app).progress_label().is_some()
        );
        let request = app.refresh_ui.source_generation;
        drop(app.rebind_source_control());
        assert_eq!(
            app.refresh_ui.source_generation, request,
            "a running read is not restarted"
        );

        // A Changes-only read that was already running lands deferred.
        let read = source_control_read(key.clone(), None, snapshot(), None, FileTree::Deferred);
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        assert!(
            app.refresh_ui.source_cancel.is_some(),
            "its landing reads for Files"
        );
        assert_ne!(app.refresh_ui.source_generation, request);

        // Once a read builds the tree, nothing more is asked.
        let request = app.refresh_ui.source_generation;
        let read = source_control_read(key.clone(), None, snapshot(), None, FileTree::Built);
        drop(app.source_control_loaded(key, request, Ok(read)));
        assert!(source(&app).files_built());
        assert!(app.refresh_ui.source_cancel.is_none());
        drop(app.rebind_source_control());
        assert!(app.refresh_ui.source_cancel.is_none());
    }

    /// The base branch shows its history in place of the Branch view it isn't
    /// offered. An open inspector loads that as it does a chosen History,
    /// rather than saying nobody has.
    #[test]
    fn a_clean_base_branch_loads_the_history_it_shows() {
        use super::super::context_sections::{Section, WorkspaceView};

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.context_sections.workspace_view = WorkspaceView::SourceControl;
        app.context_sections.set_open(Section::Workspace, true);
        drop(app.rebind_source_control());
        let key = app.sidebar_state.active_worktree().cloned().expect("bound");
        app.cancel_source_read();
        let clean = |branch| {
            let mut snapshot = snapshot();
            snapshot.status.entries.clear();
            let mut source = SourceControlModel::ready(key.clone(), &snapshot);
            source.head_oid = Some("1".repeat(40).into());
            source.branch_changes = branch;
            source
        };
        app.sidebar_state.apply(&SidebarAction::SetChangesTab {
            key: key.clone(),
            tab: sidebar::ChangesTab::Branch,
        });
        app.sidebar_model.source_control = Some(clean(sidebar::BranchChanges::OnBase));
        drop(app.rebind_source_control());
        assert!(
            !source(&app).history_requested(),
            "nothing is loaded for a closed inspector"
        );

        drop(app.update(Message::TogglePaneInspector(card)));
        app.settle_pane_inspectors();
        drop(app.rebind_source_control());
        assert!(source(&app).history_requested());

        // A Branch view with something to say stays, and loads no history.
        app.sidebar_model.source_control = Some(clean(sidebar::BranchChanges::Unavailable(
            "Waiting for a branch read",
        )));
        drop(app.rebind_source_control());
        assert!(!source(&app).history_requested());
    }

    /// Only the panel reads what a read of it found, so the workspace is
    /// projected again only when the worktree's own row changed. Whatever the
    /// new rows still have to load is asked for either way.
    #[test]
    fn a_read_projects_the_workspace_only_when_the_worktrees_row_changed() {
        use super::super::terminal_output_tests::projections;

        // Or the check's own projection would ask for the history first.
        super::super::projection_oracle::disable_settling();
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.open_pane_inspector_now(card);
        drop(app.project_workspace(false));
        let key = app.sidebar_state.active_worktree().cloned().expect("bound");
        let read = |app: &mut Cagents, snapshot: &RepositorySnapshot| {
            let before = projections();
            drop(app.update(Message::SourceControlLoaded {
                key: key.clone(),
                request: app.refresh_ui.source_generation,
                result: Ok(source_control_read(
                    key.clone(),
                    None,
                    snapshot.clone(),
                    None,
                    FileTree::Deferred,
                )),
            }));
            projections() - before
        };
        let mut found = sidebar::test_support::snapshot();
        assert_eq!(read(&mut app, &found), 1, "the row had no counts yet");

        found.status.entries.truncate(1);
        assert_eq!(read(&mut app, &found), 0);
        assert_eq!(
            source(&app)
                .source_snapshot()
                .map(|snapshot| snapshot.status.entries.len()),
            Some(1)
        );

        app.sidebar_state.apply(&SidebarAction::SetChangesTab {
            key: key.clone(),
            tab: sidebar::ChangesTab::History,
        });
        assert!(!source(&app).history_requested());
        assert_eq!(read(&mut app, &found), 0);
        assert!(source(&app).history_requested());

        found.status.dirty.unstaged += 1;
        assert_eq!(read(&mut app, &found), 1);
    }

    /// An unchanged answer stands as is for Changes. For Files it rebuilds
    /// from the kept snapshot with the ignored listing cleared, because the
    /// worker lists ignored folders again and the digest never covered
    /// them; a stale listing or error must not survive into the new rows.
    #[test]
    fn an_unchanged_answer_for_files_relists_ignored_folders() {
        let kept = unreadable_build();
        let digest = Some(SnapshotDigest::fixture(3));

        match snapshot_to_build(
            SnapshotRead::Unchanged,
            Some(&kept),
            digest,
            FileTree::Deferred,
        ) {
            Ok(ControlFlow::Break(SourceControlRead::Unchanged { digest: answered })) => {
                assert_eq!(answered, digest);
            }
            _ => panic!("an unchanged Changes read keeps the rows"),
        }

        let Ok(ControlFlow::Continue((rebuilt, answered))) = snapshot_to_build(
            SnapshotRead::Unchanged,
            Some(&kept),
            digest,
            FileTree::Built,
        ) else {
            panic!("an unchanged Files read rebuilds from the kept snapshot");
        };
        assert_eq!(answered, digest);
        assert_eq!(rebuilt.status, kept.status);
        assert_eq!(rebuilt.files.paths, kept.files.paths);
        assert!(rebuilt.files.ignored.is_empty());
        assert!(rebuilt.files.ignored_directories.is_empty());
        assert!(rebuilt.files.ignored_directory_errors.is_empty());

        assert!(snapshot_to_build(SnapshotRead::Unchanged, None, digest, FileTree::Built).is_err());

        let changed = SnapshotRead::Changed {
            snapshot: Box::new(snapshot()),
            digest: Some(SnapshotDigest::fixture(4)),
        };
        let Ok(ControlFlow::Continue((read, answered))) =
            snapshot_to_build(changed, Some(&kept), digest, FileTree::Deferred)
        else {
            panic!("a changed read builds");
        };
        assert_eq!(answered, Some(SnapshotDigest::fixture(4)));
        assert_eq!(
            read.files.ignored_directories,
            snapshot().files.ignored_directories
        );
    }

    #[test]
    fn demoting_loading_or_reloading_primary_marks_secondary_dirty_and_promotion_preserves_reload()
    {
        let mut sources = InspectorSources::default();
        let key_a = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/wt-a"),
        };
        let key_b = ActiveWorktreeKey {
            project_id: key_a.project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/wt-b"),
        };

        // Demoting a still-loading primary must mark the secondary entry dirty so
        // `sync_inspector_sources` restarts a read rather than leaving it stuck.
        sources.store_demoted(
            key_a.clone(),
            SourceControlModel::loading(key_a.clone()),
            false,
        );
        assert!(sources.entries[&key_a].dirty);

        // Demoting a ready primary whose background snapshot read was in flight
        // must also mark the secondary entry dirty so the read is retried.
        let mut ready_a = SourceControlModel::ready(key_a.clone(), &snapshot());
        ready_a.set_reloading(false);
        sources.store_demoted(key_a.clone(), ready_a, true);
        assert!(sources.entries[&key_a].dirty);

        // Promoting a ready secondary entry that had a dirty flag or in-flight read
        // must tell `rebind_source_control` that a reload is required.
        let mut ready = SourceControlModel::ready(key_b.clone(), &snapshot());
        ready.set_reloading(false);
        sources.store_demoted(key_b.clone(), ready, false);
        assert!(!sources.entries[&key_b].dirty);
        sources.entries.get_mut(&key_b).unwrap().dirty = true;
        let (_, needs_reload) = sources.take_model(&key_b).expect("promoted");
        assert!(needs_reload);
    }

    /// The fold is one for the window, so what a worktree in another pane
    /// lists has to follow it too.
    #[test]
    fn folding_untracked_rereads_every_worktree_shown() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let (bound, other) = (
            sidebar::test_support::main_key(),
            sidebar::test_support::fix_key(),
        );
        assert!(app.source_control_is_bound(&bound));
        let read = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            other.clone(),
            SecondarySource {
                model: SourceControlModel::ready(other.clone(), &snapshot()),
                generation: read,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );
        for pressed in [bound, other.clone()] {
            let before = (
                app.refresh_ui.source_generation,
                app.inspector_sources.entries[&other].generation,
            );
            drop(app.update_sidebar(SidebarAction::ToggleSection {
                key: pressed,
                section: PanelSection::Untracked,
            }));
            assert_ne!(app.refresh_ui.source_generation, before.0);
            assert_ne!(app.inspector_sources.entries[&other].generation, before.1);
        }
    }

    /// Demoting a model into an open secondary inspector keeps its in-flight
    /// history page intact because history page generations are tracked per
    /// worktree until the worktree is evicted.
    #[test]
    fn demoting_a_model_preserves_inflight_history_page() {
        let mut sources = InspectorSources::default();
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/wt"),
        };
        let mut first = SourceControlModel::ready(key.clone(), &snapshot());
        first.mark_history_requested();
        sources.store_demoted(key.clone(), first, false);
        let model = &sources.entries[&key].model;
        assert!(model.history_loading && model.history_requested());
    }

    async fn task_messages(task: Task<Message>) -> Vec<Message> {
        use iced::futures::StreamExt;

        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut messages = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    messages.push(message);
                }
            }
            messages
        })
        .await
        .expect("tasks finished")
    }

    fn read_worktree_snapshot(key: &ActiveWorktreeKey) -> SourceControlRead {
        let options = crate::repository::SnapshotOptions {
            untracked_changes: false,
            untracked_files: false,
        };
        let (read, _) = cagents_source_control::answer_repository(
            RepositoryRequest::Snapshot {
                worktree: key.canonical_path.clone(),
                options,
                previous: None,
                files: true,
                ignored: false,
            },
            &CancellationToken::default(),
        )
        .unwrap()
        .into_browsing_snapshot()
        .unwrap();
        let SnapshotRead::Changed { snapshot, digest } = read else {
            panic!("expected changed snapshot");
        };
        source_control_read(key.clone(), None, *snapshot, digest, FileTree::Deferred)
    }

    #[tokio::test]
    async fn secondary_inspector_loads_branch_comparison_and_on_base_state() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root_main = base.join("repo");
        std::fs::create_dir_all(&root_main).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&root_main, &["init", "-q", "-b", "main"]);
        std::fs::write(root_main.join("base.txt"), "base\n").unwrap();
        git(&root_main, &["add", "base.txt"]);
        git(&root_main, &["commit", "-qm", "Initial commit"]);
        git(
            &root_main,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            &root_main,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let root_a = base.join("wt-a");
        git(
            &root_main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature-a",
                root_a.to_str().unwrap(),
            ],
        );
        std::fs::write(root_a.join("a.txt"), "a\n").unwrap();
        git(&root_a, &["add", "a.txt"]);
        git(&root_a, &["commit", "-qm", "Feature A commit"]);

        let root_b = base.join("wt-b");
        git(
            &root_main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature-b",
                root_b.to_str().unwrap(),
            ],
        );
        std::fs::write(root_b.join("feature.txt"), "b\n").unwrap();
        git(&root_b, &["add", "feature.txt"]);
        git(&root_b, &["commit", "-qm", "Feature B commit"]);

        let project_id = ProjectId::new();
        let key_main = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: root_main.clone(),
        };
        let key_a = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: root_a,
        };
        let key_b = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: root_b,
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project_id,
                crate::repository::RepositoryId::new(),
                "Checkout".into(),
                root_main.join(".git"),
                vec![
                    sidebar::test_support::panel_worktree(&key_main, "main"),
                    sidebar::test_support::panel_worktree(&key_a, "feature-a"),
                    sidebar::test_support::panel_worktree(&key_b, "feature-b"),
                ],
                Vec::new(),
            )],
        )
        .with_source_control(Some(SourceControlModel::loading(key_a.clone())));
        assert!(
            app.sidebar_state
                .sync_active_worktree(&app.sidebar_model, &sidebar::test_support::focus_on(&key_a))
        );
        let req_b = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            key_b.clone(),
            SecondarySource {
                model: SourceControlModel::loading(key_b.clone()),
                generation: req_b,
                cancel: Some(CancellationToken::default()),
                dirty: false,
                read_for: None,
            },
        );
        let req_main = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            key_main.clone(),
            SecondarySource {
                model: SourceControlModel::loading(key_main.clone()),
                generation: req_main,
                cancel: Some(CancellationToken::default()),
                dirty: false,
                read_for: None,
            },
        );
        app.sidebar_state
            .set_secondary_worktrees(HashSet::from([key_b.clone(), key_main.clone()]));

        // Loading secondary worktree B's snapshot must start its branch
        // comparison without disturbing primary worktree A.
        let read_b = read_worktree_snapshot(&key_b);
        let ControlFlow::Continue(task_b) =
            app.secondary_source_control_loaded(key_b.clone(), req_b, Ok(read_b))
        else {
            panic!("secondary snapshot should continue with branch comparison");
        };
        assert!(matches!(
            app.inspector_sources.entries[&key_b].model.branch_changes,
            sidebar::BranchChanges::Loading(_)
        ));
        assert!(app.branch_ui.is_pending(&key_b));

        // Loading primary worktree A concurrently must NOT cancel secondary B's
        // in-flight branch comparison.
        let req_a = app.refresh_ui.source_generation;
        let read_a = read_worktree_snapshot(&key_a);
        let ControlFlow::Continue(task_a) =
            app.source_control_loaded(key_a.clone(), req_a, Ok(read_a))
        else {
            panic!("primary snapshot should continue with branch comparison");
        };
        assert!(app.branch_ui.is_pending(&key_a));
        assert!(app.branch_ui.is_pending(&key_b));

        for message in task_messages(task_b).await {
            if let Message::BranchUi(action) = message {
                drop(app.update_branch_ui(action));
            }
        }
        match &app.inspector_sources.entries[&key_b].model.branch_changes {
            sidebar::BranchChanges::Ready(branch) => {
                assert!(
                    branch
                        .rows
                        .iter()
                        .any(|row| row.entry.path == repo_path("feature.txt")),
                    "secondary Branch tab must list committed files on the secondary branch"
                );
            }
            other => panic!("expected secondary branch comparison Ready, got {other:?}"),
        }

        for message in task_messages(task_a).await {
            if let Message::BranchUi(action) = message {
                drop(app.update_branch_ui(action));
            }
        }
        assert!(matches!(
            source(&app).branch_changes,
            sidebar::BranchChanges::Ready(_)
        ));

        // A secondary worktree checked out on the base branch resolves to OnBase.
        let read_main = read_worktree_snapshot(&key_main);
        let ControlFlow::Continue(_) =
            app.secondary_source_control_loaded(key_main.clone(), req_main, Ok(read_main))
        else {
            panic!("base secondary snapshot should continue");
        };
        assert!(matches!(
            app.inspector_sources.entries[&key_main]
                .model
                .branch_changes,
            sidebar::BranchChanges::OnBase
        ));
    }

    #[tokio::test]
    async fn promoting_and_demoting_inspectors_preserves_branch_amend_and_history() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root_main = base.join("repo");
        std::fs::create_dir_all(&root_main).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&root_main, &["init", "-q", "-b", "main"]);
        std::fs::write(root_main.join("base.txt"), "base\n").unwrap();
        git(&root_main, &["add", "base.txt"]);
        git(&root_main, &["commit", "-qm", "Initial commit"]);
        git(
            &root_main,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            &root_main,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let root_a = base.join("wt-a");
        git(
            &root_main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature-a",
                root_a.to_str().unwrap(),
            ],
        );
        std::fs::write(root_a.join("a.txt"), "a\n").unwrap();
        git(&root_a, &["add", "a.txt"]);
        git(&root_a, &["commit", "-qm", "Feature A commit"]);
        // Leave WT A dirty so it settles on Changes while clean WT B settles on Branch.
        std::fs::write(root_a.join("a.txt"), "a edited\n").unwrap();

        let root_b = base.join("wt-b");
        git(
            &root_main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature-b",
                root_b.to_str().unwrap(),
            ],
        );
        std::fs::write(root_b.join("b.txt"), "b\n").unwrap();
        git(&root_b, &["add", "b.txt"]);
        git(&root_b, &["commit", "-qm", "Feature B commit"]);

        let mut app = super::super::tests::context_inspector_test_app(false);
        let mut pane_a = super::super::tests::terminal_card_state();
        pane_a.width_fraction = 0.5;
        if let CardKind::Terminal(session) = &mut pane_a.kind {
            session.launch.working_directory = root_a.clone();
        }
        let pane_a_id = pane_a.id;

        let mut pane_b = super::super::tests::terminal_card_state();
        pane_b.width_fraction = 0.5;
        if let CardKind::Terminal(session) = &mut pane_b.kind {
            session.launch.working_directory = root_b.clone();
        }
        let pane_b_id = pane_b.id;

        super::super::tests::install_workspace(&mut app, [pane_a, pane_b], Some(pane_a_id));
        app.cards.insert(pane_a_id, CardRuntime::Loading);
        app.cards.insert(pane_b_id, CardRuntime::Loading);
        app.index_cards();
        drop(app.workspace.resize_viewport(1800.0));

        let project_id = ProjectId::new();
        let key_a = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: root_a,
        };
        let key_b = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: root_b,
        };
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project_id,
                crate::repository::RepositoryId::new(),
                "Checkout".into(),
                root_main.join(".git"),
                vec![
                    sidebar::test_support::panel_worktree(&key_a, "feature-a"),
                    sidebar::test_support::panel_worktree(&key_b, "feature-b"),
                ],
                Vec::new(),
            )],
        );

        app.context_sections
            .set_open(context_sections::Section::Workspace, true);
        app.open_pane_inspector_now(pane_a_id);
        app.open_pane_inspector_now(pane_b_id);
        drop(app.workspace.focus(pane_a_id));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
        assert!(app.inspector_sources.entries.contains_key(&key_b));

        // Load WT A (primary) snapshot, keeping WT A's branch comparison in flight.
        let req_a = app.refresh_ui.source_generation;
        let ControlFlow::Continue(task_a) =
            app.source_control_loaded(key_a.clone(), req_a, Ok(read_worktree_snapshot(&key_a)))
        else {
            panic!("primary load should continue");
        };
        let branch_msgs_a = task_messages(task_a).await;
        assert!(app.branch_ui.is_pending(&key_a));

        // Load WT B (secondary) snapshot and settle its branch comparison to Ready.
        let req_b = app.inspector_sources.entries[&key_b].generation;
        let ControlFlow::Continue(task_b) = app.secondary_source_control_loaded(
            key_b.clone(),
            req_b,
            Ok(read_worktree_snapshot(&key_b)),
        ) else {
            panic!("secondary load should continue");
        };
        for message in task_messages(task_b).await {
            if let Message::BranchUi(action) = message {
                drop(app.update_branch_ui(action));
            }
        }
        assert!(matches!(
            app.inspector_sources.entries[&key_b].model.branch_changes,
            sidebar::BranchChanges::Ready(_)
        ));

        // Start in-flight History page requests for both WT A and WT B.
        app.sidebar_state.apply(&SidebarAction::SetChangesTab {
            key: key_a.clone(),
            tab: sidebar::ChangesTab::History,
        });
        let history_msgs = task_messages(app.load_pending_history()).await;
        assert!(source(&app).history_loading);
        assert!(app.inspector_sources.entries[&key_b].model.history_loading);

        // Start an in-flight Amend read on WT A (primary), and leave WT B
        // (secondary) with an unread Amend draft so promotion must load it.
        app.sidebar_state.apply(&SidebarAction::AmendChanged {
            key: key_a.clone(),
            amend: true,
        });
        let amend_msgs_a = task_messages(app.load_amended_message(&key_a)).await;
        app.sidebar_state.apply(&SidebarAction::AmendChanged {
            key: key_b.clone(),
            amend: true,
        });
        let head_b = app.inspector_sources.entries[&key_b]
            .model
            .head_oid
            .as_deref()
            .unwrap()
            .to_owned();
        drop(app.load_amended_message(&key_b));
        app.sidebar_state.apply(&SidebarAction::AmendedMessageRead {
            key: key_b.clone(),
            head: head_b,
            message: None,
        });

        // Switch focus to Pane B: promote WT B -> primary, demote WT A -> secondary.
        drop(app.workspace.focus(pane_b_id));
        app.sync_pane_inspectors();
        let promote_task = app.rebind_source_control();
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_b));
        assert!(app.source_control_is_bound(&key_b));
        assert!(app.inspector_sources.entries.contains_key(&key_a));

        // Clean promoted WT B with branch commits settles onto Branch.
        assert_eq!(app.sidebar_state.changes_tab(), sidebar::ChangesTab::Branch);

        // Promoted WT B's unread Amend draft is loaded on promotion.
        for message in task_messages(promote_task).await {
            if let Message::Sidebar(action) = message {
                drop(app.update_sidebar(action));
            }
        }
        assert_eq!(
            app.sidebar_state.commit_message_for(&key_b),
            "Feature B commit"
        );

        // Demoted WT A's in-flight Amend read still lands into WT A's parked draft.
        for message in amend_msgs_a {
            if let Message::Sidebar(action) = message {
                drop(app.update_sidebar(action));
            }
        }
        assert_eq!(
            app.sidebar_state.commit_message_for(&key_a),
            "Feature A commit"
        );

        // Demoted WT A's in-flight branch comparison was NOT cancelled and lands
        // into WT A's secondary inspector.
        assert!(app.branch_ui.is_pending(&key_a));
        for message in branch_msgs_a {
            if let Message::BranchUi(action) = message {
                drop(app.update_branch_ui(action));
            }
        }
        assert!(matches!(
            app.inspector_sources.entries[&key_a].model.branch_changes,
            sidebar::BranchChanges::Ready(_)
        ));

        // Both in-flight history pages land after promote/demote.
        for message in history_msgs {
            if let Message::SourceControlHistory {
                generation,
                key,
                page,
                head,
                result,
            } = message
            {
                drop(app.source_control_history(generation, key, page, head, result));
            }
        }
        assert!(source(&app).history_loaded && !source(&app).history.is_empty());
        assert!(
            app.inspector_sources.entries[&key_a].model.history_loaded
                && !app.inspector_sources.entries[&key_a]
                    .model
                    .history
                    .is_empty()
        );

        // Start in-flight CommitFiles reads on both WT A (secondary) and WT B
        // (primary), then promote WT A back to primary and demote WT B.
        let oid_a = app.inspector_sources.entries[&key_a].model.history[0]
            .oid
            .clone();
        let oid_b = source(&app).history[0].oid.clone();
        let commit_msgs_a = task_messages(app.open_history_commit(key_a.clone(), oid_a)).await;
        let commit_msgs_b = task_messages(app.open_history_commit(key_b.clone(), oid_b)).await;

        drop(app.workspace.focus(pane_a_id));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
        assert!(app.inspector_sources.entries.contains_key(&key_b));

        for message in commit_msgs_a.into_iter().chain(commit_msgs_b) {
            if let Message::CommitUi(action) = message {
                drop(app.update_commit_ui(action));
            }
        }
        assert!(matches!(
            source(&app)
                .commit_changes
                .as_ref()
                .and_then(|changes| changes.result.as_ref()),
            Some(Ok(_))
        ));
        assert!(matches!(
            app.inspector_sources.entries[&key_b]
                .model
                .commit_changes
                .as_ref()
                .and_then(|changes| changes.result.as_ref()),
            Some(Ok(_))
        ));

        // Closing Pane B's inspector evicts WT B and drops its branch/history tracking.
        let evicted_page = app.history_ui.next_page_request_for(&key_b);
        assert!(app.history_ui.accepts_page_for(&key_b, evicted_page));
        drop(app.set_pane_inspector_open(pane_b_id, false));
        app.settle_pane_inspectors();
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert!(!app.inspector_sources.entries.contains_key(&key_b));
        assert!(!app.branch_ui.is_pending(&key_b));
        assert!(!app.history_ui.accepts_page_for(&key_b, evicted_page));
    }

    #[test]
    fn a_change_during_a_secondary_read_owes_it_another() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/wt-secondary"),
        };
        let cancel = CancellationToken::default();
        let req = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            key.clone(),
            SecondarySource {
                model: SourceControlModel::loading(key.clone()),
                generation: req,
                cancel: Some(cancel),
                // Simulate a git-watch event arriving while `req` was in flight.
                dirty: true,
                read_for: None,
            },
        );
        let handled = app.secondary_source_control_loaded(
            key.clone(),
            req,
            Ok(SourceControlRead::Changed(Box::new(
                SourceControlModel::ready(key.clone(), &snapshot()),
            ))),
        );
        assert!(matches!(handled, ControlFlow::Continue(_)));
        assert!(
            app.inspector_sources.entries[&key].cancel.is_none(),
            "saves without pause don't read back to back"
        );
        let due = app.refresh_ui.source_reload.due().expect("a read is owed");
        drop(app.update_refresh(refresh_ui::Action::SourceReload(due)));
        let entry = &app.inspector_sources.entries[&key];
        assert!(entry.generation > req && entry.cancel.is_some());
    }

    #[tokio::test]
    async fn switched_away_mutation_refreshes_mutated_worktree_sidebar_status() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root_a = base.join("repo");
        std::fs::create_dir_all(&root_a).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&root_a, &["init", "-q", "-b", "main"]);
        let file = root_a.join("example.txt");
        std::fs::write(&file, "committed\n").unwrap();
        git(&root_a, &["add", "example.txt"]);
        git(&root_a, &["commit", "-qm", "Initial commit"]);
        let root_b = base.join("wt-b");
        git(
            &root_a,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "other",
                root_b.to_str().unwrap(),
            ],
        );
        // Dirty worktree A so its sidebar row starts out dirty.
        std::fs::write(&file, "edited\n").unwrap();

        let service = RepositoryService::system("git");
        let cancel = CancellationToken::default();
        let repository = service.discover(&root_a, &cancel).unwrap();
        let worktrees: Vec<(WorktreeRecord, Option<StatusSnapshot>)> = service
            .list_worktrees(&repository.common_dir, &cancel)
            .unwrap()
            .into_iter()
            .map(|record| {
                let status = service
                    .status_with_untracked(&record.path, false, &cancel)
                    .unwrap();
                (record, Some(status))
            })
            .collect();
        let (record_a, status_a) = worktrees
            .iter()
            .find(|(record, _)| record.path == root_a)
            .cloned()
            .expect("worktree A");
        let (record_b, status_b) = worktrees
            .iter()
            .find(|(record, _)| record.path == root_b)
            .cloned()
            .expect("worktree B");
        assert!(status_a.as_ref().unwrap().dirty.is_dirty());
        assert!(!status_b.as_ref().unwrap().dirty.is_dirty());

        let project_id = ProjectId::new();
        let generation = 1;
        let key_a = ActiveWorktreeKey {
            project_id,
            worktree_id: record_a.id,
            canonical_path: record_a.path.clone(),
        };
        let key_b = ActiveWorktreeKey {
            project_id,
            worktree_id: record_b.id,
            canonical_path: record_b.path.clone(),
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.repository_load
            .generations
            .insert(project_id, generation);
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project_id,
                repository.id,
                "Checkout".into(),
                repository.common_dir.clone(),
                vec![
                    SidebarWorktree::from_repository(&record_a, status_a.as_ref()),
                    SidebarWorktree::from_repository(&record_b, status_b.as_ref()),
                ],
                Vec::new(),
            )],
        )
        .with_source_control(Some(SourceControlModel::loading(key_a.clone())));
        let loaded = LoadedRepository {
            project: ProjectState {
                id: project_id,
                generation,
                name: "Checkout".into(),
                repository: repository.common_dir.clone(),
                kind: ProjectKind::Git,
                existence: Existence::Open,
            },
            name_from_checkout: false,
            repository: Some(repository),
            primary: None,
            missing_checkout: None,
            worktrees,
            canonical_paths: HashMap::new(),
            github: GitHubAvailability::NotAssociated,
            review_binding: None,
            head_repositories: HashMap::new(),
        };
        app.observe_git_repository(&loaded, generation);
        let Message::GitUi(initial_read) = task_message(app.start_git_reads()).await else {
            panic!("expected initial git read");
        };
        drop(app.update_git(initial_read));
        assert_eq!(app.start_git_reads().units(), 0);
        assert!(
            app.sidebar_model
                .project(project_id)
                .unwrap()
                .worktrees
                .iter()
                .find(|row| row.id == key_a.worktree_id)
                .unwrap()
                .dirty
                .as_ref()
                .unwrap()
                .is_dirty(),
            "worktree A starts dirty in the sidebar"
        );

        // Start a commit in worktree A, finish the commit on disk, then switch
        // away to worktree B (with no secondary inspector on A) before
        // `source_control_mutated` settles.
        let operation = app
            .begin_mutation(&key_a, MutationKind::Commit, None)
            .unwrap();
        git(&root_a, &["add", "example.txt"]);
        git(&root_a, &["commit", "-qm", "Commit worktree A"]);
        app.sidebar_model.source_control = Some(SourceControlModel::loading(key_b.clone()));
        assert!(app.inspector_sources.entries.is_empty());
        assert!(!app.source_control_is_bound(&key_a));

        let ControlFlow::Continue(task) =
            app.source_control_mutated(key_a.clone(), operation, None, true)
        else {
            panic!("mutation settlement should continue");
        };
        let Message::GitUi(action) = task_message(task).await else {
            panic!("switched-away mutation must schedule a sidebar git refresh");
        };
        assert!(matches!(
            action,
            git_ui::Action::Read {
                project,
                generation: read_gen,
                ..
            } if project == project_id && read_gen == generation
        ));
        drop(app.update_git(action));

        let row_a = app
            .sidebar_model
            .project(project_id)
            .unwrap()
            .worktrees
            .iter()
            .find(|row| row.id == key_a.worktree_id)
            .unwrap();
        assert!(
            !row_a.dirty.as_ref().unwrap().is_dirty(),
            "worktree A's sidebar row must clear its dirty status after the off-screen commit"
        );
        assert!(app.source_control_is_bound(&key_b));

        // Dropping a stash does not alter checkout status or refs, so it must
        // not trigger a redundant sidebar git read when switched away.
        app.sidebar_model.source_control = Some(SourceControlModel::loading(key_a.clone()));
        let drop_op = app
            .begin_mutation(&key_a, MutationKind::DropStash, None)
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::loading(key_b.clone()));
        let ControlFlow::Continue(drop_task) =
            app.source_control_mutated(key_a, drop_op, None, false)
        else {
            panic!("drop stash settlement should continue");
        };
        assert_eq!(drop_task.units(), 0);
    }
}
