//! Local Git invalidation has its own queue and generations. GitHub reads never
//! replace local rows, and filesystem events never schedule a GitHub process.
use super::*;
use crate::{
    git_watch,
    model::WorktreeId,
    repository::{HeadState, Oid, RefListing, TrackingState, ValidatedRefName},
    revision::SharedRevisioned,
    sidebar::ReviewScope,
};

const LOCAL_WORKERS: usize = 2;
/// How often a checkout someone works in is read while the watcher cannot
/// see edits to its files, and how often a project whose Git metadata it
/// cannot see has its worktree list read.
const FALLBACK_INTERVAL: Duration = Duration::from_secs(60);
/// How old the status of a checkout whose files are not watched may be when
/// its row comes into view, or while it has a pane out of sight, before it
/// is read again. Git's own bookkeeping is watched for every checkout, so
/// this only bounds how long an edit made outside the application, without
/// staging or committing, goes unseen there. A row that stays in view is not
/// read again on a timer, nor is a checkout nobody looks at: with hundreds of
/// worktrees, reading each in turn kept a Git process running and the disk
/// busy for as long as the window had focus.
const SHOWN_STALE: Duration = Duration::from_secs(15 * 60);
/// How soon a watcher that failed to start is tried again.
const WATCH_RETRY_INTERVAL: Duration = Duration::from_secs(10);
/// Space out failures without making an unsuccessful status read fresh.
const READ_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// What the window says when it can't follow `project`'s Git state as it
/// changes, and falls back to reading it once a minute.
fn git_watch_unavailable(
    project: ProjectId,
    name: &str,
    error: impl std::fmt::Display,
) -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        format!("Changes to {name}'s files may take up to a minute to show here."),
    )
    .with_cause(error)
    .with_key(NoticeKey::GitWatch(project))
}

/// What the window says when reading `project`'s Git status failed; it reads
/// it again shortly on its own.
fn git_read_failed(
    project: ProjectId,
    name: &str,
    error: impl std::fmt::Display,
) -> TransientNotice {
    TransientNotice::warning(Raised::Background, format!(
        "Couldn't read {name}'s Git status, so its changes may be out of date. cagents keeps trying."
    ))
    .with_cause(error)
    .with_key(NoticeKey::GitStatus(project))
}

impl Cagents {
    /// The project's name as notices say it.
    fn git_notice_project(&self, project: ProjectId) -> String {
        self.sidebar_model
            .project(project)
            .map_or_else(|| "this project".to_owned(), |project| project.name.clone())
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    repository: RepositoryInfo,
    /// As [`SidebarProject::primary`].
    primary: Option<PathBuf>,
    worktrees: Vec<(WorktreeRecord, Option<StatusSnapshot>)>,
    unavailable_checkouts: BTreeSet<PathBuf>,
    status_reads: HashMap<WorktreeId, git_watch::StatusRead>,
    heads: HashMap<WorktreeId, GitHubRepoKey>,
    /// The commit pair each worktree's recorded ahead/behind counts were
    /// taken against, so a shared-ref change can tell whether those counts
    /// still hold without re-reading any worktree's status.
    tracks: HashMap<WorktreeId, TrackedPair>,
    /// The commits each checkout's branch is at on the remotes, as their
    /// remote-tracking branches say, once the refs have been read: a push
    /// moves them without moving the head.
    pushed: Option<HashMap<WorktreeId, BTreeSet<String>>>,
    archived: Arc<ArchivedPrs>,
}

impl Snapshot {
    /// The main checkout kept apart from its Git directory, where the project
    /// has no other. Linked worktrees outlive it.
    fn sole_checkout(&self) -> Option<&Path> {
        self.primary.as_deref().filter(|primary| {
            self.worktrees
                .iter()
                .all(|(record, _)| record.path == *primary)
        })
    }

    fn read_at(&self, worktree: WorktreeId) -> Option<Instant> {
        self.status_reads
            .get(&worktree)
            .map(|read| read.completed_at)
    }

    /// Whether an archived PR names this checkout's branch but was proved
    /// against another HEAD, so only a local ancestry check can settle it.
    fn awaits_archived_proof(&self, record: &WorktreeRecord) -> bool {
        self.heads.get(&record.id).is_some_and(|head_repository| {
            self.archived.associations.iter().any(|association| {
                association.matches(record, head_repository)
                    && record.head_oid.as_deref() != Some(association.validated_head.as_str())
            })
        })
    }
}

/// Shared across snapshot clones to keep local result messages small. Remote
/// results can replace candidates while a local read is in flight.
#[derive(Debug, Clone, Default)]
struct ArchivedPrs {
    associations: Vec<ArchivedWorktreePr>,
    revision: u64,
}

pub(super) struct InitialArchivedPrs {
    pub(super) associations: Vec<ArchivedWorktreePr>,
    pub(super) unanswered_only: bool,
}

struct PendingInitialArchivedPrs {
    repository: GitHubRepoKey,
    /// No periodic refresh has completed while this lookup is pending.
    gaps: Option<HashMap<WorktreeId, ArchivedPrLookup>>,
    recent: HashMap<u64, (crate::github::PullRequest, Option<crate::work::Read>)>,
}

impl PendingInitialArchivedPrs {
    fn new(repository: GitHubRepoKey) -> Self {
        Self {
            repository,
            gaps: None,
            recent: HashMap::new(),
        }
    }
}

fn retain_archived_pr(
    old: &ArchivedWorktreePr,
    repository: &GitHubRepoKey,
    lookup: &ArchivedPrLookup,
    latest: Option<(&crate::github::PullRequest, Option<crate::work::Read>)>,
) -> Option<ArchivedWorktreePr> {
    let pr = &old.pull_request;
    if crate::github::pull_request_number(&pr.url, repository).ok() != Some(pr.number)
        || !pr.belongs_to_head(&lookup.source)
        || pr.head_ref_name != lookup.branch
    {
        return None;
    }
    // A recent listing can update this PR even when the branch lookup
    // could not prove which PR belongs to the checkout.
    let (latest, read) = latest.unwrap_or((pr, old.read));
    let mut pull_request = latest.clone();
    pull_request.keep_newer_checks(read, pr, old.read);
    if pull_request.head_ref_oid != pr.head_ref_oid
        || pull_request.head_ref_name != lookup.branch
        || !pull_request.belongs_to_head(&lookup.source)
    {
        return None;
    }
    Some(ArchivedWorktreePr {
        pull_request,
        worktree: old.worktree,
        validated_head: old.validated_head.clone(),
        read,
    })
}

/// The head and upstream commits one recorded comparison was counted
/// between, with the counts it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedPair {
    head: String,
    upstream: String,
    ahead: u64,
    behind: u64,
}

struct Entry {
    snapshot: Snapshot,
    pending_initial_archive: Option<PendingInitialArchivedPrs>,
    generation: u64,
    plan: Option<Arc<git_watch::Project>>,
    plan_retry: BTreeSet<WorktreeId>,
    cancellation: Option<CancellationToken>,
    pending: git_watch::Change,
    fallback: Option<String>,
    read_failure: Option<String>,
    read_retry_at: Option<Instant>,
    failed_worktrees: BTreeSet<WorktreeId>,
    read_full_scan: bool,
    /// A baseline was offered to this window's SessionRuntime. This is not a
    /// save acknowledgement: retry/quarantine remain owned by the writer.
    catalog_requested: bool,
    /// When the worktree list was last re-read. Polling is paced from this
    /// rather than from any read, since the edits a partial watch still
    /// reports would otherwise postpone the scan it stands in for.
    last_full_scan: Instant,
    /// While the watcher covers the project's metadata (`fallback` is
    /// `None`), the worktrees whose own files it does not watch.
    unwatched: BTreeSet<WorktreeId>,
    /// Worktrees whose change counts were updated by Source Control while a
    /// local Git read was already in flight, so a completion that did not
    /// re-read them does not replace those counts with an older cached status.
    source_status_pending: HashSet<WorktreeId>,
}

impl Entry {
    /// The watcher cannot see this project's Git metadata, or its last read
    /// failed: its worktree list and its checkouts are read on a timer.
    fn blind(&self) -> bool {
        self.fallback.is_some() || self.read_failure.is_some()
    }

    /// Some of this project's checkouts depend on periodic reads.
    fn degraded(&self) -> bool {
        self.blind() || !self.unwatched.is_empty()
    }

    fn replace_archived(&mut self, associations: Vec<ArchivedWorktreePr>) {
        self.snapshot.archived = Arc::new(ArchivedPrs {
            associations,
            revision: self.snapshot.archived.revision + 1,
        });
    }

    fn refresh_archived(
        &mut self,
        refresh: &ArchivedPrRefresh,
        repository: &GitHubRepoKey,
        recent: &[(
            crate::github::PullRequest,
            Vec<crate::github::PullRequestCheck>,
        )],
        read: Option<crate::work::Read>,
    ) {
        self.remember_unanswered_initial(refresh, repository, recent, read);
        let mut associations = refresh.associations.clone();
        associations.extend(
            self.snapshot
                .archived
                .associations
                .iter()
                .filter_map(|old| {
                    let lookup = refresh.unanswered.get(&old.worktree)?;
                    let latest = recent
                        .iter()
                        .map(|(latest, _)| (latest, read))
                        .find(|(latest, _)| latest.number == old.pull_request.number);
                    retain_archived_pr(old, repository, lookup, latest)
                }),
        );
        associations.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        // What they say outlasts the listing, which a failed refresh revokes.
        show_as_listed(&mut associations, recent.iter().map(|(pr, _)| pr), read);
        self.replace_archived(associations);
    }

    fn remember_unanswered_initial(
        &mut self,
        refresh: &ArchivedPrRefresh,
        repository: &GitHubRepoKey,
        recent: &[(
            crate::github::PullRequest,
            Vec<crate::github::PullRequestCheck>,
        )],
        read: Option<crate::work::Read>,
    ) {
        let Some(mut pending) = self.pending_initial_archive.take() else {
            return;
        };
        if !pending.repository.same_repository(repository) {
            return;
        }
        let mut lookups = refresh.unanswered.clone();
        lookups.retain(|id, query| {
            // A newer answer stays authoritative even if a subsequent
            // refresh fails. An exact match in the recent listing answers
            // this checkout, including when multiple matches make it ambiguous.
            pending.gaps.as_ref().is_none_or(|previous| {
                previous.get(id).is_some_and(|old| {
                    old.source.same_repository(&query.source)
                        && old.branch == query.branch
                        && old.head == query.head
                })
            }) && !recent.iter().any(|(pr, _)| {
                pr.head_ref_name == query.branch
                    && pr.head_ref_oid == query.head
                    && pr.belongs_to_head(&query.source)
            })
        });
        if lookups.is_empty() {
            return;
        }
        // Retain by number, including PRs whose head moved away while the
        // original lookup was pending. That newer answer revokes the proof.
        pending
            .recent
            .extend(recent.iter().map(|(pr, _)| (pr.number, (pr.clone(), read))));
        pending.gaps = Some(lookups);
        self.pending_initial_archive = Some(pending);
    }

