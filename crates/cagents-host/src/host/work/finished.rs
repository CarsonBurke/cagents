//! Deletes finished worktrees, for a person who allowed it in Settings.
//!
//! Nobody looks at a list first, so this deletes only what the board and Git
//! both say is finished: its pull request merged at the very commit checked
//! out, the work is in the default branch, and nobody touched it for
//! [`UNTOUCHED`]. Whatever is less certain stays, and so does anything a pane,
//! a stopped agent or an automation would come back to. The removal itself is
//! the one `cagents work rm --landed` makes, except that Git is not told to
//! force it, and the branch always stays. So does a worktree that was ever on
//! a commit nothing else holds. Each deletion is written down first, for a
//! person to look up.
//!
//! The setting is read again before each deletion, so turning it off stops
//! the next one.
mod history;
mod journal;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use super::{
    Handle,
    removal::{self, Stays},
};
use crate::{
    host::{
        agent_execution,
        state::{HostLock, SharedHost},
        wake::Wake,
    },
    process::CancellationToken,
    work::{Board, Column, Item, ItemKey, Scope, Staying, StayingWorktree},
};

/// How long the daemon runs before the first look, so what it reopens after a
/// restart is back in its worktrees.
const SETTLE: Duration = Duration::from_secs(10 * 60);
/// How often it looks for finished worktrees, and at the setting.
const LOOK: Duration = Duration::from_secs(10 * 60);
/// How long nothing may have touched a worktree or its pull request.
const UNTOUCHED: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a worktree that stayed is left alone, unless it changes, when only
/// what uses it was in the way.
const USED: Duration = Duration::from_secs(60 * 60);
/// The same when it holds something that would be lost, or couldn't be read,
/// which takes reading all of it to find out. Each further time doubles it, up
/// to [`STAYS_LONGEST`].
const STAYS: Duration = Duration::from_secs(6 * 60 * 60);
const STAYS_LONGEST: Duration = Duration::from_secs(48 * 60 * 60);
/// The shortest rest after each worktree read or deleted. It rests at least
/// as long as that took, so a long backlog leaves the disk to others.
const REST: Duration = Duration::from_secs(5);

/// `None` where nothing can say that no other program uses a folder: there,
/// nothing is deleted.
pub(in crate::host) fn start(host: &SharedHost) -> Result<Option<Cleaning>, String> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let inner = Arc::new(Inner {
        host: Arc::downgrade(host),
        wake: Wake::default(),
    });
    let owner = Arc::clone(&inner);
    let thread = std::thread::Builder::new()
        .name("finished-worktrees".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    Ok(Some(Cleaning {
        inner,
        thread: Some(thread),
    }))
}

