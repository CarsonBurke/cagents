//! Watches the Git checkouts that windows on other computers show.
//!
//! A checkout stays watched between a window's requests, and for a while
//! after its last one, because starting to watch one walks its folders.

use crate::{
    file_watch::Observed, model::ProjectId, process::CancellationToken,
    repository::RepositoryService,
};
use cagents_git_watch::{self as git_watch, Interest, Monitor};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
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

/// How long until a checkout that was lost again and again is tried again,
/// and how long one has to stay watched for its losses to be forgotten.
const RETRY_LAST: Duration = Duration::from_secs(5 * 60);
const RETRY_FIRST: Duration = Duration::from_secs(5);

/// How often to look whether a checkout whose folder is gone is back, as when
/// an agent makes its worktree again. That is one look at the folder.
const RETRY_GONE: Duration = Duration::from_secs(10);

/// How long after its folder was last gone a checkout that can't be read may
/// still be being made, and is tried again every [`RETRY_FIRST`].
const REMAKING: Duration = Duration::from_secs(60);

/// How often a checkout is told of while only files Git doesn't track change,
/// such as an ignored log beside tracked ones. Reading a checkout again takes
/// Git a while and mostly finds nothing new then.
const UNTRACKED_PACE: Duration = Duration::from_secs(5);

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
    /// What the monitor was told to watch, once its folders were found.
    plan: Option<Arc<git_watch::Project>>,
    /// Tells this watch from an earlier one of the same checkout, whose
    /// count says nothing about this one's.
    epoch: uuid::Uuid,
    changes: u64,
    /// When a change was last counted, and when to count what happened since
    /// to files Git doesn't track.
    counted_at: Option<Instant>,
    untracked_due: Option<Instant>,
    /// `None` until its folders are watched, also again after a loss.
    watched: Option<Result<(), String>>,
    /// When to find its folders and tell the monitor.
    due: Option<Instant>,
    /// A tracked folder came into place since the monitor was last told, and
    /// may not be watched though the plan names it.
    folder_came: bool,
    losses: u32,
    lost_at: Instant,
    /// When its folder was last found gone, or its watch lost, which a
    /// removed folder takes with it.
    gone_at: Option<Instant>,
    asked_at: Instant,
    waiting: BTreeMap<uuid::Uuid, SyncSender<()>>,
}

impl Checkout {
    fn new(now: Instant) -> Self {
        Self {
            plan: None,
            epoch: uuid::Uuid::new_v4(),
            changes: 0,
            counted_at: None,
            untracked_due: None,
            watched: None,
            due: Some(now),
            folder_came: false,
            losses: 0,
            lost_at: now,
            gone_at: None,
            asked_at: now,
            waiting: BTreeMap::new(),
        }
    }

    fn observed(&self) -> Observed {
        match &self.watched {
            None => Observed::Waiting,
            Some(Ok(())) => Observed::At(format!("{}:{}", self.epoch, self.changes)),
            Some(Err(reason)) => Observed::Unwatched(reason.clone()),
        }
    }

    fn is_watched(&self) -> bool {
        matches!(self.watched, Some(Ok(())))
    }

    /// Its changes go unseen. The first time that is put right at once and
    /// not worth a word: a folder that was removed takes its watch with it.
    /// A checkout that keeps being lost is tried less and less often.
    fn lose(&mut self, reason: String, recoverable: bool, now: Instant) {
        if now.saturating_duration_since(self.lost_at) >= RETRY_LAST {
            self.losses = 0;
        }
        self.lost_at = now;
        if recoverable {
            self.gone_at = Some(now);
        }
        self.losses = self.losses.saturating_add(1);
        let first = recoverable && self.losses == 1;
        let wait = if first {
            Duration::ZERO
        } else if recoverable {
            (RETRY_FIRST * 2_u32.pow((self.losses - 2).min(8))).min(RETRY_LAST)
        } else {
            RETRY_LAST
        };
        self.due = Some(now + wait);
        self.watched = (!first).then_some(Err(reason));
    }

    /// Its folder isn't there, so there is nothing to watch until it is.
    fn gone(&mut self, reason: String, now: Instant) {
        self.gone_at = Some(now);
        self.due = Some(now + RETRY_GONE);
        self.watched = Some(Err(reason));
    }

