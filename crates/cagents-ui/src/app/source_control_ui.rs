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
/// How often it tries again after a read failed.
const DEVICE_SOURCE_READ_FAILED: Duration = Duration::from_secs(30);
/// How often it reads what a device reports the changes of, for what no
/// watcher sees, such as a new ignored file.
const DEVICE_SOURCE_READ_WATCHED: Duration = Duration::from_secs(5 * 60);
/// How many worktrees of other panes a device is asked for at once as they
/// fall due: all of them do when it comes back.
const DEVICE_SOURCE_READS: usize = 2;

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
}

pub(super) struct SecondarySource {
    pub(super) model: SourceControlModel,
    pub(super) generation: u64,
    pub(super) cancel: Option<CancellationToken>,
    pub(super) dirty: bool,
    /// The last read failed, so the rows may be older than they look.
    failed: bool,
    /// When a device is asked for it again though nothing reported a change.
    pub(super) read_at: Option<Instant>,
    poll: DeviceSourcePoll,
}

impl SecondarySource {
    fn new(model: SourceControlModel, dirty: bool) -> Self {
        Self {
            model,
            generation: 0,
            cancel: None,
            dirty,
            failed: false,
            read_at: None,
            poll: DeviceSourcePoll::default(),
        }
    }

    /// A read begins, which `cancel` ends.
    pub(super) fn read_started(&mut self, generation: u64, cancel: CancellationToken) {
        if let Some(previous) = self.cancel.replace(cancel) {
            previous.cancel();
        }
        self.generation = generation;
        self.dirty = false;
        self.read_at = None;
    }

    /// Its folder is searched at `at`, for a filter that no read begun until
    /// now is for. `generation` leaves the answer to one of those unheard.
    fn settle_search(&mut self, generation: u64, at: Instant) {
        if let Some(previous) = self.cancel.take() {
            previous.cancel();
        }
        self.generation = generation;
        self.dirty = false;
        self.model.set_reloading(true);
        self.poll = DeviceSourcePoll::default();
        self.read_at = Some(at);
    }

    /// Whether its folder's rows are for another filter than `query`, and
    /// nothing reads it again by `at`.
    fn owes_filter(&self, query: &str, at: Instant) -> bool {
        self.cancel.is_none()
            && self.read_at.is_none_or(|due| due > at)
            && filtered_otherwise(&self.model, query)
    }
}

/// Whether `source` shows what a folder project's filter found.
fn searched(source: &SourceControlModel) -> bool {
    source
        .folder_listing()
        .is_some_and(|listing| !listing.query.is_empty())
}

/// Whether `source` is read again when its device reports a change, which a
/// filter's results are not. Once the filter is cleared, a read under way is
/// of the whole folder, though the rows are still what the filter found.
pub(super) fn follows_changes(source: &SourceControlModel, reading: bool, query: &str) -> bool {
    !searched(source) || (reading && query.is_empty())
}

impl InspectorSources {
    /// When the first of them is next read from the device. None is while
    /// as many as may be are under way.
    pub(super) fn read_due(&self) -> Option<Instant> {
        if self.reads_left() == 0 {
            return None;
        }
        self.entries
            .values()
            .filter_map(|entry| entry.read_at)
            .min()
    }

    /// How many more may be read now.
    fn reads_left(&self) -> usize {
        let reading = self.entries.values().filter(|entry| entry.cancel.is_some());
        DEVICE_SOURCE_READS.saturating_sub(reading.count())
    }

    /// The device's files changed. The results of a folder's filter, `query`,
    /// stand all the same, as the bound folder's do.
    pub(super) fn mark_changed(&mut self, query: &str) {
        for entry in self.entries.values_mut() {
            if follows_changes(&entry.model, entry.cancel.is_some(), query) {
                entry.dirty = true;
            }
        }
    }