    fn new(snapshot: Snapshot, generation: u64, fallback: Option<String>) -> Self {
        Self {
            snapshot,
            pending_initial_archive: None,
            generation,
            plan: None,
            plan_retry: BTreeSet::new(),
            cancellation: None,
            pending: git_watch::Change::default(),
            fallback,
            read_failure: None,
            read_retry_at: None,
            failed_worktrees: BTreeSet::new(),
            read_full_scan: false,
            catalog_requested: false,
            last_full_scan: Instant::now(),
            unwatched: BTreeSet::new(),
            source_status_pending: HashSet::new(),
        }
    }

    fn read_at(&self, worktree: WorktreeId) -> Option<Instant> {
        self.snapshot.read_at(worktree)
    }

    /// How much each of this project's checkouts is worth watching, given
    /// the ones someone works in. The project's own checkout is shown, as
    /// the one its row stands for; the rest are watched for Git's
    /// bookkeeping alone.
    fn interest(
        &self,
        project: ProjectId,
        work: &BTreeMap<(ProjectId, WorktreeId), git_watch::Interest>,
    ) -> HashMap<WorktreeId, git_watch::Interest> {
        let main = self.snapshot.primary.as_deref().unwrap_or_else(|| {
            crate::workspace_model::primary_checkout(&self.snapshot.repository.common_dir)
        });
        self.snapshot
            .worktrees
            .iter()
            .map(|(record, _)| {
                let interest = if let Some(interest) = work.get(&(project, record.id)) {
                    *interest
                } else if record.path == main {
                    git_watch::Interest::Shown
                } else {
                    git_watch::Interest::Metadata
                };
                (record.id, interest)
            })
            .collect()
    }
}

/// The window's watcher and the channel its wakes arrive on.
struct Watch {
    monitor: git_watch::Monitor,
    receiver: async_channel::Receiver<()>,
}

impl Watch {
    fn start() -> std::io::Result<Self> {
        let (wake, receiver) = async_channel::bounded(1);
        let monitor = git_watch::Monitor::start(move || {
            let _ = wake.try_send(());
        })?;
        Ok(Self { monitor, receiver })
    }
}

#[derive(Default)]
pub(super) struct State {
    watch: Option<Watch>,
    /// A failed watcher setup is retried by the refresh deadline rather than
    /// a permanent clock. This is cleared as soon as a watcher is available.
    watch_retry_at: Option<Instant>,
    entries: HashMap<ProjectId, Entry>,
    queue: VecDeque<ProjectId>,
    /// The checkouts someone works in. [`Interest::Active`] for a pane on
    /// screen and the selected row: their files are watched first, and read
    /// every [`FALLBACK_INTERVAL`] when the watch budget cannot cover them.
    /// [`Interest::Shown`] for one whose panes are all out of sight.
    ///
    /// [`Interest::Active`]: git_watch::Interest::Active
    /// [`Interest::Shown`]: git_watch::Interest::Shown
    pub(super) work: BTreeMap<(ProjectId, WorktreeId), git_watch::Interest>,
    /// The checkout rows in view, as of the last update, while some project
    /// relies on reads rather than the watcher; empty otherwise, so that a
    /// project which loses its watch reads its stale rows in view once.
    /// A row held in `newly_shown` is left out until it has been read.
    shown: HashSet<(ProjectId, WorktreeId)>,
    /// Rows come into view whose status is [`SHOWN_STALE`], for the next
    /// periodic check to read.
    newly_shown: HashSet<(ProjectId, WorktreeId)>,
}

impl State {
    /// When the next periodic check has a watcher to restart or something
    /// [`State::due`] reads. A healthy watch supplies its own events, so a
    /// project whose files and metadata it covers contributes no deadline.
    pub(super) fn fallback_refresh_deadline(&self, now: Instant) -> Option<Instant> {
        let watcher = (self.watch.is_none() && !self.entries.is_empty())
            .then(|| self.watch_retry_at.unwrap_or(now));
        let reads = self
            .entries
            .iter()
            // A past deadline must always name work that can actually start.
            // A queued or running entry already has its completion path; if
            // it occupied the earliest deadline it would keep a stable past
            // subscription id and hide every other refresh source.
            .filter(|(project, entry)| !self.read_scheduled(**project, entry))
            .flat_map(|(&project, entry)| {
                let topology = entry
                    .blind()
                    .then(|| entry.last_full_scan + FALLBACK_INTERVAL);
                let worktrees = self
                    .read_intervals(project, entry, |key| self.newly_shown.contains(key))
                    .map(move |(worktree, interval)| {
                        entry.read_at(worktree).map_or(now, |read| read + interval)
                    });
                topology
                    .into_iter()
                    .chain(worktrees)
                    .chain((!entry.failed_worktrees.is_empty()).then_some(now))
                    .map(move |at| entry.read_retry_at.map_or(at, |retry| at.max(retry)))
            });
        watcher.into_iter().chain(reads).min()
    }

    fn read_scheduled(&self, project: ProjectId, entry: &Entry) -> bool {
        entry.cancellation.is_some() || self.queue.contains(&project)
    }

    fn can_poll(&self, project: ProjectId, entry: &Entry, now: Instant) -> bool {
        !self.read_scheduled(project, entry) && entry.read_retry_at.is_none_or(|retry| retry <= now)
    }