    /// Its folder is there and Git can't say what to watch of it. Git may
    /// not have finished making it again yet.
    fn unreadable(&mut self, reason: String, now: Instant) {
        if self
            .gone_at
            .is_some_and(|at| now.saturating_duration_since(at) < REMAKING)
        {
            self.due = Some(now + RETRY_FIRST);
            self.watched = Some(Err(reason));
        } else {
            self.lose(reason, false, now);
        }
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
    pub(in crate::host) fn observed(&self) -> Observed {
        lock(&self.state)
            .checkouts
            .get(&self.root)
            .map_or(Observed::Waiting, Checkout::observed)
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
        state.wake();
    }
}

impl CheckoutWatches {
    /// Watches the checkout at `root`, and signals `wake` when what is known
    /// of it changes. Its folders are found on a thread of its own: that
    /// takes a while in a large checkout.
    pub(in crate::host) fn watch(
        &self,
        root: &Path,
        wake: SyncSender<()>,
    ) -> Result<Watching, String> {
        let root = match root.canonicalize() {
            Ok(root) => root,
            // Watched for, so that it is heard of once it is there.
            Err(error) if error.kind() == ErrorKind::NotFound => root.to_path_buf(),
            Err(error) => return Err(error.to_string()),
        };
        let id = uuid::Uuid::new_v4();
        let mut state = lock(&self.0);
        if state.running.is_none() {
            state.running = Some(self.start()?);
        }
        state
            .checkouts
            .entry(root.clone())
            .or_insert_with(|| Checkout::new(Instant::now()))
            .waiting
            .insert(id, wake);
        state.wake();
        Ok(Watching {
            state: Arc::clone(&self.0),
            root,
            id,
        })
    }

