//! The one request a device window holds open to hear about its files.
//!
//! Every watch of the window joins it: opening a file ends the request that
//! is held and sends one that names the new file too. A device link carries
//! few connections, so a window with twenty files open still uses one.

use super::{HOLD, MAX_TARGETS, Observed, Reply, Request, Target, Watched};
use crate::{device_service::Unanswered, process::CancellationToken, terminal_ipc::named};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
    time::{Duration, Instant},
};

/// Follows "NAME runs an older cagents that".
const CANNOT_WATCH: &str = "can't say when its files change";

/// How long a pane waits for the device to watch its file before it reads it
/// anyway. Later than that, the first answer counts as a change.
const ARMED_WITHIN: Duration = Duration::from_secs(5);

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(30);
/// How soon after a read lost the device it is asked again. A file that the
/// link never carries in time is read less and less often.
const RETRY_MISSED: Duration = Duration::from_secs(5);
const RETRY_MISSED_LAST: Duration = Duration::from_secs(5 * 60);
/// Only an update of the device's cagents changes what it can do.
const RETRY_REFUSED: Duration = Duration::from_secs(10 * 60);

type Ask = dyn Fn(&Request, &CancellationToken) -> Result<Reply, Unanswered> + Send + Sync;

/// A window's watches of its device's files.
pub struct DeviceWatches {
    ask: Box<Ask>,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    watches: BTreeMap<uuid::Uuid, Entry>,
    /// What the device last said of each watched target.
    known: BTreeMap<Target, Observed>,
    /// Ends the request being answered, once every target it names is known:
    /// until then the device answers it at once anyway.
    held: Option<CancellationToken>,
    running: bool,
    failure: Option<Failure>,
}

struct Entry {
    watch: Weak<Watch>,
    /// What the device is asked to watch.
    targets: BTreeSet<Target>,
    /// Why another of its targets is left out of that, if one is.
    refusal: Option<String>,
    /// It is told of a change with the next answer, whatever that says: its
    /// pane read before the device said what a target was, or lost the device.
    owed: bool,
    /// Reads in a row that lost the device, and the last one.
    missed: Option<(u32, Instant)>,
    /// Until then the device isn't asked on its behalf: reading would only
    /// lose it again.
    resumes: Option<Instant>,
}

impl Entry {
    /// How long to leave the device alone after another read lost it.
    fn miss(&mut self, now: Instant) -> Duration {
        let before = self
            .missed
            .filter(|(_, at)| now.saturating_duration_since(*at) < RETRY_MISSED_LAST * 2)
            .map_or(0, |(times, _)| times);
        self.missed = Some((before.saturating_add(1), now));
        (RETRY_MISSED * 2_u32.pow(before.min(8))).min(RETRY_MISSED_LAST)
    }
}

/// Why the last request had no answer.
struct Failure {
    attempts: u32,
    retry_at: Instant,
}

struct Watch {
    id: uuid::Uuid,
    /// Runs on the thread every watch shares, so it may only signal.
    wake: Box<dyn Fn() + Send + Sync>,
    status: Mutex<Status>,
    watches: Weak<DeviceWatches>,
}

#[derive(Default)]
struct Status {
    revision: u64,
    error: Option<String>,
}

impl Watch {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report(&self, changed: bool, error: Option<String>) {
        let mut status = self.status();
        if !changed && status.error == error {
            return;
        }
        status.revision = status.revision.wrapping_add(1);
        status.error = error;
        drop(status);
        (self.wake)();
    }
}

/// What to tell a watch once [`State`] is unlocked. Telling it, or dropping
/// the last handle to it, takes that lock itself.
struct Report {
    watch: Arc<Watch>,
    changed: bool,
    error: Option<String>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let Some(watches) = self.watches.upgrade() else {
            return;
        };
        let mut state = watches.state();
        state.watches.remove(&self.id);
        // The device may stop watching what nobody shows any more. Whatever
        // else is watched goes on in the request that is held.
        if state.watches.is_empty() {
            state.known.clear();
            if let Some(held) = state.held.take() {
                held.cancel();
            }
        }
        watches.changed.notify_all();
    }
}

