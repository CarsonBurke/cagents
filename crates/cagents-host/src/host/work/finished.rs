//! Deletes finished worktrees, for a person who allowed it in Settings.
//!
//! Nobody looks at a list first, so this deletes only what the board and Git
//! both say is finished: its pull request merged at the very commit checked
//! out, the work is in the default branch, and nobody touched it for the
//! configured wait period. Whatever is less certain stays, and so does anything a pane,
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
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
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
    work::{Board, Column, Item, ItemKey, Scope},
    worktree_cleanup::{Survey, survey_unless},
};

/// How long the daemon runs before the first look, so what it reopens after a
/// restart is back in its worktrees.
const SETTLE: Duration = Duration::from_secs(10 * 60);
/// How often it looks for finished worktrees, and at the setting.
const LOOK: Duration = Duration::from_secs(10 * 60);
/// Default wait when no other is configured.
#[cfg(test)]
const UNTOUCHED: Duration = Duration::from_secs(
    crate::settings::DEFAULT_DELETE_FINISHED_WORKTREES_AFTER_HOURS as u64 * 60 * 60,
);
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

fn untouched_duration(after_hours: u16) -> Duration {
    Duration::from_secs(u64::from(after_hours) * 60 * 60)
}

/// `None` where nothing can say that no other program uses a folder: there,
/// nothing is deleted.
pub(in crate::host) fn start(host: &SharedHost) -> Result<Option<Cleaning>, String> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let wake = Arc::new(Wake::default());
    host.set_finished_worktrees_wake(Some(Arc::clone(&wake)));
    let inner = Arc::new(Inner {
        host: Arc::downgrade(host),
        wake,
    });
    let owner = Arc::clone(&inner);
    let thread = match std::thread::Builder::new()
        .name("finished-worktrees".into())
        .spawn(move || owner.run())
    {
        Ok(thread) => thread,
        Err(error) => {
            host.set_finished_worktrees_wake(None);
            return Err(error.to_string());
        }
    };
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
            host.set_finished_worktrees_wake(None);
            host.unattended_removals().cancel();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    wake: Arc<Wake>,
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
    /// Whether it stayed for a [`Stays::Lasting`] reason.
    lasting: bool,
}

type Facts = (Option<String>, Option<u64>);

