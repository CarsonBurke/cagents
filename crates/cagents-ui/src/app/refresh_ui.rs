use super::*;

/// How long the selected project's rows may go unread while the window is
/// focused.
const SELECTED_PROJECT_INTERVAL: Duration = Duration::from_secs(60);
/// Every other project's rows draw the same pull request and check state, so
/// they are read as well, one at a time. A project with a pull request still
/// open can see its checks or review state change at any moment.
const ACTIVE_PROJECT_INTERVAL: Duration = Duration::from_secs(120);
/// A project with no pull request open changes when someone opens one, which
/// an agent finishing its turn there already brings forward by marking it
/// stale.
const IDLE_PROJECT_INTERVAL: Duration = Duration::from_secs(600);
/// No project is read more often than this, however often an agent finishes
/// a turn in it or the window regains focus.
const MIN_PROJECT_INTERVAL: Duration = Duration::from_secs(30);
/// Reads that keep failing, a GitHub rate limit included, wait twice as long
/// after each failure, up to this.
const MAX_PROJECT_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// State reconciliation that has no completion event gets a bounded retry,
/// but never keeps a permanent application clock alive.
const RECONCILIATION_RETRY: Duration = Duration::from_secs(10);
/// A folder that came back but can't be read yet, as while a checkout is
/// copied into place or a disk is mounted, waits twice as long after each
/// failed read, up to this.
const MAX_RETURN_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// How often the folders of folder projects are looked for. Git's reads find
/// out that a Git project's is gone; nothing else reads a plain folder.
const FOLDER_LOOK_INTERVAL: Duration = Duration::from_secs(60);
/// How soon it is retried once what held it back is gone. A draft cleared to
/// be written again gets this long before its pane is replaced.
const RECONCILIATION_SOON: Duration = Duration::from_secs(1);
/// How long after a watched change to the Changes panel's checkout the panel
/// reads it again, and the least time between one such read ending and the
/// next beginning. An agent's edits come in bursts, and every change of one
/// lands in that one read.
pub(super) const SOURCE_RELOAD_DELAY: Duration = Duration::from_millis(200);
/// The longest an untracked path waits. A file written over and over that
/// reads find nothing new in, such as an ignored log beside tracked files,
/// waits twice as long after each such read, up to this.
const MAX_UNTRACKED_RELOAD_DELAY: Duration = Duration::from_secs(5);
/// How long untracked churn must stay quiet before the backoff is forgotten,
/// so the first real file after it shows at [`SOURCE_RELOAD_DELAY`]. Churn
/// that keeps going reads at least every [`MAX_UNTRACKED_RELOAD_DELAY`], well
/// inside this.
const UNTRACKED_BACKOFF_MEMORY: Duration = Duration::from_secs(30);

/// When the Changes panel reads its checkout again because the watcher saw
/// it change since the last read began. Unlike the periodic refresh, this
/// runs unfocused and under a modal: watching agents work from another
/// window is what the panel is for.
#[derive(Debug, Default)]
pub(super) struct SourceReload {
    due: Option<Instant>,
    /// The bound worktree is owed the read, not only the other worktrees
    /// and panes on screen.
    bound: bool,
    /// A change since the last read began touched what the index or `HEAD`
    /// describes, not only untracked paths.
    tracked: bool,
    /// The read in flight began for untracked paths alone.
    reading_untracked: bool,
    /// Reads in a row, begun for untracked paths alone, that found nothing.
    quiet: u32,
    /// When the last of those finished.
    quiet_at: Option<Instant>,
}

impl SourceReload {
    /// The watcher saw the bound worktree change. The first change of a
    /// burst sets the deadline and the rest join it, so a stream of writes
    /// still reads at most once per [`SOURCE_RELOAD_DELAY`] plus the read
    /// itself.
    pub(super) fn owe(&mut self, now: Instant, untracked_only: bool) {
        self.owe_others(now, untracked_only);
        self.bound = true;
    }

    /// As [`Self::owe`], for what else is on screen: the bound worktree is
    /// not read along.
    pub(super) fn owe_others(&mut self, now: Instant, untracked_only: bool) {
        if self
            .quiet_at
            .is_some_and(|at| now.saturating_duration_since(at) >= UNTRACKED_BACKOFF_MEMORY)
        {
            self.quiet = 0;
            self.quiet_at = None;
        }
        let delay = if untracked_only {
            (SOURCE_RELOAD_DELAY * 2u32.pow(self.quiet.min(5))).min(MAX_UNTRACKED_RELOAD_DELAY)
        } else {
            SOURCE_RELOAD_DELAY
        };
        let at = now + delay;
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
        self.tracked |= !untracked_only;
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    pub(super) fn owes_bound(&self) -> bool {
        self.bound
    }

    /// Owes a read at `at` with no change seen, unless one is owed already:
    /// how a device's checkout is kept current until the device reports its
    /// changes.
    pub(super) fn poll(&mut self, at: Instant) {
        self.due.get_or_insert(at);
        self.bound = true;
    }

    /// Owes a read at `at` in place of any owed sooner, so each change to a
    /// device folder's filter waits out the typing that follows it.
    pub(super) fn settle(&mut self, at: Instant) {
        self.due = Some(at);
        self.bound = true;
    }

    /// Brings a previously scheduled poll forward without starting an
    /// extra read while a result or a mutation can supply the next one.
    pub(super) fn expedite(&mut self, at: Instant) {
        if let Some(due) = &mut self.due {
            *due = (*due).min(at);
        }
    }

    /// A read began, after every change reported so far.
    pub(super) fn read_started(&mut self) {
        self.reading_untracked = self.due.is_some() && !self.tracked;
        self.forget();
    }

    /// A read finished, and `changed` says whether it found anything the
    /// panel did not show. Changes seen meanwhile wait at least the delay
    /// after it, so back-to-back reads leave Git and the panel room.
    pub(super) fn read_finished(&mut self, now: Instant, changed: bool) {
        if changed {
            self.quiet = 0;
        } else if self.reading_untracked {
            self.quiet = self.quiet.saturating_add(1);
            self.quiet_at = Some(now);
        }
        self.reading_untracked = false;
        if let Some(due) = &mut self.due {
            *due = (*due).max(now + SOURCE_RELOAD_DELAY);
        }
    }

    /// The owed read is moot: the panel is hidden or a mutation will read.
    pub(super) fn forget(&mut self) {
        self.due = None;
        self.bound = false;
        self.tracked = false;
    }
}

/// What a watched change says of one checkout's index, `HEAD` and tracked
/// files: `None` when it did not touch them, otherwise whether it reached
/// only untracked paths.
pub(super) fn checkout_change(
    change: &crate::git_watch::Change,
    worktree: crate::model::WorktreeId,
) -> Option<bool> {
    if change.worktrees.contains(&worktree)
        || change.references
        || change.configuration
        || change.rescan
    {
        Some(false)
    } else {
        change.untracked.contains(&worktree).then_some(true)
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) git: git_ui::State,
    pub(super) review_requests: review_request_ui::State,
    pub(super) focused: bool,
    /// Platform-reported occlusion/hidden state for the main window.
    /// `None` when the compositor gives no occlusion signal (older Wayland
    /// compositors), in which case live panes fall back to `focused`.
    pub(super) occluded: Option<bool>,
    pub(super) source_generation: u64,
    pub(super) source_cancel: Option<CancellationToken>,
    pub(super) source_reload: SourceReload,
    pub(super) device_source_poll: source_control_ui::DeviceSourcePoll,
    pub(super) device_source_watch: device_source_watch::DeviceSourceWatch,
    pub(super) projects: HashMap<ProjectId, CancellationToken>,
    /// This computer's unreadable projects, whether or not their folder was
    /// there, until a read of it succeeds again. Nothing else reads them
    /// meanwhile, unless someone presses Try again.
    pub(super) gone: HashMap<ProjectId, Gone>,
    /// The selected project as of the last update, so that selecting one of
    /// those reads it without the rest of its wait.
    selected: Option<ProjectId>,
    /// When the readable folder projects are next looked for; see
    /// [`FOLDER_LOOK_INTERVAL`].
    folder_look_due: Option<Instant>,
    /// Those with a look out. One on a disk that doesn't answer is not asked
    /// about again until it does.
    folder_looks: HashSet<ProjectId>,
    /// The next retry for consumers which have no completion-driven wake.
    /// This is state, rather than a fresh `now + interval` in
    /// `subscription()`, so unrelated messages preserve the timer identity.
    reconciliation_due: Option<Instant>,
    /// The earliest next refresh or stuck-read abandonment deadline across all
    /// visible pull-request panes, translated once per update so unrelated
    /// messages preserve the one-shot timer identity and rate-limited panes
    /// wake once at reset instead of polling every 10s.
    pull_requests_due: Option<Instant>,
    /// The `pull_requests_due` instant last delivered by `Action::Tick`, used
    /// to avoid reusing an already-finished one-shot subscription identity when
    /// a wall-clock boundary race leaves a past deadline unchanged.
    fired_pull_requests_due: Option<Instant>,
    schedule: ProjectSchedule,
    /// When, by Unix milliseconds, a pull request link next shows a state
    /// nothing has confirmed for too long.
    pub(super) labels_lapse_at: Option<u64>,
    /// Cached `(projects_rev, listed_rev, review_requests_rev, checked_at,
    /// lapse_at)` for the project-list half of [`Cagents::hold_pull_requests`],
    /// avoiding a full project/PR/worktree scan on every unrelated UI message.
    pub(super) projects_hold_cache: Option<(u64, u64, u64, u64, Option<u64>)>,
    /// Cached `(projects_rev, listed_rev, github_rev, checked_at, board_lapses_at)`
    /// for [`Cagents::sync_pull_request_labels`], skipping `pull_request_board.refresh`
    /// in O(1) when neither projects, GitHub availability, poll times, nor
    /// hold expiry moved.
    pub(super) board_refresh_cache: Option<(u64, u64, u64, u64, Option<u64>)>,
    /// Cached key and next lapse deadline for the per-chat label scan in
    /// [`Cagents::sync_pull_request_labels`], skipping the full `self.cards`
    /// scan in O(1) on steady-state updates.
    pub(super) labels_cards_cache: Option<LabelsCardsCache>,
    #[cfg(test)]
    pub(super) labels_card_scans: u64,
    /// The pull request panes on screen when the window last could read,
    /// so one that comes into view catches up then rather than at the
    /// next tick.
    shown_reviews: Vec<CardId>,
    /// Repository panes whose checkout changed since they last read it. One
    /// out of view waits here until it is shown.
    pub(super) changed_panes: HashSet<CardId>,
    /// Whether the bound worktree changed while nothing on screen showed its
    /// changes, which are read once something does.
    pub(super) source_missed: bool,
    /// The diffs on screen after the last update.
    shown_diffs: Vec<CardId>,
    /// Whether a Candidates pane was on screen then.
    shown_candidates: bool,
    /// Whether the Accounts pane was on screen then.
    pub(super) shown_accounts: bool,
}

impl State {
    /// Whether the main window is watching live panes and background feeds.
    ///
    /// When the platform reports occlusion or hidden state (macOS, X11, and
    /// Wayland `xdg_toplevel` v6+ `SUSPENDED`), an unoccluded window keeps
    /// watching even while unfocused, and an occluded window stops even if
    /// focus is stale. When the compositor supplies no occlusion signal, this
    /// falls back to window focus.
    pub(super) fn watching(&self) -> bool {
        match self.occluded {
            Some(occluded) => !occluded,
            None => self.focused,
        }
    }

    /// Whether the platform has explicitly reported the main window as
    /// occluded or hidden.
    pub(super) fn is_occluded(&self) -> bool {
        self.occluded == Some(true)
    }
}

/// Cached key and next lapse deadline for the per-chat label scan in
/// [`Cagents::sync_pull_request_labels`].
pub(super) struct LabelsCardsCache {
    pub(super) board: u64,
    pub(super) worktrees: u64,
    pub(super) memory: (u64, usize),
    pub(super) tooled: u64,
    pub(super) inspected: u64,
    pub(super) chat_runtime: u64,
    pub(super) cards_len: usize,
    pub(super) durable_ptr: usize,
    pub(super) watched: pull_request_ui::ListedWatched,
    pub(super) checked_at: u64,
    pub(super) cards_lapse_at: Option<u64>,
}
/// When each project was last read, which ones something has made worth
/// reading before their interval is up, and how many reads in a row failed.
#[derive(Debug, Default)]
struct ProjectSchedule {
    /// A project first seen in an update is immediately due, but that due
    /// instant must remain stable while iced owns its one-shot subscription.
    unread: HashMap<ProjectId, Instant>,
    read: HashMap<ProjectId, Instant>,
    /// A wall-clock GitHub admission pause converted exactly once, in the
    /// update that observed it. Rebuilding subscriptions must not move this
    /// monotonic deadline under unrelated traffic.
    host_ready: HashMap<ProjectId, (u64, Instant)>,
    stale: HashSet<ProjectId>,
    failures: HashMap<ProjectId, u32>,
    /// When GitHub last answered with each project's pull requests, or that
    /// they are unchanged, in Unix milliseconds, which count sleep.
    listed: HashMap<ProjectId, u64>,
    listed_revision: u64,
}

impl ProjectSchedule {
    fn started(&mut self, project: ProjectId, now: Instant) {
        self.unread.remove(&project);
        self.read.insert(project, now);
        self.stale.remove(&project);
    }

    fn finished(&mut self, project: ProjectId, succeeded: bool) {
        if succeeded {
            self.failures.remove(&project);
        } else {
            *self.failures.entry(project).or_default() += 1;
        }
    }

    fn retain(&mut self, open: impl Fn(ProjectId) -> bool) {
        self.unread.retain(|&project, _| open(project));
        self.read.retain(|&project, _| open(project));
        self.host_ready.retain(|&project, _| open(project));
        self.stale.retain(|&project| open(project));
        self.failures.retain(|&project, _| open(project));
        let before = self.listed.len();
        self.listed.retain(|&project, _| open(project));
        if self.listed.len() != before {
            self.listed_revision = self.listed_revision.wrapping_add(1);
        }
    }

    fn forget(&mut self, project: ProjectId) {
        self.unread.remove(&project);
        self.read.remove(&project);
        self.host_ready.remove(&project);
        self.stale.remove(&project);
        self.failures.remove(&project);
        if self.listed.remove(&project).is_some() {
            self.listed_revision = self.listed_revision.wrapping_add(1);
        }
    }

    fn mark_stale(&mut self, project: ProjectId) {
        self.stale.insert(project);
    }

    /// Initialize a project's first wake in the update which introduced it,
    /// never while `subscription()` is merely being recomputed. A direct
    /// scheduler query may still report `now` for an unknown project, but
    /// actual subscriptions always own a stored instant.
    fn observe(&mut self, projects: impl IntoIterator<Item = ProjectId>, now: Instant) {
        for project in projects {
            if !self.read.contains_key(&project) {
                self.unread.entry(project).or_insert(now);
            }
        }
    }

    /// Translate host pacing from the wall clock only when it changes. The
    /// resulting `Instant` remains the subscription identity until an event
    /// changes the budget or the deadline is reached. One reached while the
    /// wall clock still has the host paused, because the two clocks drifted
    /// apart, is translated again: a finished one-shot keeps its identity,
    /// so an unchanged past deadline would never wake the window again.
    fn observe_host_ready(
        &mut self,
        ready: impl IntoIterator<Item = (ProjectId, Option<u64>)>,
        wall_now: u64,
        now: Instant,
    ) {
        let mut observed = HashSet::new();
        for (project, ready_at) in ready {
            observed.insert(project);
            let Some(ready_at) = ready_at.filter(|&ready_at| ready_at > wall_now) else {
                self.host_ready.remove(&project);
                continue;
            };
            if self
                .host_ready
                .get(&project)
                .is_none_or(|&(known, deadline)| known != ready_at || deadline <= now)
            {
                let wait = crate::github::polling::wait_for(ready_at, wall_now);
                self.host_ready.insert(project, (ready_at, now + wait));
            }
        }
        self.host_ready
            .retain(|project, _| observed.contains(project));
    }

    fn host_ready_at(&self, project: ProjectId) -> Option<Instant> {
        self.host_ready.get(&project).map(|&(_, deadline)| deadline)
    }

    /// How long `project` waits after its last read. Stale and regained
    /// focus shorten the wait to the floor; neither shortens a backoff.
    fn wait(&self, project: ProjectId, interval: Duration, eager: bool) -> Duration {
        match self.failures.get(&project) {
            Some(&failures) => interval
                .saturating_mul(1 << failures.min(8))
                .min(MAX_PROJECT_BACKOFF),
            None if eager || self.stale.contains(&project) => interval.min(MIN_PROJECT_INTERVAL),
            None => interval,
        }
    }

