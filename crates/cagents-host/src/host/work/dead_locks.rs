//! Git's lock files that a crash or a power loss left behind.
//!
//! Git makes `NAME.lock` beside a file it is about to replace and removes it
//! when done. A computer that stops in between keeps the lock, and Git then
//! refuses every push, fetch or commit that needs the file until someone
//! deletes it by hand, or skips automatic maintenance for good when an empty
//! `objects/maintenance.lock` stays behind. Only what was in the middle of
//! being written is in a lock file: the file it stands beside still has its
//! last whole contents.
//!
//! Two locks are proven to have no owner. One made before the computer started,
//! since no process outlives that, if it is on a disk of this computer, no
//! process holds it, and it is still the same file right before removal: on a
//! network disk it can be another computer's, and stays. And one that [this
//! program made](git_lock), once nobody holds it: that is looked for on every
//! scan, as the app or the daemon can be killed at any time. A lock that is
//! merely old stays, as `git commit` holds one for as long as its editor is
//! open.
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs, io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    fs_safety::{self, FileRevision, Root},
    git_lock,
    host::try_out,
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    project_location,
};

/// How long before the computer started a lock has to have been made. It is
/// short, as a computer can be back within seconds of losing power: it only
/// covers how exactly the start is known. A clock that was corrected by more
/// since the start is what [`holder`] is for.
const MARGIN: Duration = Duration::from_secs(2);

/// How long after a lock was kept for a process that may hold it, or after
/// every branch was looked through, the next scan looks again.
const AGAIN: Duration = Duration::from_secs(60);

/// Git's automatic maintenance lock. Removed only when empty and proven dead,
/// and only once everything in the repository was packed again without pruning.
///
/// Maintenance deletes what no branch holds and was last written over two weeks
/// ago, and nothing tells what the first run after a long pause will do: Git's
/// default strategy repacks as soon as a few packs are worth merging, whatever
/// `gc.auto` says. Packing writes it all anew, but for packs marked to be kept,
/// which Git never deletes from, and so starts those weeks again. That is
/// checked rather than taken from Git's word: older versions can succeed and
/// leave loose objects as they were, and the lock then stays.
const MAINTENANCE_LOCK: &str = "objects/maintenance.lock";

/// How long a repository isn't packed again for the same maintenance lock,
/// whether packing it failed or something keeps the lock from being removed
/// since. Well under the two weeks after which Git prunes, and long enough not to
/// repack a busy one often.
const PACKED_FOR: Duration = Duration::from_secs(24 * 3_600);

/// How far the clock may be set while a repository is packed. By more, and what
/// was packed can already look old enough to prune.
const CLOCK_SET: Duration = Duration::from_secs(24 * 3_600);

/// What has to stay free on the disk beside the second copy of a repository's
/// objects that packing them writes.
const RESERVE: u64 = 1 << 30;

/// How [`verify_candidate`] refuses a lock that no later look can remove.
const NEVER_REMOVED: io::ErrorKind = io::ErrorKind::Unsupported;

/// What tells Git to keep a repository's objects elsewhere, or to borrow some.
const OBJECT_ENVIRONMENT: [&str; 2] = ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];

/// What Git calls the packs it is still writing.
const PARTIAL_PACKS: &[&str] = &["tmp_pack_", "tmp_idx_", ".tmp-"];

/// How often, and how far apart, it is tried to delete what a failed repack
/// left, as another Git command may be at work in the repository. Together it is
/// short, as the daemon waits for it when it stops.
const CLEANUPS: u32 = 10;
const CLEANUP_PAUSE: Duration = Duration::from_millis(200);

/// Locks on files that every worktree of a repository shares.
const SHARED: &[&str] = &[
    "config.lock",
    "packed-refs.lock",
    "shallow.lock",
    "info/exclude.lock",
];

/// Locks on files each worktree has its own of.
const PRIVATE: &[&str] = &[
    "index.lock",
    "HEAD.lock",
    "config.worktree.lock",
    "info/sparse-checkout.lock",
    "reftable/tables.list.lock",
];

/// Directory entries read in search of locks on single branches, which a
/// repository can have any number of.
const MOST_REFERENCES: usize = 50_000;

/// What a lock is judged against.
struct Computer<'a> {
    started: SystemTime,
    processes: &'a Path,
    local_disk: fn(&fs::File) -> io::Result<bool>,
    free_space: fn(&Path) -> io::Result<u64>,
    clocks: &'a dyn Fn() -> io::Result<Clocks>,
    #[cfg(test)]
    before_verify: Option<&'a dyn Fn(&Path)>,
}

impl<'a> Computer<'a> {
    fn real(started: SystemTime, processes: &'a Path) -> Self {
        Self {
            started,
            processes,
            local_disk: on_local_disk,
            free_space: try_out::free_space,
            clocks: &Clocks::now,
            #[cfg(test)]
            before_verify: None,
        }
    }
}