#[derive(Clone)]
pub struct DeviceWatch(Arc<Watch>);

impl std::fmt::Debug for DeviceWatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("DeviceWatch")
            .field(&self.0.id)
            .finish()
    }
}

impl DeviceWatch {
    pub fn id(&self) -> uuid::Uuid {
        self.0.id
    }

    pub fn revision(&self) -> u64 {
        self.0.status().revision
    }

    pub fn error(&self) -> Option<String> {
        self.0.status().error.clone()
    }

    /// Whether the device would say so if any target changed now.
    pub fn live(&self) -> bool {
        self.0
            .watches
            .upgrade()
            .is_some_and(|watches| watches.live(&self.0))
    }

    /// The files were read, so the next read that loses the device is the
    /// first again.
    pub fn arrived(&self) {
        let Some(watches) = self.0.watches.upgrade() else {
            return;
        };
        let mut state = watches.state();
        if let Some(entry) = state.watches.get_mut(&self.0.id) {
            entry.missed = None;
        }
    }

    /// Reports a change once the device answers again.
    pub fn missed(&self) {
        if let Some(watches) = self.0.watches.upgrade() {
            watches.missed(&self.0);
        }
    }

    pub fn arm(&self, targets: Vec<Target>) {
        if let Some(watches) = self.0.watches.upgrade() {
            watches.arm(&self.0, targets.into_iter().collect());
        }
    }
}