    /// The checkouts of `project` a periodic check reads, each with how old
    /// its status may get first. See [`State::due`].
    fn read_intervals<'a>(
        &'a self,
        project: ProjectId,
        entry: &'a Entry,
        newly_shown: impl Fn(&(ProjectId, WorktreeId)) -> bool + 'a,
    ) -> impl Iterator<Item = (WorktreeId, Duration)> + 'a {
        let blind = entry.blind();
        entry
            .degraded()
            .then_some(&entry.snapshot.worktrees)
            .into_iter()
            .flatten()
            .filter(move |(record, _)| {
                !record.bare && (blind || entry.unwatched.contains(&record.id))
            })
            .filter_map(move |(record, _)| {
                let key = (project, record.id);
                let interval = if self
                    .work
                    .get(&key)
                    .is_some_and(|interest| *interest <= git_watch::Interest::Active)
                {
                    FALLBACK_INTERVAL
                } else if self.work.contains_key(&key) || newly_shown(&key) {
                    SHOWN_STALE
                } else {
                    return None;
                };
                Some((record.id, interval))
            })
    }

    /// Records the rows in view. One come into view whose unwatched status
    /// is [`SHOWN_STALE`] waits in `newly_shown`, for a periodic check that
    /// [`State::fallback_refresh_deadline`] makes immediate; the rest count
    /// as seen at once.
    fn note_shown(&mut self, mut shown: HashSet<(ProjectId, WorktreeId)>, now: Instant) {
        let came_into_view = shown
            .iter()
            .filter(|key| !self.shown.contains(key))
            .copied()
            .collect::<HashSet<_>>();
        let came_into_view = &came_into_view;
        let stale = self
            .entries
            .iter()
            .flat_map(|(&project, entry)| {
                self.read_intervals(project, entry, |key| came_into_view.contains(key))
                    .filter(move |&(worktree, interval)| {
                        came_into_view.contains(&(project, worktree))
                            && interval == SHOWN_STALE
                            && entry
                                .read_at(worktree)
                                .is_none_or(|read| now.saturating_duration_since(read) >= interval)
                    })
                    .map(move |(worktree, _)| (project, worktree))
            })
            .collect::<HashSet<_>>();
        for key in &stale {
            shown.remove(key);
        }
        self.shown = shown;
        self.newly_shown = stale;
    }

    /// Initial enrichment can supply checkouts that all newer refreshes
    /// left unanswered, while their repository, branch and tip still match.
    pub(super) fn remember_initial_archived(
        &mut self,
        project: ProjectId,
        generation: u64,
        archived: &[ArchivedWorktreePr],
    ) -> Option<InitialArchivedPrs> {
        let entry = self
            .entries
            .get_mut(&project)
            .filter(|entry| entry.generation == generation)?;
        let pending = entry.pending_initial_archive.take()?;
        let unanswered_only = pending.gaps.is_some();
        let associations = if let Some(gaps) = pending.gaps {
            let snapshot = &entry.snapshot;
            archived
                .iter()
                .filter_map(|association| {
                    let lookup = gaps.get(&association.worktree)?;
                    let head_repository = snapshot.heads.get(&association.worktree)?;
                    let (record, _) = snapshot
                        .worktrees
                        .iter()
                        .find(|(record, _)| record.id == association.worktree)?;
                    if lookup.head != association.validated_head
                        || record.head_oid.as_deref() != Some(lookup.head.as_str())
                        || !association.matches(record, head_repository)
                        || snapshot
                            .archived
                            .associations
                            .iter()
                            .any(|current| current.worktree == association.worktree)
                    {
                        return None;
                    }
                    retain_archived_pr(
                        association,
                        &pending.repository,
                        lookup,
                        pending
                            .recent
                            .get(&association.pull_request.number)
                            .map(|(latest, read)| (latest, *read)),
                    )
                })
                .collect::<Vec<_>>()
        } else {
            archived.to_vec()
        };
        if unanswered_only && associations.is_empty() {
            return None;
        }
        let mut combined = entry.snapshot.archived.associations.clone();
        combined.extend(associations.iter().cloned());
        combined.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        entry.replace_archived(combined);
        self.revalidate_archived(project);
        Some(InitialArchivedPrs {
            associations,
            unanswered_only,
        })
    }

    /// A late remote result may have been proved against an earlier local
    /// HEAD. The ordinary local worker rechecks it without another gh read.
    fn revalidate_archived(&mut self, project: ProjectId) {
        let Some(entry) = self.entries.get(&project) else {
            return;
        };
        let worktrees = entry
            .snapshot
            .worktrees
            .iter()
            .filter(|(record, _)| entry.snapshot.awaits_archived_proof(record))
            .map(|(record, _)| record.id)
            .collect::<std::collections::BTreeSet<_>>();
        if !worktrees.is_empty() {
            self.changed(
                project,
                git_watch::Change {
                    worktrees,
                    ..Default::default()
                },
            );
        }
    }

    pub(super) fn worktrees(
        &self,
        project: ProjectId,
    ) -> Option<&[(WorktreeRecord, Option<StatusSnapshot>)]> {
        self.entries
            .get(&project)
            .map(|entry| entry.snapshot.worktrees.as_slice())
    }

    /// Whether `project`'s Git state is read on a timer, as it can't be
    /// followed as it changes.
    pub(super) fn follow_fails(&self, project: ProjectId) -> bool {
        self.entries
            .get(&project)
            .is_some_and(|entry| entry.fallback.is_some())
    }

    /// Whether the last reads of `project`'s Git status failed.
    pub(super) fn read_fails(&self, project: ProjectId) -> bool {
        self.entries
            .get(&project)
            .is_some_and(|entry| entry.read_failure.is_some())
    }

    pub fn forget(&mut self, project: ProjectId) {
        if let Some(entry) = self.entries.remove(&project)
            && let Some(cancel) = entry.cancellation
        {
            cancel.cancel();
        }
        self.queue.retain(|id| *id != project);
        self.configure();
    }

    /// Take a worktree the application deleted out of the last listing, so its
    /// absence from the next one is not read as a removal made elsewhere.
    pub(super) fn forget_worktree(&mut self, project: ProjectId, worktree: WorktreeId) {
        if let Some(entry) = self.entries.get_mut(&project) {
            entry.snapshot.status_reads.remove(&worktree);
            entry.failed_worktrees.remove(&worktree);
            entry.source_status_pending.remove(&worktree);
            entry
                .snapshot
                .worktrees
                .retain(|(record, _)| record.id != worktree);
        }
    }

    /// Records the latest complete change counts read by Source Control for a
    /// worktree so a subsequent metadata or membership local Git pass cannot
    /// overwrite them with an older cached status.
    pub(super) fn note_worktree_status(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
        path: &Path,
        status: &StatusSnapshot,
    ) {
        if status.untracked_omitted {
            return;
        }
        let Some(entry) = self.entries.get_mut(&project) else {
            return;
        };
        let Some((_, cached)) = entry
            .snapshot
            .worktrees
            .iter_mut()
            .find(|(record, _)| record.id == worktree && record.path == path)
        else {
            return;
        };
        let Some(cached) = cached.as_mut() else {
            return;
        };
        cached.dirty = status.dirty.clone();
        cached.untracked_omitted = false;
        cached.untracked_overflow = status.untracked_overflow;
        cached.untracked_overflow_count = status.untracked_overflow_count;
        cached.untracked_overflow_at_least = status.untracked_overflow_at_least;
        if entry.cancellation.is_some() {
            entry.source_status_pending.insert(worktree);
        }
    }

    fn configure(&self) {
        if let Some(watch) = &self.watch {
            watch.monitor.configure(
                self.entries
                    .values()
                    .filter_map(|entry| entry.plan.clone())
                    .collect(),
            );
        }
    }

    /// Records which checkouts someone works in. A project whose set moved
    /// is planned again, which gives a newly worked checkout its file
    /// watches; the watcher asks for its read once they are in place.
    pub(super) fn set_work(
        &mut self,
        work: BTreeMap<(ProjectId, WorktreeId), git_watch::Interest>,
    ) {
        if work == self.work {
            return;
        }
        let moved = self
            .work
            .iter()
            .filter(|(key, interest)| work.get(key) != Some(interest))
            .chain(
                work.iter()
                    .filter(|(key, interest)| self.work.get(key) != Some(interest)),
            )
            .map(|((project, _), _)| *project)
            .collect::<BTreeSet<_>>();
        let before = std::mem::replace(&mut self.work, work);
        // Moving between on screen and out of sight changes only the order
        // the budget goes in, which matters only while it falls short of a
        // checkout that wants file watches, in any project, since the budget
        // is shared. Otherwise a project re-plans only when one of its
        // checkouts gains or loses file watches.
        let short = self.entries.iter().any(|(project, entry)| {
            !entry.unwatched.is_empty()
                && entry
                    .interest(*project, &before)
                    .iter()
                    .any(|(worktree, interest)| {
                        interest.watches_files() && entry.unwatched.contains(worktree)
                    })
        });
        let replan = moved
            .into_iter()
            .filter(|project| {
                let Some(entry) = self.entries.get(project) else {
                    return false;
                };
                if short {
                    return true;
                }
                let was = entry.interest(*project, &before);
                let now = entry.interest(*project, &self.work);
                let inspected = |interest: Option<&git_watch::Interest>| {
                    interest == Some(&git_watch::Interest::Inspected)
                };
                now.iter().any(|(worktree, interest)| {
                    interest.watches_files()
                        != was.get(worktree).is_some_and(|was| was.watches_files())
                        || (interest.watches_files() && entry.unwatched.contains(worktree))
                        // The watcher reports untracked paths from its plan,
                        // which only a new plan changes.
                        || inspected(Some(interest)) != inspected(was.get(worktree))
                })
            })
            .collect::<Vec<_>>();
        for project in replan {
            self.changed(
                project,
                git_watch::Change {
                    membership: true,
                    ..Default::default()
                },
            );
        }
    }

    /// What a periodic check reads, for the checkouts `shown` lists:
    ///
    /// - A project whose metadata the watcher cannot see has its worktree
    ///   list read every [`FALLBACK_INTERVAL`]. That read also notices a
    ///   checkout whose `HEAD` moved.
    /// - A checkout someone works in on screen, or selected, whose files are
    ///   not watched is read every [`FALLBACK_INTERVAL`].
    /// - One worked in out of sight is read once its status is
    ///   [`SHOWN_STALE`], and so is one whose row has come into view since
    ///   the last check.
    /// - Every other checkout, a row that stays in view included, waits for
    ///   a Git event, or for its row to come into view again.
    fn due(
        &self,
        shown: &HashSet<(ProjectId, WorktreeId)>,
        now: Instant,
    ) -> Vec<(ProjectId, git_watch::Change)> {
        let mut due = Vec::new();
        for (&project, entry) in &self.entries {
            if !self.can_poll(project, entry, now) {
                continue;
            }
            let mut change = git_watch::Change::default();
            change.worktrees.extend(&entry.failed_worktrees);
            if entry.blind()
                && now.saturating_duration_since(entry.last_full_scan) >= FALLBACK_INTERVAL
            {
                change.topology = true;
                change.membership = true;
            }
            let newly_shown =
                |key: &(ProjectId, WorktreeId)| shown.contains(key) && !self.shown.contains(key);
            for (worktree, interval) in self.read_intervals(project, entry, newly_shown) {
                if entry
                    .read_at(worktree)
                    .is_none_or(|read| now.saturating_duration_since(read) >= interval)
                {
                    change.worktrees.insert(worktree);
                }
            }
            if change.topology || !change.worktrees.is_empty() {
                due.push((project, change));
            }
        }
        due
    }

    fn changed(&mut self, project: ProjectId, mut change: git_watch::Change) {
        let Some(entry) = self.entries.get_mut(&project) else {
            return;
        };
        if let Some(covered) = change.coverage {
            match &change.unwatched {
                Some(unwatched) => {
                    entry.fallback = None;
                    entry.unwatched.clone_from(unwatched);
                }
                None if covered => {
                    entry.fallback = None;
                    entry.unwatched.clear();
                }
                None => {
                    entry.fallback = Some(
                        change
                            .error
                            .clone()
                            .unwrap_or_else(|| "file watching unavailable".to_owned()),
                    );
                }
            }
        } else if let Some(error) = &change.error {
            entry.fallback = Some(error.clone());
        }
        // Inspected checkouts receive unpaced untracked events for the Changes
        // panel / untracked diff. Bound and secondary inspectors already write
        // their read back to the sidebar row; any remaining inspected checkout
        // still paces sidebar reads to avoid running Git on every ignored write.
        change.untracked.retain(|worktree| {
            self.work.get(&(project, *worktree)) != Some(&git_watch::Interest::Inspected)
                || entry
                    .read_at(*worktree)
                    .is_none_or(|read| read.elapsed() >= git_watch::UNTRACKED_PACE)
        });
        if change.worktrees.is_empty()
            && change.untracked.is_empty()
            && !change.references
            && !change.topology
            && !change.membership
        {
            return;
        }
        entry.pending.merge(change);
        if !self.queue.contains(&project) {
            self.queue.push_back(project);
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for entry in self.entries.values() {
            if let Some(cancel) = &entry.cancellation {
                cancel.cancel();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Remote {
        project: ProjectId,
        generation: u64,
        result: Result<RemoteRead, String>,
    },
    Changed,
    /// A `.git` appeared in an open folder, or went.
    FolderGitChanged,
    /// The open folders that gained or lost a repository of their own.
    FoldersChanged(Vec<(ProjectId, PathBuf)>),
    Read {
        project: ProjectId,
        generation: u64,
        result: Result<Box<LocalRead>, String>,
    },
    /// A local read found the project's folder moved or deleted, and `error`
    /// carries the plain summary plus optional raw cause.
    Gone {
        project: ProjectId,
        generation: u64,
        error: repository_load::RepositoryLoadError,
    },
}

#[derive(Debug, Clone)]
pub struct RemoteRead {
    pub(super) availability: GitHubAvailability,
    pub(super) archived: ArchivedPrRefresh,
    pub(super) binding: Option<Box<review_request_ui::RepositoryBinding>>,
}

#[derive(Debug, Clone)]
pub struct LocalRead {
    snapshot: Box<Snapshot>,
    plan: Option<git_watch::Project>,
    plan_retry: Option<BTreeSet<WorktreeId>>,
    error: Option<String>,
    failed_worktrees: BTreeSet<WorktreeId>,
}

impl Cagents {
    pub(super) fn observe_git_repository(&mut self, loaded: &LoadedRepository, generation: u64) {
        let project = loaded.project.id;
        let state = &mut self.refresh_ui.git;
        let old = state.entries.remove(&project);
        if let Some(cancel) = old.as_ref().and_then(|old| old.cancellation.as_ref()) {
            cancel.cancel();
        }
        let Some(repository) = &loaded.repository else {
            return;
        };
        if let Some(old) = &old {
            // A reload replaces the listing wholesale, so what it dropped is
            // settled here rather than by the read that follows it.
            if let Some(session) = &self.session {
                session.save_worktrees(records_removed_outside(
                    project,
                    &old.snapshot,
                    loaded.primary.as_deref(),
                    &loaded.worktrees,
                ));
            }
        }
        let failure = if state.watch.is_none() {
            match Watch::start() {
                Ok(watch) => {
                    state.watch = Some(watch);
                    state.watch_retry_at = None;
                    None
                }
                Err(error) => {
                    state.watch_retry_at = Some(Instant::now() + WATCH_RETRY_INTERVAL);
                    Some(error.to_string())
                }
            }
        } else {
            None
        };
        let mut entry = Entry::new(
            Snapshot {
                repository: repository.clone(),
                primary: loaded.primary.clone(),
                worktrees: loaded.worktrees.clone(),
                unavailable_checkouts: BTreeSet::new(),
                status_reads: HashMap::new(),
                heads: loaded.head_repositories.clone(),
                tracks: HashMap::new(),
                // Where branches stood when last read, so a push just before
                // this reload is still seen.
                pushed: old.as_ref().and_then(|old| old.snapshot.pushed.clone()),
                archived: Arc::default(),
            },
            generation,
            failure,
        );
        if let GitHubAvailability::Ready { repository_key, .. } = &loaded.github {
            entry.pending_initial_archive =
                Some(PendingInitialArchivedPrs::new(repository_key.clone()));
        }
        state.entries.insert(project, entry);
        state.changed(
            project,
            git_watch::Change {
                // Registration requests the baseline. Read it here when
                // replacing a live entry or falling back to polling.
                topology: old.is_some() || state.watch.is_none(),
                membership: true,
                ..Default::default()
            },
        );
        // The projection after RepositoryLoaded starts the queued plan
        // with the interest from the checkout just opened.
    }

    pub(super) fn git_subscription(&self) -> Subscription<Message> {
        self.refresh_ui
            .git
            .watch
            .as_ref()
            .map_or_else(Subscription::none, |watch| {
                Subscription::run_with(Source(watch.receiver.clone()), stream)
                    .map(|()| Message::GitUi(Action::Changed))
            })
    }

    /// Tells local Git which checkouts someone works in: those holding an
    /// open pane, in a channel or not, and the selected row. Cheap when
    /// nothing moved, as after most projections.
    pub(super) fn refresh_git_interest(&mut self) -> Task<Message> {
        let index = &self.worktree_paths;
        let mut work = BTreeMap::new();
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            let Some(directory) = self.unchanneled_card_worktree_indexed(card, &index) else {
                continue;
            };
            let interest = if self.workspace.visibility(card.id) == Some(VisibilityClass::Visible) {
                git_watch::Interest::Active
            } else {
                git_watch::Interest::Shown
            };
            for row in index.rows(directory) {
                // The closest wins: a checkout in view and also out of view
                // is in view.
                let slot = work.entry(*row).or_insert(interest);
                *slot = (*slot).min(interest);
            }
        }
        if let Some(selected) = self.sidebar_state.selected_checkout() {
            work.insert(selected, git_watch::Interest::Active);
        }
        // A Changes panel listing untracked files has its checkout report
        // paths the index does not track, too. Mark every open inspector's
        // worktree (primary and secondary) once, deduplicated by key.
        let reads_untracked = self.source_control_reads_untracked();
        if reads_untracked && self.workspace_shown() {
            if let Some(source) = self.sidebar_model.source_control.as_ref() {
                work.insert(
                    (source.key.project_id, source.key.worktree_id),
                    git_watch::Interest::Inspected,
                );
            }
            for key in self.inspector_sources.entries.keys() {
                work.insert(
                    (key.project_id, key.worktree_id),
                    git_watch::Interest::Inspected,
                );
            }
        }
        // So does one whose untracked files a diff steps through by itself.
        if reads_untracked {
            for (card, _) in self.workspace.mounted_visibility() {
                if self.workspace.stays_visible(card)
                    && let Some((key, ReviewScope::Changes(ChangeArea::Untracked), _)) =
                        self.review_position(card)
                {
                    work.insert(
                        (key.project_id, key.worktree_id),
                        git_watch::Interest::Inspected,
                    );
                }
            }
        }
        self.refresh_ui.git.set_work(work);
        self.start_git_reads()
    }

    /// Schedules a sidebar Git refresh after a source-control mutation settles
    /// on `key`. On this computer that routes through [`State`] so the sidebar
    /// row (branch, dirty count, ahead/behind, and ref comparisons) updates
    /// immediately even if the user switched away from `key` before the
    /// mutation finished or `git_watch` is degraded/unattached. On a remote
    /// device window, has the device read this checkout again, or every one
    /// of the project after a transfer that moved the references they are
    /// compared with (and reloads the project for operations that can change
    /// branch or detached state).
    pub(super) fn refresh_git_after_mutation(
        &mut self,
        key: &ActiveWorktreeKey,
        kind: MutationKind,
        reloaded_in_panel: bool,
    ) -> Task<Message> {
        enum MutationRefresh {
            WorktreeOnly,
            References,
            BranchAndReferences,
        }
        let scope = match kind {
            MutationKind::DropStash => return Task::none(),
            MutationKind::Stage
            | MutationKind::Unstage
            | MutationKind::Discard
            | MutationKind::RestoreDiscarded
            | MutationKind::ResolveConflict
            | MutationKind::Stash
            | MutationKind::RestoreStash
            | MutationKind::AddToGitignore => MutationRefresh::WorktreeOnly,
            MutationKind::Commit
            | MutationKind::Push
            | MutationKind::Fetch
            | MutationKind::Pull => MutationRefresh::References,
            MutationKind::Abort | MutationKind::Continue | MutationKind::Skip => {
                MutationRefresh::BranchAndReferences
            }
        };
        let references = match scope {
            MutationRefresh::WorktreeOnly => false,
            MutationRefresh::References | MutationRefresh::BranchAndReferences => true,
        };
        if crate::device::is_remote() {
            if self.project_elsewhere(key.project_id) {
                return Task::none();
            }
            let Some(repository) = self
                .sidebar_model
                .project(key.project_id)
                .filter(|project| {
                    project.kind == ProjectKind::Git
                        && !self.project_ui.closed.contains(&project.repository)
                })
                .map(|project| project.repository.clone())
            else {
                return Task::none();
            };
            return match scope {
                MutationRefresh::WorktreeOnly if reloaded_in_panel => Task::none(),
                MutationRefresh::References
                    if kind == MutationKind::Commit && reloaded_in_panel =>
                {
                    Task::none()
                }
                MutationRefresh::WorktreeOnly | MutationRefresh::References => {
                    self.owe_device_statuses_after(key, kind);
                    self.read_device_statuses(key.project_id, false)
                }
                MutationRefresh::BranchAndReferences => {
                    self.owe_device_statuses_after(key, kind);
                    self.device_project_load_task(
                        repository,
                        key.project_id,
                        Some(ProjectKind::Git),
                    )
                }
            };
        }
        if !self.refresh_ui.git.entries.contains_key(&key.project_id) {
            return Task::none();
        }
        self.refresh_ui.git.changed(
            key.project_id,
            git_watch::Change {
                worktrees: BTreeSet::from([key.worktree_id]),
                references,
                ..Default::default()
            },
        );
        self.start_git_reads()
    }

    /// The checkouts whose rows the sidebar draws.
    fn shown_worktrees(&self) -> HashSet<(ProjectId, WorktreeId)> {
        let compact = self.projects_sidebar_mode() == SidebarMode::Compact;
        self.sidebar_model
            .projects
            .iter()
            .flat_map(|project| {
                self.sidebar_state
                    .drawn_worktrees(project, compact)
                    .into_iter()
                    .map(|worktree| (project.id, worktree.id))
            })
            .collect()
    }

    pub(super) fn git_fallback_tick(&mut self) -> Task<Message> {
        if self.refresh_ui.git.watch.is_none()
            && !self.refresh_ui.git.entries.is_empty()
            && self
                .refresh_ui
                .git
                .watch_retry_at
                .is_none_or(|retry| retry <= Instant::now())
        {
            match Watch::start() {
                Ok(watch) => {
                    self.refresh_ui.git.watch = Some(watch);
                    self.refresh_ui.git.watch_retry_at = None;
                    self.refresh_ui.git.configure();
                }
                Err(_) => {
                    self.refresh_ui.git.watch_retry_at =
                        Some(Instant::now() + WATCH_RETRY_INTERVAL);
                }
            }
        }
        let open = self
            .sidebar_model
            .projects
            .iter()
            .map(|project| project.id)
            .collect::<HashSet<_>>();
        let removed = self
            .refresh_ui
            .git
            .entries
            .keys()
            .filter(|id| !open.contains(id))
            .copied()
            .collect::<Vec<_>>();
        for project in removed {
            self.refresh_ui.git.forget(project);
        }
        let mut shown = self.shown_worktrees();
        let now = Instant::now();
        let state = &mut self.refresh_ui.git;
        let due = state.due(&shown, now);
        // Keep new rows eligible if a different project's deadline woke us
        // while this project's worker or retry delay still owns its next read.
        shown.retain(|key| {
            state.shown.contains(key)
                || state
                    .entries
                    .get(&key.0)
                    .is_none_or(|entry| state.can_poll(key.0, entry, now))
        });
        state.newly_shown.retain(|key| !shown.contains(key));
        state.shown = shown;
        for (project, change) in due {
            state.changed(project, change);
        }
        self.start_git_reads()
    }

    /// Notes the checkout rows that came into view in this update; see
    /// [`State::note_shown`]. While every project is fully watched no row
    /// needs a read for coming into view, and none are collected.
    pub(super) fn sync_git_shown(&mut self) {
        // Without a refresh subscription nothing reads on a timer; focus
        // coming back runs a periodic check against the rows last noted.
        if !self.refresh_ui.watching() || self.modal_is_open() || self.window_exit.update_prepared {
            return;
        }
        if !self.refresh_ui.git.entries.values().any(Entry::degraded) {
            self.refresh_ui.git.shown.clear();
            self.refresh_ui.git.newly_shown.clear();
            return;
        }
        let shown = self.shown_worktrees();
        self.refresh_ui.git.note_shown(shown, Instant::now());
    }

    /// Takes in what the watcher saw, and says whether any of it can change
    /// what the workspace projection derives. Untracked paths alone change
    /// nothing there: they only owe the Changes panel a read, which the
    /// projection does not wait on, so ignored output churning beside
    /// tracked files does not rebuild the workspace on every batch.
    pub(super) fn git_watch_changed(&mut self) -> bool {
        let changes = self
            .refresh_ui
            .git
            .watch
            .as_ref()
            .map(|watch| watch.monitor.drain())
            .unwrap_or_default();
        self.apply_git_changes(changes)
    }

    /// [`Self::git_watch_changed`] for changes already taken from the
    /// watcher.
    pub(super) fn apply_git_changes(
        &mut self,
        changes: impl IntoIterator<Item = (ProjectId, git_watch::Change)>,
    ) -> bool {
        // A wake with nothing drained keeps the projection it always had;
        // only a batch known to hold untracked paths alone skips it.
        let mut untracked_batch = None;
        for (project, mut change) in changes {
            untracked_batch = Some(untracked_batch.unwrap_or(true) && change.untracked_only());
            // Unwatched files alone are routine with many worktrees;
            // only metadata the watcher cannot see is worth saying.
            if let Some(error) = &change.error
                && change.unwatched.is_none()
                && self
                    .refresh_ui
                    .git
                    .entries
                    .get(&project)
                    .is_some_and(|entry| entry.fallback.as_ref() != Some(error))
            {
                let name = self.git_notice_project(project);
                self.status = Some(git_watch_unavailable(project, &name, error));
            }
            let panel_reads_untracked = self.source_control_reads_untracked();
            if let Some(untracked_only) = self.source_control_watch_change(project, &change) {
                if self.source_control_on_screen() {
                    self.refresh_ui
                        .source_reload
                        .owe(Instant::now(), untracked_only);
                    // The on-screen Changes panel reads this checkout itself
                    // and updates its sidebar row through apply_worktree_status
                    // whenever it includes untracked files.
                    if panel_reads_untracked
                        && let Some(source) = self.sidebar_model.source_control.as_ref()
                        && source.key.project_id == project
                    {
                        change.untracked.remove(&source.key.worktree_id);
                    }
                } else {
                    self.refresh_ui.source_missed = true;
                }
            }
            if let Some(untracked_only) =
                self.mark_secondary_inspector_watch_changes(project, &change)
            {
                self.refresh_ui
                    .source_reload
                    .owe_others(Instant::now(), untracked_only);
                if panel_reads_untracked {
                    for key in self.inspector_sources.entries.keys() {
                        if key.project_id == project {
                            change.untracked.remove(&key.worktree_id);
                        }
                    }
                }
            }
            if self.mark_changed_panes(|key| {
                key.project_id == project
                    && refresh_ui::checkout_change(&change, key.worktree_id) == Some(false)
            }) {
                self.refresh_ui
                    .source_reload
                    .owe_others(Instant::now(), false);
            }
            self.refresh_ui.git.changed(project, change);
        }
        untracked_batch != Some(true)
    }

    pub(super) fn update_git(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::FolderGitChanged => return self.check_project_folders(),
            Action::FoldersChanged(changed) => return self.read_changed_folders(changed),
            Action::Remote {
                project,
                generation,
                result,
            } => {
                if self.repository_load.generations.get(&project) != Some(&generation) {
                    return Task::none();
                }
                self.refresh_ui.projects.remove(&project);
                let RemoteRead {
                    availability,
                    archived,
                    binding,
                } = result.unwrap_or_else(|detail| RemoteRead {
                    availability: GitHubAvailability::Failed { detail },
                    archived: ArchivedPrRefresh::default(),
                    binding: None,
                });
                self.refresh_ui.finished_github(project, &availability);
                if let GitHubAvailability::Ready { read, .. } = &availability {
                    self.refresh_ui
                        .listed_at_time(project, read.map_or_else(unix_ms, |read| read.at_unix_ms));
                }
                if let GitHubAvailability::Ready {
                    repository_key,
                    pull_requests,
                    read,
                } = &availability
                    && let Some(entry) = self.refresh_ui.git.entries.get_mut(&project)
                {
                    entry.refresh_archived(&archived, repository_key, pull_requests, *read);
                    self.refresh_ui.git.revalidate_archived(project);
                } else if let Some(entry) = self.refresh_ui.git.entries.get_mut(&project)
                    && entry
                        .pending_initial_archive
                        .as_ref()
                        .is_some_and(|pending| {
                            matches!(availability, GitHubAvailability::NotAssociated)
                                || binding
                                    .as_ref()
                                    .and_then(|binding| binding.resolved.as_ref())
                                    .is_some_and(|resolved| {
                                        !pending.repository.same_repository(&resolved.key)
                                    })
                        })
                {
                    entry.pending_initial_archive = None;
                }
                let Some(row) = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|row| row.id == project)
                else {
                    return Task::none();
                };
                row.github_ready = availability.repository_key().is_some();
                row.github_refusal = availability.refusal();
                if let GitHubAvailability::Ready {
                    pull_requests,
                    read,
                    ..
                } = &availability
                {
                    row.replace_pull_requests(
                        pull_requests
                            .iter()
                            .map(|(pr, _)| {
                                SidebarPullRequest::from_github(project, pr).read_by(*read)
                            })
                            .collect(),
                    );
                    if let Some(entry) = self.refresh_ui.git.entries.get(&project) {
                        let snapshot = &entry.snapshot;
                        apply_attached_worktree_prs(
                            row,
                            &snapshot.worktrees,
                            &snapshot.archived.associations,
                        );
                    }
                }
                if !row.github_ready {
                    row.revoke_github();
                }
                row.github_status = availability.label().into();
                let avatar =
                    self.project_ui
                        .project_avatar_task(row, &availability, binding.as_deref());
                self.observe_pull_requests(|seen| seen.take_listed(archived.seen()));
                self.show_listed_pull_requests(project, &availability);
                self.update_review_binding(project, &availability, binding.map(|binding| *binding));
                self.repository_load
                    .github_availability
                    .insert(project, availability);
                return Task::batch([
                    avatar,
                    self.open_pending_pull_requests(project),
                    self.update_review_requests(review_request_ui::Action::Tick),
                    self.start_git_reads(),
                ]);
            }
            Action::Changed => {
                self.git_watch_changed();
            }
            Action::Gone {
                project,
                generation,
                error,
            } => {
                let Some(entry) = self
                    .refresh_ui
                    .git
                    .entries
                    .get_mut(&project)
                    .filter(|entry| entry.generation == generation)
                else {
                    return Task::none();
                };
                entry.cancellation = None;
                let current = self.repository_load.generations.get(&project) == Some(&generation);
                let panel = if current {
                    self.project_root_gone(project, error)
                } else {
                    Task::none()
                };
                return Task::batch([panel, self.start_git_reads()]);
            }
            Action::Read {
                project,
                generation,
                result,
            } => {
                let preserve_untracked = self.workspace_shown()
                    && self.sidebar_state.section_expanded(PanelSection::Untracked);
                let Some(entry) = self
                    .refresh_ui
                    .git
                    .entries
                    .get_mut(&project)
                    .filter(|entry| entry.generation == generation)
                else {
                    return Task::none();
                };
                entry.cancellation = None;
                let source_status_pending = std::mem::take(&mut entry.source_status_pending);
                if self.repository_load.generations.get(&project) != Some(&generation) {
                    return self.start_git_reads();
                }
                if self.session.is_none() {
                    entry.catalog_requested = false;
                }
                let error = match result.map(|read| *read) {
                    Ok(LocalRead {
                        snapshot,
                        plan,
                        plan_retry,
                        error,
                        failed_worktrees,
                    }) => {
                        let mut snapshot = *snapshot;
                        if !entry.failed_worktrees.is_empty() {
                            let previous = &entry.snapshot;
                            entry.failed_worktrees = snapshot
                                .worktrees
                                .iter()
                                .map(|(record, _)| record.id)
                                .filter(|id| {
                                    entry.failed_worktrees.contains(id)
                                        && previous.read_at(*id) == snapshot.read_at(*id)
                                })
                                .collect();
                        }
                        entry.failed_worktrees.extend(failed_worktrees);
                        if entry.read_full_scan
                            && error.is_none()
                            && entry.failed_worktrees.is_empty()
                        {
                            entry.read_failure = None;
                            entry.read_retry_at = None;
                        }
                        if snapshot.archived.revision != entry.snapshot.archived.revision {
                            // A newer remote lookup owns the candidates and
                            // metadata; the older local read cannot restore
                            // a removed PR or overwrite its newer state.
                            snapshot.archived = entry.snapshot.archived.clone();
                        }
                        if !source_status_pending.is_empty() {
                            let previous = &entry.snapshot;
                            let status_reads = &snapshot.status_reads;
                            for (record, status) in &mut snapshot.worktrees {
                                if source_status_pending.contains(&record.id)
                                    && previous.read_at(record.id)
                                        == status_reads
                                            .get(&record.id)
                                            .map(|read| read.completed_at)
                                    && let Some(incoming) = status.as_mut()
                                    && let Some((_, Some(noted))) =
                                        previous.worktrees.iter().find(|(old, _)| {
                                            old.id == record.id && old.path == record.path
                                        })
                                {
                                    incoming.dirty = noted.dirty.clone();
                                    incoming.untracked_omitted = noted.untracked_omitted;
                                    incoming.untracked_overflow = noted.untracked_overflow;
                                    incoming.untracked_overflow_count =
                                        noted.untracked_overflow_count;
                                    incoming.untracked_overflow_at_least =
                                        noted.untracked_overflow_at_least;
                                }
                            }
                        }
                        let previous = std::mem::replace(&mut entry.snapshot, snapshot.clone());
                        let removed = records_removed_outside(
                            project,
                            &previous,
                            snapshot.primary.as_deref(),
                            &snapshot.worktrees,
                        );
                        let reconfigure = plan.is_some();
                        let full_catalog = !entry.catalog_requested
                            || entry.plan.is_none()
                            || entry.read_full_scan;
                        if let Some(retry) = plan_retry {
                            entry.plan_retry = retry;
                        }
                        if let Some(mut plan) = plan {
                            // A reload needs a baseline even when registration
                            // keeps all the previous generation's watches.
                            plan.set_baseline_generation(generation);
                            entry.plan = Some(Arc::new(plan));
                        }
                        let Some(row) = self
                            .sidebar_model
                            .projects
                            .iter_mut()
                            .find(|row| row.id == project)
                        else {
                            self.refresh_ui.git.forget(project);
                            return Task::none();
                        };
                        let panels: Vec<&SourceControlModel> = if preserve_untracked {
                            self.sidebar_model
                                .source_control
                                .iter()
                                .chain(
                                    self.inspector_sources
                                        .entries
                                        .values()
                                        .map(|entry| &entry.model),
                                )
                                .collect()
                        } else {
                            Vec::new()
                        };
                        apply_local_with_panels(row, &snapshot, &panels);
                        apply_attached_worktree_prs(
                            row,
                            &snapshot.worktrees,
                            &snapshot.archived.associations,
                        );
                        row.show_newest_pull_requests(&self.pull_request_observations);
                        if let Some(session) = &self.session {
                            let records = catalog_changes(
                                project,
                                &previous,
                                &snapshot.worktrees,
                                removed,
                                full_catalog,
                            );
                            if !records.is_empty() {
                                session.save_worktrees(records);
                            }
                            entry.catalog_requested = true;
                        }
                        if error.is_none() {
                            self.refresh_ui.git.revalidate_archived(project);
                        }
                        if reconfigure {
                            self.refresh_ui.git.configure();
                        }
                        self.sync_worktree_operation_rows();
                        self.refresh_sidebar_channels();
                        let worktree_owners = self.refresh_sidebar_worktree_panes();
                        (error, worktree_owners)
                    }
                    Err(error) => (Some(error), Task::none()),
                };
                let (error, worktree_owners) = error;
                if let Some(error) = error {
                    let name = self.git_notice_project(project);
                    let entry = self.refresh_ui.git.entries.get_mut(&project).unwrap();
                    if entry.read_failure.as_ref() != Some(&error) {
                        self.status = Some(git_read_failed(project, &name, &error));
                    }
                    entry.read_failure = Some(error);
                    entry.read_retry_at = Some(Instant::now() + READ_RETRY_INTERVAL);
                    if entry.plan.is_none() && !entry.read_full_scan {
                        // A watch plan that could not be built cannot request
                        // the initial status pass. Read it through fallback.
                        self.refresh_ui.git.changed(
                            project,
                            git_watch::Change {
                                topology: true,
                                ..Default::default()
                            },
                        );
                    }
                }
                return Task::batch([
                    worktree_owners,
                    self.try_merged_worktree_activation(),
                    self.start_git_reads(),
                ]);
            }
        }
        self.start_git_reads()
    }

    /// Says on `project`'s row that its folder is gone, and stops reading and
    /// watching it. Its next read waits for the folder, or for Try again.
    pub(super) fn project_root_gone(
        &mut self,
        project: ProjectId,
        error: repository_load::RepositoryLoadError,
    ) -> Task<Message> {
        self.refresh_ui.git.forget(project);
        if self.sidebar_model.project(project).is_none() {
            return Task::none();
        }
        // An earlier read or the watcher may have run into the same thing
        // first, and the row now says it better.
        self.resolve_notice(NoticeKey::GitWatch(project));
        self.resolve_notice(NoticeKey::GitStatus(project));
        finish_repository_load_failure(&mut self.sidebar_model, project, error);
        self.refresh_ui
            .gone
            .insert(project, refresh_ui::Gone::default());
        // The Changes panels read the folder once more, to say so themselves
        // rather than keep showing what was there.
        let bound = (self.sidebar_model.source_control.as_ref())
            .filter(|_| self.source_control_on_screen());
        let others = self.inspector_sources.entries.values();
        let shown: HashSet<_> = bound
            .into_iter()
            .chain(others.map(|entry| &entry.model))
            .filter(|source| source.key.project_id == project && !source.busy())
            .map(|source| source.key.clone())
            .collect();
        Task::batch(
            shown
                .into_iter()
                .map(|key| self.reload_source_control(&key)),
        )
    }

    pub(super) fn start_git_reads(&mut self) -> Task<Message> {
        let state = &mut self.refresh_ui.git;
        let mut running = state
            .entries
            .values()
            .filter(|entry| entry.cancellation.is_some())
            .count();
        let mut tasks = Vec::new();
        let mut inspected = state.queue.len();
        while running < LOCAL_WORKERS && inspected > 0 {
            inspected -= 1;
            let Some(project) = state.queue.pop_front() else {
                break;
            };
            let Some(entry) = state.entries.get_mut(&project) else {
                continue;
            };
            if entry.cancellation.is_some() {
                state.queue.push_back(project);
                continue;
            }
            let change = std::mem::take(&mut entry.pending);
            entry.read_full_scan = change.topology;
            let snapshot = entry.snapshot.clone();
            let plan = entry.plan.clone();
            let plan_retry = entry.plan_retry.clone();
            let interest = entry.interest(project, &state.work);
            let generation = entry.generation;
            let cancellation = CancellationToken::default();
            entry.source_status_pending.clear();
            entry.cancellation = Some(cancellation.clone());
            if change.topology {
                entry.last_full_scan = Instant::now();
            }
            running += 1;
            // A project kept under its folder outlives the `.git` in it.
            let root = self.sidebar_model.project(project).map_or_else(
                || snapshot.repository.common_dir.clone(),
                |row| row.repository.clone(),
            );
            tasks.push(cosmic::task::future(async move {
                let known = snapshot.sole_checkout().map(Path::to_path_buf);
                let (result, gone) = tokio::task::spawn_blocking(move || {
                    let result = read_local_snapshot(
                        project,
                        snapshot,
                        change,
                        cancellation,
                        plan.as_deref(),
                        &plan_retry,
                        &interest,
                    );
                    // Asked whatever the read came to: one that found every
                    // checkout gone is no failure to it.
                    let checkout = match &result {
                        Ok(read) => read.snapshot.sole_checkout(),
                        Err(_) => known.as_deref(),
                    };
                    let gone =
                        repository_load::missing_root(&root, checkout).map(|(path, error)| {
                            repository_load::project_path_load_error(
                                path,
                                Some(ProjectKind::Git),
                                error,
                            )
                        });
                    (result, gone)
                })
                .await
                .unwrap_or_else(|error| (Err(error.to_string()), None));
                Message::GitUi(match gone {
                    Some(error) => Action::Gone {
                        project,
                        generation,
                        error,
                    },
                    None => Action::Read {
                        project,
                        generation,
                        result: result.map(Box::new),
                    },
                })
            }));
        }
        Task::batch(tasks)
    }
}

