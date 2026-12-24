//! Deletes finished worktrees, for a person who allowed it in Settings.
//!
//! Nobody looks at a list first, so this deletes only what the board and Git
//! both say is finished: its pull request merged at the very commit checked
//! out, the work is in the default branch, and nobody touched it for
//! [`UNTOUCHED`]. Whatever is less certain stays, and so does anything a pane,
//! a stopped agent or an automation would come back to. The removal itself is
//! the one `cagents work rm --landed` makes, except that Git is not told to
//! force it, and the branch always stays.
//!
//! The setting is read again before each deletion, so turning it off stops
//! the next one.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use super::{Handle, removal};
use crate::{
    host::{
        agent_execution,
        state::{HostLock, SharedHost},
        wake::Wake,
    },
    process::CancellationToken,
    work::{Board, Column, Item, ItemKey, Scope},
};

/// How long the daemon runs before the first look, so what it reopens after a
/// restart is back in its worktrees.
const SETTLE: Duration = Duration::from_secs(10 * 60);
/// How often it looks for finished worktrees, and at the setting.
const LOOK: Duration = Duration::from_secs(10 * 60);
/// How long nothing may have touched a worktree or its pull request.
const UNTOUCHED: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a worktree that stayed is left alone, unless it changes: finding
/// out why reads all of it.
const STAYS: Duration = Duration::from_secs(6 * 60 * 60);
/// The shortest rest after each worktree read or deleted. It rests at least
/// as long as that took, so a long backlog leaves the disk to others.
const REST: Duration = Duration::from_secs(5);

pub(in crate::host) fn start(host: &SharedHost) -> Result<Cleaning, String> {
    let inner = Arc::new(Inner {
        host: Arc::downgrade(host),
        wake: Wake::default(),
        cancellation: CancellationToken::new(),
    });
    let owner = Arc::clone(&inner);
    let thread = std::thread::Builder::new()
        .name("finished-worktrees".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    Ok(Cleaning {
        inner,
        thread: Some(thread),
    })
}

/// Owns the thread. Dropping it lets a deletion under way finish, starts no
/// other and joins the thread.
pub(in crate::host) struct Cleaning {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Cleaning {
    fn drop(&mut self) {
        self.inner.cancellation.cancel();
        self.inner.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    wake: Wake,
    cancellation: CancellationToken,
}

/// A worktree that stayed: the commit and the last activity it had then.
type Stayed = HashMap<PathBuf, (Option<String>, Option<u64>, Instant)>;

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

    fn look(&self, host: &SharedHost, stayed: &mut Stayed) -> Result<(), String> {
        if allowed_in(host)?.is_none() {
            stayed.clear();
            return Ok(());
        }
        let Some(work) = host.services().work() else {
            return Ok(());
        };
        let board = work.glance(host, &Scope::All)?;
        stayed.retain(|path, (_, _, at)| at.elapsed() < STAYS && path.exists());
        // The longest untouched first.
        for item in board.items.iter().rev() {
            // Read for each, since a backlog takes a while.
            let Some(managed) = allowed_in(host)? else {
                return Ok(());
            };
            let now = SystemTime::now();
            let Some(path) = finished(&board, item, &managed, now) else {
                continue;
            };
            let facts = (
                item.head.as_ref().map(|head| head.oid.clone()),
                item.touched_at_unix_ms(),
            );
            if stayed
                .get(&path)
                .is_some_and(|(head, touched, _)| (head, touched) == (&facts.0, &facts.1))
            {
                continue;
            }
            let started = Instant::now();
            let removed = work.remove_finished(host, item, &path, |board, item| {
                match allowed_in(host)? {
                    Some(managed) => finished(board, item, &managed, SystemTime::now())
                        .filter(|now| *now == path)
                        .map(drop)
                        .ok_or_else(|| "it is no longer finished".to_owned()),
                    None => Err("the setting was turned off".to_owned()),
                }
            });
            match removed {
                Ok(removed) => tracing::info!(
                    path = %removed.path.display(),
                    branch = item.branch.as_deref().unwrap_or_default(),
                    "deleted a finished worktree and kept its branch"
                ),
                Err(reason) => {
                    tracing::info!(path = %path.display(), %reason, "a finished worktree stays");
                    stayed.insert(path, (facts.0, facts.1, Instant::now()));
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
fn finished(board: &Board, item: &Item, managed: &str, now: SystemTime) -> Option<PathBuf> {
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
    let untouched = u64::try_from(UNTOUCHED.as_millis()).ok()?;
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
    /// Deletes the worktree of `card`, at `path` with links resolved, if
    /// nothing would be lost by it, or says why it stays. `still` judges the
    /// card as the board has it by then, both before the worktree is read and
    /// once nothing new can start in it.
    fn remove_finished(
        &self,
        host: &SharedHost,
        card: &Item,
        path: &Path,
        still: impl Fn(&Board, &Item) -> Result<(), String>,
    ) -> Result<crate::work::Removed, String> {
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
        let subject = self.subject_of(item)?;
        let plan = self.clearing_plan_of(host, &subject)?;
        if let Some(reason) = plan.stays {
            return Err(reason);
        }
        let inspection = plan.plan.inspection;
        if inspection.branch.is_none() || inspection.branch != subject.item.branch {
            return Err("another branch is checked out in it".into());
        }
        let token = inspection.token.ok_or("it can't be inspected")?;
        self.remove_judged(
            host,
            &subject,
            &crate::work::Removal {
                item: subject.item.label(),
                scope: scope.clone(),
                token,
                keep: crate::work::Keep::Nothing,
                delete_branch: false,
            },
            removal::Care::Unattended(&|| {
                current()?;
                ensure_unused()
            }),
        )
    }
}

#[cfg(test)]
mod tests;