/// The time that files are dated by, and one that nobody can set.
#[derive(Clone, Copy, Debug)]
struct Clocks {
    wall: SystemTime,
    since_boot: Duration,
}

impl Clocks {
    fn now() -> io::Result<Self> {
        Ok(Self {
            wall: SystemTime::now(),
            since_boot: crate::process::clock::since_boot()?,
        })
    }

    /// Refuses a clock that was set far ahead or back since `earlier`.
    fn refuse_set_since(&self, earlier: &Self) -> io::Result<()> {
        let passed = self.since_boot.saturating_sub(earlier.since_boot);
        let set = earlier.wall.checked_add(passed).map(|expected| {
            self.wall
                .duration_since(expected)
                .unwrap_or_else(|back| back.duration())
        });
        match set {
            Some(set) if set <= CLOCK_SET => Ok(()),
            _ => Err(io::Error::other(
                "the clock was set by more than a day meanwhile, so what was packed may look old",
            )),
        }
    }
}

#[derive(Default)]
pub(super) struct Held {
    /// The repositories to look at again, and when by the time
    /// [since boot](since_boot): a process may hold their locks, or the one on
    /// their maintenance stayed.
    kept: Arc<Mutex<HashMap<PathBuf, Duration>>>,
    /// The earliest that the computer was reckoned to have started. A clock set
    /// ahead since makes that later, and what is running now look dead.
    started: Mutex<Option<SystemTime>>,
    /// When the locks on single branches were last looked for.
    walked: Mutex<HashMap<PathBuf, Instant>>,
    /// Common directories currently running a background non-pruning repack
    /// before removing a dead `objects/maintenance.lock`.
    repacking: Arc<Mutex<HashSet<PathBuf>>>,
    /// Held while one of them packs, so that each finds the room on the disk
    /// that the one before left.
    packing: Arc<Mutex<()>>,
    packed: Arc<Packed>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    cancellation: CancellationToken,
}

/// What came of packing each repository for its maintenance lock, by common
/// directory. A lock that something kept from being removed after that is only
/// checked again, and one whose repository couldn't be packed is left alone: the
/// next scan can be seconds away, and would fail the same way.
#[derive(Default)]
struct Packed(Mutex<HashMap<PathBuf, Attempt>>);

struct Attempt {
    lock: FileRevision,
    at: SystemTime,
    succeeded: bool,
}

impl Packed {
    fn entries(&self) -> MutexGuard<'_, HashMap<PathBuf, Attempt>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the repository was packed for this very lock lately, if that was
    /// tried.
    fn lately(&self, pending: &PendingMaintenance) -> Option<bool> {
        self.entries()
            .get(&pending.common)
            .filter(|attempt| {
                attempt.lock == pending.lock.revision
                    // The clock went back where this fails.
                    && attempt.at.elapsed().is_ok_and(|passed| passed < PACKED_FOR)
            })
            .map(|attempt| attempt.succeeded)
    }

    /// How long another look at a repository can do nothing for its lock: until
    /// it may be packed again, if that failed.
    fn rests(&self, pending: &PendingMaintenance) -> Duration {
        self.entries()
            .get(&pending.common)
            .filter(|attempt| attempt.lock == pending.lock.revision && !attempt.succeeded)
            .and_then(|attempt| PACKED_FOR.checked_sub(attempt.at.elapsed().ok()?))
            .map_or(AGAIN, |left| left.max(AGAIN))
    }
}

/// The time since boot, which counts sleep as a day's wait has to. None passed
/// where it can't be read, and nothing is looked at then.
fn since_boot() -> Duration {
    crate::process::clock::since_boot().unwrap_or_default()
}

/// When the computer started, by what its clock says now.
fn started_by_the_clock() -> Option<SystemTime> {
    let uptime = crate::process::clock::since_boot().ok()?;
    SystemTime::now().checked_sub(uptime)
}