#[cfg(test)]
fn read_local(
    project: ProjectId,
    snapshot: Snapshot,
    change: git_watch::Change,
    cancellation: CancellationToken,
) -> Result<(Snapshot, Option<git_watch::Project>), String> {
    read_local_with_plan(
        project,
        snapshot,
        change,
        cancellation,
        None,
        &HashMap::new(),
    )
}

#[cfg(test)]
fn read_local_with_plan(
    project: ProjectId,
    snapshot: Snapshot,
    change: git_watch::Change,
    cancellation: CancellationToken,
    previous_plan: Option<&git_watch::Project>,
    interest: &HashMap<WorktreeId, git_watch::Interest>,
) -> Result<(Snapshot, Option<git_watch::Project>), String> {
    let read = read_local_snapshot(
        project,
        snapshot,
        change,
        cancellation,
        previous_plan,
        &BTreeSet::new(),
        interest,
    )?;
    match read.error {
        Some(error) => Err(error),
        None => Ok((*read.snapshot, read.plan)),
    }
}

/// Reads what `change` names. `interest` says how much each checkout's
/// files are worth watching; one it does not name is watched for its Git
/// metadata alone.
fn read_local_snapshot(
    project: ProjectId,
    mut snapshot: Snapshot,
    change: git_watch::Change,
    cancellation: CancellationToken,
    previous_plan: Option<&git_watch::Project>,
    prior_plan_retry: &BTreeSet<WorktreeId>,
    interest: &HashMap<WorktreeId, git_watch::Interest>,
) -> Result<LocalRead, String> {
    let git = RepositoryService::system("git");
    if change.topology {
        // The listing names each checkout's branch and HEAD. One where
        // neither moved keeps the status it had: adding or removing one
        // worktree must not read every other one again.
        let mut previous = std::mem::take(&mut snapshot.worktrees)
            .into_iter()
            .map(|(record, status)| (record.id, (record, status)))
            .collect::<HashMap<_, _>>();
        let mut unavailable_checkouts = BTreeSet::new();
        let mut records = git
            .list_worktrees(&snapshot.repository.common_dir, &cancellation)
            .map_err(|error| error.to_string())?;
        snapshot.primary = crate::project_location::resolve_primary_row(
            &mut records,
            &snapshot.repository.selected_path,
            snapshot.primary.as_deref(),
            &snapshot.repository.common_dir,
            &cancellation,
        );
        // Such a checkout has a marker to lose, as a linked worktree does.
        let relocated = snapshot
            .primary
            .as_ref()
            .is_some_and(|primary| *primary != snapshot.repository.common_dir);
        snapshot.worktrees = records
            .into_iter()
            .enumerate()
            .filter_map(|(index, record)| {
                // A missing linked marker can make Git discover the primary
                // repository above the directory and return its status.
                let available = record.bare
                    || worktree_ui::worktree_directory_available(&record.path)
                        && ((index == 0 && !relocated)
                            || !git_watch::checkout_removed(&record.path));
                if !available {
                    unavailable_checkouts.insert(record.path.clone());
                }
                available.then_some(record)
            })
            .map(|record| {
                let status = previous
                    .remove(&record.id)
                    .filter(|(old, _)| {
                        old.path == record.path
                            && old.head_oid == record.head_oid
                            && old.branch == record.branch
                            && old.detached == record.detached
                    })
                    .and_then(|(_, status)| status);
                (record, status)
            })
            .collect();
        snapshot.unavailable_checkouts = unavailable_checkouts;
    }
    // A shared-ref change can only move a worktree's head or its upstream
    // comparison. One ref read for the whole repository says which, so below
    // a status re-runs only where a head actually moved; every other
    // worktree keeps its recorded changes and recounts at most the one
    // comparison that moved. Failing to read the refs falls back to the
    // status reads, which stay authoritative.
    // The first read also learns where each branch stands on the remotes,
    // so the push after it is seen.
    let refs = if change.references || snapshot.pushed.is_none() {
        snapshot
            .worktrees
            .iter()
            .find(|(record, _)| !record.bare)
            .and_then(|(record, _)| git.change_ref_listing(&record.path, &cancellation).ok())
            .flatten()
    } else {
        None
    };
    match &refs {
        Some(refs) => note_pushes(&mut snapshot, refs),
        // Refs this repository won't list now are tried again when they
        // move, not on every read.
        None => {
            snapshot.pushed.get_or_insert_default();
        }
    }
    let mut recounted: HashMap<(String, String), (u64, u64)> = HashMap::new();
    let mut vanished = HashSet::new();
    let mut changed_worktrees = change.worktrees;
    let mut error = None;
    let mut failed_worktrees = BTreeSet::new();
    for (record, status) in &mut snapshot.worktrees {
        if record.bare {
            continue;
        }
        // A checkout the listing just found, or found moved, has no status.
        let listed = change.topology && status.is_none();
        let changed = changed_worktrees.contains(&record.id)
            || change.untracked.contains(&record.id)
            || (change.rescan
                && git_watch::StatusRead::needs_rescan(
                    snapshot.status_reads.get(&record.id),
                    &record.path,
                ));
        // Shared refs move every worktree's upstream comparison.
        if !listed && !change.references && !changed {
            continue;
        }
        if !listed
            && !changed
            && let Some(refs) = &refs
            && recount_from_refs(
                &git,
                refs,
                record,
                status,
                &mut snapshot.tracks,
                &mut recounted,
                &cancellation,
            )
        {
            if change.configuration {
                // The branch did not move, but what it resolves to through
                // the configuration — its remote and that remote's URLs —
                // may have, and the recorded head repository came from
                // that resolution.
                snapshot.heads.remove(&record.id);
                if let Some(branch) = status
                    .as_ref()
                    .and_then(|current| current.branch().map(str::to_owned))
                    && let Some(head) = crate::github::worktree_head_repository(
                        &record.path,
                        &branch,
                        &cancellation,
                    )
                {
                    snapshot.heads.insert(record.id, head);
                }
            }
            continue;
        }
        changed_worktrees.insert(record.id);
        let (current, read) = match git_watch::StatusRead::read(&record.path, || {
            git.status_summary(&record.path, &cancellation)
        }) {
            Ok(result) => result,
            // Its own removal is often the event being read, and one absent
            // checkout must not fail its siblings.
            Err(_) if git_watch::checkout_removed(&record.path) => {
                vanished.insert(record.id);
                snapshot.unavailable_checkouts.insert(record.path.clone());
                continue;
            }
            Err(failure) => {
                failed_worktrees.insert(record.id);
                error.get_or_insert_with(|| failure.to_string());
                continue;
            }
        };
        snapshot.status_reads.insert(record.id, read);
        match &current.head {
            HeadState::Branch { name, oid } => {
                record.branch = Some(format!("refs/heads/{name}"));
                record.head_oid = Some(oid.clone());
                record.detached = false;
            }
            HeadState::Unborn { branch } => {
                record.branch = branch.as_ref().map(|name| format!("refs/heads/{name}"));
                record.head_oid = None;
                record.detached = false;
            }
            HeadState::Detached { oid } => {
                record.branch = None;
                record.head_oid = Some(oid.clone());
                record.detached = true;
            }
            HeadState::Unknown => {}
        }
        snapshot.heads.remove(&record.id);
        if let Some(branch) = current.branch()
            && let Some(head) =
                crate::github::worktree_head_repository(&record.path, branch, &cancellation)
        {
            snapshot.heads.insert(record.id, head);
        }
        *status = Some(current);
    }
    snapshot
        .worktrees
        .retain(|(record, _)| !vanished.contains(&record.id));
    let surviving_ids = snapshot
        .worktrees
        .iter()
        .map(|(record, _)| record.id)
        .collect::<HashSet<_>>();
    snapshot.heads.retain(|id, _| surviving_ids.contains(id));
    snapshot.tracks.retain(|id, _| surviving_ids.contains(id));
    for (record, status) in &snapshot.worktrees {
        if status.is_none() {
            snapshot.status_reads.remove(&record.id);
        }
    }
    snapshot
        .status_reads
        .retain(|id, _| surviving_ids.contains(id));
    // This function runs in the local blocking worker. Only a changed proof
    // runs ancestry Git; ordinary edits retain the proof without extra work.
    let mut archived = Vec::new();
    for association in &snapshot.archived.associations {
        let checkout = snapshot
            .worktrees
            .iter()
            .map(|(record, _)| record)
            .find(|record| record.id == association.worktree)
            .and_then(|record| Some((record, snapshot.heads.get(&record.id)?)))
            .filter(|(record, head_repository)| association.matches(record, head_repository));
        let Some((record, _)) = checkout else {
            // A checkout that is briefly elsewhere (another branch, a
            // rebase's detached HEAD) has not disproved the association. It
            // applies again only at the proved HEAD or a descendant.
            archived.push(association.clone());
            continue;
        };
        let Some(local_head) = &record.head_oid else {
            continue;
        };
        if !cancellation.is_cancelled()
            && (association.validated_head == *local_head
                || association.pull_request.head_ref_oid == *local_head
                || pr_head_is_ancestor(
                    &record.path,
                    &association.pull_request.head_ref_oid,
                    local_head,
                ))
        {
            archived.push(ArchivedWorktreePr {
                validated_head: local_head.clone(),
                ..association.clone()
            });
        }
    }
    archived.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    archived.dedup_by(|a, b| a.sort_key() == b.sort_key());
    snapshot.archived = Arc::new(ArchivedPrs {
        associations: archived,
        revision: snapshot.archived.revision,
    });
    let (plan, plan_retry) = if change.membership
        || change.topology
        || !vanished.is_empty()
        || !prior_plan_retry.is_empty()
    {
        let records = snapshot
            .worktrees
            .iter()
            .map(|(record, _)| record.clone())
            .collect::<Vec<_>>();
        let refresh = git_watch::Project::refresh_plan(
            project,
            snapshot.repository.common_dir.clone(),
            &records,
            snapshot.unavailable_checkouts.clone(),
            &cancellation,
            previous_plan,
            prior_plan_retry,
            changed_worktrees,
            &|worktree| {
                interest
                    .get(&worktree)
                    .copied()
                    .unwrap_or(git_watch::Interest::Metadata)
            },
        );
        if let Some(failure) = refresh.error {
            error.get_or_insert(failure);
        }
        (refresh.plan, Some(refresh.retry))
    } else {
        (None, None)
    };
    Ok(LocalRead {
        snapshot: Box::new(snapshot),
        plan,
        plan_retry,
        error,
        failed_worktrees,
    })
}

