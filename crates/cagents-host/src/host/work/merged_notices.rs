//! Daemon-owned deterministic notices for merged worktrees.
//!
//! The Work board already tracks every open project's worktrees and their
//! GitHub pull requests with or without a window open. Whenever those facts
//! change (or the user toggles **Notify about merged worktrees**), this
//! watcher inspects each non-primary, unlocked worktree still at its merged
//! pull request's exact commit:
//! - clean worktrees (no uncommitted changes and no notable ignored files)
//!   stay completely silent, and retire any earlier notice for that worktree;
//! - worktrees with uncommitted changes, notable ignored files (such as
//!   `.env`), or that could not be checked emit a durable
//!   `Target::MergedWorktree` notice deduplicated by content fingerprint;
//! - notices for deleted, cleaned, moved, locked, or closed-project worktrees
//!   (or when the setting is turned off) are retired automatically.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    host::{
        agent_execution, notifications,
        state::{HostLock, SharedHost},
        wake::Wake,
    },
    notifications::{Content, Event, MergedWorktree, MergedWorktreeReason, Target, presentation},
    process::CancellationToken,
    repository::{HeadState, RepoPath, RepositoryError, RepositoryService, StatusSnapshot},
};

use super::{MergedWorktreeScan, merges::Candidate};

/// How soon to retry after a transient failure reading settings or inspecting
/// a merged worktree.
const RETRY: Duration = Duration::from_secs(30);
/// How soon to re-check after a worktree's HEAD changed mid-inspection.
const CHANGED_RETRY: Duration = Duration::from_secs(2);
/// Wait briefly while the notification broker finishes its initial journal restore.
const RESTORE_WAIT: Duration = Duration::from_millis(250);
/// Bounded re-check TTL so ignored files (such as `.env`) or edits in
/// metadata-only worktrees are still picked up even when Git's tracked-file
/// watcher does not update `status_read_at`.
const RECHECK_TTL: Duration = Duration::from_secs(60);
const INLINE_IGNORED: usize = 3;