    pub(super) fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.next_generation
    }

    /// Takes the model of a pane the window is now bound to, with whether it
    /// must be read again and whether its last read failed.
    pub(super) fn take_model(
        &mut self,
        key: &ActiveWorktreeKey,
    ) -> Option<(SourceControlModel, bool, bool)> {
        let entry = self.entries.remove(key)?;
        let had_inflight = entry.cancel.is_some();
        if let Some(cancel) = entry.cancel {
            cancel.cancel();
        }
        let needs_reload = entry.dirty
            || entry.failed
            || had_inflight
            || matches!(entry.model.data_state, sidebar::SidebarDataState::Loading)
            || entry.model.is_reloading();
        Some((entry.model, needs_reload, entry.failed))
    }

    /// Keeps the model the window was bound to for another pane that shows
    /// it. `failed` says its last read did, though it may still have rows.
    pub(super) fn store_demoted(
        &mut self,
        key: ActiveWorktreeKey,
        model: SourceControlModel,
        failed: bool,
    ) {
        if let Some(existing) = self.entries.remove(&key)
            && let Some(cancel) = existing.cancel
        {
            cancel.cancel();
        }
        let dirty = failed
            || !matches!(model.data_state, sidebar::SidebarDataState::Ready)
            || model.is_reloading();
        let mut entry = SecondarySource::new(model, dirty);
        entry.failed = failed;
        if crate::device::is_remote() {
            entry.read_at = Some(Instant::now() + DEVICE_SOURCE_READ_FOCUSED);
        }
        self.entries.insert(key, entry);
    }

    pub(super) fn retain_only(&mut self, needed: &HashSet<ActiveWorktreeKey>) {
        let drop_keys: Vec<ActiveWorktreeKey> = self
            .entries
            .keys()
            .filter(|key| !needed.contains(*key))
            .cloned()
            .collect();
        for key in drop_keys {
            if let Some(entry) = self.entries.remove(&key)
                && let Some(cancel) = entry.cancel
            {
                cancel.cancel();
            }
        }
    }
}

/// Only idle polls build up a streak. An explicit read or activity during a
/// poll starts fresh even if the older answer arrives afterward.
#[derive(Default)]
pub(super) struct DeviceSourcePoll {
    unchanged: u32,
    observing: bool,
}

impl DeviceSourcePoll {
    pub(super) fn started(&mut self) {
        self.observing = true;
    }

    pub(super) fn finished(&mut self, changed: bool) {
        if changed {
            self.unchanged = 0;
        } else if self.observing {
            self.unchanged = (self.unchanged + 1).min(5);
        }
        self.observing = false;
    }

    pub(super) fn delay(&self, focused: bool) -> Duration {
        let base = if focused {
            DEVICE_SOURCE_READ_FOCUSED
        } else {
            DEVICE_SOURCE_READ_UNFOCUSED
        };
        (base * 2u32.pow(self.unchanged.saturating_sub(1))).min(DEVICE_SOURCE_READ_IDLE)
    }
}