/// Records where each checkout's branch stands on the remotes, and marks the
/// pull request lookup of each one that moved since due: a push leaves the
/// head where it was, so only the remote-tracking branch shows it.
fn note_pushes(snapshot: &mut Snapshot, refs: &RefListing) {
    // A remote's default branch moves with everyone's merges, and pull
    // requests seldom come from it, so its moves are no news.
    let defaults = refs
        .remote_heads
        .iter()
        .filter_map(|head| {
            head.target
                .as_str()
                .strip_prefix("refs/remotes/")?
                .strip_prefix(head.remote.as_str())?
                .strip_prefix('/')
                .map(str::to_owned)
        })
        .collect::<HashSet<_>>();
    let pushed = snapshot
        .worktrees
        .iter()
        .filter_map(|(record, _)| {
            let branch = record.branch.as_deref()?.strip_prefix("refs/heads/")?;
            if defaults.contains(branch) {
                return None;
            }
            let at = refs
                .remote
                .iter()
                .filter(|remote| remote.branch == branch)
                .map(|remote| remote.oid.to_string())
                .collect::<BTreeSet<_>>();
            Some((record.id, at))
        })
        .collect::<HashMap<_, _>>();
    if let Some(previous) = &snapshot.pushed {
        for (record, _) in &snapshot.worktrees {
            if let (Some(before), Some(now)) = (previous.get(&record.id), pushed.get(&record.id))
                && before != now
                && let Some(branch) = record
                    .branch
                    .as_deref()
                    .and_then(|branch| branch.strip_prefix("refs/heads/"))
                && let Some(head_repository) = snapshot.heads.get(&record.id)
            {
                super::worktree_pr_pushed(head_repository, branch);
            }
        }
    }
    snapshot.pushed = Some(pushed);
}