pub(in crate::host) fn start(host: &SharedHost) -> Result<Watching, String> {
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        watching: AtomicBool::new(true),
        wake: Wake::default(),
        cancellation: CancellationToken::new(),
        state: Mutex::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("merged-worktree-notices".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.services()
        .set_merged_worktree_notices(Some(handle.clone()));
    Ok(Watching {
        handle,
        thread: Some(thread),
    })
}

/// Tells the watcher that Work board facts changed. Costs nothing while
/// `notify_merged_worktrees` is turned off.
pub(in crate::host) fn wake(host: &SharedHost) {
    if let Some(handle) = host
        .services()
        .merged_worktree_notices()
        .filter(|handle| handle.0.watching.load(Ordering::Acquire))
    {
        handle.0.wake.notify();
    }
}

/// Tells the watcher that settings or journal restore state changed.
pub(in crate::host) fn settings_changed(host: &SharedHost) {
    if let Some(handle) = host.services().merged_worktree_notices() {
        handle.0.wake.notify();
    }
}

/// Owns the watcher thread; dropping it cancels in-flight Git inspections,
/// stops the loop, and joins the thread.
pub(in crate::host) struct Watching {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            host.services()
                .clear_merged_worktree_notices_if(|handle| Arc::ptr_eq(&handle.0, &self.handle.0));
        }
        self.handle.0.cancellation.cancel();
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct InspectionKey {
    project: PathBuf,
    repository: String,
    number: u64,
    branch: String,
    head_oid: String,
    created_at_unix_ms: Option<u64>,
    status_read_at: Option<Instant>,
    worktree_error: bool,
}

impl InspectionKey {
    fn from_candidate(candidate: &Candidate) -> Self {
        Self {
            project: candidate.project.clone(),
            repository: candidate.repository.clone(),
            number: candidate.number,
            branch: candidate.branch.clone(),
            head_oid: candidate.head_oid.clone(),
            created_at_unix_ms: candidate.created_at_unix_ms,
            status_read_at: candidate.status_read_at,
            worktree_error: candidate.has_error,
        }
    }
}

#[derive(Clone)]
enum CachedVerdict {
    Clean {
        checked_at: Instant,
    },
    Notify {
        event: Box<Event>,
        checked_at: Instant,
        /// Whether the notice was given these words: one with the same target
        /// may still say what an earlier check found.
        recorded: bool,
    },
    Unavailable {
        event: Box<Event>,
        checked_at: Instant,
    },
    Skipped {
        checked_at: Instant,
    },
}

#[derive(Default)]
struct WatcherState {
    cache: BTreeMap<PathBuf, (InspectionKey, CachedVerdict)>,
    last_settings_error: Option<String>,
}

struct Inner {
    host: Weak<HostLock>,
    watching: AtomicBool,
    wake: Wake,
    cancellation: CancellationToken,
    state: Mutex<WatcherState>,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

impl Handle {
    fn run(&self) {
        loop {
            let Some(observed) = self.0.wake.generation() else {
                return;
            };
            let Some(host) = self.0.host.upgrade() else {
                return;
            };
            let next = self.tick(&host, observed).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not evaluate merged worktree notices");
                Some(RETRY)
            });
            drop(host);
            if !self.0.wake.wait(observed, next) {
                return;
            }
        }
    }

    fn tick(&self, host: &SharedHost, observed: u64) -> Result<Option<Duration>, String> {
        let control = Arc::clone(host.control_gate());
        // Phase 1: short shared control guard to check restore state, read
        // settings, and snapshot inputs. Never hold `control_guard` across
        // synchronous Git subprocesses.
        let (notifications, scan, active, removing) = {
            let Some(_control_guard) = control.try_shared() else {
                return Ok(Some(RESTORE_WAIT));
            };
            if crate::host::client::ensure_control_open(host).is_err()
                || agent_execution::mailbox::refuses_for_update(host)
            {
                return Ok(Some(RETRY));
            }
            let Some(notifications) = host.services().notifications() else {
                return Ok(Some(RETRY));
            };
            if !notifications.is_restored() {
                // The notification broker explicitly wakes us once the journal
                // restores; RETRY is only a slow safety fallback if permanent
                // journal failure keeps `restored` false.
                return Ok(Some(RETRY));
            }
            let enabled = match notifications::notify_merged_worktrees() {
                Ok(enabled) => {
                    self.0
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .last_settings_error = None;
                    enabled
                }
                Err(error) => {
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    if state.last_settings_error.as_deref() != Some(error.as_str()) {
                        tracing::warn!(%error, "could not read merged worktree notification setting");
                        state.last_settings_error = Some(error);
                    }
                    return Ok(Some(RETRY));
                }
            };
            if !enabled {
                self.0.watching.store(false, Ordering::Release);
                self.0
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cache
                    .clear();
                notifications.purge_queued_merged_worktrees();
                for target in notifications.merged_worktree_targets() {
                    notifications.retire_target(target);
                }
                return Ok(None);
            }
            self.0.watching.store(true, Ordering::Release);
            let Some(work) = host.services().work() else {
                return Ok(Some(RETRY));
            };
            let scan = work.merged_worktree_scan();
            let active = notifications.merged_worktree_targets();
            let removing: Vec<PathBuf> = host
                .worktree_removals()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .values()
                .map(|scope| scope.path().to_path_buf())
                .collect();
            (notifications, scan, active, removing)
        };

        // Phase 2: run Git inspections off-lock and outside the control gate.
        let now = Instant::now();
        let mut cache = {
            let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.cache.clone()
        };
        let cancellation = self.0.cancellation.clone();
        let outcome = reconcile_scan(&scan, &active, &removing, &mut cache, now, |path| {
            inspect_worktree(path, &cancellation)
        });
        if self.0.cancellation.is_cancelled() {
            return Ok(None);
        }
        // Keep what was checked even if its outcome is dropped below, or
        // facts that change faster than Git answers have every worktree
        // checked again and again.
        self.0.state.lock().unwrap_or_else(|p| p.into_inner()).cache = cache;

        // Phase 3: re-acquire short control guard before committing outcomes.
        // If a wake arrived while Git ran (e.g. `notify_merged_worktrees` was
        // turned off), skip committing stale outcomes and let the next loop
        // iteration re-evaluate immediately.
        let Some(_control_guard) = control.try_shared() else {
            return Ok(Some(RESTORE_WAIT));
        };
        if self.0.wake.generation() != Some(observed) {
            return Ok(Some(Duration::ZERO));
        }
        if crate::host::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            return Ok(Some(RETRY));
        }
        mark_recorded(&mut self.0.state.lock().unwrap_or_else(|p| p.into_inner()).cache);
        for event in outcome.emit {
            notifications.record(event);
        }
        for target in outcome.retire {
            notifications.retire_target(target);
        }
        Ok(outcome.next_retry)
    }
}