impl Held {
    pub(super) fn with_cancellation(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            started: Mutex::new(started_by_the_clock()),
            ..Self::default()
        }
    }

    /// Waits for the repacks to end and delete what they had written, once their
    /// cancellation was asked for.
    pub(super) fn stop(&self) {
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|p| p.into_inner()));
        for thread in threads {
            let _ = thread.join();
        }
    }

    /// Removes the locks in the repository of `checkout` that a killed cagents
    /// left, and those that were made before this computer started. Whatever
    /// cannot be proven stays, for Git to report. A scan that isn't the `first`
    /// of a project has none of the second kind to look for, as no such lock
    /// can appear while the computer runs, unless the first one kept some.
    pub(super) fn clear(&self, checkout: &Path, first: bool) {
        self.clear_abandoned(checkout, first);
        // Also by a scan that looks for nothing, as the clock may be set back
        // and then right before the next that does.
        let started = started_by_the_clock().map(|started| self.earliest(started));
        if !first && !self.is_due(checkout) {
            return;
        }
        let Some(started) = started else { return };
        let processes = Path::new("/proc");
        if !is_procfs(processes) {
            tracing::warn!("Git lock files were kept: /proc is not procfs");
            return;
        }
        self.clear_older(checkout, started, processes);
    }

    /// Whether to look again at a repository some of whose locks were kept.
    fn is_due(&self, checkout: &Path) -> bool {
        let kept = self.kept.lock().unwrap_or_else(|p| p.into_inner());
        kept.get(checkout).is_some_and(|due| *due <= since_boot())
    }

    fn look_again(&self, checkout: &Path) {
        self.kept
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(checkout.to_owned(), since_boot() + AGAIN);
    }

    /// The earliest start of the computer known so far, `started` included.
    fn earliest(&self, started: SystemTime) -> SystemTime {
        let mut known = self.started.lock().unwrap_or_else(|p| p.into_inner());
        let earliest = known.map_or(started, |known| known.min(started));
        *known = Some(earliest);
        earliest
    }

    /// Removes the locks from before the computer `started` that none of its
    /// `processes` may hold.
    fn clear_older(&self, checkout: &Path, started: SystemTime, processes: &Path) {
        let started = self.earliest(started);
        let computer = Computer::real(started, processes);
        let step = clear_step(&computer, checkout);
        if matches!(step.outcome, Outcome::Held(_)) || step.maintenance_kept {
            self.look_again(checkout);
        } else {
            self.kept
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(checkout);
        }
        if let Some(pending) = step.maintenance {
            self.spawn_maintenance_repack(
                checkout.to_owned(),
                started,
                processes.to_owned(),
                pending,
            );
        }
    }

    fn spawn_maintenance_repack(
        &self,
        checkout: PathBuf,
        started: SystemTime,
        processes: PathBuf,
        pending: PendingMaintenance,
    ) {
        {
            let mut repacking = self.repacking.lock().unwrap_or_else(|p| p.into_inner());
            if !repacking.insert(pending.common.clone()) {
                drop(repacking);
                self.look_again(&checkout);
                return;
            }
        }
        let repacking = Arc::clone(&self.repacking);
        let kept = Arc::clone(&self.kept);
        let packing = Arc::clone(&self.packing);
        let packed = Arc::clone(&self.packed);
        let cancellation = self.cancellation.clone();
        let common_for_err = pending.common.clone();
        let checkout_for_err = checkout.clone();
        let spawn = std::thread::Builder::new()
            .name("cagents-repack".to_owned())
            .spawn(move || {
                let _guard = RepackingGuard {
                    repacking,
                    common: pending.common.clone(),
                };
                let computer = Computer::real(started, &processes);
                let outcome = finish_maintenance(&computer, &packed, &pending, |common| {
                    let _turn = packing.lock().unwrap_or_else(|p| p.into_inner());
                    pack_without_pruning(&computer, common, &cancellation, repack)
                });
                if outcome != MaintenanceOutcome::Removed {
                    kept.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(checkout, since_boot() + packed.rests(&pending));
                }
            });
        match spawn {
            Ok(thread) => {
                let mut threads = self.threads.lock().unwrap_or_else(|p| p.into_inner());
                threads.retain(|thread| !thread.is_finished());
                threads.push(thread);
            }
            Err(error) => {
                self.repacking
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&common_for_err);
                self.look_again(&checkout_for_err);
                tracing::warn!(
                    repository = %common_for_err.display(),
                    %error,
                    "could not start background repack for a dead Git maintenance lock"
                );
            }
        }
    }

    fn clear_abandoned(&self, checkout: &Path, first: bool) {
        let Some(common) = project_location::find_common_directory(checkout) else {
            return;
        };
        let mut locks = candidates(&common);
        let branches = {
            let mut walked = self.walked.lock().unwrap_or_else(|p| p.into_inner());
            let due = first || walked.get(checkout).is_none_or(|at| at.elapsed() >= AGAIN);
            if due {
                walked.insert(checkout.to_owned(), Instant::now());
            }
            due
        };
        if branches {
            locks.extend(on_branches(&common));
        }
        for path in locks {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                && let Ok(parent) = Root::open(parent)
            {
                git_lock::clear_abandoned(&parent, name);
            }
        }
    }
}

struct RepackingGuard {
    repacking: Arc<Mutex<HashSet<PathBuf>>>,
    common: PathBuf,
}

impl Drop for RepackingGuard {
    fn drop(&mut self) {
        self.repacking
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.common);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Removed(Vec<PathBuf>),
    /// This process may hold one of them.
    Held(u32),
}

#[derive(Clone, Debug)]
struct Candidate {
    path: PathBuf,
    revision: FileRevision,
    identity: (u64, u64),
    maintenance: bool,
}