    fn due(&self, project: ProjectId, interval: Duration, eager: bool, now: Instant) -> bool {
        now >= self.due_at(project, interval, eager, now)
    }

    fn due_at(&self, project: ProjectId, interval: Duration, eager: bool, now: Instant) -> Instant {
        self.read.get(&project).map_or_else(
            || self.unread.get(&project).copied().unwrap_or(now),
            |&read| read + self.wait(project, interval, eager),
        )
    }

    /// The one project a refresh tick reads, if any. The selected project
    /// keeps its own cadence; the rest, each with its own interval, wait
    /// until no read is in flight, so a long project list costs one `git`
    /// and `gh` round at a time rather than a burst. The one read longest ago
    /// goes first, and a stale one only breaks a tie, so a project that keeps
    /// going stale cannot hold the others back.
    fn next(
        &self,
        selected: Option<ProjectId>,
        others: impl IntoIterator<Item = (ProjectId, Duration)>,
        in_flight: &HashMap<ProjectId, CancellationToken>,
        regained_focus: bool,
        now: Instant,
    ) -> Option<ProjectId> {
        if let Some(selected) = selected.filter(|project| !in_flight.contains_key(project))
            && self.due(selected, SELECTED_PROJECT_INTERVAL, regained_focus, now)
        {
            return Some(selected);
        }
        if !in_flight.is_empty() {
            return None;
        }
        others
            .into_iter()
            .filter(|&(project, interval)| {
                Some(project) != selected && self.due(project, interval, false, now)
            })
            .map(|(project, _)| project)
            .min_by_key(|project| (self.read.get(project), !self.stale.contains(project)))
    }
}

/// The wait for a project's folder to be there and be read.
#[derive(Debug, Default)]
pub(super) struct Gone {
    /// The folder was there when the wait began, so only the reading failed.
    /// The Changes panel goes on reading it; the project itself is read again
    /// only once the wait is over.
    present: bool,
    /// A look for the folder is out.
    looking: bool,
    /// The read under way began by itself.
    automatic: bool,
    /// The reads that failed since the folder was last missing.
    failures: u32,
    /// When the folder is next looked for after such a failure. Selecting the
    /// project, or coming back to the window, doesn't wait for it.
    retry_at: Option<Instant>,
}

impl Gone {
    fn waits(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|due| now < due)
    }

    fn read_failed(&mut self, now: Instant) {
        // Past the shift's bound the wait has long reached its own.
        let wait = RECONCILIATION_RETRY * (1_u32 << self.failures.min(8));
        self.retry_at = Some(now + wait.min(MAX_RETURN_BACKOFF));
        self.failures = self.failures.saturating_add(1);
    }
}

impl State {
    /// A read of `project` failed. `None` unless its folder is being waited
    /// for, which then goes on; otherwise whether that read began by itself.
    pub(super) fn returning_read_failed(
        &mut self,
        project: ProjectId,
        now: Instant,
    ) -> Option<bool> {
        let gone = self.gone.get_mut(&project)?;
        gone.read_failed(now);
        Some(gone.automatic)
    }

    pub(super) fn forget_project(&mut self, project: ProjectId) {
        self.schedule.forget(project);
        self.gone.remove(&project);
        self.folder_looks.remove(&project);
    }

    /// Request a one-shot reconciliation wake. Hooks which run outside the
    /// application's `update` path use this for work which otherwise has no
    /// event to deliver it.
    pub(super) fn arm_reconciliation(&mut self) {
        self.reconciliation_due.get_or_insert_with(Instant::now);
    }

    /// Brings the reconciliation wake forward, now that what held it back is
    /// gone.
    pub(super) fn hasten_reconciliation(&mut self) {
        let soon = Instant::now() + RECONCILIATION_SOON;
        self.reconciliation_due = Some(self.reconciliation_due.map_or(soon, |due| due.min(soon)));
    }

    fn reconcile_deadline(&mut self, needed: bool) {
        if needed {
            self.reconciliation_due
                .get_or_insert_with(|| Instant::now() + RECONCILIATION_RETRY);
        } else {
            self.reconciliation_due = None;
        }
    }

    fn reconciliation_tick_fired(&mut self) {
        self.reconciliation_due = None;
        self.fired_pull_requests_due = self.pull_requests_due;
    }

    pub(super) fn schedule_remote_started(&mut self, project_id: ProjectId) {
        self.schedule.started(project_id, Instant::now());
    }

    pub(super) fn started(&mut self, project: ProjectId) {
        self.schedule.started(project, Instant::now());
    }
    /// Something that usually changes a project's pull requests happened, such
    /// as an agent finishing a turn, so its rows are read sooner.
    pub(super) fn mark_stale(&mut self, project: ProjectId) {
        self.schedule.mark_stale(project);
    }

    /// A read finished. One that failed, or reached GitHub only to be
    /// refused, makes the project wait longer before the next.
    pub(super) fn finished(&mut self, project: ProjectId, succeeded: bool) {
        self.schedule.finished(project, succeeded);
    }

    /// A read of GitHub finished with what `availability` says. Without a
    /// connection it cost GitHub nothing, so the next keeps its time: the rows
    /// are then current again soon after the network is back.
    pub(super) fn finished_github(
        &mut self,
        project: ProjectId,
        availability: &GitHubAvailability,
    ) {
        if !availability.is_out_of_reach() {
            self.finished(project, availability.refresh_succeeded());
        }
    }

    /// Records that a read answered with `project`'s pull requests at `at`
    /// (Unix milliseconds).
    pub(super) fn listed_at_time(&mut self, project: ProjectId, at: u64) {
        self.schedule.listed.insert(project, at);
        self.schedule.listed_revision = self.schedule.listed_revision.wrapping_add(1);
    }

    /// When a read last did.
    pub(super) fn listed_at(&self, project: ProjectId) -> Option<u64> {
        self.schedule.listed.get(&project).copied()
    }

    /// Monotonic revision bumped whenever any project's [`Self::listed_at`]
    /// entry changes.
    pub(super) fn listed_revision(&self) -> u64 {
        self.schedule.listed_revision
    }

    #[cfg(test)]
    pub(super) fn set_listed(&mut self, project: ProjectId, at: u64) {
        self.schedule.listed.insert(project, at);
        self.schedule.listed_revision = self.schedule.listed_revision.wrapping_add(1);
    }

    #[cfg(test)]
    pub(super) fn is_stale(&self, project: ProjectId) -> bool {
        self.schedule.stale.contains(&project)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(cancel) = &self.source_cancel {
            cancel.cancel();
        }
        for cancel in self.projects.values() {
            cancel.cancel();
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Tick,
    Focused(window::Id, bool),
    Occluded(window::Id, bool),
    /// This Changes read's deadline arrived.
    SourceReload(Instant),
    /// The device was told what the panels in view show, by the watch with
    /// this id.
    DeviceSourceWatched(uuid::Uuid),
    /// It said that some of that changed.
    DeviceSourceChanged(uuid::Uuid),
    /// A device project that lost the connection is due to be read again.
    ProbeLost,
    /// A pull request link's state stopped holding. Every update relabels
    /// what its time says; this one only makes an idle window have one.
    LabelsLapsed,
    /// Whether the folder a project is registered by is there.
    RootChecked {
        project: ProjectId,
        present: bool,
    },
}

/// The main checkout of `row` where that is kept apart from the folder it is
/// registered by. Linked worktrees outlive such a checkout, so a project that
/// has them is still there without it, and this is `None`.
fn sole_checkout(row: &SidebarProject) -> Option<PathBuf> {
    row.primary.clone().filter(|primary| {
        row.worktrees
            .iter()
            .all(|worktree| worktree.path == *primary)
    })
}

/// Looks for the folder `row` is registered by, and for its
/// [`sole_checkout`].
fn root_check_task(row: &SidebarProject) -> Task<Message> {
    let (project, repository) = (row.id, row.repository.clone());
    let checkout = sole_checkout(row);
    cosmic::task::future(async move {
        let present = tokio::task::spawn_blocking(move || {
            repository_load::missing_root(&repository, checkout.as_deref()).is_none()
        })
        .await
        .unwrap_or(true);
        Message::RefreshUi(Action::RootChecked { project, present })
    })
}

/// The exact refresh deadline is the subscription identity, so replacing it
/// cancels the older sleep instead of leaving a periodic wake behind.
#[derive(Hash)]
struct RefreshDeadline(Instant);

#[derive(Hash)]
struct SourceReloadDeadline(Instant);

fn source_reload_stream(
    deadline: &SourceReloadDeadline,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = tokio::time::Instant::from_std(deadline.0);
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline).await;
        Message::RefreshUi(Action::SourceReload(deadline.into_std()))
    })
}

#[derive(Hash)]
struct LostProbeDeadline(Instant);

fn lost_probe_stream(
    deadline: &LostProbeDeadline,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = tokio::time::Instant::from_std(deadline.0);
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline).await;
        Message::RefreshUi(Action::ProbeLost)
    })
}

/// The instant pull request links lapse, in Unix milliseconds.
#[derive(Hash)]
struct LabelsLapse(u64);

fn labels_lapse_stream(
    lapse: &LabelsLapse,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let lapse = lapse.0;
    cosmic::iced::futures::stream::once(async move {
        // A finished one-shot keeps its identity, so one that woke early would
        // never wake the window again. The timer stops while the host sleeps
        // and the clock can be set, so the clock is read at least this often.
        while let Some(left) = lapse.checked_sub(unix_ms()) {
            tokio::time::sleep(Duration::from_millis(left + 1).min(Duration::from_secs(60))).await;
        }
        Message::RefreshUi(Action::LabelsLapsed)
    })
}

fn refresh_deadline_stream(
    deadline: &RefreshDeadline,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = tokio::time::Instant::from_std(deadline.0);
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline).await;
        Message::RefreshUi(Action::Tick)
    })
}

impl Cagents {
    fn next_github_project(
        &self,
        selected: Option<ProjectId>,
        regained_focus: bool,
        now: Instant,
    ) -> Option<ProjectId> {
        self.refresh_ui.schedule.next(
            selected.filter(|id| {
                self.sidebar_model.project(*id).is_some_and(|project| {
                    // The selected row is also a recovery path for an
                    // unreadable checkout. One in `gone` has its own, which
                    // selecting it hurries.
                    project.kind == ProjectKind::Git && self.github_project_polling_ready(*id)
                }) && !self.project_elsewhere(*id)
                    && !self.refresh_ui.gone.contains_key(id)
            }),
            self.sidebar_model
                .projects
                .iter()
                .filter(|project| {
                    // Another device's checkout isn't here to read.
                    project.kind == ProjectKind::Git
                        && project.unreachable.is_none()
                        && self.github_project_polling_ready(project.id)
                        && !self.project_elsewhere(project.id)
                })
                .map(|project| {
                    let interval = if project.has_open_pull_request() {
                        ACTIVE_PROJECT_INTERVAL
                    } else {
                        IDLE_PROJECT_INTERVAL
                    };
                    (project.id, interval)
                }),
            &self.refresh_ui.projects,
            regained_focus,
            now,
        )
    }

    pub(super) fn refresh_subscription(&self) -> Subscription<Message> {
        // A read in flight already began after every change but those seen
        // since, which wait for it to finish rather than cancel it: under a
        // steady stream of writes, cancelling would never let one finish.
        let source = self
            .refresh_ui
            .source_reload
            .due()
            .filter(|_| self.refresh_ui.source_cancel.is_none())
            .map_or_else(Subscription::none, |due| {
                Subscription::run_with(SourceReloadDeadline(due), source_reload_stream)
            });
        let watched = self.refresh_ui.device_source_watch.subscription();
        // A lost device is looked for even while the window is in the
        // background, where its rows may still be in view.
        let probe = self
            .lost_probe_deadline()
            .filter(|_| !self.window_exit.update_prepared)
            .map_or_else(Subscription::none, |deadline| {
                Subscription::run_with(LostProbeDeadline(deadline), lost_probe_stream)
            });
        // What a window in the background shows can be read too, and its
        // projects are not being polled.
        let lapse = self
            .refresh_ui
            .labels_lapse_at
            .map_or_else(Subscription::none, |at| {
                Subscription::run_with(LabelsLapse(at), labels_lapse_stream)
            });
        if !self.refresh_ui.watching() || self.modal_is_open() || self.window_exit.update_prepared {
            return Subscription::batch([source, watched, probe, lapse]);
        }
        let refresh = self
            .refresh_deadline(Instant::now())
            .map_or_else(Subscription::none, |deadline| {
                Subscription::run_with(RefreshDeadline(deadline), refresh_deadline_stream)
            });
        Subscription::batch([source, watched, probe, lapse, refresh])
    }