/// Notes that the notices of the last [`reconcile_scan`] are being recorded.
fn mark_recorded(cache: &mut BTreeMap<PathBuf, (InspectionKey, CachedVerdict)>) {
    for (_, verdict) in cache.values_mut() {
        if let CachedVerdict::Notify { recorded, .. } = verdict {
            *recorded = true;
        }
    }
}

#[derive(Debug, Default)]
struct ReconcileOutcome {
    emit: Vec<Event>,
    retire: Vec<Target>,
    next_retry: Option<Duration>,
}

enum Inspection {
    Gone,
    Changed,
    Clean,
    Dirty {
        uncommitted: bool,
        ignored: Vec<String>,
        fingerprint: String,
    },
    Unavailable,
}

fn inspect_worktree(
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<(StatusSnapshot, Vec<RepoPath>), RepositoryError> {
    let repository = RepositoryService::system("git");
    let status = repository.status(path, cancellation)?;
    let ignored = repository.notable_ignored_files(path, cancellation)?;
    Ok((status, ignored))
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn evaluate_candidate(
    candidate: &Candidate,
    inspect: &mut impl FnMut(&Path) -> Result<(StatusSnapshot, Vec<RepoPath>), RepositoryError>,
) -> Inspection {
    if !candidate.worktree.exists() {
        return Inspection::Gone;
    }
    let (status, ignored) = match inspect(&candidate.worktree) {
        Ok(state) => state,
        Err(error) => {
            if !candidate.worktree.exists() {
                return Inspection::Gone;
            }
            tracing::warn!(%error, worktree = %candidate.worktree.display(), "could not inspect merged worktree");
            return Inspection::Unavailable;
        }
    };
    if !matches!(
        &status.head,
        HeadState::Branch { name, oid }
            if name == &candidate.branch && oid == &candidate.head_oid
    ) {
        return Inspection::Changed;
    }
    if !status.dirty.is_dirty() && ignored.is_empty() {
        return Inspection::Clean;
    }
    let basis = (
        candidate.project.as_os_str().as_encoded_bytes(),
        candidate.worktree.as_os_str().as_encoded_bytes(),
        &candidate.repository,
        candidate.number,
        &candidate.branch,
        &candidate.head_oid,
        candidate.created_at_unix_ms,
        &status.entries,
        &ignored,
    );
    let encoded = match serde_json::to_vec(&basis) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "could not fingerprint inspected merged worktree");
            return Inspection::Unavailable;
        }
    };
    Inspection::Dirty {
        uncommitted: status.dirty.is_dirty(),
        ignored: ignored.iter().map(ToString::to_string).collect(),
        fingerprint: crate::digest::sha256_hex(&encoded),
    }
}

