//! Watches the Git checkouts that windows on other computers show.
//!
//! A checkout stays watched between a window's requests, and for a while
//! after its last one, because starting to watch one walks its folders.

use crate::{
    file_watch::Observed,
    model::ProjectId,
    process::CancellationToken,
    repository::{RepositoryService, WorktreeRecord},
};
use cagents_git_watch::{self as git_watch, Interest, Monitor};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

/// How long a checkout nobody asks about stays watched. A window that lost
/// its link asks again within this.
const KEPT: Duration = Duration::from_secs(3 * 60);

/// How long until a checkout that couldn't be watched is tried again.
const RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(in crate::host) struct CheckoutWatches(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    running: Option<Running>,
    checkouts: BTreeMap<PathBuf, Checkout>,
}

struct Running {
    monitor: Monitor,
    /// Wakes the thread that settles what the monitor saw.
    wake: SyncSender<()>,
}

struct Checkout {
    record: WorktreeRecord,
    plan: Arc<git_watch::Project>,
    /// Tells this watch from an earlier one of the same checkout, whose
    /// count says nothing about this one's.
    epoch: uuid::Uuid,
    changes: u64,
    /// `None` until its folders are watched.
    watched: Option<Result<(), String>>,
    planned_at: Instant,
    asked_at: Instant,
    waiting: BTreeMap<uuid::Uuid, SyncSender<()>>,
}

impl Checkout {
    fn observed(&self) -> Option<Observed> {
        Some(match self.watched.as_ref()? {
            Ok(()) => Observed::At(format!("{}:{}", self.epoch, self.changes)),
            Err(reason) => Observed::Unwatched(reason.clone()),
        })
    }