/// Settles one worktree from the shared refs alone, when they prove that its
/// recorded changes still hold. Returns false where only a status read can
/// say: the branch went away or was born, the head moved, the upstream is
/// another one or a ref the listing doesn't cover, or Git couldn't count.
/// The head repository stays as recorded, because the branch it was resolved
/// from did not change.
fn recount_from_refs(
    git: &RepositoryService,
    refs: &RefListing,
    record: &WorktreeRecord,
    status: &mut Option<StatusSnapshot>,
    tracks: &mut HashMap<WorktreeId, TrackedPair>,
    recounted: &mut HashMap<(String, String), (u64, u64)>,
    cancellation: &CancellationToken,
) -> bool {
    let Some(previous) = status.as_ref() else {
        return false;
    };
    let Some(branch) = record.branch.as_deref() else {
        // A detached head names no ref, so a ref change cannot move it.
        // Anything else without a branch needs a status read to explain it.
        return record.detached;
    };
    let Some(local) = refs
        .local
        .iter()
        .find(|local| local.name.as_str() == branch)
    else {
        return false;
    };
    let Some(head) = record.head_oid.as_deref() else {
        return false;
    };
    if local.oid.as_str() != head {
        return false;
    }
    let recorded = match &previous.tracking {
        TrackingState::NoUpstream => None,
        TrackingState::Compared { upstream, .. } => Some(upstream),
        TrackingState::Unknown { upstream } => upstream.as_ref(),
    };
    let (Some(upstream), Some(configured)) = (recorded, local.upstream.as_ref()) else {
        return recorded.is_none() && local.upstream.is_none();
    };
    if configured.short_name() != upstream {
        return false;
    }
    let tracking = match upstream_tip(refs, configured) {
        Some(tip) => {
            let Some((ahead, behind)) =
                count_from_refs(git, record, head, tip, tracks, recounted, cancellation)
            else {
                return false;
            };
            TrackingState::Compared {
                upstream: upstream.clone(),
                ahead,
                behind,
            }
        }
        // Deleted on the remote, as after its pull request merged. A status
        // would name the upstream and compare the branch with nothing. Most
        // worktrees of a long-lived repository can be like that.
        None if would_be_listed(configured) => TrackingState::Unknown {
            upstream: Some(upstream.clone()),
        },
        None => return false,
    };
    if previous.tracking != tracking {
        *status = Some(StatusSnapshot {
            tracking,
            ..previous.clone()
        });
    }
    true
}