fn format_verdict_preview(uncommitted: bool, ignored: &[String]) -> String {
    let mut held = Vec::new();
    if uncommitted {
        held.push("uncommitted changes".to_owned());
    }
    if !ignored.is_empty() {
        let mut names = ignored[..ignored.len().min(INLINE_IGNORED)].join(", ");
        if ignored.len() > INLINE_IGNORED {
            names.push_str(&format!(" and {} more", ignored.len() - INLINE_IGNORED));
        }
        held.push(format!("ignored files ({names})"));
    }
    let summary = held.join(" and ");
    let mut chars = summary.chars();
    let capitalized = match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => summary,
    };
    format!("{capitalized} would be discarded if deleted")
}

fn build_event(
    candidate: &Candidate,
    reason: MergedWorktreeReason,
    evidence_key: String,
    preview: String,
) -> Option<Event> {
    let target = MergedWorktree {
        repository: candidate.project.clone(),
        worktree: candidate.worktree.clone(),
        pull_request_repository: candidate.repository.clone(),
        number: candidate.number,
        branch: candidate.branch.clone(),
        reason,
    };
    let event = Event::merged_worktree(
        target,
        evidence_key,
        Some(Content {
            conversation: presentation::title(&candidate.branch),
            preview: presentation::plain_preview(&preview),
            request: None,
        }),
    );
    if let Err(error) = event.validate() {
        tracing::warn!(%error, worktree = %candidate.worktree.display(), "invalid merged worktree notice skipped");
        return None;
    }
    Some(event)
}

