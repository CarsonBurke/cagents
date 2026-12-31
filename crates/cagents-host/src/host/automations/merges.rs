//! Starting the automations a pull request merging starts. The Work board
//! already follows every open project's worktrees and their pull requests,
//! with or without a window; each time what it read changes, this looks for
//! a worktree whose pull request merged at the commit it is at, and starts
//! each automation that covers its project once for that merge.
//!
//! A merge from before an automation was turned on starts nothing, so turning
//! one on doesn't set it to work on every old worktree. A merge waits, rather
//! than being skipped, while the automation's last run is still going, and
//! an automation takes its merges one run at a time.
//!
//! The runs are the automation's own, started through the broker like any
//! other: they show in its history and stop when it is turned off.
//!
//! The same thread works through the steward queue, whose items the board
//! describes as well; see [`super::steward`]. So are the candidates that a
//! bot can start for once they are new; see [`super::new_candidates`].

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use uuid::Uuid;

use crate::{
    automations::merges::Merge,
    host::model::automation_merges::Listener,
    host::{
        agent_execution,
        state::{HostLock, SharedHost},
        wake::Wake,
    },
};

/// How soon it looks again after a merge couldn't start an automation.
pub(super) const RETRY: Duration = Duration::from_secs(30);
/// How soon it looks again while a merge waits for a run that, ending, wakes
/// it anyway.
pub(super) const BUSY_FALLBACK: Duration = Duration::from_secs(5 * 60);
/// A merge up to this long before an automation was turned on still starts
/// it: GitHub's clock and this computer's may differ a little.
const ARMED_SLACK_MS: u64 = 2 * 60 * 1000;

pub(in crate::host) fn start(host: &SharedHost) -> Result<Watching, String> {
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        watching: AtomicBool::new(true),
        wake: Wake::default(),
        failures: Mutex::default(),
        steward_failures: Mutex::default(),
        candidate_looks: Mutex::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("merge-automations".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.services().set_merge_automations(Some(handle.clone()));
    Ok(Watching {
        handle,
        thread: Some(thread),
    })
}

/// Tells it what the Work board read may have changed. Nothing while no
/// automation waits for that.
pub(in crate::host) fn wake(host: &SharedHost) {
    if let Some(handle) = host
        .services()
        .merge_automations()
        .filter(|handle| handle.0.watching.load(Ordering::Acquire))
    {
        handle.0.wake.notify();
    }
}

/// Tells it the automations may have changed: one turned on, off or edited.
pub(in crate::host) fn automations_changed(host: &SharedHost) {
    if let Some(handle) = host.services().merge_automations() {
        handle.0.wake.notify();
    }
}

/// Tells it that a project's pull requests are known anew, whatever it waits
/// for: one may be of work in the steward queue.
pub(in crate::host) fn listing_changed(host: &SharedHost) {
    automations_changed(host);
}

/// Owns the thread; dropping it stops the thread.
pub(in crate::host) struct Watching {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            host.services()
                .clear_merge_automations_if(|handle| Arc::ptr_eq(&handle.0, &self.handle.0));
        }
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    /// Whether any automation ran on a merge, or an item of the steward queue
    /// waited for one, at the last look; lets the Work board's wakes cost
    /// nothing otherwise.
    watching: AtomicBool,
    wake: Wake,
    /// Why each merge an automation couldn't start for last failed, so a
    /// failure repeated at every look is reported once.
    failures: Mutex<BTreeMap<(Uuid, String), String>>,
    steward_failures: Mutex<super::steward::Failures>,
    candidate_looks: Mutex<super::new_candidates::Looks>,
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
            let next = self.tick_under_control(&host).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not look for merged pull requests to run automations on");
                Some(RETRY)
            });
            drop(host);
            if !self.0.wake.wait(observed, next) {
                return;
            }
        }
    }

    fn tick_under_control(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let control = Arc::clone(host.control_gate());
        // Never wait behind shutdown's writer, which may be joining this
        // thread.
        let Some(control_guard) = control.try_shared() else {
            return Ok(Some(Duration::from_millis(250)));
        };
        // A confirmed update takes no new work; the merge still waits.
        if crate::host::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            return Ok(Some(RETRY));
        }
        // Neither holds the other up.
        let merges = self.tick(host);
        let stewarding = super::steward::tick(
            host,
            &mut self
                .0
                .steward_failures
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        let candidates = super::new_candidates::tick(
            host,
            &mut self
                .0
                .candidate_looks
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        drop(control_guard);
        // Watching when in doubt costs one look.
        let watching = merges.as_ref().map_or(true, |(watching, _)| *watching)
            || stewarding.as_ref().map_or(true, |(watching, _)| *watching)
            || candidates.as_ref().map_or(true, |(watching, _)| *watching);
        self.0.watching.store(watching, Ordering::Release);
        let next = [merges?.1, stewarding?.1, candidates?.1]
            .into_iter()
            .flatten()
            .min();
        Ok(next)
    }

    /// Starts what a merge starts. Answers whether any automation listens for
    /// one, and how soon to look again.
    fn tick(&self, host: &SharedHost) -> Result<(bool, Option<Duration>), String> {
        let registry = agent_execution::registry(host)?;
        let listeners = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .merge_listeners()?;
        self.0
            .failures
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(id, _), _| listeners.iter().any(|listener| listener.id == *id));
        if listeners.is_empty() {
            return Ok((false, None));
        }
        let (Some(work), Some(broker)) = (host.services().work(), host.services().automations())
        else {
            return Ok((true, Some(RETRY)));
        };
        let merges = work.merged_worktrees();
        if merges.is_empty() {
            return Ok((true, None));
        }
        let mut next = None;
        let mut again =
            |after: Duration| next = Some(next.map_or(after, |n: Duration| n.min(after)));
        let mut started_now = BTreeSet::new();
        for listener in &listeners {
            let covered = covered(listener, &merges);
            if covered.is_empty() {
                continue;
            }
            let occurrences: Vec<String> = covered.iter().map(|merge| merge.occurrence()).collect();
            let started = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .merges_started(listener.id, &occurrences)?;
            let mut pending = covered
                .into_iter()
                .filter(|merge| !started.contains(&merge.occurrence()));
            let Some(merge) = pending.next() else {
                continue;
            };
            if listener.busy || started_now.contains(&listener.id) {
                // A run ending wakes this through the automations changing;
                // the slow look is only in case that wake is missed.
                again(BUSY_FALLBACK);
                continue;
            }
            // The rest start once this run is done, which wakes this.
            if pending.next().is_some() {
                again(BUSY_FALLBACK);
            }
            let key = (listener.id, merge.occurrence());
            let outcome = broker.fire_on_merge(listener, merge);
            let mut failures = self.0.failures.lock().unwrap_or_else(|p| p.into_inner());
            match outcome {
                Ok(()) => {
                    started_now.insert(listener.id);
                    failures.remove(&key);
                }
                Err(error) => {
                    again(RETRY);
                    if failures.get(&key) != Some(&error) {
                        tracing::warn!(
                            %error,
                            automation = %listener.id,
                            pull_request = %key.1,
                            "an automation could not start for a merged pull request"
                        );
                        failures.insert(key, error);
                    }
                }
            }
        }
        Ok((true, next))
    }
}