    /// Caller holds the lock, which the new thread waits for.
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

/// How to watch the checkout at `root`, for a window that shows its untracked
/// files.
fn plan(
    root: &Path,
    previous: Option<&git_watch::Project>,
) -> Result<git_watch::Project, Unplanned> {
    if is_gone(root) {
        return Err(Unplanned::Gone);
    }
    // Removed while Git was asked about it.
    find(root, previous).map_err(|error| {
        if is_gone(root) {
            Unplanned::Gone
        } else {
            Unplanned::Failed(error)
        }
    })
}

/// Why the folders of a checkout were not found.
enum Unplanned {
    /// It has none: the checkout was removed.
    Gone,
    Failed(String),
}

fn is_gone(root: &Path) -> bool {
    matches!(root.try_exists(), Ok(false))
}

fn find(root: &Path, previous: Option<&git_watch::Project>) -> Result<git_watch::Project, String> {
    let cancel = CancellationToken::new();
    let git = RepositoryService::system("git");
    let common = git
        .common_dir(root, &cancel)
        .map_err(|error| error.to_string())?;
    let record = git
        .list_worktrees(&common, &cancel)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|record| record.path.canonicalize().is_ok_and(|path| path == root))
        .ok_or_else(|| format!("{} is not a Git checkout.", root.display()))?;
    git_watch::Project::read_changed_with_interest(
        previous.map_or_else(ProjectId::new, |previous| previous.id),
        common,
        std::slice::from_ref(&record),
        &cancel,
        previous,
        &BTreeSet::from([record.id]),
        &|_| Interest::Inspected,
    )
}

/// Runs while any checkout is watched. It sleeps until the monitor saw
/// something, a request came or left, or a checkout expires or is due to be
/// tried again.
fn settle(shared: &Mutex<State>, woken: &mpsc::Receiver<()>) {
    loop {
        let (due, next) = {
            let mut state = lock(shared);
            state.take_changes();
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
            (state.take_due(now), state.next())
        };
        if let Some((root, previous)) = due {
            let planned = plan(&root, previous.as_deref());
            lock(shared).planned(&root, planned, Instant::now());
            continue;
        }
        let woke = match next {
            Some(at) => woken.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        if woke == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

type Due = (PathBuf, Option<Arc<git_watch::Project>>);

impl State {
    fn wake(&self) {
        if let Some(running) = &self.running {
            let _ = running.wake.try_send(());
        }
    }

    fn configure(&self) {
        if let Some(running) = &self.running {
            running.monitor.configure(
                self.checkouts
                    .values()
                    .filter_map(|checkout| checkout.plan.clone())
                    .collect(),
            );
        }
    }

    /// A checkout whose folders are to be found now.
    fn take_due(&mut self, now: Instant) -> Option<Due> {
        let (root, checkout) = self
            .checkouts
            .iter_mut()
            .find(|(_, checkout)| checkout.due.is_some_and(|due| due <= now))?;
        checkout.due = None;
        Some((root.clone(), checkout.plan.clone()))
    }

    /// When something is due without anything happening.
    fn next(&self) -> Option<Instant> {
        self.checkouts
            .values()
            .flat_map(|checkout| {
                let expires = checkout
                    .waiting
                    .is_empty()
                    .then_some(checkout.asked_at + KEPT);
                [checkout.due, checkout.untracked_due, expires]
            })
            .flatten()
            .min()
    }

    fn planned(
        &mut self,
        root: &Path,
        planned: Result<git_watch::Project, Unplanned>,
        now: Instant,
    ) {
        let Some(checkout) = self.checkouts.get_mut(root) else {
            return;
        };
        let known = checkout.observed();
        match planned {
            Ok(planned) => {
                // The monitor answers each registration, and one that fails
                // is due again: the same plan is registered again only when
                // the last registration was lost, or a folder it names came
                // into place since.
                if checkout.is_watched()
                    && !checkout.folder_came
                    && checkout.plan.as_deref() == Some(&planned)
                {
                    return;
                }
                checkout.folder_came = false;
                checkout.plan = Some(Arc::new(planned));
                self.configure();
            }
            Err(Unplanned::Gone) => {
                let reason = format!("{} is not there.", root.display());
                checkout.gone(reason, now);
                if checkout.observed() != known {
                    checkout.notify();
                }
                // Made again, its folders are others.
                if checkout.plan.take().is_some() {
                    self.configure();
                }
            }
            Err(Unplanned::Failed(error)) => {
                checkout.unreadable(error, now);
                if checkout.observed() != known {
                    checkout.notify();
                }
            }
        }
    }

    /// Counts what the monitor saw.
    fn take_changes(&mut self) {
        let Some(running) = &self.running else {
            return;
        };
        let mut changes = running.monitor.drain();
        let now = Instant::now();
        for checkout in self.checkouts.values_mut() {
            let known = checkout.observed();
            if let Some(change) = checkout
                .plan
                .as_ref()
                .and_then(|plan| changes.remove(&plan.id))
            {
                checkout.saw(change, now);
            }
            checkout.count_untracked(now);
            if checkout.observed() != known {
                checkout.notify();
            }
        }
    }
}

impl Checkout {
    /// Has whoever shows the checkout read it again, all of it.
    fn count(&mut self, now: Instant) {
        self.changes += 1;
        self.counted_at = Some(now);
        self.untracked_due = None;
    }

    fn count_untracked(&mut self, now: Instant) {
        if self.untracked_due.is_some_and(|due| due <= now) {
            self.count(now);
        }
    }

    fn saw(&mut self, change: git_watch::Change, now: Instant) {
        let moved = change.topology || change.membership || change.rescan;
        self.folder_came |= change.directories;
        if moved || change.references || change.configuration || !change.worktrees.is_empty() {
            self.count(now);
        } else if !change.untracked.is_empty() {
            let due = self
                .counted_at
                .map_or(now, |at| now.max(at + UNTRACKED_PACE));
            self.untracked_due.get_or_insert(due);
        }
        // The one checkout of its plan is all that can be left out.
        let files_unwatched = change
            .unwatched
            .as_ref()
            .is_none_or(|unwatched| !unwatched.is_empty());
        match change.coverage {
            Some(false) if files_unwatched => {
                let reason = change
                    .error
                    .unwrap_or_else(|| "It has too many folders to watch.".into());
                self.lose(reason, change.recoverable, now);
                return;
            }
            Some(_) => self.watched = Some(Ok(())),
            None => {}
        }
        // Folders came or went. One that isn't watched is due already, or
        // being registered, which a folder can come too late for.
        if (moved || self.folder_came) && self.is_watched() {
            self.due = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::test_fixture::git::git;

    fn seen(checkout: &mut Checkout, now: Instant, change: git_watch::Change) -> Observed {
        checkout.saw(change, now);
        checkout.count_untracked(now);
        checkout.observed()
    }

    /// A log Git ignores has windows read its checkout seldom, whatever else
    /// they are told of meanwhile, and an edit isn't held up by that.
    #[test]
    fn a_checkout_is_told_of_seldom_while_only_untracked_files_change() {
        let now = Instant::now();
        let mut checkout = Checkout::new(now);
        let logged = || git_watch::Change {
            untracked: BTreeSet::from([crate::model::WorktreeId::new()]),
            ..Default::default()
        };
        let edited = || git_watch::Change {
            references: true,
            ..Default::default()
        };
        let second = Duration::from_secs(1);
        let quiet = seen(&mut checkout, now, covered());
        let first = seen(&mut checkout, now, logged());
        assert_ne!(first, quiet);
        for later in 1..5 {
            assert_eq!(seen(&mut checkout, now + second * later, logged()), first);
        }
        // Counted when it is due, though nothing more happens.
        assert_eq!(checkout.untracked_due, Some(now + UNTRACKED_PACE));
        checkout.count_untracked(now + UNTRACKED_PACE);
        let next = checkout.observed();
        assert_ne!(next, first);
        assert_eq!(checkout.untracked_due, None);

        let edit = now + UNTRACKED_PACE + second;
        assert_eq!(seen(&mut checkout, edit, logged()), next);
        assert_ne!(seen(&mut checkout, edit, edited()), next);
        assert_eq!(checkout.untracked_due, None);
    }

    fn lost(recoverable: bool) -> git_watch::Change {
        git_watch::Change {
            topology: true,
            coverage: Some(false),
            recoverable,
            error: Some("no watches left".into()),
            ..Default::default()
        }
    }

    fn covered() -> git_watch::Change {
        git_watch::Change {
            coverage: Some(true),
            unwatched: Some(BTreeSet::new()),
            ..Default::default()
        }
    }

    /// A removed folder takes its watch with it, which no window hears of; a
    /// checkout lost right after each try says so and is tried less often.
    #[test]
    fn a_lost_checkout_is_put_right_once_and_then_ever_less_often() {
        let now = Instant::now();
        let mut checkout = Checkout::new(now);
        assert_eq!(checkout.observed(), Observed::Waiting);
        checkout.due = None;
        let first = seen(&mut checkout, now, covered());
        assert!(matches!(first, Observed::At(_)));
        assert_eq!(checkout.due, None);

        assert_eq!(seen(&mut checkout, now, lost(true)), Observed::Waiting);
        assert_eq!(checkout.due, Some(now));
        let mut waits = Vec::new();
        for _ in 0..9 {
            // Registering works each time and is lost again at once.
            checkout.due = None;
            seen(&mut checkout, now, covered());
            assert_eq!(
                seen(&mut checkout, now, lost(true)),
                Observed::Unwatched("no watches left".into())
            );
            waits.push((checkout.due.unwrap() - now).as_secs());
        }
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);

        let later = now + RETRY_LAST;
        assert_eq!(seen(&mut checkout, later, lost(true)), Observed::Waiting);
    }

    #[test]
    fn a_checkout_too_large_to_watch_says_so_and_is_not_tried_at_once() {
        let now = Instant::now();
        let mut checkout = Checkout::new(now);
        let told = seen(
            &mut checkout,
            now,
            git_watch::Change {
                error: None,
                ..lost(false)
            },
        );
        assert_eq!(
            told,
            Observed::Unwatched("It has too many folders to watch.".into())
        );
        assert_eq!(checkout.due, Some(now + RETRY_LAST));
    }

    /// A worktree an agent removed and made again is found soon, however
    /// long it was gone, and until then costs one look at its folder.
    #[test]
    fn a_checkout_that_was_removed_is_watched_soon_after_it_is_back() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("worktree");
        assert!(matches!(plan(&root, None), Err(Unplanned::Gone)));

        let (wake, woken) = mpsc::sync_channel(1);
        let mut checkout = Checkout::new(Instant::now());
        checkout.due = None;
        checkout.waiting.insert(uuid::Uuid::new_v4(), wake);
        let mut state = State {
            running: None,
            checkouts: BTreeMap::from([(root.clone(), checkout)]),
        };
        for look in 0..40 {
            let now = Instant::now();
            state.planned(&root, Err(Unplanned::Gone), now);
            let checkout = &state.checkouts[&root];
            assert!(matches!(checkout.observed(), Observed::Unwatched(_)));
            assert_eq!(checkout.due, Some(now + RETRY_GONE));
            // Its window is told once, not at every look.
            assert_eq!(woken.try_recv().is_ok(), look == 0);
        }

        std::fs::create_dir(&root).unwrap();
        assert!(!matches!(plan(&root, None), Err(Unplanned::Gone)));
    }

    /// Git makes a worktree's folder before it can say what is in it. One
    /// found in between is tried again soon, but not for ever.
    #[test]
    fn a_checkout_found_before_git_finished_making_it_again_is_tried_again_soon() {
        let root = PathBuf::from("/work/remade");
        let (wake, woken) = mpsc::sync_channel(1);
        let start = Instant::now();
        let mut checkout = Checkout::new(start);
        checkout.waiting.insert(uuid::Uuid::new_v4(), wake);
        let mut state = State {
            running: None,
            checkouts: BTreeMap::from([(root.clone(), checkout)]),
        };
        let unfinished = || Err(Unplanned::Failed("not a Git checkout".into()));
        state.planned(&root, Err(Unplanned::Gone), start);
        assert!(woken.try_recv().is_ok());

        let mut now = start + RETRY_GONE;
        let mut tries = 0;
        while now < start + REMAKING {
            state.planned(&root, unfinished(), now);
            // Its window is told once, not at every try.
            assert_eq!(woken.try_recv().is_ok(), tries == 0);
            assert_eq!(state.checkouts[&root].due, Some(now + RETRY_FIRST));
            now += RETRY_FIRST;
            tries += 1;
        }
        assert_eq!(tries, 10);
        state.planned(&root, unfinished(), now);
        assert_eq!(state.checkouts[&root].due, Some(now + RETRY_LAST));

        // One removed and made again at once takes only its watch with it.
        let mut checkout = Checkout::new(now);
        checkout.lose("no watch".into(), true, now);
        checkout.unreadable("not a Git checkout".into(), now);
        assert_eq!(checkout.due, Some(now + RETRY_FIRST));

        // One that was never gone keeps the ordinary pace.
        let mut checkout = Checkout::new(now);
        checkout.unreadable("not a Git checkout".into(), now);
        assert_eq!(checkout.due, Some(now + RETRY_LAST));
    }

    #[test]
    fn folders_that_come_or_go_are_found_again_and_other_changes_only_counted() {
        let now = Instant::now();
        let mut checkout = Checkout::new(now);
        checkout.due = None;
        let first = seen(&mut checkout, now, covered());
        let edited = seen(
            &mut checkout,
            now,
            git_watch::Change {
                references: true,
                ..Default::default()
            },
        );
        assert_ne!(edited, first);
        assert_eq!(checkout.due, None);
        let moved = seen(
            &mut checkout,
            now,
            git_watch::Change {
                topology: true,
                ..Default::default()
            },
        );
        assert_ne!(moved, edited);
        assert_eq!(checkout.due, Some(now));
    }

    /// A folder that was away while its checkout was registered isn't watched
    /// until the same plan is registered once more.
    #[test]
    fn a_folder_that_comes_back_has_the_same_plan_registered_again() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("README"), "tracked\n").unwrap();
        git(&root, &["add", "README"]);
        git(&root, &["commit", "-qm", "fixture"]);
        let now = Instant::now();
        let planned = plan(&root, None).unwrap();
        let mut state = State::default();
        state.checkouts.insert(root.clone(), Checkout::new(now));
        // Whether a plan read the same was given to the monitor again.
        let registers = |state: &mut State| {
            let before = state.checkouts[&root].plan.clone();
            state.planned(&root, Ok(planned.clone()));
            let after = &state.checkouts[&root].plan;
            !before
                .zip(after.clone())
                .is_some_and(|(before, after)| Arc::ptr_eq(&before, &after))
        };
        assert!(registers(&mut state));
        let saw = |state: &mut State, change| {
            let checkout = state.checkouts.get_mut(&root).unwrap();
            checkout.due = None;
            checkout.saw(change, now);
            checkout.due
        };
        let moved = |directories| git_watch::Change {
            membership: true,
            directories,
            ..Default::default()
        };
        assert_eq!(saw(&mut state, covered()), None);

        // Staging moves the index, not the folders.
        assert_eq!(saw(&mut state, moved(false)), Some(now));
        assert!(!registers(&mut state));

        assert_eq!(saw(&mut state, moved(true)), Some(now));
        assert!(registers(&mut state));
        assert_eq!(saw(&mut state, covered()), None);
        assert!(!registers(&mut state));

        // It comes while the monitor is still at work on the last loss.
        saw(&mut state, lost(true));
        assert!(registers(&mut state));
        assert_eq!(saw(&mut state, moved(true)), None);
        assert_eq!(saw(&mut state, covered()), Some(now));
        assert!(registers(&mut state));
    }
}