fn reconcile_scan(
    scan: &MergedWorktreeScan,
    active: &[Target],
    removing: &[PathBuf],
    cache: &mut BTreeMap<PathBuf, (InspectionKey, CachedVerdict)>,
    now: Instant,
    mut inspect: impl FnMut(&Path) -> Result<(StatusSnapshot, Vec<RepoPath>), RepositoryError>,
) -> ReconcileOutcome {
    let mut outcome = ReconcileOutcome::default();
    let mut again = |after: Duration| {
        outcome.next_retry = Some(
            outcome
                .next_retry
                .map_or(after, |current| current.min(after)),
        );
    };
    let candidate_paths: BTreeSet<PathBuf> = scan
        .candidates
        .iter()
        .map(|candidate| candidate.worktree.clone())
        .collect();
    cache.retain(|path, _| candidate_paths.contains(path));

    let mut keep = BTreeSet::new();
    let mut deferred = BTreeSet::new();

    for candidate in &scan.candidates {
        if removing
            .iter()
            .any(|path| paths_overlap(path, &candidate.worktree))
        {
            cache.remove(&candidate.worktree);
            deferred.insert(candidate.worktree.clone());
            again(CHANGED_RETRY);
            continue;
        }
        let key = InspectionKey::from_candidate(candidate);
        let cached = cache
            .get(&candidate.worktree)
            .and_then(|(old_key, verdict)| {
                if *old_key != key {
                    return None;
                }
                let ttl = match verdict {
                    CachedVerdict::Unavailable { .. } => RETRY,
                    CachedVerdict::Clean { .. }
                    | CachedVerdict::Notify { .. }
                    | CachedVerdict::Skipped { .. } => RECHECK_TTL,
                };
                let checked_at = match verdict {
                    CachedVerdict::Clean { checked_at }
                    | CachedVerdict::Notify { checked_at, .. }
                    | CachedVerdict::Unavailable { checked_at, .. }
                    | CachedVerdict::Skipped { checked_at } => *checked_at,
                };
                if now.saturating_duration_since(checked_at) >= ttl {
                    return None;
                }
                Some((verdict.clone(), ttl, checked_at))
            });
        if let Some((verdict, ttl, checked_at)) = cached {
            let remaining = ttl.saturating_sub(now.saturating_duration_since(checked_at));
            again(remaining.max(Duration::from_secs(1)));
            let unrecorded = matches!(
                verdict,
                CachedVerdict::Notify {
                    recorded: false,
                    ..
                }
            );
            match verdict {
                CachedVerdict::Clean { .. } | CachedVerdict::Skipped { .. } => {}
                CachedVerdict::Notify { event, .. } | CachedVerdict::Unavailable { event, .. } => {
                    keep.insert(candidate.worktree.clone());
                    let already_present = active.iter().any(|target| target == &event.target);
                    if unrecorded || !already_present {
                        outcome.emit.push(*event);
                    }
                }
            }
            continue;
        }

        match evaluate_candidate(candidate, &mut inspect) {
            Inspection::Gone => {
                cache.remove(&candidate.worktree);
            }
            Inspection::Changed => {
                cache.remove(&candidate.worktree);
                deferred.insert(candidate.worktree.clone());
                again(CHANGED_RETRY);
            }
            Inspection::Clean => {
                again(RECHECK_TTL);
                cache.insert(
                    candidate.worktree.clone(),
                    (key, CachedVerdict::Clean { checked_at: now }),
                );
            }
            Inspection::Dirty {
                uncommitted,
                ignored,
                fingerprint,
            } => {
                let reason = match (uncommitted, !ignored.is_empty()) {
                    (true, true) => MergedWorktreeReason::UncommittedAndIgnored,
                    (true, false) => MergedWorktreeReason::Uncommitted,
                    (false, true) => MergedWorktreeReason::Ignored,
                    (false, false) => unreachable!("dirty inspection has uncommitted or ignored"),
                };
                let preview = format_verdict_preview(uncommitted, &ignored);
                again(RECHECK_TTL);
                if let Some(event) = build_event(candidate, reason, fingerprint, preview) {
                    keep.insert(candidate.worktree.clone());
                    cache.insert(
                        candidate.worktree.clone(),
                        (
                            key,
                            CachedVerdict::Notify {
                                event: Box::new(event.clone()),
                                checked_at: now,
                                recorded: false,
                            },
                        ),
                    );
                    outcome.emit.push(event);
                } else {
                    cache.insert(
                        candidate.worktree.clone(),
                        (key, CachedVerdict::Skipped { checked_at: now }),
                    );
                }
            }
            Inspection::Unavailable => {
                let evidence_key =
                    format!("unavailable:{}:{}", candidate.number, candidate.head_oid);
                let preview =
                    "Could not be checked for uncommitted changes or ignored files".to_owned();
                if let Some(event) = build_event(
                    candidate,
                    MergedWorktreeReason::Unavailable,
                    evidence_key,
                    preview,
                ) {
                    keep.insert(candidate.worktree.clone());
                    again(RETRY);
                    cache.insert(
                        candidate.worktree.clone(),
                        (
                            key,
                            CachedVerdict::Unavailable {
                                event: Box::new(event.clone()),
                                checked_at: now,
                            },
                        ),
                    );
                    outcome.emit.push(event);
                } else {
                    again(RECHECK_TTL);
                    cache.insert(
                        candidate.worktree.clone(),
                        (key, CachedVerdict::Skipped { checked_at: now }),
                    );
                }
            }
        }
    }

    for target in active {
        let Target::MergedWorktree(mw) = target else {
            continue;
        };
        if keep.contains(&mw.worktree) || deferred.contains(&mw.worktree) {
            continue;
        }
        let project_closed = scan.projects_loaded && !scan.open_projects.contains(&mw.repository);
        let project_scanned = scan.scanned_projects.contains(&mw.repository);
        if project_closed || project_scanned {
            outcome.retire.push(target.clone());
        }
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{ChangeArea, ChangeKind, ChangedPath, DirtyState, TrackingState};

    fn status(branch: &str, oid: &str, dirty: bool) -> StatusSnapshot {
        StatusSnapshot {
            untracked_omitted: false,
            untracked_overflow: false,
            untracked_overflow_count: 0,
            untracked_overflow_at_least: false,
            head: HeadState::Branch {
                name: branch.into(),
                oid: oid.into(),
            },
            tracking: TrackingState::default(),
            dirty: DirtyState {
                unstaged: u32::from(dirty),
                ..Default::default()
            },
            entries: if dirty {
                vec![ChangedPath {
                    path: RepoPath::parse("src/lib.rs").unwrap(),
                    old_path: None,
                    area: ChangeArea::Unstaged,
                    kind: ChangeKind::Modified,
                    conflict: None,
                    submodule: false,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    link: None,
                }]
            } else {
                Vec::new()
            },
        }
    }

    fn candidate(dir: &Path, status_read_at: Option<Instant>) -> Candidate {
        Candidate {
            project: dir.join("repo"),
            repository: "acme/repo".into(),
            number: 42,
            worktree: dir.join("worktree"),
            branch: "feat/fix".into(),
            head_oid: "a".repeat(40),
            created_at_unix_ms: Some(1_700_000_000_000),
            status_read_at,
            has_error: false,
        }
    }

    #[test]
    fn clean_merged_worktree_stays_silent_and_retires_prior_notice() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("worktree");
        std::fs::create_dir(&wt).unwrap();
        let cand = candidate(dir.path(), Some(Instant::now()));
        let prior = Target::MergedWorktree(MergedWorktree {
            repository: cand.project.clone(),
            worktree: cand.worktree.clone(),
            pull_request_repository: cand.repository.clone(),
            number: cand.number,
            branch: cand.branch.clone(),
            reason: MergedWorktreeReason::Uncommitted,
        });
        let scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: [cand.project.clone()].into(),
            scanned_projects: [cand.project.clone()].into(),
            candidates: vec![cand.clone()],
        };
        let mut cache = BTreeMap::new();
        let outcome = reconcile_scan(
            &scan,
            std::slice::from_ref(&prior),
            &[],
            &mut cache,
            Instant::now(),
            |_| Ok((status("feat/fix", &cand.head_oid, false), Vec::new())),
        );
        assert!(outcome.emit.is_empty(), "clean merge must stay silent");
        assert_eq!(outcome.retire, vec![prior]);
    }

    #[test]
    fn dirty_and_ignored_worktree_emits_bounded_verdict_and_rechecks_on_rescan_or_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("worktree");
        std::fs::create_dir(&wt).unwrap();
        let first_read = Instant::now();
        let cand = candidate(dir.path(), Some(first_read));
        let scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: [cand.project.clone()].into(),
            scanned_projects: [cand.project.clone()].into(),
            candidates: vec![cand.clone()],
        };
        let mut cache = BTreeMap::new();
        let mut calls = 0usize;
        let mut outcome = reconcile_scan(&scan, &[], &[], &mut cache, first_read, |_| {
            calls += 1;
            Ok((
                status("feat/fix", &cand.head_oid, true),
                vec![
                    RepoPath::parse(".env").unwrap(),
                    RepoPath::parse(".env.local").unwrap(),
                    RepoPath::parse(".env.test").unwrap(),
                    RepoPath::parse(".env.prod").unwrap(),
                ],
            ))
        });
        assert_eq!(calls, 1);
        assert_eq!(outcome.emit.len(), 1);
        assert_eq!(outcome.next_retry, Some(RECHECK_TTL));
        let emitted = &outcome.emit[0];
        assert!(matches!(
            emitted.target,
            Target::MergedWorktree(MergedWorktree {
                reason: MergedWorktreeReason::UncommittedAndIgnored,
                ..
            })
        ));
        let content = emitted.content.as_ref().unwrap();
        assert_eq!(content.conversation, "feat/fix");
        assert_eq!(
            content.preview,
            "Uncommitted changes and ignored files (.env, .env.local, .env.test and 1 more) would be discarded if deleted"
        );
        assert!(outcome.retire.is_empty());

        // A pass whose outcome was dropped keeps what it checked, and the next
        // one records it, though a notice with older words is there.
        let active = vec![emitted.target.clone()];
        let dropped = outcome.emit;
        outcome = reconcile_scan(
            &scan,
            &active,
            &[],
            &mut cache,
            first_read + Duration::from_secs(5),
            |_| panic!("should not check again what a dropped pass checked"),
        );
        assert_eq!(outcome.emit, dropped);
        mark_recorded(&mut cache);

        // Within RECHECK_TTL and with unchanged `status_read_at`, reuses cache without running git.
        let again = reconcile_scan(
            &scan,
            &active,
            &[],
            &mut cache,
            first_read + Duration::from_secs(10),
            |_| {
                calls += 1;
                panic!("should not re-inspect unchanged worktree within TTL")
            },
        );
        assert_eq!(calls, 1);
        assert!(again.emit.is_empty());
        assert!(again.retire.is_empty());

        // Once RECHECK_TTL elapses (even without `status_read_at` changing — e.g. `.env` deleted),
        // it re-inspects and retires the active notice if now clean.
        let ttl_cleaned = reconcile_scan(
            &scan,
            &active,
            &[],
            &mut cache,
            first_read + RECHECK_TTL,
            |_| {
                calls += 1;
                Ok((status("feat/fix", &cand.head_oid, false), Vec::new()))
            },
        );
        assert_eq!(calls, 2);
        assert!(ttl_cleaned.emit.is_empty());
        assert_eq!(ttl_cleaned.retire, active);
    }

    #[test]
    fn active_worktree_removal_defers_inspection_without_spurious_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("worktree");
        std::fs::create_dir(&wt).unwrap();
        let now = Instant::now();
        let cand = candidate(dir.path(), Some(now));
        let scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: [cand.project.clone()].into(),
            scanned_projects: [cand.project.clone()].into(),
            candidates: vec![cand.clone()],
        };
        let mut cache = BTreeMap::new();
        let outcome = reconcile_scan(
            &scan,
            &[],
            std::slice::from_ref(&wt),
            &mut cache,
            now,
            |_| panic!("must not run git inside a worktree currently being deleted"),
        );
        assert!(outcome.emit.is_empty());
        assert!(outcome.retire.is_empty());
        assert_eq!(outcome.next_retry, Some(CHANGED_RETRY));
    }

    #[test]
    fn unscanned_project_on_startup_does_not_retire_persisted_notice() {
        let dir = tempfile::tempdir().unwrap();
        let cand = candidate(dir.path(), None);
        let prior = Target::MergedWorktree(MergedWorktree {
            repository: cand.project.clone(),
            worktree: cand.worktree.clone(),
            pull_request_repository: cand.repository.clone(),
            number: cand.number,
            branch: cand.branch.clone(),
            reason: MergedWorktreeReason::Ignored,
        });
        let startup_scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: [cand.project.clone()].into(),
            scanned_projects: BTreeSet::new(),
            candidates: Vec::new(),
        };
        let mut cache = BTreeMap::new();
        let outcome = reconcile_scan(
            &startup_scan,
            std::slice::from_ref(&prior),
            &[],
            &mut cache,
            Instant::now(),
            |_| unreachable!(),
        );
        assert!(
            outcome.retire.is_empty(),
            "must wait until the project's local and forge reads complete"
        );

        // Once the project closes, retire immediately.
        let closed_scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: BTreeSet::new(),
            scanned_projects: BTreeSet::new(),
            candidates: Vec::new(),
        };
        let closed = reconcile_scan(
            &closed_scan,
            std::slice::from_ref(&prior),
            &[],
            &mut cache,
            Instant::now(),
            |_| unreachable!(),
        );
        assert_eq!(closed.retire, vec![prior]);
    }

    #[test]
    fn unavailable_inspection_emits_notice_and_retries_after_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("worktree");
        std::fs::create_dir(&wt).unwrap();
        let start = Instant::now();
        let cand = candidate(dir.path(), Some(start));
        let scan = MergedWorktreeScan {
            projects_loaded: true,
            open_projects: [cand.project.clone()].into(),
            scanned_projects: [cand.project.clone()].into(),
            candidates: vec![cand.clone()],
        };
        let mut cache = BTreeMap::new();
        let first = reconcile_scan(&scan, &[], &[], &mut cache, start, |_| {
            Err(RepositoryError::InvalidOutput {
                field: "status",
                reason: "index locked".into(),
            })
        });
        assert_eq!(first.emit.len(), 1);
        assert!(matches!(
            first.emit[0].target,
            Target::MergedWorktree(MergedWorktree {
                reason: MergedWorktreeReason::Unavailable,
                ..
            })
        ));
        assert_eq!(
            first.emit[0].content.as_ref().unwrap().preview,
            "Could not be checked for uncommitted changes or ignored files"
        );
        assert_eq!(first.next_retry, Some(RETRY));

        // After RETRY elapses and git succeeds cleanly, the unavailable notice retires.
        let active = vec![first.emit[0].target.clone()];
        let recovered = reconcile_scan(&scan, &active, &[], &mut cache, start + RETRY, |_| {
            Ok((status("feat/fix", &cand.head_oid, false), Vec::new()))
        });
        assert!(recovered.emit.is_empty());
        assert_eq!(recovered.retire, active);
    }

    #[test]
    fn real_git_inspection_ignores_build_caches_tracks_dirty_and_env_and_detects_head_moves() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), ".env*\ntarget/\n.next/\n").unwrap();
        std::fs::write(repo.join("README.md"), "fixture\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let service = RepositoryService::system("git");
        let head = || {
            service
                .resolve_head(&repo, &CancellationToken::new())
                .unwrap()
                .unwrap()
                .to_string()
        };
        let mut cand = Candidate {
            project: repo.clone(),
            repository: "acme/repo".into(),
            number: 1,
            worktree: repo.clone(),
            branch: "main".into(),
            head_oid: head(),
            created_at_unix_ms: Some(1),
            status_read_at: None,
            has_error: false,
        };
        let cancel = CancellationToken::new();
        let mut run_inspect = |path: &Path| inspect_worktree(path, &cancel);
        assert!(matches!(
            evaluate_candidate(&cand, &mut run_inspect),
            Inspection::Clean
        ));
        for cache in ["target/debug", ".next"] {
            std::fs::create_dir_all(repo.join(cache)).unwrap();
            std::fs::write(repo.join(cache).join("artifact"), "x").unwrap();
        }
        assert!(matches!(
            evaluate_candidate(&cand, &mut run_inspect),
            Inspection::Clean
        ));

        std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(repo.join("README.md"), "edited\n").unwrap();
        let Inspection::Dirty {
            uncommitted,
            ignored,
            fingerprint: first_fp,
        } = evaluate_candidate(&cand, &mut run_inspect)
        else {
            panic!("expected dirty inspection");
        };
        assert!(uncommitted);
        assert_eq!(ignored, vec![".env".to_owned()]);

        std::fs::write(repo.join(".env.other"), "SECRET=2\n").unwrap();
        let Inspection::Dirty {
            fingerprint: second_fp,
            ..
        } = evaluate_candidate(&cand, &mut run_inspect)
        else {
            panic!("expected dirty inspection");
        };
        assert_ne!(second_fp, first_fp);

        git(&["commit", "-q", "-am", "second"]);
        assert!(matches!(
            evaluate_candidate(&cand, &mut run_inspect),
            Inspection::Changed
        ));

        cand.worktree = repo.join("missing");
        assert!(matches!(
            evaluate_candidate(&cand, &mut run_inspect),
            Inspection::Gone
        ));
    }
}
