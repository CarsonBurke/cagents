//! Deletes finished worktrees, for a person who allowed it in Settings.
//!
//! Nobody looks at a list first, so this deletes only what the board and Git
//! both say is finished: its pull request merged at the very commit checked
//! out, the work is in the default branch, and nobody touched it for
//! [`UNTOUCHED`]. Whatever is less certain stays, and so does anything a pane,
//! a stopped agent or an automation would come back to. The removal itself is
//! the one `cagents work rm --landed` makes, except that Git is not told to
//! force it, the branch always stays, and a snapshot [records](removal::record)
//! what went. One that a person brought back from it stays, too, and so does a
//! worktree that was ever on a commit nothing else holds. Each deletion is
//! written down first, for a person to look up.
//!
//! The setting is read again before each deletion, so turning it off stops
//! the next one.
mod history;
pub(super) mod journal;

use std::{
    collections::HashMap,
    fs, io,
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
        worktree_removal::ensure_removable_now,
    },
    process::CancellationToken,
    work::{Board, Column, Item, ItemKey, Scope, Staying, StayingWorktree},
    worktree_cleanup::{Survey, survey_unless},
};

/// How long the daemon runs before the first look, so what it reopens after a
/// restart is back in its worktrees.
const SETTLE: Duration = Duration::from_secs(10 * 60);
/// How often it looks for finished worktrees, and at the setting.
const LOOK: Duration = Duration::from_secs(10 * 60);
/// How long nothing may have touched a worktree, all the way down, or its pull
/// request.
const UNTOUCHED: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a worktree that stayed is left alone, unless it changes, when only
/// what uses it was in the way, which is quick to find out.
const USED: Duration = Duration::from_secs(60 * 60);
/// The same when it holds something that would be lost, or couldn't be read or
/// removed, which takes reading all of it to find out. Each further time
/// doubles it, up to [`STAYS_LONGEST`].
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
    /// By the clock on the wall, which goes on while the computer sleeps.
    since: SystemTime,
    length: Duration,
    /// Why it stayed, as [`fact`] puts it.
    reason: String,
    /// Whether it stayed for a [`Stays::Lasting`] reason.
    lasting: bool,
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
    fn stays(&self, item: &Item, reason: &str) {
        if let (Some(left), Some(worktree)) = (self.lock().as_mut(), &item.worktree)
            && let Some((_, staying)) = left.iter_mut().find(|(path, _)| *path == worktree.path)
        {
            staying.reason = Some(reason.to_owned());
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

/// What `reason` says besides its advice. Removal words its refusals for
/// somebody who just asked for one, and here nobody did.
fn fact(reason: &str) -> String {
    const SENTENCES: [&str; 8] = [
        "Close it",
        "Finish or cancel it",
        "If that doesn't help",
        "Move it elsewhere",
        "Nothing was deleted",
        "Try again",
        "Unlock it",
        "Wait for",
    ];
    const CLAUSES: [&str; 5] = [
        "cancel it first",
        "close it and retry",
        "remove it with Git",
        "retry shortly",
        "wait and retry",
    ];
    let reason = reason.replace(removal::CHANGED, "it changed while it was being checked");
    let facts: Vec<&str> = reason
        .split(". ")
        .filter(|sentence| !SENTENCES.iter().any(|advice| sentence.starts_with(advice)))
        .map(|sentence| match sentence.rsplit_once("; ") {
            Some((fact, advice)) if CLAUSES.contains(&advice.trim_end_matches('.')) => fact,
            _ => sentence,
        })
        .collect();
    if facts.is_empty() {
        return reason;
    }
    facts.join(". ")
}

impl Rest {
    /// The rest after `stays`, following `before` if it rested already.
    fn after(stays: &Stays, facts: Facts, before: Option<&Self>, now: SystemTime) -> Self {
        let length = match stays {
            Stays::Passing(_) => USED,
            // Until then, reading all of it again would find the same.
            Stays::Until(rest) => (*rest).clamp(USED, UNTOUCHED),
            Stays::Lasting(_) => before
                .filter(|before| before.facts == facts && before.lasting)
                .map_or(STAYS, |before| (before.length * 2).min(STAYS_LONGEST)),
        };
        Self {
            facts,
            since: now,
            length,
            reason: fact(&stays.to_string()),
            lasting: matches!(stays, Stays::Lasting(_)),
        }
    }

    fn lasts(&self, facts: &Facts, now: SystemTime) -> bool {
        // A clock set back ends it, rather than draw it out.
        self.facts == *facts
            && now
                .duration_since(self.since)
                .is_ok_and(|rested| rested < self.length)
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
        // Whatever the setting says by now, the last look still tells why.
        if paused(host) {
            return Ok(());
        }
        let work = host.services().work();
        let managed = setting()?;
        if managed.is_none() {
            stayed.clear();
            if let Some(work) = &work {
                work.0.finished.forget();
            }
        }
        let Some(cancellation) = self.begin(host) else {
            return Ok(());
        };
        let Some(work) = work else {
            return Ok(());
        };
        // Also with the setting off, as it may have been turned off since. It
        // deletes nothing.
        work.settle_finished(host, &cancellation)?;
        let Some(managed) = managed else {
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
                .is_some_and(|rest| rest.lasts(&facts, SystemTime::now()))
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
            let removed =
                work.remove_finished(host, item, &path, SystemTime::now(), still, &cancellation);
            match removed {
                Ok(removed) => tracing::info!(
                    path = %removed.path.display(),
                    branch = item.branch.as_deref().unwrap_or_default(),
                    snapshot = removed.snapshot.as_ref().map(|snapshot| snapshot.refname.as_str()),
                    "deleted a finished worktree and kept its branch"
                ),
                // It was stopped, which says nothing about the worktree.
                Err(_) if cancellation.is_cancelled() || allowed_in(host)?.is_none() => {
                    return Ok(());
                }
                Err(reason) => {
                    tracing::info!(path = %path.display(), %reason, "a finished worktree stays");
                    let rest = Rest::after(&reason, facts, stayed.get(&path), SystemTime::now());
                    last.stays(item, &rest.reason);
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

/// Whether the daemon begins nothing now: it stops, or gives way to an update.
fn paused(host: &SharedHost) -> bool {
    crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
}

/// The directory setting for worktrees, if finished ones may be deleted now.
fn allowed_in(host: &SharedHost) -> Result<Option<String>, String> {
    if paused(host) {
        return Ok(None);
    }
    setting()
}

/// The directory setting for worktrees, if the settings file says that
/// finished ones are to be deleted.
fn setting() -> Result<Option<String>, String> {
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
        .ok_or(Some("its project is no longer open"))?;
    let branch = item
        .branch
        .as_deref()
        .ok_or(Some("no branch is checked out in it"))?;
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
        .ok_or(Some("nothing says when it was last touched"))?
        // One made a moment ago for a branch merged long ago is about to be
        // used.
        .max(worktree.created_at_unix_ms.unwrap_or_default());
    now.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(millis)
        .and_then(|now| now.checked_sub(touched))
        .zip(millis(UNTOUCHED))
        .filter(|(age, untouched)| age >= untouched)
        .ok_or(Some("it or its pull request changed within the last day"))?;
    // Links are resolved on both sides, so neither can name another place.
    let path = worktree
        .path
        .canonicalize()
        .map_err(|_| Some("its folder can't be opened"))?;
    project
        .root
        .as_ref()
        .and_then(|root| root.join(managed).canonicalize().ok())
        .filter(|managed| path != *managed && path.starts_with(managed))
        .ok_or(Some("it is outside the project's folder for worktrees"))?;
    Ok(path)
}

/// What the worktree at `path` holds, if nothing in it, however deep, changed
/// within [`UNTOUCHED`], and nothing was committed or staged there. `admin` is
/// Git's own directory for it.
fn quiet(
    path: &Path,
    admin: &Path,
    now: SystemTime,
    cancellation: &CancellationToken,
) -> Result<Survey, Stays> {
    let untouched_since = |changed: SystemTime| {
        // A time to come is as recent as one just past.
        let age = now.duration_since(changed).unwrap_or_default();
        if age < UNTOUCHED {
            return Err(Stays::Until(UNTOUCHED - age));
        }
        Ok(())
    };
    // Reading all of a worktree takes longest, so it comes last.
    let used = last_git_use(admin)
        .map_err(|error| Stays::Lasting(format!("Git's record of it can't be read: {error}")))?;
    untouched_since(used)?;
    let survey = survey_unless(path, now, cancellation).map_err(Stays::Lasting)?;
    untouched_since(survey.newest())?;
    Ok(survey)
}

/// When a commit, a checkout or staging last wrote in `admin`.
fn last_git_use(admin: &Path) -> io::Result<SystemTime> {
    let mut last = fs::metadata(admin.join("HEAD"))?.modified()?;
    // A commit may give the log any time it likes, but not the file its
    // message was in.
    for name in ["index", "COMMIT_EDITMSG"] {
        if let Some(metadata) = existing(fs::metadata(admin.join(name)))? {
            last = last.max(metadata.modified()?);
        }
    }
    // Not when the log itself was written: `git gc` does that to idle ones.
    if let Some(log) = existing(fs::read(admin.join("logs/HEAD")))?
        && let Some(logged) = last_logged(&log)?
    {
        last = last.max(logged);
    }
    Ok(last)
}

fn existing<T>(read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

/// The time of the last entry in a `log` of Git's, if it has any.
fn last_logged(log: &[u8]) -> io::Result<Option<SystemTime>> {
    let mut entries = log.trim_ascii_end().rsplit(|byte| *byte == b'\n');
    let Some(entry) = entries.next().filter(|entry| !entry.is_empty()) else {
        return Ok(None);
    };
    // The time follows the address, and only that ends in a `>`.
    entry
        .iter()
        .position(|byte| *byte == b'>')
        .and_then(|end| {
            let time = entry[end + 1..].trim_ascii_start();
            let seconds = time.split(|byte| *byte == b' ').next()?;
            let seconds = std::str::from_utf8(seconds).ok()?.parse().ok()?;
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
        })
        .map(Some)
        .ok_or_else(|| io::Error::other("the last entry in its log makes no sense"))
}

impl Handle {
    /// Why landed worktrees are still there, as the last look found them.
    pub(in crate::host) fn staying(&self) -> Result<Staying, String> {
        let on = cfg!(target_os = "linux") && setting()?.is_some();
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
    /// nothing would be lost by it and it was left alone for [`UNTOUCHED`]
    /// before `now`, or says why it stays. `still` judges the card as the
    /// board has it by then, both before the worktree is read and once nothing
    /// new can start in it.
    pub(super) fn remove_finished(
        &self,
        host: &SharedHost,
        card: &Item,
        path: &Path,
        now: SystemTime,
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
        let ensure_unnamed = || {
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
        let untouched = || -> Result<Survey, Stays> {
            let git = crate::project_location::git_directories(path)
                .ok_or("Git's record of it can't be found")?;
            quiet(path, &git.private, now, cancellation)
        };
        let item = current()?;
        ensure_unnamed()?;
        // Whatever runs in it may run for days, so this comes before anything
        // that reads all of the worktree.
        ensure_removable_now(host, path)?;
        let head = item.head.as_ref().map(|head| head.oid.as_str());
        removal::record::ensure_deletable(&card.project, path, head, cancellation)
            .map_err(Stays::Lasting)?;
        let ensure_held = || history::ensure_held(path, cancellation);
        ensure_held().map_err(Stays::Lasting)?;
        let subject = self.subject_of(item)?;
        untouched()?;
        let (plan, stays) = self
            .clearing_plan_of(host, &subject, cancellation)
            .map_err(Stays::Lasting)?;
        if let Some(stays) = stays {
            return Err(stays);
        }
        let inspection = plan.inspection;
        // A person who asks for this sees the list. Here nobody does.
        if let Some(reason) = removal::handmade(path, &inspection, cancellation) {
            return Err(Stays::Lasting(reason));
        }
        if inspection.branch.is_none() || inspection.branch != subject.item.branch {
            return Err(Stays::Lasting("another branch is checked out in it".into()));
        }
        let (Some(token), Some(branch), Some(commit)) =
            (inspection.token, inspection.branch, inspection.head)
        else {
            return Err(Stays::Lasting("it can't be inspected".into()));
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
                    ensure_unnamed()?;
                    let found = untouched().map_err(|stays| stays.to_string())?;
                    // Reading it can take long enough for a person to pin it
                    // or to save an automation that opens there.
                    current()?;
                    ensure_unnamed()?;
                    Ok(found)
                },
                begins: &|| {
                    ensure_held()?;
                    if cancellation.is_cancelled() {
                        return Err("the daemon is about to stop".into());
                    }
                    // Part of it may be there even if this fails.
                    written.set(true);
                    journal::deleting(path, &branch, &commit)
                        .map_err(|error| format!("its deletion can't be written down: {error}"))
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
            // By now all of it has been read, more than once.
            Stays::Lasting(reason)
        })
    }
}

#[cfg(test)]
pub(super) mod tests;