/// The merges that would start `listener`, oldest first: those in a project it
/// covers since it was turned on, each pull request once however many clones
/// have it checked out.
fn covered<'a>(listener: &Listener, merges: &'a [Merge]) -> Vec<&'a Merge> {
    let mut covered: Vec<&Merge> = merges
        .iter()
        .filter(|merge| {
            listener.covers(&merge.project)
                && merge.merged_ms.saturating_add(ARMED_SLACK_MS) >= listener.armed_ms
        })
        .collect();
    covered.sort_by(|a, b| (a.merged_ms, &a.worktree).cmp(&(b.merged_ms, &b.worktree)));
    let mut seen = BTreeSet::new();
    covered.retain(|merge| seen.insert(merge.occurrence()));
    covered
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::automations::PromptScope;

    fn listener(scope: PromptScope, armed_ms: u64) -> Listener {
        Listener {
            id: Uuid::nil(),
            execution_revision: 1,
            trigger: 1,
            repository: "/home".into(),
            scope,
            armed_ms,
            busy: false,
        }
    }

    fn merge(project: &str, number: u64, merged_ms: u64, worktree: &str) -> Merge {
        Merge {
            project: project.into(),
            repository: "me/repo".into(),
            number,
            title: format!("Pull request {number}"),
            url: format!("https://github.com/me/repo/pull/{number}"),
            merged_at: String::new(),
            merged_ms,
            worktree: worktree.into(),
            branch: format!("branch-{number}"),
            uncommitted: None,
        }
    }

    fn numbers(merges: Vec<&Merge>) -> Vec<(u64, &Path)> {
        merges
            .into_iter()
            .map(|merge| (merge.number, merge.worktree.as_path()))
            .collect()
    }

    #[test]
    fn an_automation_takes_its_projects_merges_since_it_was_turned_on_oldest_first() {
        let armed = 10 * ARMED_SLACK_MS;
        let merges = [
            merge("/home", 3, armed + 5, "/home/.worktrees/c"),
            // Within the clocks' slack of turning it on.
            merge("/home", 2, armed - ARMED_SLACK_MS, "/home/.worktrees/b"),
            // Before it was turned on.
            merge("/home", 1, armed - ARMED_SLACK_MS - 1, "/home/.worktrees/a"),
            merge("/other", 4, armed + 1, "/other/.worktrees/d"),
        ];
        assert_eq!(
            numbers(covered(&listener(PromptScope::Project, armed), &merges)),
            [
                (2, Path::new("/home/.worktrees/b")),
                (3, Path::new("/home/.worktrees/c"))
            ]
        );
        assert_eq!(
            numbers(covered(&listener(PromptScope::Everywhere, armed), &merges)),
            [
                (2, Path::new("/home/.worktrees/b")),
                (4, Path::new("/other/.worktrees/d")),
                (3, Path::new("/home/.worktrees/c"))
            ]
        );
    }

    #[test]
    fn a_pull_request_checked_out_in_two_clones_is_one_merge() {
        let merges = [
            merge("/other", 7, 50, "/other/.worktrees/fix"),
            merge("/home", 7, 50, "/home/.worktrees/fix"),
        ];
        assert_eq!(
            numbers(covered(&listener(PromptScope::Everywhere, 0), &merges)),
            [(7, Path::new("/home/.worktrees/fix"))]
        );
    }
}