/// The commit `upstream` leads to.
fn upstream_tip<'a>(refs: &'a RefListing, upstream: &ValidatedRefName) -> Option<&'a Oid> {
    let remote = refs.remote.iter().map(|remote| (&remote.name, &remote.oid));
    let local = refs.local.iter().map(|local| (&local.name, &local.oid));
    let unoffered = refs.unoffered.iter().map(|(name, oid)| (name, oid));
    remote
        .chain(local)
        .chain(unoffered)
        .find_map(|(name, oid)| (name == upstream).then_some(oid))
}

/// Whether the listing covers refs like `upstream`, so that there is no such
/// ref when it is missing there.
fn would_be_listed(upstream: &ValidatedRefName) -> bool {
    let name = upstream.as_str();
    name.starts_with("refs/heads/") || name.starts_with("refs/remotes/")
}

/// How far the worktree's `head` is ahead of and behind its `upstream`,
/// counted once for each pair of commits.
fn count_from_refs(
    git: &RepositoryService,
    record: &WorktreeRecord,
    head: &str,
    upstream: &Oid,
    tracks: &mut HashMap<WorktreeId, TrackedPair>,
    recounted: &mut HashMap<(String, String), (u64, u64)>,
    cancellation: &CancellationToken,
) -> Option<(u64, u64)> {
    if let Some(pair) = tracks.get(&record.id)
        && pair.head == head
        && pair.upstream == upstream.as_str()
    {
        return Some((pair.ahead, pair.behind));
    }
    let key = (head.to_owned(), upstream.to_string());
    let counts = match recounted.get(&key) {
        Some(counts) => *counts,
        None => {
            let head = Oid::parse(head).ok()?;
            let counts = git
                .ahead_behind(&record.path, &head, upstream, cancellation)
                .ok()?;
            recounted.insert(key, counts);
            counts
        }
    };
    let (ahead, behind) = counts;
    tracks.insert(
        record.id,
        TrackedPair {
            head: head.to_owned(),
            upstream: upstream.to_string(),
            ahead,
            behind,
        },
    );
    Some(counts)
}