impl Rest {
    /// The rest after `stays`, following `before` if it rested already.
    fn after(
        stays: &Stays,
        facts: Facts,
        before: Option<&Self>,
        now: SystemTime,
        untouched: Duration,
    ) -> Self {
        let length = match stays {
            Stays::Passing(_) => USED,
            // Until then, reading all of it again would find the same.
            Stays::Until(rest) => (*rest).clamp(USED.min(untouched), untouched),
            Stays::Lasting(_) => before
                .filter(|before| before.facts == facts && before.lasting)
                .map_or(STAYS, |before| (before.length * 2).min(STAYS_LONGEST)),
        };
        Self {
            facts,
            since: now,
            length,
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

/// Evicts non-lasting cached entries when the wait period shrinks so
/// worktrees waiting only on time are reconsidered on the next look without
/// re-walking lasting blockers.
fn note_after_hours(stayed: &mut Stayed, last_after_hours: &mut Option<u16>, after_hours: u16) {
    if last_after_hours.is_some_and(|previous| after_hours < previous) {
        stayed.retain(|_, rest| rest.lasting);
    }
    *last_after_hours = Some(after_hours);
}

impl Inner {
    fn run(&self) {
        let mut stayed = Stayed::new();
        let mut last_after_hours = None;
        if !self.rest_full(SETTLE) {
            return;
        }
        loop {
            let Some(observed) = self.wake.generation() else {
                return;
            };
            let Some(host) = self.host.upgrade() else {
                return;
            };
            if let Err(error) = self.look(&host, &mut stayed, &mut last_after_hours) {
                tracing::warn!(%error, "could not look for finished worktrees");
            }
            if !self.wake.wait(observed, Some(LOOK)) {
                return;
            }
        }
    }

    /// Waits for the full `time`, ignoring policy wakes (ending early only when
    /// stopped). Keeps startup settle and per-item disk cooldown intact.
    fn rest_full(&self, time: Duration) -> bool {
        let deadline = Instant::now() + time;
        loop {
            let Some(observed) = self.wake.generation() else {
                return false;
            };
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            if remaining.is_zero() {
                return true;
            }
            if !self.wake.wait(observed, Some(remaining)) {
                return false;
            }
        }
    }

    /// What stops this look, or nothing if it is not to begin.
    fn begin(&self, host: &SharedHost) -> Option<CancellationToken> {
        let cancellation = CancellationToken::new();
        let last = std::mem::replace(&mut *host.unattended_removals(), cancellation.clone());
        // An upgrade or shutdown was refused since the last look: leave the
        // way clear until the next, for whoever asks again.
        (!last.is_cancelled() && self.wake.generation().is_some()).then_some(cancellation)
    }

    fn look(
        &self,
        host: &SharedHost,
        stayed: &mut Stayed,
        last_after_hours: &mut Option<u16>,
    ) -> Result<(), String> {
        let Some(policy) = policy_for(host)? else {
            stayed.clear();
            *last_after_hours = None;
            return Ok(());
        };
        note_after_hours(stayed, last_after_hours, policy.after_hours);
        let Some(cancellation) = self.begin(host) else {
            return Ok(());
        };
        let Some(work) = host.services().work() else {
            return Ok(());
        };
        let board = work.glance(host, &Scope::All)?;
        stayed.retain(|path, _| path.exists());
        // The longest untouched first.
        for item in board.items.iter().rev() {
            // Asked again for each, since a backlog takes a while.
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let Some(current_policy) = policy_for(host)? else {
                stayed.clear();
                *last_after_hours = None;
                return Ok(());
            };
            note_after_hours(stayed, last_after_hours, current_policy.after_hours);
            let untouched = untouched_duration(current_policy.after_hours);
            let Some(path) = finished(
                &board,
                item,
                &current_policy.managed_directory,
                SystemTime::now(),
                untouched,
            ) else {
                continue;
            };
            let facts = (
                item.head.as_ref().map(|head| head.oid.clone()),
                item.touched_at_unix_ms(),
            );
            let started = Instant::now();
            if stayed
                .get(&path)
                .is_some_and(|rest| rest.lasts(&facts, SystemTime::now()))
            {
                continue;
            }
            let still = |board: &Board, item: &Item| match policy_for(host)? {
                Some(policy) => {
                    let untouched = untouched_duration(policy.after_hours);
                    finished(
                        board,
                        item,
                        &policy.managed_directory,
                        SystemTime::now(),
                        untouched,
                    )
                    .filter(|now| *now == path)
                    .map(|_| untouched)
                    .ok_or_else(|| "it is no longer finished".to_owned())
                }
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
                Err(_) if cancellation.is_cancelled() => return Ok(()),
                Err(reason) => {
                    tracing::info!(path = %path.display(), %reason, "a finished worktree stays");
                    let rest = Rest::after(
                        &reason,
                        facts,
                        stayed.get(&path),
                        SystemTime::now(),
                        untouched,
                    );
                    stayed.insert(path, rest);
                }
            }
            if !self.rest_full(started.elapsed().max(REST)) {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// The directory and wait settings for worktrees, if finished ones may be
/// deleted now.
fn policy_for(
    host: &SharedHost,
) -> Result<Option<crate::settings::FinishedWorktreesPolicy>, String> {
    if crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Ok(None);
    }
    crate::instance::settings_path().map_or(Ok(None), |path| {
        crate::settings::finished_worktrees_policy(&path)
    })
}

/// The worktree of `item`, if by what the board says it is finished and lies
/// in the `managed` directory. A pin, a lock or an error reading it keeps it.
fn finished(
    board: &Board,
    item: &Item,
    managed: &str,
    now: SystemTime,
    untouched: Duration,
) -> Option<PathBuf> {
    let worktree = item.worktree.as_ref()?;
    let project = board
        .projects
        .iter()
        .find(|project| project.repository == item.project)?;
    let branch = item.branch.as_deref()?;
    if !matches!(item.key, ItemKey::Branch(_))
        || item.derived != Column::Landed
        || item.pinned
        || item.error.is_some()
        || worktree.primary
        || worktree.locked
        || !item.sessions.is_empty()
        || project.scan_error.is_some()
        || project.is_default_branch(branch)
    {
        return None;
    }
    let now = u64::try_from(now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_millis()).ok()?;
    let untouched = u64::try_from(untouched.as_millis()).ok()?;
    // One made a moment ago for a branch merged long ago is about to be used.
    let touched = item
        .touched_at_unix_ms()?
        .max(worktree.created_at_unix_ms.unwrap_or_default());
    if now.checked_sub(touched)? < untouched {
        return None;
    }
    // Links are resolved on both sides, so neither can name another place.
    let managed = project.root.as_ref()?.join(managed).canonicalize().ok()?;
    let path = worktree.path.canonicalize().ok()?;
    (path != managed && path.starts_with(&managed)).then_some(path)
}

/// What the worktree at `path` holds, if nothing in it, however deep, changed
/// within `untouched`, and nothing was committed or staged there. `admin` is
/// Git's own directory for it.
fn quiet(
    path: &Path,
    admin: &Path,
    now: SystemTime,
    untouched: Duration,
    cancellation: &CancellationToken,
) -> Result<Survey, Stays> {
    let untouched_since = |changed: SystemTime| {
        // A time to come is as recent as one just past.
        let age = now.duration_since(changed).unwrap_or_default();
        if age < untouched {
            return Err(Stays::Until(untouched - age));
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
    /// Deletes the worktree of `card`, at `path` with links resolved, if
    /// nothing would be lost by it and it was left alone for the wait duration
    /// `still` returns, or says why it stays. `still` judges the card as the
    /// board has it by then, both before the worktree is read and once nothing
    /// new can start in it.
    pub(super) fn remove_finished(
        &self,
        host: &SharedHost,
        card: &Item,
        path: &Path,
        now: SystemTime,
        still: impl Fn(&Board, &Item) -> Result<Duration, String>,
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
            let untouched = still(&board, item)?;
            Ok::<_, String>((item.clone(), untouched))
        };
        let recorded = card
            .worktree
            .as_ref()
            .map_or(path, |worktree| worktree.path.as_path());
        let ensure_unnamed = || {
            // On its own readonly snapshot, so that reading it holds nobody up.
            let model_path = agent_execution::registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .path()
                .to_owned();
            if crate::host::model::ReadonlyRegistry::read_snapshot(&model_path, |snapshot| {
                snapshot.names_directory(&[path, recorded])
            })? {
                return Err("a pane, an agent or an automation opens in it".to_owned());
            }
            Ok(())
        };
        let untouched_check = |untouched: Duration| -> Result<Survey, Stays> {
            let git = crate::project_location::git_directories(path)
                .ok_or("Git's record of it can't be found")?;
            quiet(path, &git.private, now, untouched, cancellation)
        };
        let (item, initial_untouched) = current()?;
        ensure_unnamed()?;
        // Whatever runs in it may run for days, so this comes before anything
        // that reads all of the worktree.
        ensure_removable_now(host, path)?;
        let ensure_held = || history::ensure_held(path, cancellation);
        ensure_held().map_err(Stays::Lasting)?;
        let subject = self.subject_of(item)?;
        untouched_check(initial_untouched)?;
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
                    let (_, fresh_untouched) = current()?;
                    ensure_unnamed()?;
                    let found =
                        untouched_check(fresh_untouched).map_err(|stays| stays.to_string())?;
                    // Reading it can take long enough for a person to pin it
                    // or to save an automation that opens there.
                    let (_, after_untouched) = current()?;
                    if after_untouched > fresh_untouched {
                        return Err("the wait before deleting was lengthened".into());
                    }
                    ensure_unnamed()?;
                    Ok(found)
                },
                verified: &|| {
                    ensure_held()?;
                    if cancellation.is_cancelled() {
                        return Err("the daemon is about to stop".into());
                    }
                    Ok(())
                },
                before_decide: &|| {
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
mod tests;