impl Cagents {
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
        self.refresh_ui.source_failed = result.is_err();
        // Identical rows can still carry a new digest, such as when a file
        // that was already modified is edited again. Only a matching digest
        // proves a device poll found the checkout unchanged.
        let repository_changed = match &result {
            Ok(SourceControlRead::Unchanged {
                digest: Some(digest),
            }) => {
                self.sidebar_model
                    .source_control
                    .as_ref()
                    .and_then(SourceControlModel::source_digest)
                    != Some(digest)
            }
            _ => true,
        };
        self.refresh_ui
            .device_source_poll
            .finished(repository_changed);
        let model = match result {
            Ok(SourceControlRead::Changed(model)) => *model,
            Ok(SourceControlRead::Unchanged { digest }) => {
                let Some(source) = self.sidebar_model.source_control.as_mut() else {
                    return ControlFlow::Break(Task::none());
                };
                source.set_reloading(false);
                source.set_source_digest(digest);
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
                let branch = self.refresh_branch_changes(&snapshot);
                self.leave_empty_branch();
                let amended = self.load_amended_message(&key);
                return ControlFlow::Continue(Task::batch([
                    branch,
                    amended,
                    self.load_deferred_files(),
                ]));
            }
            Err(error) => {
                let shows_files = self.worktree_shows_files(&key);
                if let Some(source) = self
                    .sidebar_model
                    .source_control
                    .as_mut()
                    .filter(|source| outlasts_failed_read(source, shows_files))
                {
                    if let Some(notice) = keep_unrefreshed(source, &error) {
                        self.status = Some(notice);
                    }
                    return ControlFlow::Continue(self.schedule_device_source_read());
                }
                crate::ui_trace::forget("changes shown");
                self.replace_source_control(SourceControlModel::failed(key, error));
                self.cancel_branch_changes();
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
        // A worktree's first read decides which Git view it opens on.
        if let Some(source) = self.sidebar_model.source_control.as_ref() {
            self.sidebar_state.settle_changes_tab(source);
            self.sidebar_state.settle_pull_choice(source);
            self.sidebar_state.retain_picked_changes(source);
            self.sidebar_state.adopt_operation_message(source);
        }
        let branch = self.refresh_branch_changes(&snapshot);
        self.leave_empty_branch();
        let amended = self.load_amended_message(&key);
        ControlFlow::Continue(Task::batch([branch, amended, self.load_deferred_files()]))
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
    ///
    /// On this computer it also reads a folder project whose rows are for
    /// another filter, which a pane that shares it changed. From a device
    /// that waits out the typing.
    pub(super) fn load_deferred_files(&mut self) -> Task<Message> {
        let query = self.sidebar_state.files_query();
        if self.refresh_ui.source_cancel.is_none()
            && let Some(key) = self
                .sidebar_model
                .source_control
                .as_ref()
                .filter(|source| {
                    (!source.files_built()
                        || !crate::device::is_remote() && filtered_otherwise(source, query))
                        && self.worktree_shows_files(&source.key)
                })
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
    /// it does its Changes.
    pub(super) fn device_folder_read(&mut self, changed: bool) -> Task<Message> {
        if !crate::device::is_remote() {
            return Task::none();
        }
        self.refresh_ui
            .source_reload
            .read_finished(Instant::now(), changed);
        self.refresh_ui.device_source_poll.finished(changed);
        self.schedule_device_source_read()
    }

    /// Has the device report changes to the shown Changes or Files, and owes
    /// them another read for when it doesn't: soon at first, then less often
    /// while nothing changes, and rarely once it reports.
    pub(super) fn schedule_device_source_read(&mut self) -> Task<Message> {
        if !self.workspace_shown() {
            self.reset_device_source_poll();
            self.refresh_ui.source_reload.forget();
            self.refresh_ui.device_source_watch.release();
            return Task::none();
        }
        let watch = self.follow_device_sources();
        self.owe_device_source_read();
        watch
    }

    /// Unless a read or a change is under way that reads it anyway.
    fn owe_device_source_read(&mut self) {
        if self.refresh_ui.source_cancel.is_some() {
            return;
        }
        let Some(source) = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| !source.busy())
        else {
            return;
        };
        let due = self.refresh_ui.source_reload.due();
        // Every pane shares the filter, so another can have changed it.
        if filtered_otherwise(source, self.sidebar_state.files_query()) {
            let at = Instant::now() + DEVICE_FOLDER_SEARCH_SETTLE;
            if due.is_none_or(|due| due > at) {
                let key = source.key.clone();
                self.settle_device_folder_search(&key);
            }
            return;
        }
        if due.is_some() {
            return;
        }
        // A folder project's filter searches all of it. Its results stand
        // until the filter changes or the window regains focus rather than
        // being searched for again each time.
        let searched = searched(source);
        let wait = if self.refresh_ui.source_failed {
            DEVICE_SOURCE_READ_FAILED
        } else if searched {
            return;
        } else if self.refresh_ui.device_source_watch.reports() {
            DEVICE_SOURCE_READ_WATCHED
        } else {
            self.refresh_ui
                .device_source_poll
                .delay(self.refresh_ui.watching())
        };
        self.refresh_ui.source_reload.poll(Instant::now() + wait);
    }

    /// Searches a device's folder once typing in its filter pauses, so that
    /// it isn't kept searching for queries already replaced. The panel shows
    /// it is searching meanwhile.
    pub(super) fn settle_device_folder_search(&mut self, key: &ActiveWorktreeKey) {
        let at = Instant::now() + DEVICE_FOLDER_SEARCH_SETTLE;
        if !self.source_control_is_bound(key) {
            // A focused pane can show a folder other than its workspace's,
            // which stays the one the window is bound to.
            let generation = self.inspector_sources.next_generation();
            if let Some(entry) = self.inspector_sources.entries.get_mut(key) {
                entry.settle_search(generation, at);
            }
            return;
        }
        self.cancel_source_read();
        if let Some(source) = self.sidebar_model.source_control.as_mut() {
            source.set_reloading(true);
        }
        self.reset_device_source_poll();
        self.refresh_ui.source_reload.settle(at);
    }

    pub(super) fn reset_device_source_poll(&mut self) {
        self.refresh_ui.device_source_poll = DeviceSourcePoll::default();
    }

    /// Returning to a device window catches up immediately. Actions in
    /// Changes restore the normal interval, without delaying a sooner read
    /// or interrupting one in flight. The device coming back, or the computer
    /// waking, is as good as returning: a read that failed meanwhile may be
    /// long from its next turn.
    pub(super) fn device_source_activity(&mut self, returned: bool) {
        if !crate::device::is_remote() || !self.workspace_shown() {
            return;
        }
        self.reset_device_source_poll();
        let now = Instant::now();
        // While the device reports changes, what is shown is current or its
        // read is owed already, unless the last one failed.
        let reports = self.refresh_ui.device_source_watch.reports();
        if returned {
            for entry in self.inspector_sources.entries.values_mut() {
                if searched(&entry.model) && entry.cancel.is_none() {
                    // Nothing else reads a filter's results again.
                    entry.read_at = Some(now);
                } else if entry.failed || !reports {
                    entry.poll = DeviceSourcePoll::default();
                    entry.read_at = entry.read_at.map(|at| at.min(now));
                }
            }
        }
        // A folder's filter results are not polled, so nothing is owed to
        // bring forward: returning searches the device again.
        if returned
            && self.refresh_ui.source_cancel.is_none()
            && self
                .sidebar_model
                .source_control
                .as_ref()
                .is_some_and(searched)
        {
            self.refresh_ui.source_reload.poll(now);
        } else if reports && !(returned && self.refresh_ui.source_failed) {
            return;
        }
        let delay = if returned {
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
        if let Some(worktree) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter_mut()
                    .find(|worktree| worktree.id == key.worktree_id)
            })
        {
            worktree.apply_status(status);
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
        let fetched = kind == MutationKind::Fetch && report.is_none();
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
            | MutationKind::Abort
            | MutationKind::Continue
            | MutationKind::Skip
            | MutationKind::Stash
            | MutationKind::RestoreStash
            | MutationKind::DropStash => None,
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
        if fetched {
            // It may have found nothing, and then nothing else would change.
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                "Fetched the remote’s commits",
            ));
        } else if let Some(notice) = outran_cancel {
            self.status = Some(TransientNotice::warning(Raised::Asked, notice));
        }
        // Navigation does not cancel Git. Only this exact completion
        // releases the worktree, then the index is read afresh.
        if let Some(bound) = bound {
            refreshes.push(self.reload_source_control(&bound));
        }
        for key in secondary {
            refreshes.push(self.reload_secondary_source_control(&key));
        }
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

    /// Whether the last read of `key` failed. Rows it still shows are from
    /// an earlier one.
    pub(super) fn source_read_failed(&self, key: &ActiveWorktreeKey) -> bool {
        if self.source_control_is_bound(key) {
            self.refresh_ui.source_failed
        } else {
            self.inspector_sources
                .entries
                .get(key)
                .is_some_and(|entry| entry.failed)
        }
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

    /// Deduplicated set of worktree keys required by open, visible inspectors
    /// other than the window's primary bound worktree.
    pub(super) fn needed_secondary_inspector_keys(&self) -> HashSet<ActiveWorktreeKey> {
        self.secondary_inspector_keys(|_| true)
    }

    /// Those of them in panes that `shown` picks by where they are.
    fn secondary_inspector_keys(
        &self,
        shown: impl Fn(VisibilityClass) -> bool,
    ) -> HashSet<ActiveWorktreeKey> {
        let mut keys = HashSet::new();
        let primary = self.sidebar_state.active_worktree();
        for (card, class) in self.workspace.mounted_visibility() {
            if !shown(class)
                || !self.pane_inspectors.is_visible(card)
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

    /// Ensures every worktree shown by an open secondary inspector has one
    /// shared `SourceControlModel`, evicting worktrees no longer shown.
    pub(super) fn sync_inspector_sources(&mut self) -> Task<Message> {
        let needed = self.needed_secondary_inspector_keys();
        self.inspector_sources.retain_only(&needed);
        self.sidebar_state.set_secondary_worktrees(needed.clone());
        let mut tasks = Vec::new();
        let remote = crate::device::is_remote();
        if remote {
            tasks.push(self.reload_dirty_secondary_sources());
        }
        for key in needed {
            let folder = self.folder_scope(&key);
            let browse_files = self.worktree_shows_files(&key);
            let needs_start = match self.inspector_sources.entries.get(&key) {
                None => {
                    let mut source = if folder {
                        SourceControlModel::loading_folder(key.clone())
                    } else {
                        SourceControlModel::loading(key.clone())
                    };
                    show_mutation_in(
                        self.source_control_mutations.get(&key.canonical_path),
                        &mut source,
                    );
                    self.inspector_sources
                        .entries
                        .insert(key.clone(), SecondarySource::new(source, false));
                    true
                }
                Some(entry) => {
                    entry.cancel.is_none()
                        && (entry.dirty && !remote || (browse_files && !entry.model.files_built()))
                }
            };
            if needs_start {
                tasks.push(self.secondary_source_snapshot_task(key));
            } else if remote {
                // Every pane shares the filter, so another can have changed
                // it, and a filter's results are not otherwise read again.
                let at = Instant::now() + DEVICE_FOLDER_SEARCH_SETTLE;
                let query = self.sidebar_state.files_query();
                if self
                    .inspector_sources
                    .entries
                    .get(&key)
                    .is_some_and(|entry| entry.owes_filter(query, at))
                {
                    self.settle_device_folder_search(&key);
                }
            } else if self
                .inspector_sources
                .entries
                .get(&key)
                .is_some_and(|entry| {
                    entry.cancel.is_none()
                        && filtered_otherwise(&entry.model, self.sidebar_state.files_query())
                })
            {
                // As above, without the wait for typing to pause.
                tasks.push(self.reload_secondary_source_control(&key));
            }
        }
        Task::batch(tasks)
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

    /// Reads the other panes' worktrees that changed. A device is asked for
    /// a few at a time: one that comes back can report every one at once.
    pub(super) fn reload_dirty_secondary_sources(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            let now = Instant::now();
            let mut owed = false;
            for entry in self.inspector_sources.entries.values_mut() {
                // A mutation reads the worktree again when it finishes.
                if entry.dirty && entry.cancel.is_none() && !entry.model.busy() {
                    entry.read_at = Some(entry.read_at.map_or(now, |at| at.min(now)));
                    owed = true;
                }
            }
            return self
                .inspector_sources
                .read_due()
                .filter(|_| owed)
                .map_or_else(Task::none, |due| self.secondary_sources_due(due));
        }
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

    /// Reads the other panes' worktrees that the device is due to be asked
    /// for again, those in view first. The rest go as these are answered.
    pub(super) fn secondary_sources_due(&mut self, deadline: Instant) -> Task<Message> {
        // A read or a closed pane may have replaced what this wake was for.
        if self.inspector_sources.read_due() != Some(deadline) || !self.workspace_shown() {
            return Task::none();
        }
        let now = Instant::now().max(deadline);
        let mut due = Vec::new();
        for (key, entry) in &mut self.inspector_sources.entries {
            if entry.read_at.is_none_or(|at| at > now) {
                continue;
            }
            // A mutation reads the worktree again when it finishes.
            if entry.model.busy() {
                entry.read_at = Some(now + DEVICE_SOURCE_READ_FOCUSED);
                continue;
            }
            due.push((entry.read_at, key.clone()));
        }
        let in_view = self.secondary_inspector_keys(|class| class == VisibilityClass::Visible);
        due.sort_by_key(|(at, key)| (!in_view.contains(key), *at));
        due.truncate(self.inspector_sources.reads_left());
        for (_, key) in &due {
            if let Some(entry) = self.inspector_sources.entries.get_mut(key) {
                entry.poll.started();
            }
        }
        Task::batch(
            due.into_iter()
                .map(|(_, key)| self.secondary_source_snapshot_task(key)),
        )
    }

    /// Settles a read of another pane's worktree, and has a device asked for
    /// it again as often as for the bound one: soon at first, then less often
    /// while nothing changes, and rarely once the device reports changes or
    /// can't be read.
    fn secondary_source_read(&mut self, key: &ActiveWorktreeKey, failed: bool, changed: bool) {
        let reports = self.refresh_ui.device_source_watch.reports();
        let watching = self.refresh_ui.watching();
        let Some(entry) = self.inspector_sources.entries.get_mut(key) else {
            return;
        };
        entry.failed = failed;
        entry.poll.finished(changed);
        if !crate::device::is_remote() {
            return;
        }
        // The results of a folder's filter stand until it changes.
        let searched = searched(&entry.model);
        let wait = if failed {
            Some(DEVICE_SOURCE_READ_FAILED)
        } else if searched {
            None
        } else if reports {
            Some(DEVICE_SOURCE_READ_WATCHED)
        } else {
            Some(entry.poll.delay(watching))
        };
        entry.read_at = wait.map(|wait| Instant::now() + wait);
    }

    pub(super) fn secondary_source_control_loaded(
        &mut self,
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    ) -> Handled {
        let shows_files = self.worktree_shows_files(&key);
        let Some(entry) = self.inspector_sources.entries.get_mut(&key) else {
            return ControlFlow::Break(Task::none());
        };
        if entry.generation != request {
            return ControlFlow::Break(Task::none());
        }
        entry.cancel = None;
        let dirty_during_read = entry.dirty;
        let failed = result.is_err();
        // Equal rows with another digest are an edit.
        let changed = !matches!(
            &result,
            Ok(SourceControlRead::Unchanged { digest: Some(digest) })
                if entry.model.source_digest() == Some(digest)
        );
        let status = match result {
            Ok(SourceControlRead::Changed(model)) => {
                let mut next = *model;
                entry.model.carry_mutation_into(&mut next);
                let status = next.source_snapshot().map(|s| s.status.clone());
                entry.model = next;
                status
            }
            Ok(SourceControlRead::Unchanged { digest }) => {
                entry.model.set_reloading(false);
                entry.model.set_source_digest(digest);
                entry.model.source_snapshot().map(|s| s.status.clone())
            }
            Err(error) if outlasts_failed_read(&entry.model, shows_files) => {
                if let Some(notice) = keep_unrefreshed(&mut entry.model, &error) {
                    self.status = Some(notice);
                }
                None
            }
            Err(error) => {
                let mut next = SourceControlModel::failed(key.clone(), error);
                entry.model.carry_mutation_into(&mut next);
                entry.model = next;
                None
            }
        };
        self.sidebar_state.retain_picked_changes(&entry.model);
        self.sidebar_state.adopt_operation_message(&entry.model);
        if let Some(status) = status {
            self.apply_worktree_status(&key, &status);
        }
        self.secondary_source_read(&key, failed, changed);
        let amended = self.load_amended_message(&key);
        let follow_up = if dirty_during_read {
            self.read_secondary_source_again(key)
        } else {
            self.load_pending_history()
        };
        ControlFlow::Continue(Task::batch([amended, follow_up]))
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
        let failed = result.is_err();
        let changed = !matches!(result, Ok(None));
        let kept = folder_outlasts_failed_read(&entry.model, self.sidebar_state.files_query());
        match result {
            Ok(None) => entry.model.set_reloading(false),
            Ok(Some(source)) => entry.model = *source,
            Err(error) if kept => {
                if let Some(notice) = keep_unrefreshed(&mut entry.model, &error) {
                    self.status = Some(notice);
                }
            }
            Err(error) => entry.model = SourceControlModel::failed_folder(key.clone(), error),
        }
        self.secondary_source_read(&key, failed, changed);
        if dirty_during_read {
            self.read_secondary_source_again(key)
        } else {
            Task::none()
        }
    }

    /// Follows a read during which its worktree changed. On a device the
    /// panes share a few reads, so this one takes its turn with the others.
    fn read_secondary_source_again(&mut self, key: ActiveWorktreeKey) -> Task<Message> {
        if crate::device::is_remote() {
            self.reload_dirty_secondary_sources()
        } else {
            self.secondary_source_snapshot_task(key)
        }
    }
}

/// Whether the rows a device last sent for `source` stay when it can't be
/// read: not where Files would then wait for a tree that isn't coming.
fn outlasts_failed_read(source: &SourceControlModel, shows_files: bool) -> bool {
    crate::device::is_remote()
        && matches!(source.data_state, sidebar::SidebarDataState::Ready)
        && (source.files_built() || !shows_files)
}

/// [`outlasts_failed_read`] for a folder project, whose rows are those that
/// its filter found: another filter's would pass for `query`'s.
pub(super) fn folder_outlasts_failed_read(source: &SourceControlModel, query: &str) -> bool {
    crate::device::is_remote()
        && source
            .folder_listing()
            .is_some_and(|listing| listing.query == query)
}

/// Whether `source` shows a folder project's files for another filter than
/// `query`.
fn filtered_otherwise(source: &SourceControlModel, query: &str) -> bool {
    source
        .folder_listing()
        .is_some_and(|listing| listing.query != query)
}

/// Leaves `source` the rows it has after a read that failed, and says that
/// they are still the old ones if someone asked for that read.
pub(super) fn keep_unrefreshed(
    source: &mut SourceControlModel,
    error: &str,
) -> Option<TransientNotice> {
    if !source.is_reloading() {
        return None;
    }
    source.set_reloading(false);
    let location = display_path(&source.key.canonical_path);
    Some(TransientNotice::failure(
        Raised::Asked,
        format!("Couldn't refresh {location}, so it may be out of date"),
        error,
    ))
}

/// How long typing in a device folder's filter must pause before the device
/// is searched.
const DEVICE_FOLDER_SEARCH_SETTLE: Duration = Duration::from_millis(300);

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
        app.cancel_branch_changes();

        let model = app.sidebar_model.source_control.as_mut().unwrap();
        // Without a kept digest, the worker has to compare the actual read
        // with the snapshot captured when the reload starts.
        model.set_source_digest(None);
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

        // Promoting a ready secondary entry that had a dirty flag or in-flight read
        // must tell `rebind_source_control` that a reload is required.
        let mut ready = SourceControlModel::ready(key_b.clone(), &snapshot());
        ready.set_reloading(false);
        sources.store_demoted(key_b.clone(), ready, false);
        assert!(!sources.entries[&key_b].dirty);
        sources.entries.get_mut(&key_b).unwrap().dirty = true;
        let (_, needs_reload, failed) = sources.take_model(&key_b).expect("promoted");
        assert!(needs_reload && !failed);

        // A pane whose last read failed is read again under either role.
        let failed = SourceControlModel::failed(key_a.clone(), "Lost the connection");
        sources.store_demoted(key_a.clone(), failed, true);
        assert!(sources.entries[&key_a].dirty);
        let kept = SourceControlModel::ready(key_b.clone(), &snapshot());
        sources.store_demoted(key_b.clone(), kept, true);
        assert!(sources.entries[&key_b].dirty);
        sources.entries.get_mut(&key_b).unwrap().dirty = false;
        let (_, needs_reload, failed) = sources.take_model(&key_b).expect("promoted");
        assert!(needs_reload && failed);
    }

    #[test]
    fn watch_change_during_inflight_secondary_read_retriggers_snapshot() {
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
                generation: req,
                cancel: Some(cancel),
                // Simulate a git-watch event arriving while `req` was in flight.
                ..SecondarySource::new(SourceControlModel::loading(key.clone()), true)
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
        let entry = &app.inspector_sources.entries[&key];
        assert!(
            entry.generation > req && entry.cancel.is_some(),
            "a dirty flag raised during an in-flight read must immediately start a fresh read"
        );
    }
}