struct PendingMaintenance {
    common: PathBuf,
    lock: Candidate,
}

struct ClearStep {
    outcome: Outcome,
    maintenance: Option<PendingMaintenance>,
    /// Whether a dead maintenance lock was found that can't be removed now, but
    /// may be later.
    maintenance_kept: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum MaintenanceOutcome {
    Removed,
    Held(u32),
    Kept,
}

#[cfg(test)]
fn clear_on(computer: &Computer<'_>, checkout: &Path) -> Outcome {
    let step = clear_step(computer, checkout);
    match (step.outcome, step.maintenance) {
        (Outcome::Removed(mut removed), Some(pending)) => {
            if finish_maintenance(computer, &Packed::default(), &pending, |common| {
                pack_without_pruning(computer, common, &CancellationToken::new(), repack)
            }) == MaintenanceOutcome::Removed
            {
                removed.push(pending.lock.path);
            }
            Outcome::Removed(removed)
        }
        (outcome, _) => outcome,
    }
}

fn clear_step(computer: &Computer<'_>, checkout: &Path) -> ClearStep {
    let empty = || ClearStep {
        outcome: Outcome::Removed(Vec::new()),
        maintenance: None,
        maintenance_kept: false,
    };
    let Some(common) = project_location::find_common_directory(checkout) else {
        return empty();
    };
    let maintenance_path = common.join(MAINTENANCE_LOCK);
    let dead = candidates(&common)
        .into_iter()
        .chain(on_branches(&common))
        .chain(maintenance_candidate(&common))
        .filter_map(|path| {
            let metadata = fs::symlink_metadata(&path).ok()?;
            let maintenance = path == maintenance_path;
            if !computer.made_before(&metadata) || (maintenance && metadata.len() != 0) {
                return None;
            }
            Some(Candidate {
                path,
                revision: FileRevision::from_metadata(&metadata),
                identity: (metadata.dev(), metadata.ino()),
                maintenance,
            })
        })
        .collect::<Vec<_>>();
    if dead.is_empty() {
        return empty();
    }
    let found_maintenance = dead.iter().any(|candidate| candidate.maintenance);
    // The clock may have been set far ahead since the computer started, as
    // when it started without knowing the time. A lock made in between then
    // looks older than the start, so what runs now is asked too.
    match holder(computer.processes, &common, &dead) {
        Ok(None) => {}
        Ok(Some(pid)) => {
            tracing::info!(
                repository = %common.display(),
                pid,
                "Git lock files from before the computer started were kept: a process may hold them"
            );
            return ClearStep {
                outcome: Outcome::Held(pid),
                maintenance: None,
                maintenance_kept: found_maintenance,
            };
        }
        Err(error) => {
            tracing::warn!(
                repository = %common.display(),
                %error,
                "Git lock files were kept: the running processes cannot be read"
            );
            return ClearStep {
                maintenance_kept: found_maintenance,
                ..empty()
            };
        }
    }
    let mut removed = Vec::new();
    let mut pending_maintenance = None;
    let mut maintenance_kept = false;
    for candidate in dead {
        if candidate.maintenance {
            match verify_candidate(computer, &candidate) {
                Ok(_) => {
                    pending_maintenance = Some(PendingMaintenance {
                        common: common.clone(),
                        lock: candidate,
                    });
                }
                Err(error) => {
                    maintenance_kept = error.kind() != NEVER_REMOVED;
                    tracing::warn!(
                        path = %candidate.path.display(),
                        %error,
                        "a Git maintenance lock from before the computer started was kept"
                    );
                }
            }
            continue;
        }
        match remove(computer, &candidate) {
            Ok(()) => {
                tracing::info!(
                    path = %candidate.path.display(),
                    "removed a Git lock file from before the computer started"
                );
                removed.push(candidate.path);
            }
            Err(error) => {
                tracing::warn!(
                    path = %candidate.path.display(),
                    %error,
                    "a Git lock file from before the computer started was kept"
                );
            }
        }
    }
    ClearStep {
        outcome: Outcome::Removed(removed),
        maintenance_kept,
        maintenance: pending_maintenance,
    }
}

/// Packs the repository without pruning unreachable commits while the dead
/// `objects/maintenance.lock` still holds off Git's automatic maintenance, then
/// re-verifies and removes the lock only once packing succeeds. A repository
/// that was `packed` for this lock lately, or couldn't be, is not packed again.
fn finish_maintenance(
    computer: &Computer<'_>,
    packed: &Packed,
    pending: &PendingMaintenance,
    pack: impl FnOnce(&Path) -> io::Result<()>,
) -> MaintenanceOutcome {
    let succeeded = packed.lately(pending).unwrap_or_else(|| {
        let at = SystemTime::now();
        // A clock set far ahead makes this attempt look old, so that the next
        // scan packs again by the right time.
        let result = (computer.clocks)().and_then(|before| {
            pack(&pending.common)?;
            (computer.clocks)()?.refuse_set_since(&before)
        });
        if let Err(error) = &result {
            tracing::warn!(
                repository = %pending.common.display(),
                path = %pending.lock.path.display(),
                %error,
                "could not pack a repository before removing its dead Git maintenance lock; the lock was kept"
            );
        }
        let attempt = Attempt {
            lock: pending.lock.revision,
            at,
            succeeded: result.is_ok(),
        };
        packed.entries().insert(pending.common.clone(), attempt);
        result.is_ok()
    });
    if !succeeded {
        return MaintenanceOutcome::Kept;
    }
    let outcome = remove_packed(computer, pending);
    if outcome == MaintenanceOutcome::Removed {
        packed.entries().remove(&pending.common);
    }
    outcome
}

/// Removes the maintenance lock of a repository that was packed for it, unless a
/// process may hold it by now.
fn remove_packed(computer: &Computer<'_>, pending: &PendingMaintenance) -> MaintenanceOutcome {
    match holder(
        computer.processes,
        &pending.common,
        std::slice::from_ref(&pending.lock),
    ) {
        Ok(None) => {}
        Ok(Some(pid)) => {
            tracing::info!(
                repository = %pending.common.display(),
                pid,
                "a Git maintenance lock from before the computer started was kept after packing: a process may hold it"
            );
            return MaintenanceOutcome::Held(pid);
        }
        Err(error) => {
            tracing::warn!(
                repository = %pending.common.display(),
                %error,
                "a Git maintenance lock was kept after packing: the running processes cannot be read"
            );
            return MaintenanceOutcome::Kept;
        }
    }
    match remove(computer, &pending.lock) {
        Ok(()) => {
            tracing::info!(
                path = %pending.lock.path.display(),
                "removed a dead Git maintenance lock after packing the repository without pruning"
            );
            MaintenanceOutcome::Removed
        }
        Err(error) => {
            tracing::warn!(
                path = %pending.lock.path.display(),
                %error,
                "a Git maintenance lock from before the computer started was kept after packing"
            );
            MaintenanceOutcome::Kept
        }
    }
}

/// Packs `common` with `repack`, which keeps the unreachable objects, if it has
/// all its objects itself and the disk has the room for the second copy that
/// writes. One that fails or is cancelled leaves none of it behind. It succeeds
/// only once no loose object is older than the packing.
fn pack_without_pruning(
    computer: &Computer<'_>,
    common: &Path,
    cancellation: &CancellationToken,
    repack: impl Fn(&Path, &CancellationToken) -> io::Result<()>,
) -> io::Result<()> {
    let objects = common.join("objects");
    refuse_borrowed(&objects)?;
    let packs = objects.join("pack");
    let before = partial_packs(&packs)?;
    let began = SystemTime::now();
    let pack = || {
        require_room(computer, &objects, &packs, cancellation)?;
        repack(common, cancellation)?;
        older_loose_object(&objects, began)
    };
    // Git before 2.50 packs loose objects that nothing names only where there
    // is a pack already, which the first run makes.
    let result = pack()
        .and_then(|left| left.map_or(Ok(None), |_| pack()))
        .and_then(|left| match left {
            None => Ok(()),
            Some(object) => Err(io::Error::other(format!(
                "Git left {} out of the pack, and may delete it",
                object.display()
            ))),
        });
    if result.is_err() {
        for attempt in 1..=CLEANUPS {
            match remove_partial_packs(computer, common, &packs, &before) {
                Ok(()) => break,
                Err(error) if attempt == CLEANUPS => {
                    tracing::warn!(
                        repository = %common.display(),
                        %error,
                        "what an unfinished Git repack wrote was kept"
                    );
                    break;
                }
                Err(_) => std::thread::sleep(CLEANUP_PAUSE),
            }
        }
    }
    result
}

/// Refuses a disk without the room for a second copy of `objects`.
fn require_room(
    computer: &Computer<'_>,
    objects: &Path,
    packs: &Path,
    cancellation: &CancellationToken,
) -> io::Result<()> {
    let needed = size_of(objects, cancellation)?.saturating_add(RESERVE);
    let free = (computer.free_space)(packs)?;
    if free < needed {
        return Err(io::Error::other(format!(
            "the disk has too little room: it takes {} MB and {} MB are free",
            needed.div_ceil(1_000_000),
            free / 1_000_000
        )));
    }
    Ok(())
}

/// A loose object last written before `began`, if there is one. What a crash
/// left half-written beside them has another name and is no object.
fn older_loose_object(objects: &Path, began: SystemTime) -> io::Result<Option<PathBuf>> {
    let gone = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let hex = |name: &OsStr| {
        name.as_encoded_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    for first in 0..=u8::MAX {
        let directory = objects.join(format!("{first:02x}"));
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            // The rest of a SHA-1 or a SHA-256 name.
            if !matches!(name.len(), 38 | 62) || !hex(&name) {
                continue;
            }
            match entry.metadata().and_then(|metadata| metadata.modified()) {
                Ok(written) if written < began => return Ok(Some(entry.path())),
                Ok(_) => {}
                // Another Git command packed it meanwhile.
                Err(error) if gone(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(None)
}

/// Refuses a repository that borrows objects from another. Packing would leave
/// out those that the other has too and delete this one's own copy, and nothing
/// tells the other to keep its copy when it prunes.
fn refuse_borrowed(objects: &Path) -> io::Result<()> {
    match fs::symlink_metadata(objects.join("info/alternates")) {
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => Ok(()),
        Ok(_) => Err(io::Error::other(
            "it borrows objects from another repository (objects/info/alternates)",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The bytes of every file in `directory`, which may hold no link: what is
/// behind one can be on another disk.
fn size_of(directory: &Path, cancellation: &CancellationToken) -> io::Result<u64> {
    let gone = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let mut size = 0u64;
    let mut directories = vec![directory.to_owned()];
    while let Some(directory) = directories.pop() {
        if cancellation.is_cancelled() {
            return Err(io::Error::other("it was cancelled"));
        }
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_symlink() {
                return Err(io::Error::other(format!(
                    "{} is a link",
                    entry.path().display()
                )));
            }
            if metadata.is_dir() {
                directories.push(entry.path());
            } else {
                size = size.saturating_add(metadata.len());
            }
        }
    }
    Ok(size)
}

/// The names in `packs` of what Git has yet to finish writing.
fn partial_packs(packs: &Path) -> io::Result<HashSet<OsString>> {
    let mut found = HashSet::new();
    for entry in fs::read_dir(packs)? {
        let name = entry?.file_name();
        if PARTIAL_PACKS
            .iter()
            .any(|prefix| name.as_encoded_bytes().starts_with(prefix.as_bytes()))
        {
            found.insert(name);
        }
    }
    Ok(found)
}

/// Deletes the unfinished files in `packs` that weren't there `before`, all or
/// none: a fetch writes its own under the same names, and closes them before it
/// gives them their last ones. It either still runs in the repository, or left
/// them too.
fn remove_partial_packs(
    computer: &Computer<'_>,
    common: &Path,
    packs: &Path,
    before: &HashSet<OsString>,
) -> io::Result<()> {
    let parent = Root::open(packs)?;
    let uid = crate::daemon::current_uid();
    let partial = partial_packs(packs)?
        .into_iter()
        .filter(|name| !before.contains(name))
        .filter_map(|name| {
            let path = packs.join(name);
            let metadata = fs::symlink_metadata(&path).ok()?;
            (metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == uid).then(|| {
                Candidate {
                    path,
                    revision: FileRevision::from_metadata(&metadata),
                    identity: (metadata.dev(), metadata.ino()),
                    maintenance: false,
                }
            })
        })
        .collect::<Vec<_>>();
    if partial.is_empty() {
        return Ok(());
    }
    if let Some(pid) = holder(computer.processes, common, &partial)? {
        return Err(io::Error::other(format!("process {pid} may be writing it")));
    }
    for file in partial {
        let Some(name) = file.path.file_name() else {
            continue;
        };
        let named =
            fs_safety::metadata_beneath(&parent, Path::new(name)).map_err(io::Error::other)?;
        if FileRevision::from_metadata(&named) != file.revision || !parent.is_current() {
            return Err(io::Error::other("it changed while it was looked at"));
        }
        fs_safety::unlink_within(&parent, name).map_err(io::Error::other)?;
        tracing::info!(path = %file.path.display(), "deleted what an unfinished Git repack wrote");
    }
    Ok(())
}

/// Writes the objects of `common` into one new pack, unreachable ones included,
/// so that Git takes them for just written. It leaves out those in packs marked
/// to be kept, which stay, and any that `common` borrows, which is why
/// [`refuse_borrowed`] comes first. Git before 2.50 also leaves out unreachable
/// loose objects where every pack is marked to be kept, or there is none, and
/// succeeds all the same: [`older_loose_object`] finds those.
fn repack(common: &Path, cancellation: &CancellationToken) -> io::Result<()> {
    let mut command = CommandSpec::new("git")
        .args([OsStr::new("-C"), common.as_os_str()])
        .args([
            "-c",
            "safe.bareRepository=all",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "repack",
            "-a",
            "-d",
            "-l",
            "-k",
            "-n",
            "-q",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_NO_LAZY_FETCH", "1")
        .without_timeout();
    for variable in project_location::GIT_REPOSITORY_ENVIRONMENT
        .into_iter()
        .chain(OBJECT_ENVIRONMENT)
    {
        command = command.env_remove(variable);
    }
    let output = SystemProcessExecutor
        .execute(&command, cancellation)
        .map_err(io::Error::other)?;
    if output.success {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!(
            "git repack failed: {}",
            stderr.trim()
        )))
    }
}

impl Computer<'_> {
    /// Whether nothing running can have made this lock. Its change time says
    /// so too, which no program can set.
    fn made_before(&self, metadata: &fs::Metadata) -> bool {
        let Some(limit) = self.started.checked_sub(MARGIN) else {
            return false;
        };
        let before = |seconds: i64, nanos: i64| {
            let Ok(seconds) = u64::try_from(seconds) else {
                return false;
            };
            let Ok(nanos) = u32::try_from(nanos) else {
                return false;
            };
            Duration::from_secs(seconds)
                .checked_add(Duration::from_nanos(nanos.into()))
                .and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since))
                .is_some_and(|at| at < limit)
        };
        metadata.is_file()
            && metadata.nlink() == 1
            && metadata.uid() == crate::daemon::current_uid()
            && before(metadata.mtime(), metadata.mtime_nsec())
            && before(metadata.ctime(), metadata.ctime_nsec())
    }
}

/// Every lock file of the two kinds above that exists in a repository.
fn candidates(common: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut look = |directory: &Path, names: &[&str]| {
        found.extend(
            names
                .iter()
                .map(|name| directory.join(name))
                .filter(|path| fs::symlink_metadata(path).is_ok()),
        );
    };
    look(common, SHARED);
    look(common, PRIVATE);
    if let Ok(worktrees) = fs::read_dir(common.join("worktrees")) {
        for worktree in worktrees.flatten() {
            if worktree.file_type().is_ok_and(|kind| kind.is_dir()) {
                look(&worktree.path(), PRIVATE);
            }
        }
    }
    found
}

/// `objects/maintenance.lock` when `objects` is a real directory (never a
/// symlink) and the lock entry exists.
fn maintenance_candidate(common: &Path) -> Option<PathBuf> {
    if !fs::symlink_metadata(common.join("objects")).is_ok_and(|metadata| metadata.is_dir()) {
        return None;
    }
    let path = common.join(MAINTENANCE_LOCK);
    fs::symlink_metadata(&path).is_ok().then_some(path)
}

/// Every lock file on a single branch or another reference.
fn on_branches(common: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut directories = vec![common.join("refs")];
    let mut left = MOST_REFERENCES;
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if left == 0 {
                return found;
            }
            left -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_file()
                // Git allows no branch or tag a name that ends so.
                && entry.path().extension() == Some(OsStr::new("lock"))
            {
                found.push(entry.path());
            }
        }
    }
    found
}

fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// A process that has one of `locks` open, or a Git command that may be
/// working in the repository. Git closes a lock it has written and keeps it
/// until it is done, so an open file alone is not enough to go by.
///
/// Only this user's processes count: the locks are this user's, so nobody
/// else's process made them.
fn holder(processes: &Path, common: &Path, locks: &[Candidate]) -> io::Result<Option<u32>> {
    let uid = crate::daemon::current_uid();
    for entry in fs::read_dir(processes)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        // A process that has ended since holds nothing.
        match entry.metadata() {
            Ok(metadata) if metadata.uid() == uid => {}
            Ok(_) => continue,
            Err(error) if is_gone(&error) => continue,
            Err(_) => return Ok(Some(pid)),
        }
        let name = match fs::read(process.join("comm")) {
            Ok(name) => name,
            Err(error) if is_gone(&error) => continue,
            Err(_) => return Ok(Some(pid)),
        };
        let git_process = is_git(&name);
        if git_process {
            match fs::read_link(process.join("cwd")) {
                Ok(directory) if !works_elsewhere(&directory, common) => return Ok(Some(pid)),
                Ok(_) => {}
                Err(error) if is_gone(&error) => continue,
                Err(_) => return Ok(Some(pid)),
            }
        }
        let descriptors = match fs::read_dir(process.join("fd")) {
            Ok(descriptors) => descriptors,
            Err(error) if is_gone(&error) => continue,
            // Non-dumpable system daemons owned by this user (such as
            // `(sd-pam)` or `sshd-session`) refuse `/proc/<pid>/fd`; a Git
            // process with an unreadable descriptor table still fails closed.
            Err(error) if !git_process && error.kind() == io::ErrorKind::PermissionDenied => {
                continue;
            }
            Err(_) => return Ok(Some(pid)),
        };
        for descriptor in descriptors {
            let descriptor = match descriptor {
                Ok(descriptor) => descriptor,
                Err(error) if is_gone(&error) => continue,
                Err(_) => return Ok(Some(pid)),
            };
            let path = descriptor.path();
            let Ok(target) = fs::read_link(&path) else {
                continue;
            };
            // Only a file of a lock's name is looked at itself: asking about
            // one on a disk that doesn't answer never returns.
            let holds = locks.iter().any(|lock| {
                lock.path == target
                    || lock.path.file_name() == target.file_name()
                        && fs::metadata(&path)
                            .is_ok_and(|metadata| lock.identity == (metadata.dev(), metadata.ino()))
            });
            if holds {
                return Ok(Some(pid));
            }
        }
    }
    Ok(None)
}

/// Whether a process of this name is Git, and not one of the many programs
/// named after it. A password helper stays for hours and touches no
/// repository; the system cuts its name to 15 bytes.
fn is_git(name: &[u8]) -> bool {
    let name = name.trim_ascii_end();
    name == b"git" || name.starts_with(b"git-") && !name.starts_with(b"git-credential-")
}

/// Whether a Git command in `directory` works in another repository than the
/// one at `common`. In no repository at all, it was told which one to use.
fn works_elsewhere(directory: &Path, common: &Path) -> bool {
    !directory.starts_with(common)
        && directory
            .ancestors()
            .find_map(project_location::git_directories)
            .is_some_and(|found| found.common != common)
}

struct VerifiedLock {
    parent: Root,
    name: OsString,
    /// Held open so the exclusive `flock` stays held until after `unlink_within`.
    _file: fs::File,
}

/// Verifies every safety invariant on `candidate` right before removal (or
/// before starting a non-pruning repack): pinned parent without symlink
/// traversal, local disk, exclusive non-blocking flock, unchanged file
/// identity, pre-boot timestamps, emptiness for `objects/maintenance.lock`,
/// and current parent directory.
fn verify_candidate(computer: &Computer<'_>, candidate: &Candidate) -> io::Result<VerifiedLock> {
    let changed = || io::Error::other("it changed while it was looked at");
    let (Some(parent), Some(name)) = (
        candidate.path.parent(),
        candidate.path.file_name().map(OsString::from),
    ) else {
        return Err(changed());
    };
    let parent = Root::open(parent)?;
    let file = fs_safety::open_beneath(&parent, Path::new(&name)).map_err(io::Error::other)?;
    if !(computer.local_disk)(&file)? {
        return Err(io::Error::new(
            NEVER_REMOVED,
            "it may be on another computer's disk, so that one may hold it",
        ));
    }
    // Two daemons can find the same lock. Whoever removes it holds this for
    // as long as its name is checked and removed, so the other never removes
    // the lock that a Git command makes under that name right afterwards.
    // SAFETY: the descriptor is open for the whole call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    if let Some(hook) = computer.before_verify {
        hook(&candidate.path);
    }
    let opened = FileRevision::of(&file)?;
    let named = fs_safety::metadata_beneath(&parent, Path::new(&name)).map_err(io::Error::other)?;
    if opened != candidate.revision
        || opened != FileRevision::from_metadata(&named)
        || !computer.made_before(&named)
        || (candidate.maintenance && named.len() != 0)
        || !parent.is_current()
    {
        return Err(changed());
    }
    Ok(VerifiedLock {
        parent,
        name,
        _file: file,
    })
}

/// Removes the lock `candidate` if it is still the same file from before the
/// computer started.
fn remove(computer: &Computer<'_>, candidate: &Candidate) -> io::Result<()> {
    let verified = verify_candidate(computer, candidate)?;
    fs_safety::unlink_within(&verified.parent, &verified.name).map_err(io::Error::other)
}

/// Whether `file` is on a file system of this computer. One not known to be is
/// taken to be another's. A computer that serves its own disk to others can't
/// tell that one of them holds a lock there.
fn on_local_disk(file: &fs::File) -> io::Result<bool> {
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is held open, and stats is writable.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs initialized the struct on success.
    let kind = unsafe { stats.assume_init() }.f_type as u64;
    Ok(is_local_filesystem_magic(kind))
}

fn is_local_filesystem_magic(magic: u64) -> bool {
    const F2FS: u64 = 0xF2F5_2010;
    const ZFS: u64 = 0x2FC1_2FC1;
    const BCACHEFS: u64 = 0xCA45_1A4E;
    [
        libc::BTRFS_SUPER_MAGIC as u64,
        libc::EXT4_SUPER_MAGIC as u64,
        libc::XFS_SUPER_MAGIC as u64,
        libc::TMPFS_MAGIC as u64,
        F2FS,
        ZFS,
        BCACHEFS,
    ]
    .contains(&magic)
}

fn is_procfs(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is held open, and stats is writable.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: fstatfs initialized the struct on success.
    unsafe { stats.assume_init() }.f_type as u64 == libc::PROC_SUPER_MAGIC as u64
}

#[cfg(test)]
mod tests;