    fn notify(&self) {
        for waiting in self.waiting.values() {
            // A full channel already holds a wake.
            let _ = waiting.try_send(());
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One request's interest in a checkout.
pub(in crate::host) struct Watching {
    state: Arc<Mutex<State>>,
    root: PathBuf,
    id: uuid::Uuid,
}

impl Watching {
    /// What is known of the checkout, once it is watched or can't be.
    pub(in crate::host) fn observed(&self) -> Option<Observed> {
        match lock(&self.state).checkouts.get(&self.root) {
            Some(checkout) => checkout.observed(),
            None => Some(Observed::Unwatched(
                "This checkout is no longer watched.".into(),
            )),
        }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if let Some(checkout) = state.checkouts.get_mut(&self.root) {
            checkout.waiting.remove(&self.id);
            checkout.asked_at = Instant::now();
        }
        // Its expiry starts now.
        if let Some(running) = &state.running {
            let _ = running.wake.try_send(());
        }
    }
}

impl CheckoutWatches {
    /// Watches the checkout at `root`, and signals `wake` when what is known
    /// of it changes.
    pub(in crate::host) fn watch(
        &self,
        root: &Path,
        wake: SyncSender<()>,
        cancel: &CancellationToken,
    ) -> Result<Watching, String> {
        let root = root.canonicalize().map_err(|error| error.to_string())?;
        let id = uuid::Uuid::new_v4();
        let watching = || Watching {
            state: Arc::clone(&self.0),
            root: root.clone(),
            id,
        };
        if lock(&self.0).join(&root, id, &wake) {
            return Ok(watching());
        }
        // Reads the index, which takes a moment in a large checkout. Two
        // windows that ask at once both read it, and the later one joins.
        let git = RepositoryService::system("git");
        let common = git
            .common_dir(&root, cancel)
            .map_err(|error| error.to_string())?;
        let record = git
            .list_worktrees(&common, cancel)
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|record| record.path.canonicalize().is_ok_and(|path| path == root))
            .ok_or_else(|| format!("{} is not a Git checkout.", root.display()))?;
        let plan = plan(ProjectId::new(), &common, &record, None, cancel)?;
        let mut state = lock(&self.0);
        if state.join(&root, id, &wake) {
            return Ok(watching());
        }
        if state.running.is_none() {
            state.running = Some(self.start()?);
        }
        let now = Instant::now();
        let mut waiting = state
            .checkouts
            .remove(&root)
            .map(|replaced| replaced.waiting)
            .unwrap_or_default();
        waiting.insert(id, wake);
        state.checkouts.insert(
            root.clone(),
            Checkout {
                record,
                plan: Arc::new(plan),
                epoch: uuid::Uuid::new_v4(),
                changes: 0,
                watched: None,
                planned_at: now,
                asked_at: now,
                waiting,
            },
        );
        state.configure();
        Ok(watching())
    }

    fn start(&self) -> Result<Running, String> {
        let (wake, woken) = mpsc::sync_channel(1);
        let monitor = Monitor::start({
            let wake = wake.clone();
            move || {
                let _ = wake.try_send(());
            }
        })
        .map_err(|error| error.to_string())?;
        let state = Arc::clone(&self.0);
        std::thread::Builder::new()
            .name("cagents-checkout-watch".into())
            .spawn(move || settle(&state, &woken))
            .map_err(|error| error.to_string())?;
        Ok(Running { monitor, wake })
    }
}

/// How to watch one checkout, for a window that shows its untracked files.
fn plan(
    id: ProjectId,
    common: &Path,
    record: &WorktreeRecord,
    previous: Option<&git_watch::Project>,
    cancel: &CancellationToken,
) -> Result<git_watch::Project, String> {
    git_watch::Project::read_changed_with_interest(
        id,
        common.to_owned(),
        std::slice::from_ref(record),
        cancel,
        previous,
        &BTreeSet::from([record.id]),
        &|_| Interest::Inspected,
    )
}

/// Runs while any checkout is watched. Nothing is read on a timer: it sleeps
/// until the monitor saw something, a request left, or a checkout expires.
fn settle(state: &Mutex<State>, woken: &mpsc::Receiver<()>) {
    loop {
        let expires_at = {
            let mut state = lock(state);
            let now = Instant::now();
            let before = state.checkouts.len();
            state.checkouts.retain(|_, checkout| {
                !checkout.waiting.is_empty() || now < checkout.asked_at + KEPT
            });
            if state.checkouts.is_empty() {
                // Dropped once unlocked: the monitor ends its own threads.
                let running = state.running.take();
                drop(state);
                drop(running);
                return;
            }
            if state.checkouts.len() != before {
                state.configure();
            }
            state
                .checkouts
                .values()
                .filter(|checkout| checkout.waiting.is_empty())
                .map(|checkout| checkout.asked_at + KEPT)
                .min()
        };
        let woke = match expires_at {
            Some(at) => woken.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        if woke == Err(RecvTimeoutError::Disconnected) {
            return;
        }
        let replan = lock(state).take_changes();
        for (root, record, plan_before) in replan {
            let planned = plan(
                plan_before.id,
                &plan_before.common_dir,
                &record,
                Some(&plan_before),
                &CancellationToken::new(),
            );
            let mut state = lock(state);
            let Some(checkout) = state
                .checkouts
                .get_mut(&root)
                .filter(|checkout| Arc::ptr_eq(&checkout.plan, &plan_before))
            else {
                continue;
            };
            match planned {
                Ok(planned) => {
                    checkout.plan = Arc::new(planned);
                    checkout.planned_at = Instant::now();
                    state.configure();
                }
                Err(error) => {
                    checkout.watched = Some(Err(error));
                    checkout.planned_at = Instant::now();
                    checkout.notify();
                }
            }
        }
    }
}

type Replan = (PathBuf, WorktreeRecord, Arc<git_watch::Project>);

impl State {
    /// Adds a request to a checkout that is watched, or isn't worth trying
    /// again yet.
    fn join(&mut self, root: &Path, id: uuid::Uuid, wake: &SyncSender<()>) -> bool {
        let Some(checkout) = self.checkouts.get_mut(root) else {
            return false;
        };
        if matches!(checkout.watched, Some(Err(_))) && checkout.planned_at.elapsed() >= RETRY {
            return false;
        }
        checkout.waiting.insert(id, wake.clone());
        true
    }

    fn configure(&self) {
        if let Some(running) = &self.running {
            running.monitor.configure(
                self.checkouts
                    .values()
                    .map(|checkout| Arc::clone(&checkout.plan))
                    .collect(),
            );
        }
    }

    /// Counts what the monitor saw, and answers the checkouts whose folders
    /// have to be found again.
    fn take_changes(&mut self) -> Vec<Replan> {
        let Some(running) = &self.running else {
            return Vec::new();
        };
        let mut changes = running.monitor.drain();
        let mut replan = Vec::new();
        for (root, checkout) in &mut self.checkouts {
            let Some(change) = changes.remove(&checkout.plan.id) else {
                continue;
            };
            let known = checkout.observed();
            if change.references
                || change.configuration
                || change.rescan
                || change.topology
                || change.membership
                || !change.worktrees.is_empty()
                || !change.untracked.is_empty()
            {
                checkout.changes += 1;
            }
            if let Some(covered) = change.coverage {
                let files_unwatched = change
                    .unwatched
                    .as_ref()
                    .is_none_or(|unwatched| unwatched.contains(&checkout.record.id));
                checkout.watched = Some(if covered || !files_unwatched {
                    Ok(())
                } else {
                    Err(change
                        .error
                        .clone()
                        .unwrap_or_else(|| "It has too many folders to watch.".into()))
                });
            }
            if change.topology || change.membership || change.rescan {
                replan.push((
                    root.clone(),
                    checkout.record.clone(),
                    Arc::clone(&checkout.plan),
                ));
            }
            if checkout.observed() != known {
                checkout.notify();
            }
        }
        replan
    }
}