    /// What a watched change in `project` owes the Changes panel: `None`
    /// when nothing it shows can have moved, otherwise whether only
    /// untracked paths did. Its own checkout's files, index and `HEAD`, and
    /// the refs and configuration every checkout shares, are what it shows.
    pub(super) fn source_control_watch_change(
        &self,
        project: ProjectId,
        change: &crate::git_watch::Change,
    ) -> Option<bool> {
        let source = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key.project_id == project)?;
        checkout_change(change, source.key.worktree_id)
    }

    /// Marks any other worktree in `project` that an inspector or a diff
    /// shows whose watched state changed so the next reload tick refreshes it once.
    pub(super) fn mark_secondary_inspector_watch_changes(
        &mut self,
        project: ProjectId,
        change: &crate::git_watch::Change,
    ) -> Option<bool> {
        let mut untracked_only: Option<bool> = None;
        for (key, entry) in &mut self.inspector_sources.entries {
            if key.project_id != project {
                continue;
            }
            if let Some(only_untracked) = checkout_change(change, key.worktree_id) {
                entry.dirty = true;
                untracked_only =
                    Some(untracked_only.map_or(only_untracked, |prev| prev && only_untracked));
            }
        }
        untracked_only
    }

    /// Owes a read to every repository pane on a checkout that `changed`
    /// names, and says whether one of them is in view.
    pub(super) fn mark_changed_panes(
        &mut self,
        changed: impl Fn(&sidebar::ActiveWorktreeKey) -> bool,
    ) -> bool {
        let mut visible = false;
        for (&card, runtime) in &self.cards {
            if let CardRuntime::Repository(runtime) = runtime
                && self
                    .worktree_at(&runtime.descriptor.worktree)
                    .is_some_and(|key| changed(&key))
            {
                self.refresh_ui.changed_panes.insert(card);
                visible |= self.workspace.stays_visible(card);
            }
        }
        visible
    }

    /// Reads the panes in view that [`Self::mark_changed_panes`] marked. The
    /// others look again for the change on screen if that is owed, which on a
    /// device no other tick asks for.
    pub(super) fn refresh_changed_panes(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        let cards = &mut self.cards;
        let workspace = &self.workspace;
        self.refresh_ui.changed_panes.retain(|&card| {
            let Some(CardRuntime::Repository(runtime)) = cards.get_mut(&card) else {
                return false;
            };
            // A read under way may have missed the change.
            if !workspace.stays_visible(card) || runtime.file_list_read_outstanding() {
                return true;
            }
            tasks.push(repository_task(runtime.refresh_changed(card)));
            false
        });
        for (&card, runtime) in cards.iter_mut() {
            if let CardRuntime::Repository(runtime) = runtime
                && workspace.stays_visible(card)
                && !runtime.file_list_read_outstanding()
            {
                tasks.push(repository_task(runtime.recheck_change(card)));
            }
        }
        Task::batch(tasks)
    }

    /// Whether the panel's read lists untracked files, and so whether their
    /// changes are worth watching for.
    pub(super) fn source_control_reads_untracked(&self) -> bool {
        self.sidebar_state.section_expanded(PanelSection::Untracked)
            || self.any_inspector_shows_files()
    }

    fn source_reload_fired(&mut self, deadline: Instant) -> Task<Message> {
        // A queued wake may be superseded by focus, a new binding, or a
        // read in flight. Only the still-pending wake can start a read.
        if self.refresh_ui.source_reload.due() != Some(deadline) {
            return Task::none();
        }
        let panes = self.refresh_changed_panes();
        let remote = crate::device::is_remote();
        if remote {
            self.refresh_ui.device_source_poll.started();
            let reports = self.refresh_ui.device_source_watch.reports();
            for entry in self.inspector_sources.entries.values_mut() {
                entry.dirty |=
                    entry.cancel.is_none() && (!reports || entry.model.failure().is_some());
            }
        }
        let secondary = self.reload_dirty_secondary_sources();
        if self.refresh_ui.source_cancel.is_some() {
            return Task::batch([panes, secondary]);
        }
        let shown = self.source_control_on_screen();
        let owed = self.refresh_ui.source_reload.owes_bound();
        self.refresh_ui.source_missed |= owed && !shown;
        let key = self
            .sidebar_model
            .source_control
            .as_ref()
            // A mutation reads the worktree again when it finishes.
            .filter(|source| owed && shown && !source.busy())
            .map(|source| source.key.clone());
        let primary = match key {
            // A background read: the rows stay as they are, without the
            // "Refreshing…" state or its stand-down of row actions, which a
            // stream of agent writes would otherwise keep on.
            Some(key) => self.source_control_snapshot_task(key),
            None => {
                self.refresh_ui.source_reload.read_started();
                if !shown {
                    // The other worktrees' reads are all there is to catch
                    // up with what the device watches.
                    self.refresh_ui.device_source_watch.read_started();
                }
                // A filter's search owed when the panel went away is not
                // under way, so the panel must not say it is.
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.set_reloading(false);
                }
                // No read of it ends to owe its next poll.
                if remote && shown {
                    self.schedule_device_source_read()
                } else {
                    Task::none()
                }
            }
        };
        Task::batch([panes, primary, secondary])
    }

    /// The one next refresh wake.  This is deliberately a deadline instead of
    /// an interval: a quiet workspace has no subscription at all, while a
    /// GitHub backoff or failed watch wakes exactly when it can do work again.
    pub(super) fn refresh_deadline(&self, now: Instant) -> Option<Instant> {
        let mut deadline = None;
        let mut include = |candidate: Option<Instant>| {
            if let Some(candidate) = candidate {
                deadline =
                    Some(deadline.map_or(candidate, |current: Instant| current.min(candidate)));
            }
        };

        include(self.refresh_ui.reconciliation_due);
        include(self.refresh_ui.pull_requests_due);
        include(self.first_send_reason_due());

        if crate::device::is_remote() {
            include(self.project_refresh_deadline(now, true));
            return deadline;
        }

        include(self.refresh_ui.git.fallback_refresh_deadline(now));
        include(self.shared_project_recovery.retry_deadline());
        include(self.refresh_ui.folder_look_due);

        include(self.project_refresh_deadline(now, false));
        deadline
    }

    /// Consumers without their own event stream retry at a stored deadline.
    /// Their cadence is visible-work-only; chats and terminals do not enter
    /// this set once their handoff has settled.
    fn reconciliation_refresh_needed(&self) -> bool {
        self.document_tone.is_stale()
            || !self.refresh_ui.gone.is_empty()
            || !self.terminal_recovery.pending_handoffs.is_empty()
            || self.shared_views.blocked.iter().any(|scope| {
                !self
                    .shared_views
                    .awaiting_saved_checkouts
                    .contains_key(scope)
                    && !self
                        .shared_views
                        .refused_saved_checkouts
                        .contains_key(scope)
            })
            || self.cards.iter().any(|(&card, runtime)| {
                self.workspace.visibility(card) == Some(VisibilityClass::Visible)
                    && matches!(runtime, CardRuntime::Repository(_))
            })
            || (self.workspace_shown()
                && self.refresh_ui.source_cancel.is_none()
                && self
                    .sidebar_model
                    .source_control
                    .as_ref()
                    .is_some_and(|source| self.source_control_reloads(source)))
    }

    /// Whether the Changes panel keeps itself current by reading again: not
    /// while it is at work, nor while its project's folder is gone.
    fn source_control_reloads(&self, source: &sidebar::SourceControlModel) -> bool {
        !source.busy()
            && self
                .refresh_ui
                .gone
                .get(&source.key.project_id)
                .is_none_or(|gone| gone.present)
    }

    /// Looks whether a project whose read just failed is one whose folder is
    /// gone. Either way it is read again by itself: once the folder is back,
    /// or after a wait where it is there.
    pub(super) fn look_for_unread_project(&self, project: ProjectId) -> Task<Message> {
        if crate::device::is_remote() || self.project_elsewhere(project) {
            return Task::none();
        }
        self.sidebar_model
            .project(project)
            .map_or_else(Task::none, root_check_task)
    }

    /// Looks for the folder of every project known to have lost its own,
    /// except where a read has just failed and waits its turn.
    fn look_for_gone_projects(&mut self) -> Task<Message> {
        let now = Instant::now();
        let model = &self.sidebar_model;
        let mut looks = Vec::new();
        self.refresh_ui.gone.retain(|&id, gone| {
            let Some(row) = model
                .project(id)
                .filter(|project| project.unreachable.is_some())
            else {
                return false;
            };
            if !row.reloading && !gone.looking && !gone.waits(now) {
                gone.looking = true;
                looks.push(root_check_task(row));
            }
            true
        });
        Task::batch(looks)
    }

    /// This computer's folder projects, but for those already known to be
    /// unreadable.
    fn readable_folders(&self) -> impl Iterator<Item = &SidebarProject> {
        self.sidebar_model.projects.iter().filter(|project| {
            project.kind == ProjectKind::Folder
                && project.unreachable.is_none()
                && !self.project_elsewhere(project.id)
        })
    }

    /// Looks whether the readable folder projects are still there, when that
    /// is due.
    fn look_for_folders(&mut self, now: Instant) -> Task<Message> {
        if self.refresh_ui.folder_look_due.is_none_or(|due| now < due) {
            return Task::none();
        }
        // The next is due an interval after this update.
        self.refresh_ui.folder_look_due = None;
        let (projects, looks): (Vec<_>, Vec<_>) = self
            .readable_folders()
            .filter(|project| !self.refresh_ui.folder_looks.contains(&project.id))
            .map(|project| (project.id, root_check_task(project)))
            .unzip();
        self.refresh_ui.folder_looks.extend(projects);
        Task::batch(looks)
    }

    fn project_root_checked(&mut self, project: ProjectId, present: bool) -> Task<Message> {
        if let Some(gone) = self.refresh_ui.gone.get_mut(&project) {
            gone.looking = false;
        }
        self.refresh_ui.folder_looks.remove(&project);
        // A read under way settles it.
        let Some(row) = self
            .sidebar_model
            .project(project)
            .filter(|row| !row.reloading)
        else {
            return Task::none();
        };
        if row.unreachable.is_none() {
            // A Git project's own reads say when its folder is gone.
            if present || row.kind != ProjectKind::Folder {
                return Task::none();
            }
            let error = repository_load::project_path_load_error(
                &row.repository,
                Some(row.kind),
                std::io::ErrorKind::NotFound.into(),
            );
            return self.project_root_gone(project, error);
        }
        if !present {
            self.refresh_ui.gone.insert(project, Gone::default());
            return Task::none();
        }
        let now = Instant::now();
        let Some(gone) = self.refresh_ui.gone.get(&project) else {
            // The folder was there all along. What kept it from being read may
            // pass, as a busy disk does, but reading it at once would likely
            // only meet it again.
            let mut wait = Gone {
                present: true,
                ..Gone::default()
            };
            wait.read_failed(now);
            self.refresh_ui.gone.insert(project, wait);
            return Task::none();
        };
        // One that came back is read, unless a read failed since this look
        // began.
        if gone.waits(now) {
            return Task::none();
        }
        let (repository, kind) = (row.repository.clone(), row.kind);
        let read = self.project_load_task(repository, Some(project), false, Some(kind));
        if let Some(gone) = self.refresh_ui.gone.get_mut(&project) {
            gone.automatic = true;
        }
        read
    }

    pub(super) fn sync_refresh_reconciliation_deadline(&mut self) {
        self.sync_git_shown();
        let now = Instant::now();
        self.refresh_ui.schedule.observe(
            self.sidebar_model.projects.iter().map(|project| project.id),
            now,
        );
        // `polling::ready_at` is wall-clock state. Capture its translation
        // while handling an update, never while rebuilding a subscription;
        // otherwise a GitHub backoff continually changes the one-shot id.
        let wall_now = crate::github::polling::now();
        self.refresh_ui.schedule.observe_host_ready(
            self.repository_load
                .review_repositories
                .iter()
                .map(|(&project, repository)| {
                    (
                        project,
                        crate::github::polling::ready_at(&repository.authority()),
                    )
                }),
            wall_now,
            now,
        );
        let selected = sidebar::selected_project(&self.sidebar_model, &self.sidebar_state)
            .map(|project| project.id);
        if std::mem::replace(&mut self.refresh_ui.selected, selected) != selected
            && let Some(gone) = selected.and_then(|id| self.refresh_ui.gone.get_mut(&id))
            && gone.retry_at.take().is_some()
        {
            // The next tick looks for its folder.
            self.refresh_ui.reconciliation_due = Some(now);
        }
        let needed = self.reconciliation_refresh_needed();
        self.refresh_ui.reconcile_deadline(needed);
        if self.readable_folders().next().is_some() {
            self.refresh_ui
                .folder_look_due
                .get_or_insert(now + FOLDER_LOOK_INTERVAL);
        } else {
            self.refresh_ui.folder_look_due = None;
        }
        self.refresh_ui.pull_requests_due = if self.refresh_ui.watching()
            && !self.modal_is_open()
            && !self.window_exit.update_prepared
        {
            let mut earliest: Option<Instant> = None;
            let visible_pr_cards: Vec<CardId> = self
                .workspace
                .mounted_visibility()
                .filter_map(|(card, visibility)| {
                    (visibility == VisibilityClass::Visible
                        && matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(pane)) if pane.shows_review()))
                    .then_some(card)
                })
                .collect();
            for card in visible_pr_cards {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
                    && let Some(due) = pane.review.next_refresh_at(now, wall_now)
                {
                    earliest = Some(earliest.map_or(due, |current| current.min(due)));
                }
            }
            if earliest.is_some()
                && earliest == self.refresh_ui.fired_pull_requests_due
                && earliest.is_some_and(|due| due <= now)
            {
                // A finished RefreshDeadline(d) keeps its subscription identity;
                // advance past an unchanged already-fired deadline so a wall-clock
                // boundary race can never lose the wake.
                earliest = Some(now + Duration::from_secs(1));
            }
            if earliest != self.refresh_ui.fired_pull_requests_due {
                self.refresh_ui.fired_pull_requests_due = None;
            }
            earliest
        } else {
            self.refresh_ui.fired_pull_requests_due = None;
            None
        };
    }

    /// When a device project that lost the connection is next read: never
    /// while another read is out, whose result sets the next.
    pub(super) fn lost_probe_deadline(&self) -> Option<Instant> {
        if !crate::device::is_remote()
            || self.device_ui.disconnected.is_empty()
            || self.read_in_flight()
        {
            return None;
        }
        self.device_ui.probe.due_at()
    }

    pub(super) fn read_in_flight(&self) -> bool {
        !self.project_ui.resolving_picks.is_empty()
            || self.refresh_ui.projects.iter().any(|(id, cancellation)| {
                self.repository_load.generations.contains_key(id) && !cancellation.is_cancelled()
            })
    }

    /// Compute the next selected/other project poll without turning a
    /// not-yet-due project into a fixed app tick. Local windows poll GitHub;
    /// device windows use the same scheduler to reload their daemon catalog.
    fn project_refresh_deadline(&self, now: Instant, remote: bool) -> Option<Instant> {
        if self.read_in_flight() {
            // A result message re-arms the subscription. Starting another
            // read while one is in flight was never useful.
            return None;
        }
        let selected = sidebar::selected_project(&self.sidebar_model, &self.sidebar_state)
            .filter(|project| {
                remote
                    || (project.kind == ProjectKind::Git
                        && !self.refresh_ui.gone.contains_key(&project.id))
            })
            .map(|project| project.id);
        let project_deadline = |project: &SidebarProject, interval| {
            let due = self
                .refresh_ui
                .schedule
                .due_at(project.id, interval, false, now);
            if remote {
                return due;
            }
            self.refresh_ui
                .schedule
                .host_ready_at(project.id)
                .map(|ready_at| due.max(ready_at))
                .unwrap_or(due)
        };
        let mut earliest = selected.and_then(|id| {
            self.sidebar_model
                .project(id)
                .map(|project| project_deadline(project, SELECTED_PROJECT_INTERVAL))
        });
        for project in self.sidebar_model.projects.iter().filter(|project| {
            Some(project.id) != selected
                && project.unreachable.is_none()
                && (remote || project.kind == ProjectKind::Git)
        }) {
            let interval = if remote || project.has_open_pull_request() {
                ACTIVE_PROJECT_INTERVAL
            } else {
                IDLE_PROJECT_INTERVAL
            };
            let due = project_deadline(project, interval);
            earliest = Some(earliest.map_or(due, |current| current.min(due)));
        }
        earliest
    }

    pub(super) fn update_refresh(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Tick => {
                self.refresh_ui.reconciliation_tick_fired();
                self.refresh(false)
            }
            Action::Focused(window, focused) if self.core.main_window_id() == Some(window) => {
                self.main_window_focus_changed(focused)
            }
            // The palette drawn as a surface of its own has the keyboard
            // while it is open, and closes once it loses it for good.
            #[cfg(target_os = "linux")]
            Action::Focused(window, focused) => match self.note_overlay_keyboard(window, focused) {
                Some(true) if !focused => self.palette_may_have_lost_keyboard(),
                _ => Task::none(),
            },
            #[cfg(not(target_os = "linux"))]
            Action::Focused(..) => Task::none(),
            Action::Occluded(window, occluded) if self.core.main_window_id() == Some(window) => {
                self.main_window_occlusion_changed(occluded)
            }
            Action::Occluded(..) => Task::none(),
            Action::SourceReload(deadline) => self.source_reload_fired(deadline),
            Action::DeviceSourceWatched(id) => self.device_sources_watched(id),
            Action::DeviceSourceChanged(id) => {
                self.device_sources_changed(id);
                Task::none()
            }
            Action::ProbeLost => self
                .probe_lost_projects(Instant::now())
                .unwrap_or_else(Task::none),
            Action::LabelsLapsed => Task::none(),
            Action::RootChecked { project, present } => self.project_root_checked(project, present),
        }
    }

    /// Everything that follows the main window's focus. Keyboard-bound state
    /// always tracks focus; live-pane catch-up runs when [`State::watching`]
    /// transitions from inactive to active (which is focus regain on
    /// compositors that supply no occlusion signal).
    pub(super) fn main_window_focus_changed(&mut self, focused: bool) -> Task<Message> {
        let regained_focus = focused && !self.refresh_ui.focused;
        let was_watching = self.refresh_ui.watching();
        let mut palette = Task::none();
        if !focused {
            // Opening the palette as a surface of its own takes the keyboard
            // from the window, which the surface is told of a moment later;
            // a compositor that never gives the surface the keyboard leaves
            // it with the window, until the reader goes elsewhere.
            #[cfg(target_os = "linux")]
            self.overlay_keyboard_on_its_way();
            palette = self.palette_may_have_lost_keyboard();
            self.tab_history.finish(self.workspace.focused());
            // Losing the window is not a choice of workspace, and the
            // release that would have made one never arrives.
            self.cancel_workspace_preview();
            // Nor does the release that would end push-to-talk.
            self.dictation_unfocused();
        }
        self.refresh_ui.focused = focused;
        let now_watching = self.refresh_ui.watching();
        let regained_watching = now_watching && !was_watching;
        if !now_watching {
            self.work_ui.watch_detached();
        }
        crate::ui_controls::animate_activity(now_watching);
        let mut tasks = Vec::new();
        if !focused {
            tasks.push(palette);
            tasks.push(self.accounts_focus_changed(false, false));
        }
        if regained_focus {
            // Coming back to the window is coming back to the pane in use.
            tasks.push(self.focus_pane_keyboard_on_activation());
            // Settings files edited while away show in an open permissions
            // picker.
            tasks.push(self.reread_open_permission_settings());
        }
        // An agent may have been installed or signed in to from a terminal,
        // perhaps one beside the window, which then stayed in view.
        let agents_listed = regained_focus && self.start_page_lists_agents();
        if agents_listed {
            self.recheck_signed_out_accounts();
        }
        if regained_watching {
            tasks.push(self.catch_up_watching());
        } else {
            if agents_listed {
                tasks.push(self.accounts_watching_regained());
            }
            // So may GitHub, which an open pull request form waits on. A
            // window still out of view reads it once it is seen again.
            if regained_focus && now_watching && !self.window_exit.update_prepared {
                tasks.push(self.read_pull_request_project());
            }
        }
        Task::batch(tasks)
    }

    /// Everything that follows the main window's occlusion or hidden state.
    /// Keeps live panes watching while visible on screen even if unfocused,
    /// stops watching when covered/minimized/suspended, and catches up when
    /// the window becomes visible again.
    pub(super) fn main_window_occlusion_changed(&mut self, occluded: bool) -> Task<Message> {
        let was_watching = self.refresh_ui.watching();
        self.refresh_ui.occluded = Some(occluded);
        let now_watching = self.refresh_ui.watching();
        if !now_watching {
            self.work_ui.watch_detached();
        }
        crate::ui_controls::animate_activity(now_watching);
        // Not part of catching up, which regained focus also does and hiding
        // doesn't.
        let load = self.sync_device_load_watch();
        if now_watching && !was_watching {
            Task::batch([load, self.catch_up_watching()])
        } else {
            load
        }
    }

    /// Catches up panes and feeds that watch or poll only while the window
    /// can be seen.
    fn catch_up_watching(&mut self) -> Task<Message> {
        self.device_source_activity(true);
        self.project_page.catch_up();
        // Someone is back to look: a project the device lost is read now.
        self.device_ui.probe.wake(Instant::now());
        Task::batch([
            // A request that arrived while away is offered on return.
            self.read_owed_automation_requests(),
            self.refresh(true),
            self.accounts_watching_regained(),
            self.installation_focus_regained(),
            self.review_requests_focus_regained(),
            self.candidates_caught_up(),
            // What automations did about prompts while away shows on the
            // prompts they left at once, not at the next poll.
            self.update_prompt_answering(crate::prompt_answering_ui::Action::Refresh),
        ])
    }

    /// Panes that read themselves again only while on screen in a visible
    /// window catch up as soon as one comes into view, by scrolling, a
    /// change of channel or workspace, or a dialog closing, rather than at
    /// their next tick. They read only what is due, so this adds no reads
    /// the tick would not have made. Becoming visible again catches every pane
    /// up through [`Self::refresh`] instead.
    pub(super) fn catch_up_panes_shown_again(&mut self) -> Option<Task<Message>> {
        if !self.refresh_ui.watching() || self.modal_is_open() || self.window_exit.update_prepared {
            // Nothing is read meanwhile, so every pane on screen counts as
            // shown again once reading resumes, and reads what fell due.
            self.refresh_ui.shown_reviews.clear();
            self.refresh_ui.shown_candidates = false;
            self.refresh_ui.shown_accounts = false;
            return None;
        }
        let mut shown = 0;
        let mut newly = Vec::new();
        for (card, visibility) in self.workspace.mounted_visibility() {
            if visibility == VisibilityClass::Visible
                && matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(pane)) if pane.shows_review())
            {
                shown += 1;
                if !self.refresh_ui.shown_reviews.contains(&card) {
                    newly.push(card);
                }
            }
        }
        if !newly.is_empty() || shown != self.refresh_ui.shown_reviews.len() {
            let cards = &self.cards;
            let workspace = &self.workspace;
            self.refresh_ui.shown_reviews.retain(|card| {
                let shows_review = |runtime: &CardRuntime| {
                    matches!(runtime, CardRuntime::PullRequests(pane) if pane.shows_review())
                };
                cards.get(card).is_some_and(shows_review)
                    && workspace.visibility(*card) == Some(VisibilityClass::Visible)
            });
            self.refresh_ui.shown_reviews.extend_from_slice(&newly);
        }
        let candidates = self.work_pane_visible();
        let candidates_newly = candidates && !self.refresh_ui.shown_candidates;
        self.refresh_ui.shown_candidates = candidates;
        let accounts = self.accounts_pane_on_screen();
        let accounts_newly = accounts && !self.refresh_ui.shown_accounts;
        self.refresh_ui.shown_accounts = accounts;
        if newly.is_empty() && !candidates_newly && !accounts_newly {
            return None;
        }
        let now = Instant::now();
        let mut tasks = newly
            .into_iter()
            .map(|card| {
                self.apply_pull_request_review(card, pull_request_review::Action::RefreshIfDue(now))
            })
            .collect::<Vec<_>>();
        if candidates_newly {
            tasks.push(self.candidates_caught_up());
        }
        if accounts_newly {
            tasks.push(self.accounts_pane_shown_again());
        }
        Some(Task::batch(tasks))
    }

    /// Owes a read to what is on screen and went without one, because it was
    /// out of view as its checkout changed or was being read already. Moving
    /// the workspace projects nothing, so a diff that this brings into view
    /// has its worktree's changes read here, and new files watched for if it
    /// lists them.
    pub(super) fn catch_up_shown_changes(&mut self) -> Option<Task<Message>> {
        let visible = |card| self.workspace.stays_visible(card);
        let pane = self.refresh_ui.changed_panes.iter().any(|&card| {
            visible(card)
                && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                    if !runtime.file_list_read_outstanding())
        });
        let source = self.refresh_ui.source_missed && self.source_control_on_screen();
        let mut diffs = Vec::new();
        for (card, visibility) in self.workspace.mounted_visibility() {
            if visibility == VisibilityClass::Visible
                && !self.workspace.is_passing(card)
                && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.shows_diff())
            {
                diffs.push(card);
            }
        }
        if source {
            self.refresh_ui.source_missed = false;
            self.refresh_ui.source_reload.owe(Instant::now(), false);
        }
        if pane {
            self.refresh_ui
                .source_reload
                .owe_others(Instant::now(), false);
        }
        if diffs.is_empty() && self.refresh_ui.shown_diffs.is_empty() {
            return None;
        }
        let shown = std::mem::replace(&mut self.refresh_ui.shown_diffs, diffs);
        (self.refresh_ui.shown_diffs.iter())
            .any(|card| !shown.contains(card))
            .then(|| {
                let sources = self.sync_inspector_sources();
                let sources = Task::batch([sources, self.refresh_git_interest()]);
                if crate::device::is_remote() {
                    let read = self.schedule_device_source_read();
                    // The read already owed may be a rare one.
                    self.expedite_device_search();
                    Task::batch([sources, read])
                } else {
                    sources
                }
            })
    }

    /// Catches up pull request panes after computer sleep or device reconnect:
    /// visible panes refresh immediately if their host's GitHub budget admits
    /// it, while hidden or unfocused panes mark themselves owed so they read as
    /// soon as they return to view (never bypassing active rate-limit pauses).
    pub(super) fn catch_up_pull_requests(&mut self, project: Option<ProjectId>) -> Task<Message> {
        let can_read = self.refresh_ui.watching()
            && !self.modal_is_open()
            && !self.window_exit.update_prepared;
        let mut visible = Vec::new();
        let mut hidden = Vec::new();
        for (&card, runtime) in &self.cards {
            let CardRuntime::PullRequests(pane) = runtime else {
                continue;
            };
            if let Some(project_id) = project
                && pane.project(&self.sidebar_model) != Some(project_id)
            {
                continue;
            }
            if can_read
                && pane.shows_review()
                && self.workspace.visibility(card) == Some(VisibilityClass::Visible)
            {
                visible.push(card);
            } else {
                hidden.push(card);
            }
        }
        for card in hidden {
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                pane.review.mark_catch_up();
            }
        }
        Task::batch(
            visible
                .into_iter()
                .map(|card| {
                    self.apply_pull_request_review(card, pull_request_review::Action::CatchUp)
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Asks each pull request list and review on screen whether it is due a
    /// read: at once on a return to the window, otherwise on their cadence.
    /// Each answers through the host's shared GitHub pacing.
    fn refresh_shown_pull_requests(&mut self, regained_focus: bool, now: Instant) -> Task<Message> {
        let shown = self
            .cards
            .iter()
            .filter_map(|(&card, runtime)| {
                (self.workspace.visibility(card) == Some(VisibilityClass::Visible)
                    && matches!(runtime, CardRuntime::PullRequests(pane) if pane.shows_review()))
                .then_some(card)
            })
            .collect::<Vec<_>>();
        Task::batch(
            shown
                .into_iter()
                .map(|card| {
                    self.apply_pull_request_review(
                        card,
                        if regained_focus {
                            pull_request_review::Action::BrowserFocused
                        } else {
                            pull_request_review::Action::RefreshIfDue(now)
                        },
                    )
                })
                .collect::<Vec<_>>(),
        )
    }

    fn refresh(&mut self, regained_focus: bool) -> Task<Message> {
        // Device windows refresh their navigation catalog through the daemon.
        // Git, editor and filesystem refreshes below remain local-only.
        if !self.refresh_ui.watching() || self.window_exit.update_prepared {
            return Task::none();
        }
        if self.modal_is_open() {
            // Someone back from signing in to GitHub finds that their pull
            // request can be created.
            return if regained_focus {
                self.read_pull_request_project()
            } else {
                Task::none()
            };
        }
        // Focus return may race a deadline which became due while unfocused.
        // This refresh performs the same reconciliation, so consume it rather
        // than immediately doing the work a second time on a stale Tick.
        self.refresh_ui.reconciliation_tick_fired();
        if crate::device::is_remote() {
            self.refresh_ui.projects.retain(|id, cancellation| {
                self.repository_load.generations.contains_key(id) && !cancellation.is_cancelled()
            });
            let projects = &self.sidebar_model.projects;
            self.refresh_ui
                .schedule
                .retain(|id| projects.iter().any(|project| project.id == id));
            // Another device's projects are read on that device.
            let selected = sidebar::selected_project(&self.sidebar_model, &self.sidebar_state)
                .map(|project| project.id)
                .filter(|id| !self.project_elsewhere(*id));
            let target = self.refresh_ui.schedule.next(
                selected,
                projects
                    .iter()
                    .filter(|project| {
                        project.unreachable.is_none() && !self.project_elsewhere(project.id)
                    })
                    .map(|project| (project.id, ACTIVE_PROJECT_INTERVAL)),
                &self.refresh_ui.projects,
                regained_focus,
                Instant::now(),
            );
            let project = target
                .and_then(|id| self.sidebar_model.project(id))
                .map(|project| (project.id, project.repository.clone(), project.kind))
                .map_or_else(Task::none, |(id, repository, kind)| {
                    self.project_load_task(repository, Some(id), false, Some(kind))
                });
            // A device window's pull request panes read GitHub here, through
            // the same pacing, so they keep current as a local window's do.
            return Task::batch([
                project,
                self.refresh_shown_pull_requests(regained_focus, Instant::now()),
            ]);
        }
        let now = Instant::now();
        let mut tasks = vec![self.retry_shared_checkouts(now, regained_focus)];
        if regained_focus {
            // Someone is back, perhaps from putting right what kept these from
            // being read.
            for gone in self.refresh_ui.gone.values_mut() {
                gone.retry_at = None;
            }
        }
        tasks.push(self.look_for_gone_projects());
        tasks.push(self.look_for_folders(now));
        tasks.push(self.git_fallback_tick());
        tasks.push(self.commit_terminal_handoffs());
        for (&card, runtime) in &mut self.cards {
            if self.workspace.visibility(card) == Some(VisibilityClass::Visible)
                && let CardRuntime::Repository(runtime) = runtime
            {
                tasks.push(repository_task(runtime.refresh_visible(card)));
            }
        }
        if self.workspace_shown()
            && self.refresh_ui.source_cancel.is_none()
            && let Some(key) = self
                .sidebar_model
                .source_control
                .as_ref()
                .filter(|source| self.source_control_reloads(source))
                .map(|source| source.key.clone())
        {
            tasks.push(self.reload_source_control(&key));
        }
        tasks.push(self.refresh_shown_pull_requests(regained_focus, now));
        if regained_focus {
            tasks.push(self.check_project_folders());
        }
        let projects = &self.sidebar_model.projects;
        self.refresh_ui
            .schedule
            .retain(|id| projects.iter().any(|project| project.id == id));
        self.refresh_ui.projects.retain(|id, cancellation| {
            self.repository_load.generations.contains_key(id) && !cancellation.is_cancelled()
        });
        // A focus-regain poll of the existing row must not supersede a
        // picker read under another ID. Wait through discovery and the read,
        // then resume polling without waiting for a publication receipt.
        if !self.project_ui.resolving_picks.is_empty()
            || self
                .refresh_ui
                .projects
                .keys()
                .any(|id| self.project_ui.resolved_picks.contains_key(id))
        {
            return Task::batch(tasks);
        }
        // A project whose checkout could not be read is retried from its row
        // rather than in the background, unless it is selected.
        if let Some(id) = self.next_github_project(
            sidebar::selected_project(&self.sidebar_model, &self.sidebar_state)
                .map(|project| project.id),
            regained_focus,
            now,
        ) {
            tasks.push(self.github_read_task(id));
        }
        Task::batch(tasks)
    }

    pub(super) fn cancel_source_read(&mut self) {
        if let Some(cancel) = self.refresh_ui.source_cancel.take() {
            cancel.cancel();
        }
        self.refresh_ui.source_generation = self.refresh_ui.source_generation.wrapping_add(1);
    }

    /// Reads the project at `path`. The GitHub repository its remotes name
    /// arrives ahead of the first answer from gh, so its pull requests open
    /// here meanwhile. A device that can't be asked about GitHub has none.
    pub(super) fn repository_read_task(
        &mut self,
        path: PathBuf,
        project_id: ProjectId,
        generation: u64,
        open_cards: bool,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        let identity = (kind != Some(ProjectKind::Folder)
            && self.repository_load.read_repository(project_id).is_none()
            && !self
                .repository_load
                .github_availability
                .contains_key(&project_id)
            && self.device_outdated_reason(project_id).is_none())
        .then(|| identity_task(path.clone(), project_id));
        let read = self.project_read_task(path, project_id, generation, open_cards, kind);
        match identity {
            Some(identity) => Task::batch([identity, read]),
            None => read,
        }
    }

    fn project_read_task(
        &mut self,
        path: PathBuf,
        project_id: ProjectId,
        generation: u64,
        open_cards: bool,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        if crate::device::is_remote() {
            return self.device_project_read_task(
                path,
                project_id,
                generation,
                kind,
                super::device_ui::LOST_READ_RETRY_BUDGET,
            );
        }
        self.refresh_ui.schedule.started(project_id, Instant::now());
        self.refresh_ui.git.forget(project_id);
        // Only a read that succeeds ends the wait for its folder.
        if let Some(gone) = self.refresh_ui.gone.get_mut(&project_id) {
            gone.automatic = false;
        }
        let cancellation = CancellationToken::default();
        if let Some(previous) = self
            .refresh_ui
            .projects
            .insert(project_id, cancellation.clone())
        {
            previous.cancel();
        }
        // The picker can use an alias for a project registered as a Folder.
        // Resolve its path once, in the loader, before consulting these rows.
        let mut known = self.known_projects();
        if let (Some(key), Some(kind)) = (self.project_ui.resolved_picks.get(&project_id), kind) {
            known.push((key.clone(), kind));
        }
        let kind = kind.or_else(|| self.sidebar_model.project(project_id).map(|row| row.kind));
        let shared = self
            .shared_project_recovery
            .reserve_read(project_id)
            .map(|request| (path.clone(), request));
        // A main checkout kept apart from its Git directory may be named by
        // nothing there, so a read of the project starts from the one known.
        let relocated = self
            .sidebar_model
            .project(project_id)
            .filter(|project| project.is_relocated() && project.repository == path);
        let checkout = relocated.and_then(|project| project.primary.clone());
        let sole = relocated.and_then(sole_checkout);
        // What is read may turn out to be the project of another row, whose
        // main checkout may have moved here.
        let others: Vec<_> = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| project.id != project_id && project.is_relocated())
            .filter_map(|project| Some((project.repository.clone(), project.primary.clone()?)))
            .collect();
        // Shared adoption publishes the local checkout even when GitHub is
        // slow. The ordinary focused refresh reads its pull requests later.
        let read_github = shared.is_none();
        cosmic::task::future(async move {
            let read_cancel = cancellation.clone();
            let read = move || {
                // The Git directory reads well without its checkout, and would
                // pass for the main checkout itself where there is no other.
                if sole.is_some()
                    && let Some((missing, error)) =
                        repository_load::missing_root(&path, sole.as_deref())
                    && !repository_load::outlives_checkout(&path, &read_cancel)
                {
                    return Err(repository_load::project_path_load_error(
                        missing,
                        Some(ProjectKind::Git),
                        error,
                    ));
                }
                let from = checkout
                    .filter(|checkout| {
                        crate::project_location::is_primary_checkout(checkout, &path)
                    })
                    .unwrap_or_else(|| path.clone());
                let mut loaded = load_known_project(
                    &path,
                    &from,
                    project_id,
                    read_cancel,
                    read_github,
                    kind,
                    &known,
                )?;
                loaded.missing_checkout = others
                    .into_iter()
                    .find(|(repository, checkout)| {
                        *repository == loaded.project.repository
                            && repository_load::missing_root(checkout, None).is_some()
                    })
                    .map(|(_, checkout)| checkout);
                Ok(loaded)
            };
            let result = if let Some((path, request)) = shared {
                request.run(path, kind, cancellation, read).await
            } else {
                tokio::task::spawn_blocking(read)
                    .await
                    .map_err(|error| {
                        tracing::warn!(%error, "repository loader join failed");
                        repository_load::RepositoryLoadError::with_cause(
                            "The project reader stopped unexpectedly",
                            error.to_string(),
                        )
                    })
                    .and_then(|result| result)
            };
            Message::RepositoryLoaded {
                open_cards,
                project_id,
                generation,
                result: result.map(Box::new),
            }
        })
    }
}

/// Reads which GitHub repository the remotes of the checkout at `path` name.
/// A folder, or a checkout that can't be read, names none; its load says why.
fn identity_task(path: PathBuf, project_id: ProjectId) -> Task<Message> {
    let read = move || {
        let remotes = cagents_source_control::window_review(&path)
            .1
            .remotes(&path, &CancellationToken::default())
            .ok()?;
        review_request_ui::RepositoryBinding::from_remotes(&path, &remotes).local
    };
    iced::Task::future(async move { tokio::task::spawn_blocking(read).await.ok().flatten() })
        .and_then(move |repository| {
            cosmic::task::message(Message::RepositoryIdentified {
                project_id,
                repository,
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::{FileWatch, Observed, Reply, Target, device::DeviceWatches};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn projects<const N: usize>() -> [ProjectId; N] {
        std::array::from_fn(|_| ProjectId::new())
    }

    fn active<const N: usize>(projects: [ProjectId; N]) -> [(ProjectId, Duration); N] {
        projects.map(|project| (project, ACTIVE_PROJECT_INTERVAL))
    }

    fn recipe_identities(subscription: Subscription<Message>) -> Vec<u64> {
        use cosmic::iced::advanced::subscription::{Hasher, Recipe, into_recipes};
        use std::hash::Hasher as _;

        into_recipes(subscription)
            .iter()
            .map(|recipe| {
                let mut hasher = Hasher::default();
                Recipe::hash(&**recipe, &mut hasher);
                hasher.finish()
            })
            .collect()
    }

    /// Spinners take their cadence from the main window's focus and nothing
    /// else: another window's focus changes must neither slow nor restore it.
    #[test]
    fn activity_spinners_run_at_full_cadence_only_while_the_main_window_is_focused() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        let other = window::Id::unique();
        assert!(!crate::ui_controls::activity_animates());

        drop(app.update(Message::RefreshUi(Action::Focused(main, true))));
        assert!(crate::ui_controls::activity_animates());
        drop(app.update(Message::RefreshUi(Action::Focused(other, false))));
        assert!(crate::ui_controls::activity_animates());

        drop(app.update(Message::RefreshUi(Action::Focused(main, false))));
        assert!(!crate::ui_controls::activity_animates());
        drop(app.update(Message::RefreshUi(Action::Focused(other, true))));
        assert!(!crate::ui_controls::activity_animates());
    }

    #[test]
    fn settled_chat_and_terminal_workspaces_do_not_arm_a_refresh_timer() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;

        assert_eq!(
            app.refresh_subscription().units(),
            0,
            "daemon wakes keep settled chats and terminals current without polling"
        );
    }

    #[test]
    fn pending_refresh_consumers_keep_the_timer_armed() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;

        app.shared_views
            .blocked
            .insert(crate::workspace_model::views::Scope::Channel(
                crate::model::ChannelId::new(),
            ));
        app.sync_refresh_reconciliation_deadline();
        assert_ne!(app.refresh_subscription().units(), 0);
        app.shared_views.blocked.clear();

        let terminal = match super::super::tests::terminal_card_state().kind {
            CardKind::Terminal(terminal) => terminal,
            _ => unreachable!("test terminal card has a terminal session"),
        };
        app.terminal_recovery.owe_handoff(&terminal);
        app.sync_refresh_reconciliation_deadline();
        assert_ne!(app.refresh_subscription().units(), 0);
    }

    #[test]
    fn stale_document_tone_arms_a_one_shot_refresh_deadline() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;
        app.document_tone
            .mark_stale_for(crate::settings::AppTheme::System);
        app.refresh_ui.arm_reconciliation();

        assert_ne!(app.refresh_subscription().units(), 0);
    }

    #[test]
    fn a_blocked_scope_set_free_is_reconciled_sooner_than_its_retry() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.shared_views
            .blocked
            .insert(crate::workspace_model::views::Scope::Channel(
                crate::model::ChannelId::new(),
            ));
        app.sync_refresh_reconciliation_deadline();
        let retry = app.refresh_ui.reconciliation_due.unwrap();

        app.refresh_ui.hasten_reconciliation();
        app.sync_refresh_reconciliation_deadline();
        let soon = app.refresh_ui.reconciliation_due.unwrap();
        assert!(soon < retry);
        // Asking again doesn't put it off.
        app.refresh_ui.hasten_reconciliation();
        assert_eq!(app.refresh_ui.reconciliation_due, Some(soon));
    }

    #[test]
    fn reconciliation_deadline_keeps_its_subscription_identity_during_unrelated_updates() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.workspace.resize_viewport(1_600.0);
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(card))),
        );
        app.sync_refresh_reconciliation_deadline();
        let before = recipe_identities(app.refresh_subscription());
        assert_eq!(before.len(), 1);

        // A scale-factor event causes a normal app update without changing
        // the visible repository consumer or its stored refresh deadline.
        drop(app.update(Message::WindowScaleFactorChanged(
            cosmic::iced::window::Id::unique(),
            app.window_geometry.scale_factor,
        )));
        assert_eq!(recipe_identities(app.refresh_subscription()), before);
    }

    #[test]
    fn visible_repository_keeps_the_timer_armed() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;
        let card = app.workspace.focused().expect("fixture has a visible card");
        app.workspace.resize_viewport(1_600.0);
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(card))),
        );
        app.sync_refresh_reconciliation_deadline();

        assert_ne!(app.refresh_subscription().units(), 0);
    }

    #[test]
    fn visible_pull_request_pane_gets_its_own_refresh_deadline() {
        use crate::candidates_ui::test_support as list;
        let host = "pr-exact-deadline-app.invalid";
        let repo = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[]);
        app.active_workspace = Some("/repo".into());
        let (browser, _) = app.add_pull_requests_card("/repo".into());
        drop(app.new_native_chat(crate::agent::Provider::Codex, Some("/repo".into())));
        app.workspace.resize_viewport(2_400.0);
        app.workspace.native_scroll(0.0, 2_400.0);
        assert_eq!(
            app.workspace.visibility(browser),
            Some(VisibilityClass::Visible)
        );
        app.refresh_ui.focused = true;
        let now = Instant::now();
        app.refresh_ui.schedule.started(project, now);

        // Before a GitHub source is bound, the visible PR pane does not arm
        // either a 10s reconciliation busy-poll or a PR timer.
        drop(app.apply_pull_request_review(browser, pull_request_review::Action::SetSource(None)));
        app.sync_refresh_reconciliation_deadline();
        assert!(app.refresh_ui.reconciliation_due.is_none());
        assert!(app.refresh_ui.pull_requests_due.is_none());

        // Bind a source and settle its initial list load: the pane schedules
        // its exact 30s cadence (not 10s) with stable subscription identity.
        drop(app.apply_pull_request_review(
            browser,
            pull_request_review::Action::SetSource(Some(pull_request_review::ReviewSource {
                repository: repo,
                worktree: "/repo".into(),
            })),
        ));
        let reply = if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) {
            pull_request_review::test_support::browser_reply(
                &mut pane.review,
                0,
                Ok(crate::github::PullRequestPage {
                    pull_requests: Vec::new(),
                    next_cursor: None,
                }),
            )
        } else {
            panic!("expected pull request pane");
        };
        drop(app.apply_pull_request_review(browser, reply));
        app.sync_refresh_reconciliation_deadline();
        assert!(app.refresh_ui.reconciliation_due.is_none());
        let due = app
            .refresh_ui
            .pull_requests_due
            .expect("exact PR cadence deadline");
        assert!(
            due > Instant::now() + RECONCILIATION_RETRY
                && due <= Instant::now() + Duration::from_secs(31),
            "PR pane wakes at 30s cadence instead of 10s reconciliation: {due:?}"
        );
        let before_ids = recipe_identities(app.refresh_subscription());
        app.sync_refresh_reconciliation_deadline();
        assert_eq!(
            recipe_identities(app.refresh_subscription()),
            before_ids,
            "unrelated updates preserve the PR refresh timer identity"
        );

        // Beneath the page of a branch nobody sees what GitHub would answer.
        // The review counts as shown again once the branch is gone.
        let beneath = |app: &mut Cagents, branch| {
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) else {
                panic!("expected pull request pane");
            };
            pane.branch = branch;
            app.sync_refresh_reconciliation_deadline();
        };
        let item = list::branch("atlas", "fix/zoom", "Keep the zoom", 1);
        let opened = crate::work_ui::CardRef::of(&item);
        let mut candidates = list::viewing(list::board(&["atlas"], vec![item]), Vec::new());
        candidates.set_local(true);
        let (branch, _) = candidates.open_branch(&opened).unwrap();
        drop(app.catch_up_panes_shown_again());
        assert!(app.refresh_ui.shown_reviews.contains(&browser));
        beneath(&mut app, Some(Box::new(branch)));
        assert!(app.refresh_ui.pull_requests_due.is_none());
        assert!(app.catch_up_panes_shown_again().is_none());
        assert!(!app.refresh_ui.shown_reviews.contains(&browser));
        beneath(&mut app, None);
        assert!(app.refresh_ui.pull_requests_due.is_some());
        assert!(app.catch_up_panes_shown_again().is_some());

        // If a Tick fires for an already-past PR deadline and a wall-clock
        // boundary race leaves the pane reporting the exact same past Instant,
        // sync_refresh_reconciliation_deadline advances it so the one-shot
        // subscription identity never stalls forever.
        if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) {
            pane.review.mark_catch_up();
        }
        app.sync_refresh_reconciliation_deadline();
        let fired = app
            .refresh_ui
            .pull_requests_due
            .expect("catch-up deadline armed");
        let fired_ids = recipe_identities(app.refresh_subscription());
        // Simulate Tick firing while refresh_if_due deferred at a 1ms boundary.
        app.refresh_ui.reconciliation_tick_fired();
        app.sync_refresh_reconciliation_deadline();
        let next_due = app
            .refresh_ui
            .pull_requests_due
            .expect("advanced deadline after fired past wake");
        assert!(
            next_due > fired,
            "finished past PR deadline must advance: {next_due:?} vs {fired:?}"
        );
        assert_ne!(
            recipe_identities(app.refresh_subscription()),
            fired_ids,
            "finished past PR deadline must never keep the same one-shot identity"
        );

        // During a 5-minute GitHub rate limit, the PR pane sleeps straight to
        // reset (1 wake instead of 30 wakes).
        let reset = crate::github::polling::now() + 300;
        crate::github::polling::pause(host, crate::github::polling::RateLimit::secondary(reset));
        app.sync_refresh_reconciliation_deadline();
        let paused_due = app
            .refresh_ui
            .pull_requests_due
            .expect("cooldown wake scheduled");
        assert!(
            paused_due >= Instant::now() + Duration::from_secs(295),
            "rate-limited PR pane sleeps until reset: {paused_due:?}"
        );
    }

    #[test]
    fn shown_source_control_gets_its_own_refresh_deadline() {
        use super::super::context_sections::{Action as ContextAction, WorkspaceView};

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.open_pane_inspector_now(card);
        drop(app.handle_context_section(ContextAction::Show(WorkspaceView::SourceControl)));
        assert!(app.workspace_view_shown().is_some());
        assert!(
            app.sidebar_model
                .source_control
                .as_ref()
                .is_some_and(|source| !source.busy())
        );
        app.refresh_ui.focused = true;
        let now = Instant::now();
        for project in &app.sidebar_model.projects {
            app.refresh_ui.schedule.started(project.id, now);
        }
        app.sync_refresh_reconciliation_deadline();

        assert!(
            app.refresh_deadline(Instant::now())
                .is_some_and(|deadline| deadline <= Instant::now() + RECONCILIATION_RETRY)
        );
    }

    /// A burst of watched changes to the panel's checkout reads it once, the
    /// window unfocused; a change to any other checkout reads nothing.
    #[test]
    fn watched_changes_to_the_shown_checkout_reload_the_panel_once() {
        use super::super::context_sections::{Action as ContextAction, WorkspaceView};
        use crate::git_watch::Change;
        use crate::model::WorktreeId;

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("fixture has a focused card");
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.open_pane_inspector_now(card);
        drop(app.handle_context_section(ContextAction::Show(WorkspaceView::SourceControl)));
        let key = app
            .sidebar_model
            .source_control
            .as_ref()
            .unwrap()
            .key
            .clone();
        let finish_read = |app: &mut Cagents, read: SourceControlRead| {
            let request = app.refresh_ui.source_generation;
            drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        };
        // The read showing the panel started has finished.
        finish_read(&mut app, SourceControlRead::Unchanged { digest: None });
        app.refresh_ui.focused = false;
        assert_eq!(app.refresh_subscription().units(), 0);

        let change = |worktree| Change {
            worktrees: BTreeSet::from([worktree]),
            ..Change::default()
        };
        // Through the update's own handling of what the watcher drained:
        // another checkout of the project, or another project's checkout
        // with the same id, owes the panel nothing.
        assert!(app.apply_git_changes([(key.project_id, change(WorktreeId::new()))]));
        assert!(app.apply_git_changes([(ProjectId::new(), change(key.worktree_id))]));
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        let untracked = Change {
            untracked: BTreeSet::from([key.worktree_id]),
            ..Change::default()
        };
        assert_eq!(
            app.source_control_watch_change(key.project_id, &untracked),
            Some(true)
        );

        // A thousand changes to the shown checkout owe it one read, due the
        // delay after the first.
        let before = Instant::now();
        for _ in 0..1_000 {
            assert!(app.apply_git_changes([(key.project_id, change(key.worktree_id))]));
        }
        let after = Instant::now();
        assert!(app.refresh_ui.source_reload.due().is_some_and(|due| due
            >= before + SOURCE_RELOAD_DELAY
            && due <= after + SOURCE_RELOAD_DELAY));
        // Untracked paths alone owe the panel a read and nothing derived,
        // so the update that takes them skips the workspace projection.
        assert!(!app.apply_git_changes([(key.project_id, untracked)]));
        assert_ne!(
            app.refresh_subscription().units(),
            0,
            "an unfocused window still wakes for the panel"
        );
        let generation = app.refresh_ui.source_generation;
        let deadline = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update(Message::RefreshUi(Action::SourceReload(deadline))));
        assert_eq!(app.refresh_ui.source_generation, generation.wrapping_add(1));
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        assert_eq!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .progress_label(),
            None,
            "a background read keeps the rows as they are"
        );

        // A change during that read waits for it rather than cancelling it,
        // and then waits the delay after it.
        app.refresh_ui.source_reload.owe(Instant::now(), false);
        assert_eq!(app.refresh_subscription().units(), 0);
        let generation = app.refresh_ui.source_generation;
        let deadline = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update(Message::RefreshUi(Action::SourceReload(deadline))));
        assert_eq!(
            app.refresh_ui.source_generation, generation,
            "not cancelled"
        );
        let finished = Instant::now();
        finish_read(&mut app, SourceControlRead::Unchanged { digest: None });
        assert!(app.refresh_ui.source_cancel.is_none());
        assert!(
            app.refresh_ui
                .source_reload
                .due()
                .is_some_and(|due| due >= finished + SOURCE_RELOAD_DELAY)
        );
        assert_ne!(app.refresh_subscription().units(), 0);
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(Action::SourceReload(due)));
        assert!(app.refresh_ui.source_cancel.is_some());
        finish_read(&mut app, SourceControlRead::Unchanged { digest: None });

        // Another worktree on screen is read without the panel's.
        let other = ActiveWorktreeKey {
            worktree_id: WorktreeId::new(),
            canonical_path: "/repo/elsewhere".into(),
            ..key.clone()
        };
        let mut model = SourceControlModel::loading(other.clone());
        model.data_state = sidebar::SidebarDataState::Ready;
        app.inspector_sources
            .store_demoted(other.clone(), model, false);
        assert!(!app.inspector_sources.entries[&other].dirty);
        app.apply_git_changes([(other.project_id, change(other.worktree_id))]);
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(Action::SourceReload(due)));
        assert!(app.inspector_sources.entries[&other].cancel.is_some());
        assert!(app.refresh_ui.source_cancel.is_none());
        assert!(!app.refresh_ui.source_missed);
        assert_eq!(app.refresh_ui.source_reload.due(), None);
    }

    #[test]
    fn unchanged_device_polls_back_off_and_a_changed_answer_restores_the_pace() {
        let mut poll = source_control_ui::DeviceSourcePoll::default();
        assert_eq!(poll.delay(true), Duration::from_secs(3));
        assert_eq!(poll.delay(false), Duration::from_secs(15));
        for seconds in [3, 6, 12, 24, 30, 30] {
            poll.started();
            poll.finished(Some(false));
            assert_eq!(poll.delay(true), Duration::from_secs(seconds));
        }
        assert_eq!(poll.delay(false), Duration::from_secs(30));
        poll.started();
        poll.finished(Some(true));
        assert_eq!(poll.delay(true), Duration::from_secs(3));
        assert_eq!(poll.delay(false), Duration::from_secs(15));
        // One failure is tried again as soon; the next ones wait longer.
        for seconds in [3, 30, 30] {
            poll.started();
            poll.finished(None);
            assert_eq!(poll.delay(true), Duration::from_secs(seconds));
        }
        poll.finished(Some(false));
        assert_eq!(poll.delay(true), Duration::from_secs(3));
    }

    /// Whether this process is `test` in a window of a device, which only a
    /// process of its own can be. The first call runs that process.
    fn in_a_device_window(test: &str) -> bool {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_POLL";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return false;
        }
        crate::device::save(crate::device::Device {
            name: "poll-test".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("poll-test")).unwrap();
        true
    }

    /// A window that shows the Changes of a device's checkout, which a read
    /// with `digest` found empty.
    fn showing_device_changes(
        digest: crate::repository::SnapshotDigest,
    ) -> (Cagents, CardId, ActiveWorktreeKey) {
        use super::super::context_sections::{Action as ContextAction, WorkspaceView};

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.open_pane_inspector_now(card);
        drop(app.handle_context_section(ContextAction::Show(WorkspaceView::SourceControl)));
        let key = app
            .sidebar_model
            .source_control
            .as_ref()
            .unwrap()
            .key
            .clone();
        let snapshot = Arc::new(RepositorySnapshot {
            status: StatusSnapshot::default(),
            files: crate::repository::WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        });
        app.sidebar_model.source_control = Some(
            SourceControlModel::ready(key.clone(), &snapshot).built_from(snapshot, Some(digest)),
        );
        (app, card, key)
    }

    /// A device that reports a change each time `version` moves.
    fn a_reporting_device(version: &Arc<AtomicU64>) -> Arc<DeviceWatches> {
        let version = Arc::clone(version);
        DeviceWatches::asking(move |request, cancel| {
            loop {
                let observed = Observed::At(version.load(Ordering::SeqCst).to_string());
                if cancel.is_cancelled()
                    || request
                        .targets
                        .iter()
                        .any(|watched| watched.seen.as_ref() != Some(&observed))
                {
                    let observed = vec![observed; request.targets.len()];
                    return Ok(Reply { observed });
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    }

    /// The panel's read ends and found what it shows.
    fn finish_unchanged(
        app: &mut Cagents,
        key: &ActiveWorktreeKey,
        digest: crate::repository::SnapshotDigest,
    ) {
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(
            key.clone(),
            request,
            Ok(SourceControlRead::Unchanged {
                digest: Some(digest),
            }),
        ));
    }

    /// Has `watch` report what the panel shows, which is then left to it.
    fn rely_on_reports(
        app: &mut Cagents,
        watch: &FileWatch,
        key: &ActiveWorktreeKey,
        digest: crate::repository::SnapshotDigest,
    ) {
        finish_unchanged(app, key, digest);
        app.refresh_ui.device_source_watch =
            device_source_watch::DeviceSourceWatch::through(watch.clone());
        let wanted = app.device_source_targets();
        assert!(wanted.contains(&Target::Checkout(key.canonical_path.clone())));
        let arming = app.refresh_ui.device_source_watch.follow(wanted).unwrap();
        drop(app.update_refresh(Action::DeviceSourceWatched(arming.run())));
        // The panel's rows are from before the device watched, so they are
        // read once more, and then stand.
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(due <= Instant::now() + Duration::from_secs(30));
        drop(app.update_refresh(Action::SourceReload(due)));
        finish_unchanged(app, key, digest);
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(due > Instant::now() + Duration::from_secs(4 * 60));
    }

    /// While Git can't be asked about a commit in view, a quiet device that
    /// reports its changes is read at the pace of one that doesn't, then once
    /// the pane may ask again, whichever of the read and the search ends first.
    #[test]
    fn a_search_owed_on_a_quiet_device_does_not_wait_for_its_rare_read() {
        use crate::repository_widget::test_support::{follow_commit, move_head, search_answer};

        if !in_a_device_window(
            "app::refresh_ui::tests::a_search_owed_on_a_quiet_device_does_not_wait_for_its_rare_read",
        ) {
            return;
        }
        let digest = crate::repository::SnapshotDigest::fixture(1);
        let (mut app, card, key) = showing_device_changes(digest);
        app.workspace.resize_viewport(2400.0);
        assert!(app.workspace.stays_visible(card));
        let watches = a_reporting_device(&Arc::new(AtomicU64::new(1)));
        rely_on_reports(&mut app, &FileWatch::through(&watches), &key, digest);
        let mut runtime = RepositoryRuntime::new(crate::model::RepositoryView {
            project: key.project_id,
            repository: key.canonical_path.join(".git"),
            worktree: key.canonical_path.clone(),
            selected_file: None,
            reveal: None,
        });
        follow_commit(&mut runtime);
        move_head(&mut runtime, "3");
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));

        let end_search = |app: &mut Cagents, found| {
            let runtime = super::super::tests::repository_runtime_mut(app, card);
            let answer = search_answer(runtime, card, found);
            drop(app.update_repository(answer));
        };
        let wait = |app: &Cagents| {
            let due = app.refresh_ui.source_reload.due().unwrap();
            due.saturating_duration_since(Instant::now())
        };
        let (rare, soon) = (Duration::from_secs(4 * 60), Duration::from_secs(30));
        for (search_first, at_least, at_most) in [
            (true, Duration::ZERO, soon),
            (false, Duration::ZERO, soon),
            (false, soon, Duration::from_secs(60)),
        ] {
            let due = app.refresh_ui.source_reload.due().unwrap();
            drop(app.update_refresh(Action::SourceReload(due)));
            if search_first {
                end_search(&mut app, false);
                finish_unchanged(&mut app, &key, digest);
            } else {
                finish_unchanged(&mut app, &key, digest);
                assert!(wait(&app) > rare, "nothing is owed while it is looked for");
                end_search(&mut app, false);
            }
            assert!((at_least..=at_most).contains(&wait(&app)));
        }

        // A pane that comes into view brings the rare read forward, once.
        let mut catch_up_with_a_rare_read_owed = || {
            app.refresh_ui.source_reload = SourceReload::default();
            let at = Instant::now() + Duration::from_secs(5 * 60);
            app.refresh_ui.source_reload.poll(at);
            let shown = app.catch_up_shown_changes().is_some();
            (shown, wait(&app) > rare)
        };
        assert_eq!(catch_up_with_a_rare_read_owed(), (true, false));
        assert_eq!(catch_up_with_a_rare_read_owed(), (false, true));

        // Once Git answers, the device is left alone again.
        move_head(
            super::super::tests::repository_runtime_mut(&mut app, card),
            "4",
        );
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(Action::SourceReload(due)));
        end_search(&mut app, true);
        finish_unchanged(&mut app, &key, digest);
        assert!(wait(&app) > rare);
    }

    /// A device that reports changes is read when it does and otherwise
    /// left alone, until the panel goes away and takes its watch along.
    #[test]
    fn a_device_that_reports_changes_is_not_polled() {
        if !in_a_device_window(
            "app::refresh_ui::tests::a_device_that_reports_changes_is_not_polled",
        ) {
            return;
        }
        let digest = crate::repository::SnapshotDigest::fixture(1);
        let (mut app, card, key) = showing_device_changes(digest);
        let version = Arc::new(AtomicU64::new(1));
        let watches = a_reporting_device(&version);
        let watch = FileWatch::through(&watches);
        rely_on_reports(&mut app, &watch, &key, digest);
        let due = app.refresh_ui.source_reload.due().unwrap();
        app.device_source_activity(true);
        assert_eq!(app.refresh_ui.source_reload.due(), Some(due));

        version.store(2, Ordering::SeqCst);
        watch.receiver().recv_blocking().unwrap();
        drop(app.update_refresh(Action::DeviceSourceChanged(watch.id())));
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(due <= Instant::now() + SOURCE_RELOAD_DELAY);
        drop(app.update_refresh(Action::SourceReload(due)));
        assert!(app.refresh_ui.source_cancel.is_some());
        finish_unchanged(&mut app, &key, digest);

        // A read that failed is tried again without waiting for a change.
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(Action::SourceReload(due)));
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(key.clone(), request, Err("unreachable".into())));
        assert!(app.refresh_ui.device_source_watch.reports());
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(due <= Instant::now() + Duration::from_secs(30));

        drop(app.set_pane_inspector_open(card, false));
        app.settle_pane_inspectors();
        drop(app.load_deferred_files());
        drop(app.update_refresh(Action::DeviceSourceChanged(watch.id())));
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        assert!(!app.refresh_ui.device_source_watch.reports());
    }

    #[test]
    fn device_changes_activity_replaces_an_idle_deadline_without_double_reading() {
        if !in_a_device_window(
            "app::refresh_ui::tests::device_changes_activity_replaces_an_idle_deadline_without_double_reading",
        ) {
            return;
        }
        let digest = crate::repository::SnapshotDigest::fixture(1);
        let (mut app, card, key) = showing_device_changes(digest);
        let finish_with = |app: &mut Cagents, digest| {
            let request = app.refresh_ui.source_generation;
            drop(app.source_control_loaded(
                key.clone(),
                request,
                Ok(SourceControlRead::Unchanged {
                    digest: Some(digest),
                }),
            ));
        };
        let finish = |app: &mut Cagents| finish_with(app, digest);
        app.refresh_ui.focused = false;
        finish(&mut app);
        let old = app.refresh_ui.source_reload.due().unwrap();
        assert!(old > Instant::now() + Duration::from_secs(10));

        drop(app.main_window_focus_changed(true));
        let expedited = app.refresh_ui.source_reload.due().unwrap();
        assert!(expedited <= Instant::now());
        let generation = app.refresh_ui.source_generation;
        drop(app.update_refresh(Action::SourceReload(old)));
        assert_eq!(app.refresh_ui.source_generation, generation);
        drop(app.update_refresh(Action::SourceReload(expedited)));
        assert_eq!(app.refresh_ui.source_generation, generation + 1);
        assert!(app.refresh_ui.source_cancel.is_some());

        // Interacting during a poll resets its streak without cancelling it.
        app.device_source_activity(false);
        assert_eq!(app.refresh_ui.source_generation, generation + 1);
        finish(&mut app);
        for _ in 0..4 {
            let due = app.refresh_ui.source_reload.due().unwrap();
            drop(app.update_refresh(Action::SourceReload(due)));
            finish(&mut app);
        }
        let idle = app.refresh_ui.source_reload.due().unwrap();
        assert!(idle > Instant::now() + Duration::from_secs(20));

        let start = Instant::now();
        drop(app.update_sidebar(SidebarAction::SetChangesTab {
            key: key.clone(),
            tab: sidebar::ChangesTab::History,
        }));
        let after_action = app.refresh_ui.source_reload.due().unwrap();
        assert!(after_action >= start + Duration::from_secs(3));
        assert!(after_action <= Instant::now() + Duration::from_secs(3));

        // The same rows with a new digest are an edit, so they reset the
        // idle interval too. The next identical answer uses that new digest.
        let newer = crate::repository::SnapshotDigest::fixture(2);
        for _ in 0..4 {
            let due = app.refresh_ui.source_reload.due().unwrap();
            drop(app.update_refresh(Action::SourceReload(due)));
            finish(&mut app);
        }
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(Action::SourceReload(due)));
        let start = Instant::now();
        finish_with(&mut app, newer);
        let after_edit = app.refresh_ui.source_reload.due().unwrap();
        assert!(after_edit >= start + Duration::from_secs(3));
        assert!(after_edit <= Instant::now() + Duration::from_secs(3));

        // Hiding and reopening the same inspector discards its idle timer.
        drop(app.set_pane_inspector_open(card, false));
        app.settle_pane_inspectors();
        drop(app.load_deferred_files());
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        let start = Instant::now();
        app.open_pane_inspector_now(card);
        drop(app.load_deferred_files());
        let after_reopen = app.refresh_ui.source_reload.due().unwrap();
        assert!(after_reopen >= start + Duration::from_secs(3));
        assert!(after_reopen <= Instant::now() + Duration::from_secs(3));

        // A diff's worktree that the panel doesn't show is read along.
        let other = ActiveWorktreeKey {
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: "/repo/elsewhere".into(),
            ..key.clone()
        };
        let unread = SourceControlModel::loading(other.clone());
        (app.inspector_sources).store_demoted(other.clone(), unread, false);
        app.inspector_sources.entries.get_mut(&other).unwrap().dirty = false;
        drop(app.update_refresh(Action::SourceReload(after_reopen)));
        assert!(app.inspector_sources.entries[&other].cancel.is_some());

        // A change found there restores the pace of an idle panel.
        for _ in 0..4 {
            finish_with(&mut app, newer);
            let due = app.refresh_ui.source_reload.due().unwrap();
            drop(app.update_refresh(Action::SourceReload(due)));
        }
        finish_with(&mut app, newer);
        let idle = app.refresh_ui.source_reload.due().unwrap();
        assert!(idle > Instant::now() + Duration::from_secs(10));
        let request = app.inspector_sources.entries[&other].generation;
        let read = SourceControlRead::Unchanged {
            digest: Some(newer),
        };
        drop(app.secondary_source_control_loaded(other, request, Ok(read)));
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(due <= Instant::now() + Duration::from_secs(3));
    }

    /// A path written over and over that no read finds anything new in, such
    /// as an ignored log beside tracked files, is read less and less often;
    /// a tracked change, or a read that finds something, restores the pace.
    #[test]
    fn untracked_changes_that_read_as_nothing_back_off() {
        let mut reload = SourceReload::default();
        let delay = |reload: &mut SourceReload, untracked_only| {
            let now = Instant::now();
            reload.owe(now, untracked_only);
            let delay = reload.due().unwrap() - now;
            reload.read_started();
            delay
        };
        let mut delays = Vec::new();
        for _ in 0..8 {
            delays.push(delay(&mut reload, true));
            reload.read_finished(Instant::now(), false);
        }
        assert_eq!(delays[0], SOURCE_RELOAD_DELAY);
        assert_eq!(delays[1], SOURCE_RELOAD_DELAY * 2);
        assert_eq!(delays[7], MAX_UNTRACKED_RELOAD_DELAY);
        assert_eq!(delay(&mut reload, false), SOURCE_RELOAD_DELAY);
        // A tracked read that finds nothing leaves the pace where it was.
        reload.read_finished(Instant::now(), false);
        assert_eq!(delay(&mut reload, true), MAX_UNTRACKED_RELOAD_DELAY);
        reload.read_finished(Instant::now(), true);
        assert_eq!(delay(&mut reload, true), SOURCE_RELOAD_DELAY);

        // Churn that stops is forgotten: backed off fully, then quiet for
        // longer than the memory, a new untracked file reads promptly.
        for _ in 0..8 {
            delay(&mut reload, true);
            reload.read_finished(Instant::now(), false);
        }
        let later = Instant::now() + UNTRACKED_BACKOFF_MEMORY;
        reload.owe(later, true);
        assert_eq!(reload.due().unwrap() - later, SOURCE_RELOAD_DELAY);
    }

    #[test]
    fn failed_github_project_keeps_its_retry_subscription_during_backoff() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let repository = PathBuf::from("/repository");
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repository".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository,
            });
        let started = Instant::now();
        app.refresh_ui.schedule.started(project, started);
        app.refresh_ui.schedule.finished(project, false);

        // The scheduling clock correctly defers the failed read, while the
        // subscription remains armed to reach the later retry.
        assert_eq!(app.next_github_project(None, false, Instant::now()), None);
        assert_ne!(app.refresh_subscription().units(), 0);
        let now = Instant::now();
        assert_eq!(
            app.refresh_deadline(now),
            Some(started + SELECTED_PROJECT_INTERVAL * 2),
            "the schedule backoff itself supplies the next actionable wake"
        );
    }

    #[test]
    fn selected_unreadable_project_keeps_its_recovery_deadline() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let repository = PathBuf::from("/unavailable-mount");
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Unavailable".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("mount unavailable".into());
        app.sidebar_model.projects.push(row);
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository,
            });

        let now = Instant::now();
        assert_eq!(
            app.next_github_project(Some(project), false, now),
            Some(project)
        );
        assert_eq!(app.project_refresh_deadline(now, false), Some(now));
    }

    /// A project whose folder is gone, whether it went or was missing at the
    /// start, is only looked for, and is read once the folder is back (#1114).
    #[test]
    fn a_gone_project_is_read_again_once_its_folder_returns() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("repo");
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Moved".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("No folder found".into());
        app.sidebar_model.projects.push(row);
        let deliver = |app: &mut Cagents, look: Task<Message>| {
            let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
                panic!("expected a look for the folder");
            };
            drop(app.update_refresh(action));
        };

        let look = app.look_for_unread_project(project);
        deliver(&mut app, look);
        assert!(app.refresh_ui.gone.contains_key(&project));
        assert!(app.reconciliation_refresh_needed(), "no tick looks for it");
        let now = Instant::now();
        assert_eq!(app.next_github_project(Some(project), true, now), None);

        // One look at a time, and a folder still missing starts no read.
        let look = app.look_for_gone_projects();
        assert_eq!(app.look_for_gone_projects().units(), 0);
        deliver(&mut app, look);
        assert!(app.refresh_ui.gone.contains_key(&project));
        assert!(!app.sidebar_model.project(project).unwrap().reloading);

        std::fs::create_dir(&repository).unwrap();
        let look = app.look_for_gone_projects();
        deliver(&mut app, look);
        assert!(app.sidebar_model.project(project).unwrap().reloading);
        assert!(app.repository_load.generations.contains_key(&project));
        assert_eq!(
            app.look_for_gone_projects().units(),
            0,
            "looked for while it is read"
        );
    }

    /// A checkout being copied back has its `.git` before the `HEAD` in it.
    /// The reads that fail meanwhile are made again, further and further
    /// apart and without a notice each, until one succeeds.
    #[test]
    fn a_folder_that_returns_half_copied_is_read_until_it_loads() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap().join("repo");
        let repository = checkout.join(".git");
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Copied".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("No folder found".into());
        app.sidebar_model.projects.push(row);
        app.refresh_ui.gone.insert(project, Gone::default());
        // One look finds the folder and starts a read, whose answer is what
        // the disk holds.
        let read = |app: &mut Cagents| {
            let look = app.look_for_gone_projects();
            let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
                panic!("expected a look for the folder");
            };
            drop(app.update_refresh(action));
            assert!(app.sidebar_model.project(project).unwrap().reloading);
            let generation = app.repository_load.generations[&project];
            let result =
                load_repository_checkout(&repository, Some(project), &CancellationToken::default());
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: project,
                generation,
                result: result.map(Box::new),
            }));
        };

        std::fs::create_dir_all(&repository).unwrap();
        let mut waited = Duration::ZERO;
        for failures in 1..=3 {
            let began = Instant::now();
            read(&mut app);
            let row = app.sidebar_model.project(project).unwrap();
            assert!(row.unreachable.is_some() && !row.reloading);
            assert!(app.status.is_none(), "a notice repeats the row");
            assert_eq!(app.look_for_gone_projects().units(), 0, "it does not wait");
            assert!(app.reconciliation_refresh_needed(), "no tick looks for it");
            let gone = app.refresh_ui.gone.get_mut(&project).unwrap();
            assert_eq!(gone.failures, failures);
            // Time passes.
            let wait = gone.retry_at.take().unwrap() - began;
            assert!(wait > waited, "{wait:?} after {waited:?}");
            waited = wait;
        }

        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&checkout)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--template="]);
        git(&["commit", "--allow-empty", "-m", "initial"]);
        read(&mut app);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.unreachable, None);
        assert_eq!(row.worktrees.len(), 1);
        assert!(app.refresh_ui.gone.is_empty());
    }

    /// Nothing reads a plain folder, so it is looked for now and then while
    /// the window is in view, and its row says when it is gone.
    #[test]
    fn a_folder_project_that_goes_says_so_on_its_row() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("notes");
        std::fs::create_dir(&folder).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let [notes, away, checkout] = projects();
        for (project, path, kind) in [
            (notes, folder.clone(), ProjectKind::Folder),
            (away, folder.clone(), ProjectKind::Folder),
            (checkout, directory.path().join("moved"), ProjectKind::Git),
        ] {
            app.sidebar_model.projects.push(
                SidebarProject::new(
                    project,
                    RepositoryId::new(),
                    "Project".into(),
                    path,
                    Vec::new(),
                    Vec::new(),
                )
                .with_kind(kind),
            );
        }
        // Another device's folder is not on this computer's disk.
        app.project_devices.assign(
            away,
            crate::device::DeviceKey::Device(uuid::Uuid::new_v4().to_string().parse().unwrap()),
        );
        app.sync_refresh_reconciliation_deadline();
        let due = app.refresh_ui.folder_look_due.unwrap();
        assert!(due > Instant::now() + FOLDER_LOOK_INTERVAL / 2);
        assert!(
            app.refresh_deadline(Instant::now())
                .is_some_and(|deadline| deadline <= due)
        );
        assert_eq!(app.look_for_folders(Instant::now()).units(), 0, "not due");

        // Out of view, it is only owed.
        app.refresh_ui.folder_look_due = Some(Instant::now());
        app.refresh_ui.focused = false;
        assert_eq!(app.refresh(false).units(), 0);
        assert!(app.refresh_ui.folder_look_due.is_some());

        let look = |app: &mut Cagents| {
            app.refresh_ui.folder_look_due = Some(Instant::now());
            let look = app.look_for_folders(Instant::now());
            assert_eq!(look.units(), 1, "only this computer's folder");
            app.refresh_ui.folder_look_due = Some(Instant::now());
            let again = app.look_for_folders(Instant::now());
            assert_eq!(again.units(), 0, "one look at a time");
            let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
                panic!("expected a look for the folder");
            };
            drop(app.update_refresh(action));
        };
        look(&mut app);
        assert_eq!(app.sidebar_model.project(notes).unwrap().unreachable, None);

        std::fs::remove_dir(&folder).unwrap();
        look(&mut app);
        let row = app.sidebar_model.project(notes).unwrap();
        let reason = row.unreachable.as_deref().unwrap();
        assert!(reason.contains(" isn't there. "), "{reason}");
        assert!(app.refresh_ui.gone.contains_key(&notes));
        app.sync_refresh_reconciliation_deadline();
        assert_eq!(app.refresh_ui.folder_look_due, None, "nothing left to miss");
    }

    /// Selecting an unreadable project, or coming back to the window, reads it
    /// without the rest of its wait, and still without a notice.
    #[test]
    fn a_waiting_project_is_read_once_selected_or_returned_to() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().to_path_buf();
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Broken".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("Could not read Git metadata".into());
        app.sidebar_model.projects.push(row);
        let wait = || Gone {
            present: true,
            failures: 5,
            retry_at: Some(Instant::now() + MAX_RETURN_BACKOFF),
            ..Gone::default()
        };
        app.refresh_ui.gone.insert(project, wait());
        app.sync_refresh_reconciliation_deadline();
        assert_eq!(app.look_for_gone_projects().units(), 0, "it does not wait");

        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository,
            });
        app.sync_refresh_reconciliation_deadline();
        let due = app.refresh_ui.reconciliation_due;
        assert!(due.is_some_and(|due| due <= Instant::now()));
        let look = app.look_for_gone_projects();
        let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
            panic!("expected a look for the folder");
        };
        drop(app.update_refresh(action));
        assert!(app.sidebar_model.project(project).unwrap().reloading);
        assert_eq!(
            app.refresh_ui
                .returning_read_failed(project, Instant::now()),
            Some(true),
            "a notice repeats the row"
        );

        // Staying selected doesn't cut the next wait short; coming back does.
        app.sidebar_model.projects[0].reloading = false;
        app.refresh_ui.gone.insert(project, wait());
        app.sync_refresh_reconciliation_deadline();
        drop(app.refresh(false));
        assert!(!app.refresh_ui.gone[&project].looking);
        drop(app.refresh(true));
        assert!(app.refresh_ui.gone[&project].looking);
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(directory)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A checkout `repo` in `root` whose Git directory is `metadata`.
    fn separate_repository(root: &Path) {
        let create = [
            "init",
            "--template=",
            "--separate-git-dir",
            "metadata",
            "repo",
        ];
        git(root, &create);
        let checkout = root.join("repo");
        git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    }

    /// Try again on a project whose separate checkout is missing says so,
    /// rather than reading the Git directory that stayed as if it were it.
    #[test]
    fn a_missing_separate_checkout_is_not_read_as_its_git_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let [checkout, metadata] = ["repo", "metadata"].map(|name| root.join(name));
        separate_repository(&root);
        std::fs::rename(&checkout, root.join("moved")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            metadata.clone(),
            Vec::new(),
            Vec::new(),
        );
        row.primary = Some(checkout);
        app.sidebar_model.projects.push(row);

        let mut refusal = || {
            let kind = Some(ProjectKind::Git);
            let read = app.project_read_task(metadata.clone(), project, 1, false, kind);
            let Message::RepositoryLoaded { result, .. } =
                super::super::tests::task_app_message(read)
            else {
                panic!("expected the project's read");
            };
            result.err()
        };
        let reason = refusal();
        assert!(
            reason
                .as_ref()
                .is_some_and(|reason| reason.summary.contains("repo isn't there. ")),
            "{reason:?}"
        );
        // It goes on through a worktree added since, while that is there, or
        // as a bare repository.
        git(&metadata, &["worktree", "add", "--detach", "../linked"]);
        assert_eq!(refusal(), None);
        std::fs::remove_dir_all(root.join("linked")).unwrap();
        assert!(refusal().is_some());
        git(&metadata, &["config", "core.bare", "true"]);
        assert_eq!(refusal(), None);
    }

    /// Opening another folder of a project whose main checkout is kept apart
    /// makes it the main checkout only where that is missing, and the missing
    /// one's row goes. Until then the other folder is saved closed, so that no
    /// start reads the project from it.
    #[test]
    fn a_copied_checkout_replaces_only_a_missing_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let [checkout, metadata, copy] = ["repo", "metadata", "copy"].map(|name| root.join(name));
        separate_repository(&root);
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(checkout.join(".git"), copy.join(".git")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            metadata.clone(),
            vec![SidebarWorktree::from_durable(
                crate::repository::stable_worktree_id(&checkout),
                checkout.clone(),
                None,
            )],
            Vec::new(),
        );
        row.primary = Some(checkout.clone());
        app.sidebar_model.projects.push(row);
        let (session, _) = SessionRuntime::open(
            root.join("window.sqlite3"),
            crate::model::BootId::new("copied-checkout"),
        )
        .unwrap();
        let store = session.operation_store();
        session.save_project(ProjectState {
            id: project,
            generation: 0,
            name: "repo".into(),
            repository: metadata,
            kind: ProjectKind::Git,
            existence: Existence::Open,
        });
        session.save_worktrees([WorktreeState {
            id: crate::repository::stable_worktree_id(&checkout),
            project_id: project,
            generation: 0,
            path: checkout.clone(),
            branch: None,
            existence: Existence::Open,
        }]);
        app.session = Some(session);
        let saved_open = |app: &Cagents| {
            let session = app.session.as_ref().unwrap();
            session.flush(Duration::from_secs(5)).unwrap();
            [&checkout, &copy].map(|path| {
                let id = crate::repository::stable_worktree_id(path);
                let row = store.load_worktree(id).unwrap().unwrap();
                row.existence.is_open()
            })
        };
        let open_copy = |app: &mut Cagents| {
            // A read of it failed, as one may while its disk is busy.
            app.sidebar_model.projects[0].unreachable = Some("Could not read it".into());
            let opened = ProjectId::new();
            app.repository_load.generations.insert(opened, 1);
            let kind = Some(ProjectKind::Git);
            let read = app.project_read_task(copy.clone(), opened, 1, false, kind);
            drop(app.update(super::super::tests::task_app_message(read)));
            assert_eq!(app.sidebar_model.projects.len(), 1);
            let row = &app.sidebar_model.projects[0];
            assert_eq!(row.unreachable, None);
            let listed = row.worktrees.iter().any(|row| row.path == checkout);
            (row.primary.clone(), listed)
        };
        assert_eq!(open_copy(&mut app), (Some(checkout.clone()), true));
        assert_eq!(saved_open(&app), [true, false]);
        std::fs::rename(&checkout, root.join("away")).unwrap();
        assert_eq!(open_copy(&mut app), (Some(copy.clone()), false));
        // The project is read again from the checkout just found.
        assert!(app.sidebar_model.projects[0].reloading);
        assert_eq!(saved_open(&app), [false, true]);
    }

    #[test]
    fn the_wait_for_a_returned_folder_is_bounded() {
        let now = Instant::now();
        let mut gone = Gone::default();
        for seconds in [10, 20, 40, 80, 160, 300, 300] {
            gone.read_failed(now);
            assert_eq!(gone.retry_at, Some(now + Duration::from_secs(seconds)));
        }
        gone.failures = u32::MAX;
        gone.read_failed(now);
        assert_eq!(gone.retry_at, Some(now + MAX_RETURN_BACKOFF));
    }

    /// One failed read of a folder that is there doesn't leave its project
    /// unreadable for good: it is read again after a wait, not at once.
    #[test]
    fn an_unreadable_project_whose_folder_is_there_is_read_again_after_a_wait() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Broken".into(),
            directory.path().to_path_buf(),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("Could not read Git metadata".into());
        app.sidebar_model.projects.push(row);
        let deliver = |app: &mut Cagents, look: Task<Message>| {
            let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
                panic!("expected a look for the folder");
            };
            drop(app.update_refresh(action));
        };
        let look = app.look_for_unread_project(project);
        deliver(&mut app, look);
        assert!(!app.sidebar_model.project(project).unwrap().reloading);
        assert!(app.refresh_ui.gone[&project].present);
        assert_eq!(app.look_for_gone_projects().units(), 0, "it does not wait");
        assert!(
            app.reconciliation_refresh_needed(),
            "no tick reads it again"
        );

        // Time passes.
        let gone = app.refresh_ui.gone.get_mut(&project).unwrap();
        assert!(gone.retry_at.take().is_some());
        let look = app.look_for_gone_projects();
        deliver(&mut app, look);
        assert!(app.sidebar_model.project(project).unwrap().reloading);
        // Failing again only lengthens the wait, without a notice.
        assert_eq!(
            app.refresh_ui
                .returning_read_failed(project, Instant::now()),
            Some(true)
        );
        assert_eq!(app.refresh_ui.gone[&project].failures, 2);
    }

    #[test]
    fn github_deadline_rearms_after_picker_discovery_fails() {
        let (mut app, _) = super::super::tests::pull_request_test_app(&[]);
        app.refresh_ui.focused = true;
        app.sync_refresh_reconciliation_deadline();
        let now = Instant::now();
        let due = app
            .project_refresh_deadline(now, false)
            .expect("GitHub poll");
        let picker = ProjectId::new();
        drop(app.repository_load_task("/unreadable-picker".into(), Some(picker), true));
        assert_eq!(app.project_refresh_deadline(now, false), None);
        drop(app.update(Message::RepositoryLocationResolved {
            project_id: picker,
            result: Err("fixture discovery failed".into()),
        }));
        assert_eq!(app.project_refresh_deadline(now, false), Some(due));
    }

    #[test]
    fn the_selected_project_keeps_its_own_cadence() {
        let [selected, other] = projects();
        let start = Instant::now();
        let mut schedule = ProjectSchedule::default();
        schedule.started(selected, start);
        schedule.started(other, start);
        let in_flight = HashMap::new();
        let next = |schedule: &ProjectSchedule, regained_focus, elapsed| {
            schedule.next(
                Some(selected),
                active([selected, other]),
                &in_flight,
                regained_focus,
                start + elapsed,
            )
        };
        assert_eq!(next(&schedule, false, MIN_PROJECT_INTERVAL), None);
        // Regaining focus reads it early, but never twice within the floor.
        assert_eq!(next(&schedule, true, Duration::from_secs(10)), None);
        assert_eq!(next(&schedule, true, MIN_PROJECT_INTERVAL), Some(selected));
        assert_eq!(
            next(&schedule, false, SELECTED_PROJECT_INTERVAL),
            Some(selected)
        );
        schedule.started(selected, start + SELECTED_PROJECT_INTERVAL);
        assert_eq!(next(&schedule, false, SELECTED_PROJECT_INTERVAL), None);
        // Every other project is read too, once its longer interval is up.
        schedule.started(selected, start + ACTIVE_PROJECT_INTERVAL);
        assert_eq!(next(&schedule, false, ACTIVE_PROJECT_INTERVAL), Some(other));
    }

    #[test]
    fn other_projects_are_read_one_at_a_time_oldest_first() {
        let [selected, older, newer, unread] = projects();
        let start = Instant::now();
        let mut schedule = ProjectSchedule::default();
        schedule.started(selected, start + ACTIVE_PROJECT_INTERVAL);
        schedule.started(older, start);
        schedule.started(newer, start + Duration::from_secs(10));
        let now = start + ACTIVE_PROJECT_INTERVAL + Duration::from_secs(10);
        let others = active([selected, newer, older]);
        assert_eq!(
            schedule.next(Some(selected), others, &HashMap::new(), false, now),
            Some(older)
        );
        // A project never read goes before any that was.
        assert_eq!(
            schedule.next(
                Some(selected),
                active([selected, newer, older, unread]),
                &HashMap::new(),
                false,
                now
            ),
            Some(unread)
        );
        // Nothing else starts while a read is in flight.
        let in_flight = HashMap::from([(older, CancellationToken::default())]);
        assert_eq!(
            schedule.next(Some(selected), others, &in_flight, false, now),
            None
        );
    }

    #[test]
    fn a_project_without_an_open_pull_request_is_read_least_often() {
        let [idle, open] = projects();
        let start = Instant::now();
        let mut schedule = ProjectSchedule::default();
        schedule.started(idle, start);
        schedule.started(open, start);
        let others = [
            (idle, IDLE_PROJECT_INTERVAL),
            (open, ACTIVE_PROJECT_INTERVAL),
        ];
        let next = |schedule: &ProjectSchedule, elapsed| {
            schedule.next(None, others, &HashMap::new(), false, start + elapsed)
        };
        assert_eq!(next(&schedule, ACTIVE_PROJECT_INTERVAL), Some(open));
        schedule.started(open, start + ACTIVE_PROJECT_INTERVAL);
        assert_eq!(next(&schedule, ACTIVE_PROJECT_INTERVAL), None);
        assert_eq!(next(&schedule, IDLE_PROJECT_INTERVAL), Some(idle));
    }

    #[test]
    fn a_stale_project_is_read_early_but_not_ahead_of_older_reads() {
        let [selected, other, stale] = projects();
        let start = Instant::now();
        let mut schedule = ProjectSchedule::default();
        for project in [selected, other, stale] {
            schedule.started(project, start);
        }
        schedule.mark_stale(stale);
        let next = |schedule: &ProjectSchedule, others: &[ProjectId], in_flight, now| {
            schedule.next(
                Some(selected),
                others
                    .iter()
                    .map(|&project| (project, ACTIVE_PROJECT_INTERVAL)),
                in_flight,
                false,
                now,
            )
        };
        let idle = HashMap::new();
        // Stale shortens the wait to the floor rather than skipping it.
        assert_eq!(
            next(
                &schedule,
                &[selected, other, stale],
                &idle,
                start + Duration::from_secs(10)
            ),
            None
        );
        let now = start + MIN_PROJECT_INTERVAL;
        assert_eq!(
            next(&schedule, &[selected, other, stale], &idle, now),
            Some(stale)
        );
        schedule.started(stale, now);
        assert_eq!(next(&schedule, &[selected, other, stale], &idle, now), None);
        // Going stale again cannot put it ahead of a project read longer ago.
        schedule.mark_stale(stale);
        let later = start + ACTIVE_PROJECT_INTERVAL;
        schedule.started(selected, later);
        assert_eq!(
            next(&schedule, &[selected, other, stale], &idle, later),
            Some(other)
        );
        // Among reads started together, the stale one goes first.
        schedule.started(other, now);
        assert_eq!(
            next(&schedule, &[selected, other, stale], &idle, later),
            Some(stale)
        );
        // The selected project is read first when it is the stale one.
        schedule.mark_stale(selected);
        let in_flight = HashMap::from([(other, CancellationToken::default())]);
        assert_eq!(
            next(
                &schedule,
                &[selected],
                &in_flight,
                later + MIN_PROJECT_INTERVAL
            ),
            Some(selected)
        );
    }

    #[test]
    fn a_project_read_without_a_connection_keeps_its_pace() {
        let [project] = projects();
        let mut state = State::default();
        let offline = GitHubAvailability::Failed {
            detail: "gh: error connecting to api.github.com".into(),
        };
        for _ in 0..40 {
            state.finished_github(project, &offline);
        }
        assert!(state.schedule.failures.is_empty());
        let refused = GitHubAvailability::Failed {
            detail: "gh: Bad Gateway (HTTP 502)".into(),
        };
        state.finished_github(project, &refused);
        assert_eq!(state.schedule.failures.get(&project), Some(&1));
        state.finished_github(project, &GitHubAvailability::NotAssociated);
        assert!(state.schedule.failures.is_empty());
    }

    #[test]
    fn failed_reads_back_off_until_one_succeeds() {
        let [project] = projects();
        let start = Instant::now();
        let mut schedule = ProjectSchedule::default();
        let next = |schedule: &ProjectSchedule, regained_focus, elapsed| {
            schedule.next(
                Some(project),
                [],
                &HashMap::new(),
                regained_focus,
                start + elapsed,
            )
        };
        schedule.started(project, start);
        schedule.finished(project, false);
        schedule.mark_stale(project);
        // Neither stale nor focus shortens a backoff.
        assert_eq!(next(&schedule, true, SELECTED_PROJECT_INTERVAL), None);
        assert_eq!(
            next(&schedule, false, SELECTED_PROJECT_INTERVAL * 2),
            Some(project)
        );
        schedule.finished(project, false);
        assert_eq!(next(&schedule, false, SELECTED_PROJECT_INTERVAL * 2), None);
        assert_eq!(
            next(&schedule, false, SELECTED_PROJECT_INTERVAL * 4),
            Some(project)
        );
        for _ in 0..40 {
            schedule.finished(project, false);
        }
        assert_eq!(next(&schedule, false, MAX_PROJECT_BACKOFF), Some(project));
        schedule.finished(project, true);
        assert_eq!(
            next(&schedule, false, SELECTED_PROJECT_INTERVAL),
            Some(project)
        );
    }

    #[test]
    fn remote_windows_record_focus_without_scheduling_local_repository_refresh() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_WINDOW_FOCUS";
        const TEST: &str = "app::refresh_ui::tests::remote_windows_record_focus_without_scheduling_local_repository_refresh";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "focus-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("focus-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "remote".into(),
            PathBuf::from("/remote"),
            Vec::new(),
            Vec::new(),
        );
        row.unreachable = Some("device disconnected".into());
        app.sidebar_model.projects.push(row);
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository: PathBuf::from("/remote"),
            });
        let window = window::Id::RESERVED;
        app.core.set_main_window_id(Some(window));
        let source_generation = app.refresh_ui.source_generation;
        app.refresh_ui.focused = true;
        let now = Instant::now();
        assert_ne!(
            app.refresh_subscription().units(),
            0,
            "the selected disconnected device project arms its own scheduled wake"
        );
        assert_eq!(app.project_refresh_deadline(now, true), Some(now));
        app.refresh_ui.focused = false;
        drop(app.update(Message::RefreshUi(Action::Focused(window, true))));
        assert!(app.refresh_ui.focused);
        assert_eq!(app.refresh_ui.source_generation, source_generation);
        assert!(app.refresh_ui.projects.contains_key(&project));
        drop(app.update(Message::RefreshUi(Action::Tick)));
        assert_eq!(app.refresh_ui.source_generation, source_generation);
        assert!(app.refresh_ui.projects.contains_key(&project));
        drop(app.update(Message::RefreshUi(Action::Focused(window, false))));
        assert!(!app.refresh_ui.focused);
    }

    #[test]
    fn closed_projects_leave_the_schedule() {
        let [open, closed] = projects();
        let mut schedule = ProjectSchedule::default();
        schedule.started(open, Instant::now());
        schedule.started(closed, Instant::now());
        schedule.mark_stale(closed);
        schedule.finished(closed, false);
        schedule.retain(|project| project == open);
        assert_eq!(schedule.read.keys().collect::<Vec<_>>(), [&open]);
        assert!(schedule.stale.is_empty());
        assert!(schedule.failures.is_empty());
    }

    #[test]
    fn review_project_rate_limits_remain_failures_in_both_completion_routes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let availability = || GitHubAvailability::RateLimited {
            limit: crate::github::polling::RateLimit::secondary(
                crate::github::polling::now() + 120,
            ),
        };
        app.repository_load.generations.insert(project, 1);
        drop(app.update(Message::GitUi(git_ui::Action::Remote {
            project,
            generation: 1,
            result: Ok(git_ui::RemoteRead {
                availability: availability(),
                archived: Default::default(),
                binding: None,
            }),
        })));
        assert_eq!(app.refresh_ui.schedule.failures.get(&project), Some(&1));
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation: 1,
            result: Ok(Box::new(LoadedRepository {
                name_from_checkout: true,
                project: ProjectState {
                    id: project,
                    generation: 0,
                    name: "paused".into(),
                    repository: "/review-paused-project".into(),
                    existence: Existence::Open,
                    kind: ProjectKind::Git,
                },
                repository: None,
                primary: None,
                missing_checkout: None,
                worktrees: Vec::new(),
                canonical_paths: HashMap::new(),
                github: availability(),
                review_binding: None,
                head_repositories: HashMap::new(),
            })),
        }));
        assert_eq!(app.refresh_ui.schedule.failures.get(&project), Some(&2));
    }

    #[test]
    fn review_project_polling_skips_shared_backoff_before_repository_discovery() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let key = GitHubRepoKey::new("review-project-backoff.invalid", None, "o", "r").unwrap();
        app.repository_load
            .review_repositories
            .insert(project, key.clone());
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "paused".into(),
            "/review-paused-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        crate::github::polling::failed(
            &key.authority(),
            &crate::github::GitHubError::Inspection("offline".into()),
        );
        let sequence = app.repository_load.sequence;
        drop(app.github_read_task(project));
        assert_eq!(app.repository_load.sequence, sequence);
        assert!(app.repository_load.generations.is_empty());
        assert!(app.refresh_ui.projects.is_empty());
    }

    #[test]
    fn host_backoff_moves_a_past_project_deadline_to_the_ready_instant() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let project = ProjectId::new();
        let key = GitHubRepoKey::new("refresh-deadline-backoff.invalid", None, "o", "r").unwrap();
        app.repository_load
            .review_repositories
            .insert(project, key.clone());
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "paused".into(),
            PathBuf::from("/refresh-deadline-backoff"),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository: PathBuf::from("/refresh-deadline-backoff"),
            });
        let now = Instant::now();
        app.refresh_ui
            .schedule
            .started(project, now.checked_sub(SELECTED_PROJECT_INTERVAL).unwrap());
        crate::github::polling::failed(
            &key.authority(),
            &crate::github::GitHubError::Inspection("offline".into()),
        );

        app.sync_refresh_reconciliation_deadline();
        let expected = app.refresh_ui.schedule.host_ready_at(project).unwrap();
        assert_eq!(
            app.project_refresh_deadline(now, false),
            Some(expected),
            "a refused due read must wait for the host budget rather than keep a past timer id"
        );

        // Rebuilding subscriptions repeatedly runs this synchronizer. It must
        // retain the original monotonic conversion rather than translating
        // the same wall-clock deadline from a fresh `now` each time.
        let before = app.refresh_ui.schedule.host_ready_at(project);
        app.sync_refresh_reconciliation_deadline();
        assert_eq!(app.refresh_ui.schedule.host_ready_at(project), before);
        assert_eq!(
            app.project_refresh_deadline(Instant::now(), false),
            Some(expected)
        );
    }

    #[test]
    fn a_host_pause_outlasting_its_deadline_is_translated_again() {
        let mut schedule = ProjectSchedule::default();
        let project = ProjectId::new();
        let start = Instant::now();
        schedule.observe_host_ready([(project, Some(1_030))], 1_000, start);
        let first = schedule.host_ready_at(project).unwrap();
        assert_eq!(first, start + Duration::from_secs(30));
        schedule.observe_host_ready(
            [(project, Some(1_030))],
            1_010,
            start + Duration::from_secs(10),
        );
        assert_eq!(
            schedule.host_ready_at(project),
            Some(first),
            "unchanged while pending"
        );
        // The monotonic deadline passed, but the wall clock lags a second.
        let reached = first + Duration::from_millis(5);
        schedule.observe_host_ready([(project, Some(1_030))], 1_029, reached);
        assert_eq!(
            schedule.host_ready_at(project),
            Some(reached + Duration::from_secs(1)),
            "the same past deadline would never fire again"
        );
    }

    #[test]
    fn a_host_pause_no_clock_can_hold_still_wakes_the_window() {
        let mut schedule = ProjectSchedule::default();
        let project = ProjectId::new();
        let start = Instant::now();
        schedule.observe_host_ready([(project, Some(u64::MAX))], 1_000, start);
        let first = schedule.host_ready_at(project).unwrap();
        assert!(first > start);
        // Still paused when that wait is over: wait again.
        schedule.observe_host_ready([(project, Some(u64::MAX))], 100_000, first);
        assert!(schedule.host_ready_at(project).unwrap() > first);
    }

    #[test]
    fn stale_in_flight_project_does_not_block_the_next_deadline() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            PathBuf::from("/project"),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository: PathBuf::from("/project"),
            });
        let now = Instant::now();
        app.refresh_ui.schedule.started(project, now);
        app.refresh_ui
            .projects
            .insert(ProjectId::new(), CancellationToken::new());

        assert_eq!(
            app.project_refresh_deadline(now, false),
            Some(now + SELECTED_PROJECT_INTERVAL)
        );
    }

    #[test]
    fn stale_repository_completion_preserves_the_current_poll_fence() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        app.repository_load.generations.insert(project, 2);
        app.refresh_ui
            .projects
            .insert(project, CancellationToken::new());

        drop(app.repository_loaded(false, project, 1, Err("late reply".into())));

        assert!(
            app.refresh_ui.projects.contains_key(&project),
            "a late result must not remove a newer read's in-flight token"
        );
    }

    #[test]
    fn review_project_scheduler_skips_paused_selected_and_oldest_hosts_without_starving_others() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let [paused, ready] = projects();
        for (project, host) in [
            (paused, "review-scheduler-paused.invalid"),
            (ready, "review-scheduler-ready.invalid"),
        ] {
            app.repository_load
                .review_repositories
                .insert(project, GitHubRepoKey::new(host, None, "o", "r").unwrap());
            app.sidebar_model.projects.push(SidebarProject::new(
                project,
                RepositoryId::new(),
                host.into(),
                PathBuf::from("/review-scheduler").join(host),
                Vec::new(),
                Vec::new(),
            ));
        }
        crate::github::polling::failed(
            "review-scheduler-paused.invalid",
            &crate::github::GitHubError::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(
                    crate::github::polling::now() + 120,
                ),
            },
        );
        let now = Instant::now();
        assert_eq!(
            app.next_github_project(Some(paused), false, now),
            Some(ready)
        );
        assert_eq!(app.next_github_project(None, false, now), Some(ready));
        app.refresh_ui.schedule.started(ready, now);
        assert_eq!(app.next_github_project(Some(paused), false, now), None);
    }

    #[test]
    fn occlusion_keeps_unfocused_visible_refresh_active_and_pauses_when_occluded() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        let other = window::Id::unique();
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            PathBuf::from("/project"),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state
            .apply(&sidebar::SidebarAction::OpenRepository {
                project_id: project,
                repository: PathBuf::from("/project"),
            });
        // Mark the project freshly read so regaining visibility arms its next
        // periodic refresh deadline rather than leaving an immediate read in flight.
        app.refresh_ui.schedule.started(project, Instant::now());

        // Without an occlusion report, watching tracks focus and non-main windows are ignored.
        drop(app.update(Message::RefreshUi(Action::Occluded(other, false))));
        assert_eq!(app.refresh_ui.occluded, None);
        assert!(!app.refresh_ui.watching());
        assert_eq!(
            cosmic::iced::advanced::subscription::into_recipes(app.refresh_subscription()).len(),
            0
        );

        drop(app.update(Message::RefreshUi(Action::Focused(main, true))));
        assert!(app.refresh_ui.watching());
        assert_eq!(
            cosmic::iced::advanced::subscription::into_recipes(app.refresh_subscription()).len(),
            1
        );

        // Once the platform reports the main window visible (not occluded),
        // losing focus keeps periodic refresh and activity animations running,
        // while `focused` itself still drops so notification unread state stays
        // focus-driven.
        drop(app.update(Message::RefreshUi(Action::Occluded(main, false))));
        drop(app.update(Message::RefreshUi(Action::Focused(main, false))));
        assert!(!app.refresh_ui.focused);
        assert!(app.refresh_ui.watching());
        assert!(crate::ui_controls::activity_animates());
        assert_eq!(
            cosmic::iced::advanced::subscription::into_recipes(app.refresh_subscription()).len(),
            1
        );

        // Occluding stops periodic refresh and animations even if focused.
        drop(app.update(Message::RefreshUi(Action::Focused(main, true))));
        drop(app.update(Message::RefreshUi(Action::Occluded(main, true))));
        assert!(app.refresh_ui.focused);
        assert!(!app.refresh_ui.watching());
        assert!(!crate::ui_controls::activity_animates());
        assert_eq!(
            cosmic::iced::advanced::subscription::into_recipes(app.refresh_subscription()).len(),
            0
        );

        // Unoccluding resumes watching even while unfocused.
        drop(app.update(Message::RefreshUi(Action::Focused(main, false))));
        drop(app.update(Message::RefreshUi(Action::Occluded(main, false))));
        assert!(!app.refresh_ui.focused);
        assert!(app.refresh_ui.watching());
        assert!(crate::ui_controls::activity_animates());
        assert_eq!(
            cosmic::iced::advanced::subscription::into_recipes(app.refresh_subscription()).len(),
            1
        );
    }
}