impl DeviceWatches {
    /// The watches of the device this window was opened for.
    pub fn of_this_window() -> &'static Arc<Self> {
        static WATCHES: OnceLock<Arc<DeviceWatches>> = OnceLock::new();
        WATCHES.get_or_init(|| {
            Self::asking(|request, cancel| {
                let held = request.hold();
                let request = request.encode().map_err(Unanswered::Refused)?;
                let reply = crate::device_service::request_named(
                    named::WatchFiles(request),
                    held + Duration::from_secs(30),
                    cancel,
                    CANNOT_WATCH,
                )?;
                Reply::decode(&reply).map_err(Unanswered::Refused)
            })
        })
    }

    /// Watches whose requests `ask` answers.
    pub fn asking(
        ask: impl Fn(&Request, &CancellationToken) -> Result<Reply, Unanswered> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            ask: Box::new(ask),
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    pub fn watch(self: &Arc<Self>, wake: impl Fn() + Send + Sync + 'static) -> DeviceWatch {
        DeviceWatch(Arc::new(Watch {
            id: uuid::Uuid::new_v4(),
            wake: Box::new(wake),
            status: Mutex::default(),
            watches: Arc::downgrade(self),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether every target of `watch` is watched now.
    fn live(&self, watch: &Watch) -> bool {
        let state = self.state();
        state.failure.is_none()
            && state.watches.get(&watch.id).is_some_and(|entry| {
                !entry.owed
                    && entry.refusal.is_none()
                    && entry
                        .targets
                        .iter()
                        .all(|target| matches!(state.known.get(target), Some(Observed::At(_))))
            })
    }

    fn missed(&self, watch: &Watch) {
        let mut state = self.state();
        let now = Instant::now();
        let Some(entry) = state.watches.get_mut(&watch.id) else {
            return;
        };
        entry.resumes = Some(now + entry.miss(now));
        entry.owed = true;
        // Asked again for the others at once, which also finds out whether
        // the link is gone.
        if let Some(held) = state.held.take() {
            held.cancel();
        }
        self.changed.notify_all();
    }

    fn arm(self: &Arc<Self>, watch: &Arc<Watch>, mut targets: BTreeSet<Target>) {
        let refusal = targets.iter().find_map(Target::refusal);
        if refusal.is_some() {
            targets.retain(|target| target.refusal().is_none());
            watch.report(false, refusal.clone());
        }
        let mut state = self.state();
        let before = state.watches.get(&watch.id);
        let missed = before.and_then(|entry| entry.missed.filter(|_| entry.targets == targets));
        let was_refused = before.is_some_and(|entry| entry.refusal.is_some());
        state.watches.insert(
            watch.id,
            Entry {
                watch: Arc::downgrade(watch),
                targets: targets.clone(),
                refusal,
                owed: false,
                missed,
                resumes: None,
            },
        );
        // What couldn't be watched is tried again when someone reads it.
        state.known.retain(|target, observed| {
            !matches!(observed, Observed::Unwatched(_)) || !targets.contains(target)
        });
        let known = |state: &State| {
            targets
                .iter()
                .all(|target| state.known.contains_key(target))
        };
        if known(&state) && state.failure.is_none() {
            // No answer is due that would say it is watched now.
            let watched = was_refused
                && state
                    .watches
                    .get(&watch.id)
                    .is_some_and(|entry| entry.refusal.is_none());
            drop(state);
            if watched {
                watch.report(false, None);
            }
            return;
        }
        // Somebody looks at these files now, so what failed is tried again.
        if let Some(failure) = &mut state.failure {
            failure.retry_at = Instant::now();
        }
        if !known(&state)
            && let Some(held) = state.held.take()
        {
            held.cancel();
        }
        if !state.running {
            let watches = Arc::downgrade(self);
            match std::thread::Builder::new()
                .name("device-file-watch".into())
                .spawn(move || run(&watches))
            {
                Ok(_) => state.running = true,
                Err(error) => {
                    drop(state);
                    watch.report(false, Some(error.to_string()));
                    return;
                }
            }
        }
        let attempts = state.failure.as_ref().map(|failure| failure.attempts);
        self.changed.notify_all();
        let deadline = Instant::now() + ARMED_WITHIN;
        // Until it is watched, or an attempt since has failed.
        while !known(&state)
            && state.failure.as_ref().map(|failure| failure.attempts) == attempts
            && state.watches.contains_key(&watch.id)
        {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !known(&state)
            && let Some(entry) = state.watches.get_mut(&watch.id)
        {
            entry.owed = true;
        }
    }

    /// One request and what came of it. False once nothing is watched.
    fn step(&self) -> bool {
        let mut state = self.state();
        let (wanted, owed, hold) = loop {
            if state.watches.values().all(|entry| entry.targets.is_empty()) {
                state.running = false;
                state.known.clear();
                state.failure = None;
                return false;
            }
            let now = Instant::now();
            let mut wanted = BTreeSet::new();
            let mut owed = BTreeSet::new();
            let mut resumes = None;
            for entry in state.watches.values_mut() {
                entry.resumes = entry.resumes.filter(|at| *at > now);
                if let Some(at) = entry.resumes {
                    resumes = Some(resumes.map_or(at, |first: Instant| first.min(at)));
                    continue;
                }
                wanted.extend(entry.targets.iter().cloned());
                if entry.owed {
                    owed.extend(entry.targets.iter().cloned());
                }
            }
            let resumes = resumes.map(|at| at.saturating_duration_since(now));
            let left = if wanted.is_empty() {
                resumes.unwrap_or_default()
            } else {
                state.failure.as_ref().map_or(Duration::ZERO, |failure| {
                    failure.retry_at.saturating_duration_since(now)
                })
            };
            if left.is_zero() {
                break (wanted, owed, resumes.map_or(HOLD, |left| left.min(HOLD)));
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        state.known.retain(|target, _| wanted.contains(target));
        let request = Request {
            targets: wanted
                .iter()
                .take(MAX_TARGETS)
                .map(|target| Watched {
                    target: target.clone(),
                    // Answered at once for whoever is owed an answer.
                    seen: state
                        .known
                        .get(target)
                        .filter(|_| !owed.contains(target))
                        .cloned(),
                })
                .collect(),
            hold_seconds: hold.as_secs() + 1,
        };
        let cancel = CancellationToken::new();
        if request.targets.iter().all(|watched| watched.seen.is_some()) {
            state.held = Some(cancel.clone());
        }
        drop(state);

        let answer = (self.ask)(&request, &cancel);
        let mut state = self.state();
        state.held = None;
        let mut reports = Vec::new();
        // Ended here, for the next request to name something else.
        if !cancel.is_cancelled() {
            match answer {
                Ok(reply) if reply.observed.len() == request.targets.len() => {
                    let mut answered: Vec<_> = request
                        .targets
                        .into_iter()
                        .map(|watched| watched.target)
                        .zip(reply.observed)
                        .collect();
                    answered.extend(wanted.into_iter().skip(MAX_TARGETS).map(|target| {
                        let reason = "This window shows too many files to watch them all.";
                        (target, Observed::Unwatched(reason.into()))
                    }));
                    reports = state.answered(answered);
                }
                Ok(_) => {
                    let message = "The device gave an unexpected answer.";
                    reports = state.failed(Unanswered::Refused(message.into()));
                }
                Err(error) => reports = state.failed(error),
            }
        }
        drop(state);
        for Report {
            watch,
            changed,
            error,
        } in reports
        {
            watch.report(changed, error);
        }
        self.changed.notify_all();
        true
    }
}

impl State {
    fn answered(&mut self, answered: Vec<(Target, Observed)>) -> Vec<Report> {
        self.failure = None;
        let mut moved = BTreeSet::new();
        for (target, observed) in answered {
            let before = self.known.insert(target.clone(), observed.clone());
            // Told once it is watched again, whatever happened meanwhile.
            if matches!(observed, Observed::At(_)) && before.is_some_and(|it| it != observed) {
                moved.insert(target);
            }
        }
        let mut reports = Vec::new();
        for entry in self.watches.values_mut() {
            // Told once the device is asked on its behalf again.
            if entry.resumes.is_some() {
                continue;
            }
            let Some(watch) = entry.watch.upgrade() else {
                continue;
            };
            let answered = entry
                .targets
                .iter()
                .all(|target| self.known.contains_key(target));
            // Settled whether or not the answer moved, or the next request
            // would have to be answered at once again.
            let owed = answered && std::mem::take(&mut entry.owed);
            let changed = owed || !entry.targets.is_disjoint(&moved);
            let unwatched = entry
                .targets
                .iter()
                .find_map(|target| match self.known.get(target) {
                    Some(Observed::Unwatched(reason)) => Some(reason.clone()),
                    _ => None,
                });
            reports.push(Report {
                watch,
                changed,
                error: entry.refusal.clone().or(unwatched),
            });
        }
        reports
    }

    fn failed(&mut self, error: Unanswered) -> Vec<Report> {
        let attempts = self
            .failure
            .as_ref()
            .map_or(0, |failure| failure.attempts)
            .saturating_add(1);
        let (message, wait) = match error {
            Unanswered::Outdated(message) | Unanswered::Refused(message) => {
                (Some(message), RETRY_REFUSED)
            }
            Unanswered::Unreached(message) => {
                tracing::debug!(%message, "a device's files are not watched for now");
                let wait = RETRY_FIRST * 2_u32.pow((attempts - 1).min(5));
                (None, wait.min(RETRY_LAST))
            }
        };
        if message.is_some() {
            // What was watched before is not any more, and whoever can watch
            // again starts from what it finds then.
            self.known.clear();
        }
        self.failure = Some(Failure {
            attempts,
            retry_at: Instant::now() + wait,
        });
        self.watches
            .values()
            .filter_map(|entry| {
                Some(Report {
                    watch: entry.watch.upgrade()?,
                    changed: false,
                    // A lost link says so itself. A path nothing can watch
                    // comes first, as when it was armed: a watch whose reason
                    // went back and forth would be read again each time.
                    error: entry.refusal.clone().or_else(|| message.clone()),
                })
            })
            .collect()
    }
}

fn run(watches: &Weak<DeviceWatches>) {
    while let Some(watches) = watches.upgrade() {
        if !watches.step() {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