/// Owns the thread. Dropping it lets a deletion that has begun finish, stops
/// anything before that and joins the thread.
pub(in crate::host) struct Cleaning {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Cleaning {
    fn drop(&mut self) {
        // In this order: a look that begins now sees that it is stopped.
        self.inner.wake.stop();
        if let Some(host) = self.inner.host.upgrade() {
            host.unattended_removals().cancel();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    wake: Wake,
}

/// The worktrees that stayed, by their path.
type Stayed = HashMap<PathBuf, Rest>;

/// How long a worktree that stayed is left alone.
struct Rest {
    /// The commit and the last activity it had. Others end the rest.
    facts: Facts,
    since: Instant,
    length: Duration,
    /// Why it stayed.
    reason: String,
}

type Facts = (Option<String>, Option<u64>);

fn facts(item: &Item) -> Facts {
    (
        item.head.as_ref().map(|head| head.oid.clone()),
        item.touched_at_unix_ms(),
    )
}

/// The landed worktrees the last look left, by their path on the board, for a
/// person who wonders why they are there. Nothing here decides a deletion.
/// `None` until a look began.
#[derive(Default)]
pub(super) struct LastLook(Mutex<Option<Vec<(PathBuf, StayingWorktree)>>>);

impl LastLook {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<(PathBuf, StayingWorktree)>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn begins(&self, left: Vec<(PathBuf, StayingWorktree)>) {
        *self.lock() = Some(left);
    }

    fn forget(&self) {
        *self.lock() = None;
    }

    /// Notes that the worktree of `item` stays for `reason`.
    fn stays(&self, item: &Item, reason: &Stays) {
        if let (Some(left), Some(worktree)) = (self.lock().as_mut(), &item.worktree)
            && let Some((_, staying)) = left.iter_mut().find(|(path, _)| *path == worktree.path)
        {
            staying.reason = Some(reason.to_string());
        }
    }

    /// What is left by now. One removed since the look isn't.
    fn left(&self) -> Option<Vec<StayingWorktree>> {
        let left = self.lock().clone()?;
        Some(
            left.into_iter()
                .filter(|(path, _)| path.exists())
                .map(|(_, staying)| staying)
                .collect(),
        )
    }
}

/// The landed worktrees on `board`, with what is known of why they stay
/// before any is read again.
fn left(
    board: &Board,
    managed: &str,
    now: SystemTime,
    stayed: &Stayed,
) -> Vec<(PathBuf, StayingWorktree)> {
    board
        .items
        .iter()
        .filter_map(|item| {
            let reason = match finished(board, item, managed, now) {
                Ok(path) => stayed
                    .get(&path)
                    .filter(|rest| rest.facts == facts(item))
                    .map(|rest| rest.reason.clone()),
                Err(reason) => Some(reason?.to_owned()),
            };
            let staying = StayingWorktree {
                project: item.project.clone(),
                item: item.label(),
                reason,
            };
            Some((item.worktree.as_ref()?.path.clone(), staying))
        })
        .collect()
}

impl Rest {
    /// The rest after `stays`, following `before` if it rested already.
    fn after(stays: &Stays, facts: Facts, before: Option<&Self>, now: Instant) -> Self {
        let length = match stays {
            Stays::Passing(_) => USED,
            Stays::Lasting(_) => before
                .filter(|before| before.facts == facts && before.length >= STAYS)
                .map_or(STAYS, |before| (before.length * 2).min(STAYS_LONGEST)),
        };
        Self {
            facts,
            since: now,
            length,
            reason: stays.to_string(),
        }
    }

    fn lasts(&self, facts: &Facts, now: Instant) -> bool {
        self.facts == *facts && now.duration_since(self.since) < self.length
    }
}

impl From<String> for Stays {
    fn from(reason: String) -> Self {
        Self::Passing(reason)
    }
}

impl From<&str> for Stays {
    fn from(reason: &str) -> Self {
        Self::Passing(reason.to_owned())
    }
}

impl Inner {
    fn run(&self) {
        let mut stayed = Stayed::new();
        let mut wait = SETTLE;
        while self.rest(wait) {
            let Some(host) = self.host.upgrade() else {
                return;
            };
            if let Err(error) = self.look(&host, &mut stayed) {
                tracing::warn!(%error, "could not look for finished worktrees");
            }
            wait = LOOK;
        }
    }

    /// Waits for `time`. False once stopped.
    fn rest(&self, time: Duration) -> bool {
        self.wake
            .generation()
            .is_some_and(|observed| self.wake.wait(observed, Some(time)))
    }

    /// What stops this look, or nothing if it is not to begin.
    fn begin(&self, host: &SharedHost) -> Option<CancellationToken> {
        let cancellation = CancellationToken::new();
        let last = std::mem::replace(&mut *host.unattended_removals(), cancellation.clone());
        // An upgrade or shutdown was refused since the last look: leave the
        // way clear until the next, for whoever asks again.
        (!last.is_cancelled() && self.wake.generation().is_some()).then_some(cancellation)
    }

    fn look(&self, host: &SharedHost, stayed: &mut Stayed) -> Result<(), String> {
        let work = host.services().work();
        let Some(managed) = allowed_in(host)? else {
            stayed.clear();
            if let Some(work) = work {
                work.0.finished.forget();
            }
            return Ok(());
        };
        let Some(cancellation) = self.begin(host) else {
            return Ok(());
        };
        let Some(work) = work else {
            return Ok(());
        };
        let board = work.glance(host, &Scope::All)?;
        stayed.retain(|path, _| path.exists());
        let last = &work.0.finished;
        last.begins(left(&board, &managed, SystemTime::now(), stayed));
        // The longest untouched first.
        for item in board.items.iter().rev() {
            let Ok(path) = finished(&board, item, &managed, SystemTime::now()) else {
                continue;
            };
            let facts = facts(item);
            let started = Instant::now();
            if stayed
                .get(&path)
                .is_some_and(|rest| rest.lasts(&facts, started))
            {
                continue;
            }
            // Asked again for each, since a backlog takes a while.
            if cancellation.is_cancelled() || allowed_in(host)?.is_none() {
                return Ok(());
            }
            let still = |board: &Board, item: &Item| match allowed_in(host)? {
                Some(managed) => match finished(board, item, &managed, SystemTime::now()) {
                    Ok(now) if now == path => Ok(()),
                    Ok(_) | Err(None) => Err("it is no longer finished".to_owned()),
                    Err(Some(reason)) => Err(reason.to_owned()),
                },
                None => Err("the setting was turned off".to_owned()),
            };
            let removed = work.remove_finished(host, item, &path, still, &cancellation);
            match removed {
                Ok(removed) => tracing::info!(
                    path = %removed.path.display(),
                    branch = item.branch.as_deref().unwrap_or_default(),
                    "deleted a finished worktree and kept its branch"
                ),
                Err(_) if cancellation.is_cancelled() => return Ok(()),
                Err(reason) => {
                    tracing::info!(path = %path.display(), %reason, "a finished worktree stays");
                    last.stays(item, &reason);
                    let rest = Rest::after(&reason, facts, stayed.get(&path), Instant::now());
                    stayed.insert(path, rest);
                }
            }
            if !self.rest(started.elapsed().max(REST)) {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// The directory setting for worktrees, if finished ones may be deleted now.
fn allowed_in(host: &SharedHost) -> Result<Option<String>, String> {
    if crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Ok(None);
    }
    crate::instance::settings_path().map_or(Ok(None), |path| {
        crate::settings::finished_worktrees_deleted_in(&path)
    })
}

/// The worktree of `item`, if by what the board says it is finished and lies
/// in the `managed` directory. A pin, a lock or an error reading it keeps it.
/// Otherwise why it stays, or `None` for one that nobody expects to go: its
/// work hasn't landed, or it is no worktree to delete at all.
fn finished(
    board: &Board,
    item: &Item,
    managed: &str,
    now: SystemTime,
) -> Result<PathBuf, Option<&'static str>> {
    let Some(worktree) = &item.worktree else {
        return Err(None);
    };
    if item.derived != Column::Landed || worktree.primary {
        return Err(None);
    }
    let project = board
        .projects
        .iter()
        .find(|project| project.repository == item.project)
        .ok_or("its project is no longer open")?;
    let branch = item
        .branch
        .as_deref()
        .ok_or("no branch is checked out in it")?;
    let kept = [
        (item.pinned, "you pinned its card on the Work board"),
        (worktree.locked, "it is locked"),
        (
            !item.sessions.is_empty(),
            "a terminal or chat is open there",
        ),
        (
            !matches!(item.key, ItemKey::Branch(_)),
            "its branch is checked out in another worktree too",
        ),
        (
            project.is_default_branch(branch),
            "the default branch is checked out in it",
        ),
        (
            item.error.is_some() || project.scan_error.is_some(),
            "Git couldn't read it or its project",
        ),
    ];
    if let Some((_, reason)) = kept.into_iter().find(|(keeps, _)| *keeps) {
        return Err(Some(reason));
    }
    let millis = |time: Duration| u64::try_from(time.as_millis()).ok();
    let touched = item
        .touched_at_unix_ms()
        .ok_or("nothing says when it was last touched")?
        // One made a moment ago for a branch merged long ago is about to be
        // used.
        .max(worktree.created_at_unix_ms.unwrap_or_default());
    now.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(millis)
        .and_then(|now| now.checked_sub(touched))
        .zip(millis(UNTOUCHED))
        .filter(|(age, untouched)| age >= untouched)
        .ok_or("it or its pull request changed within the last day")?;
    // Links are resolved on both sides, so neither can name another place.
    let path = worktree
        .path
        .canonicalize()
        .map_err(|_| "its folder can't be opened")?;
    project
        .root
        .as_ref()
        .and_then(|root| root.join(managed).canonicalize().ok())
        .filter(|managed| path != *managed && path.starts_with(managed))
        .ok_or("it is outside the project's folder for worktrees")?;
    Ok(path)
}

/// Refuses a worktree whose own folder, or an entry right in it, changed
/// within [`UNTOUCHED`]: a build or a tool ran there, though no file Git
/// tracks shows it.
fn untouched_on_disk(path: &Path, now: SystemTime) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("its files can't be read: {error}");
    let recent = |metadata: &std::fs::Metadata| {
        metadata.modified().map(|modified| {
            // A time to come is as recent as one just past.
            now.duration_since(modified)
                .map_or(true, |age| age < UNTOUCHED)
        })
    };
    let mut touched = recent(&std::fs::symlink_metadata(path).map_err(failed)?).map_err(failed)?;
    for entry in std::fs::read_dir(path).map_err(failed)? {
        if touched {
            break;
        }
        let metadata = entry.and_then(|entry| entry.metadata()).map_err(failed)?;
        touched = recent(&metadata).map_err(failed)?;
    }
    if touched {
        return Err("something in it changed within the last day".into());
    }
    Ok(())
}

impl Handle {
    /// Why landed worktrees are still there, as the last look found them.
    pub(in crate::host) fn staying(&self) -> Result<Staying, String> {
        let on = cfg!(target_os = "linux")
            && match crate::instance::settings_path() {
                Some(path) => crate::settings::finished_worktrees_deleted_in(&path)?.is_some(),
                None => false,
            };
        Ok(if on {
            self.0
                .finished
                .left()
                .map_or(Staying::NotLooked, Staying::Left)
        } else {
            Staying::Off
        })
    }

    /// Deletes the worktree of `card`, at `path` with links resolved, if
    /// nothing would be lost by it, or says why it stays. `still` judges the
    /// card as the board has it by then, both before the worktree is read and
    /// once nothing new can start in it.
    pub(super) fn remove_finished(
        &self,
        host: &SharedHost,
        card: &Item,
        path: &Path,
        still: impl Fn(&Board, &Item) -> Result<(), String>,
        cancellation: &CancellationToken,
    ) -> Result<crate::work::Removed, Stays> {
        let scope = Scope::Project(card.project.clone());
        let current = || {
            let board = self.glance(host, &scope)?;
            let item = board
                .items
                .iter()
                .find(|item| item.project == card.project && item.key == card.key)
                .ok_or("it is no longer on the board")?;
            still(&board, item)?;
            Ok::<_, String>(item.clone())
        };
        let recorded = card
            .worktree
            .as_ref()
            .map_or(path, |worktree| worktree.path.as_path());
        let ensure_unused = || {
            untouched_on_disk(path, SystemTime::now())?;
            // On its own connection, so that reading it holds nobody up.
            let connection = agent_execution::registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .execution_connection()?;
            if connection.names_directory(&[path, recorded])? {
                return Err("a pane, an agent or an automation opens in it".to_owned());
            }
            Ok(())
        };
        let item = current()?;
        ensure_unused()?;
        let ensure_held = || history::ensure_held(path, cancellation);
        ensure_held().map_err(Stays::Lasting)?;
        let subject = self.subject_of(item)?;
        let (plan, stays) = self
            .clearing_plan_of(host, &subject, cancellation)
            .map_err(Stays::Lasting)?;
        if let Some(stays) = stays {
            return Err(stays);
        }
        let inspection = plan.inspection;
        if inspection.branch.is_none() || inspection.branch != subject.item.branch {
            return Err("another branch is checked out in it".into());
        }
        let (Some(token), Some(branch), Some(commit)) =
            (inspection.token, inspection.branch, inspection.head)
        else {
            return Err("it can't be inspected".into());
        };
        let written = std::cell::Cell::new(false);
        let removed = self.remove_judged(
            host,
            &subject,
            &crate::work::Removal {
                item: subject.item.label(),
                scope: scope.clone(),
                token,
                keep: crate::work::Keep::Nothing,
                delete_branch: false,
            },
            removal::Care::Unattended {
                allows: &|| {
                    current()?;
                    ensure_unused()
                },
                begins: &|| {
                    ensure_held()?;
                    if cancellation.is_cancelled() {
                        return Err("the daemon is about to stop".into());
                    }
                    journal::deleting(path, &branch, &commit)
                        .map_err(|error| format!("its deletion can't be written down: {error}"))?;
                    written.set(true);
                    Ok(())
                },
                cancellation,
            },
        );
        removed.map_err(|reason| {
            if written.get()
                && let Err(error) = journal::failed(path, &reason)
            {
                tracing::warn!(%error, "could not write that a finished worktree stays");
            }
            Stays::from(reason)
        })
    }
}

#[cfg(test)]
mod tests;