/// Whether a failed read is explained by the directory no longer being a
/// checkout: deleted outright, or part-way through `git worktree remove`,
/// which takes `.git` before the files and the listing that names them. A
/// permission or transient I/O failure is not evidence of either.
/// The records to close for worktrees Git listed in `previous` and no longer
/// does. One the application deleted has already left the snapshot, so its own
/// tombstone stands. That of `primary`, the main checkout, stays open while it
/// is missing: without it, a linked worktree's could pass for it at a start.
fn records_removed_outside(
    project: ProjectId,
    previous: &Snapshot,
    primary: Option<&Path>,
    listed: &[(WorktreeRecord, Option<StatusSnapshot>)],
) -> Vec<WorktreeState> {
    let listed_ids = listed
        .iter()
        .map(|(record, _)| record.id)
        .collect::<HashSet<_>>();
    previous
        .worktrees
        .iter()
        .filter(|(old, _)| !listed_ids.contains(&old.id) && primary != Some(old.path.as_path()))
        .map(|(record, _)| {
            worktree_ui::worktree_state(project, record, worktree_ui::removed_outside())
        })
        .collect()
}

/// Only catalog fields belong in this comparison. Status, locks, commit IDs,
/// and PR authority still flow through the ordinary UI application below.
/// First reads and full scans reassert every open row, including tombstone reopen.
/// Adopting a watch plan alone does not.
fn catalog_changes(
    project: ProjectId,
    previous: &Snapshot,
    listed: &[(WorktreeRecord, Option<StatusSnapshot>)],
    mut removed: Vec<WorktreeState>,
    full: bool,
) -> Vec<WorktreeState> {
    let open =
        |record: &WorktreeRecord| worktree_ui::worktree_state(project, record, Existence::Open);
    if full {
        removed.extend(listed.iter().map(|(record, _)| open(record)));
        return removed;
    }
    let previous = previous
        .worktrees
        .iter()
        .map(|(record, _)| (record.id, open(record)))
        .collect::<HashMap<_, _>>();
    // The writer keeps the last row for an identity. Compare only that row:
    // an earlier duplicate must not become the sole delta when the final row
    // already matches the durable baseline.
    let first_change = removed.len();
    let mut seen = HashSet::new();
    removed.extend(listed.iter().rev().filter_map(|(record, _)| {
        if !seen.insert(record.id) {
            return None;
        }
        let current = open(record);
        (previous.get(&record.id) != Some(&current)).then_some(current)
    }));
    removed[first_change..].reverse();
    removed
}

#[cfg(test)]
fn apply_local(
    project: &mut SidebarProject,
    snapshot: &Snapshot,
    panel: Option<&SourceControlModel>,
) {
    match panel {
        Some(panel) => apply_local_with_panels(project, snapshot, &[panel]),
        None => apply_local_with_panels(project, snapshot, &[]),
    }
}

fn apply_local_with_panels(
    project: &mut SidebarProject,
    snapshot: &Snapshot,
    panels: &[&SourceControlModel],
) {
    // Each shown panel owns its checkout's count once it has read untracked
    // files. A summary or partial sidebar read cannot replace that
    // measurement, or combine newer tracked counts with files that may since
    // have been staged.
    let project_id = project.id;
    project.primary.clone_from(&snapshot.primary);
    let mut previous = SharedRevisioned::into_inner(std::mem::take(&mut project.worktrees))
        .into_iter()
        .map(|row| (row.id, row))
        .collect::<HashMap<_, _>>();
    project.worktrees = snapshot
        .worktrees
        .iter()
        .map(|(record, status)| {
            let inspected = panels
                .iter()
                .copied()
                .find(|source| {
                    source.key.project_id == project_id
                        && record.id == source.key.worktree_id
                        && record.path == source.key.canonical_path
                })
                .and_then(SourceControlModel::source_snapshot)
                .map(|snapshot| &snapshot.status);
            let mut row = previous
                .remove(&record.id)
                .unwrap_or_else(|| SidebarWorktree::from_repository(record, status.as_ref()));
            row.apply_repository(record, status.as_ref(), inspected);
            let head = snapshot.heads.get(&record.id).cloned();
            if row.head_repository != head {
                row.clear_pull_request();
            }
            row.head_repository = head;
            row
        })
        .collect();
}

struct Source(async_channel::Receiver<()>);
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = ()> + Send>> {
    Box::pin(iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move {
            receiver.recv().await.ok()?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            Some(((), receiver))
        },
    ))
}

impl Cagents {
    pub(super) fn github_project_polling_ready(&self, project: ProjectId) -> bool {
        self.repository_load
            .review_repositories
            .get(&project)
            .is_none_or(|repository| crate::github::polling::ready(&repository.authority(), false))
    }

    /// Shows a pull request this window created or found there already, as
    /// that read it, and reads GitHub again only for what that can't say.
    pub(super) fn show_created_pull_request(
        &mut self,
        project: ProjectId,
        created: Option<&crate::github::PullRequest>,
    ) -> Task<Message> {
        let listed = created.is_some_and(|created| self.list_created(project, created));
        if crate::device::is_remote() {
            // Only the device knows where a branch pushed since its last read
            // went.
            return self.read_device_github(project, false);
        }
        // A read under way may have asked GitHub before it existed.
        if !listed || self.refresh_ui.projects.contains_key(&project) {
            self.refresh_ui.mark_stale(project);
        }
        Task::none()
    }

    /// Adds `created` to what `project` lists and to the checkouts on its
    /// branch. Whether the project lists it.
    fn list_created(&mut self, project: ProjectId, created: &crate::github::PullRequest) -> bool {
        let Some(mut availability) = self
            .repository_load
            .github_availability
            .get(&project)
            .cloned()
        else {
            return false;
        };
        let GitHubAvailability::Ready {
            repository_key,
            pull_requests,
            read,
        } = &mut availability
        else {
            return false;
        };
        if crate::github::pull_request_number(&created.url, repository_key).ok()
            != Some(created.number)
        {
            return false;
        }
        if pull_requests
            .iter()
            .any(|(listed, _)| listed.number == created.number)
        {
            return true;
        }
        let Some(row) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|row| row.id == project)
        else {
            return false;
        };
        // GitHub lists the newest first.
        pull_requests.insert(0, (created.clone(), created.check_summaries()));
        let mut rows = row.pull_requests.clone();
        // As read by who read the rest, so that a merge or a close seen since
        // shows on it too.
        rows.insert(
            0,
            SidebarPullRequest::from_github(project, created).read_by(*read),
        );
        row.replace_pull_requests(rows);
        if let Some(entry) = self.refresh_ui.git.entries.get(&project) {
            let snapshot = &entry.snapshot;
            apply_attached_worktree_prs(row, &snapshot.worktrees, &snapshot.archived.associations);
            row.show_newest_pull_requests(&self.pull_request_observations);
        }
        self.repository_load
            .github_availability
            .insert(project, availability);
        self.show_device_github(project);
        true
    }

    pub(super) fn github_read_task(&mut self, project: ProjectId) -> Task<Message> {
        if !self.github_project_polling_ready(project) {
            return Task::none();
        }
        let Some(entry) = self.refresh_ui.git.entries.get_mut(&project) else {
            // Initial loads and explicit retries still discover the project;
            // subsequent remote ticks need no local census.
            return self
                .sidebar_model
                .project(project)
                .map(|row| (row.repository.clone(), row.kind))
                .map_or_else(Task::none, |(path, _)| {
                    self.repository_load_task(path, Some(project), false)
                });
        };
        let snapshot = entry.snapshot.clone();
        let generation = entry.generation;
        let cancellation = CancellationToken::default();
        self.refresh_ui
            .projects
            .insert(project, cancellation.clone());
        self.refresh_ui.started(project);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let github = GitHubService::system("gh");
                let (availability, binding) = load_repository_github(
                    &snapshot.repository,
                    &snapshot.worktrees,
                    &github,
                    true,
                    &cancellation,
                );
                let archived = if let GitHubAvailability::Ready {
                    repository_key,
                    pull_requests,
                    ..
                } = &availability
                {
                    let recent = pull_requests
                        .iter()
                        .map(|(pr, _)| pr.clone())
                        .collect::<Vec<_>>();
                    attached_worktree_pull_requests(
                        &github,
                        repository_key,
                        &snapshot.worktrees,
                        &recent,
                        &snapshot.heads,
                        &cancellation,
                    )
                } else {
                    ArchivedPrRefresh::default()
                };
                RemoteRead {
                    availability,
                    archived,
                    binding: binding.map(Box::new),
                }
            })
            .await
            .map_err(|error| error.to_string());
            Message::GitUi(Action::Remote {
                project,
                generation,
                result,
            })
        })
    }
}

#[cfg(test)]
mod tests;
