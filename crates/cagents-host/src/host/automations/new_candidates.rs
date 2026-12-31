//! Starting the bots that new candidates start: a branch or pull request that
//! enters the Candidates list after its trigger was turned on, by the same
//! board and the same filed candidates as the list. A run is told of all that
//! are new, once each; those that appear meanwhile wait for the next.
//!
//! A project that can't be read whole says nothing: a branch would seem new
//! only because its merged pull request isn't known.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{
    merges::{BUSY_FALLBACK, RETRY},
    schedule::Compiled,
};
use crate::{
    automations::{
        TriggerId,
        new_candidates::{MAX_AT_ONCE, NewCandidate},
    },
    candidates::{AuthorIdentity, Candidate, listing},
    host::{
        agent_execution,
        model::automation_candidates::{Card, Given, Place, Watcher},
        state::SharedHost,
    },
    work::{Board, Forge, Item, ItemKey, Project, PullRequestState},
};

/// The board changes with every edit an agent makes, so it isn't looked at for
/// each.
const BETWEEN_LOOKS: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 });
/// A schedule goes by the wall clock, which can jump, as over a suspend.
const WALL_CLOCK: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Looks {
    last: Option<Instant>,
    /// Why each trigger couldn't start its bot last, so a failure repeated at
    /// every look is reported once.
    failures: BTreeMap<(Uuid, TriggerId), String>,
}

/// Starts whatever can start now. Answers whether any bot watches for new
/// candidates, and how soon to look again regardless of the board.
pub(super) fn tick(
    host: &SharedHost,
    looks: &mut Looks,
) -> Result<(bool, Option<Duration>), String> {
    let registry = agent_execution::registry(host)?;
    let registry = || registry.lock().unwrap_or_else(|p| p.into_inner());
    let watchers = registry().candidate_watchers()?;
    looks.failures.retain(|(id, trigger), _| {
        watchers
            .iter()
            .any(|watcher| (watcher.id, watcher.trigger) == (*id, *trigger))
    });
    if watchers.is_empty() {
        return Ok((false, None));
    }
    let (Some(work), Some(broker), Some(candidates)) = (
        host.services().work(),
        host.services().automations(),
        host.services().candidates(),
    ) else {
        return Ok((true, Some(RETRY)));
    };
    if let Some(early) = looks
        .last
        .and_then(|last| BETWEEN_LOOKS.checked_sub(last.elapsed()))
        .filter(|early| !early.is_zero())
    {
        return Ok((true, Some(early)));
    }
    looks.last = Some(Instant::now());
    let board = work.all_as_it_stands(host)?;
    let boards = read(&board, &candidates.all_filed(host)?);
    let open: Vec<PathBuf> = board
        .projects
        .iter()
        .map(|project| project.repository.clone())
        .collect();
    let mut next = None;
    let mut again = |after: Duration| next = Some(next.map_or(after, |n: Duration| n.min(after)));
    let mut started = BTreeSet::new();
    for mut watcher in watchers {
        let now = super::service::now()?;
        let before = watcher.watch.clone();
        let covered: Vec<PathBuf> = open
            .iter()
            .filter(|project| watcher.covers(project))
            .cloned()
            .collect();
        let own = registry().run_sessions(watcher.id)?;
        watcher.watch.cover(&covered, now);
        for project in &covered {
            if let Some(cards) = boards.get(project) {
                watcher.watch.look(project, cards, &own, now);
            }
        }
        let busy = watcher.busy || started.contains(&watcher.id);
        let look = consider(&mut watcher, &covered, &boards, busy, now)?;
        // Kept before a run is claimed, which says what it takes in the same
        // record.
        if watcher.watch != before {
            registry().keep_candidate_watch(&watcher)?;
        }
        if let Some(after) = look.again {
            again(after);
        }
        let Some((new, given)) = look.start else {
            continue;
        };
        let key = (watcher.id, watcher.trigger);
        match broker.fire_on_candidates(&watcher, &new, given) {
            Ok(()) => {
                started.insert(watcher.id);
                looks.failures.remove(&key);
                again(BUSY_FALLBACK);
            }
            Err(error) => {
                again(RETRY);
                if looks.failures.get(&key) != Some(&error) {
                    tracing::warn!(
                        %error,
                        automation = %watcher.id,
                        name = %watcher.name,
                        "a bot could not start for new candidates"
                    );
                    looks.failures.insert(key, error);
                }
            }
        }
    }
    Ok((true, next))
}

#[derive(Debug, Default)]
struct Decision {
    start: Option<(Vec<NewCandidate>, Given)>,
    again: Option<Duration>,
}

/// Whether the bot of `watcher` runs now, and for what. Moves its schedule on
/// past a time that has nothing to run for.
fn consider(
    watcher: &mut Watcher,
    covered: &[PathBuf],
    boards: &BTreeMap<PathBuf, Vec<Card>>,
    busy: bool,
    now_ms: u64,
) -> Result<Decision, String> {
    let mut waiting: Vec<_> = covered
        .iter()
        .filter_map(|project| Some((project, boards.get(project)?)))
        .flat_map(|(project, cards)| {
            watcher
                .watch
                .waiting(project, cards)
                .into_iter()
                .map(move |(seen_ms, starts, card)| (seen_ms, project, &card.key, starts, card))
        })
        .collect();
    waiting.sort_by_key(|(seen_ms, project, key, ..)| (*seen_ms, *project, *key));
    let mut decision = Decision::default();
    let next = match &watcher.schedule {
        None => {
            if !waiting.iter().any(|(_, _, _, starts, _)| *starts) {
                return Ok(decision);
            }
            None
        }
        Some(schedule) => {
            let schedule = Compiled::new(schedule)?;
            let until = |due_ms: u64| {
                Duration::from_millis(due_ms.saturating_sub(now_ms).max(50)).min(WALL_CLOCK)
            };
            let Some(persisted) = &watcher.watch.next else {
                let next = schedule.next_after(now_ms)?;
                decision.again = Some(until(next.due_ms));
                watcher.watch.next = Some(next);
                return Ok(decision);
            };
            let due = schedule.due(persisted, now_ms)?;
            let unread = || covered.iter().any(|project| !boards.contains_key(project));
            if due.fire.is_none() || waiting.is_empty() && !unread() {
                decision.again = Some(until(due.next.due_ms));
                watcher.watch.next = Some(due.next);
                return Ok(decision);
            }
            if waiting.is_empty() {
                // After a restart, say. Its time passes if that takes long.
                decision.again = Some(RETRY);
                return Ok(decision);
            }
            Some(due.next)
        }
    };
    if busy {
        // A run ending wakes this through the automations changing. One that
        // ends within its schedule's grace still leaves room for the next.
        decision.again = Some(if next.is_some() { RETRY } else { BUSY_FALLBACK });
        return Ok(decision);
    }
    waiting.truncate(MAX_AT_ONCE);
    let cards = waiting
        .iter()
        .map(|(_, project, key, ..)| ((*project).clone(), (*key).clone()))
        .collect();
    let new = waiting
        .iter()
        .map(|(.., card)| card.candidate.clone())
        .collect();
    decision.start = Some((new, Given { cards, next }));
    Ok(decision)
}

/// The cards of each project that was read whole.
pub(in crate::host) fn read(
    board: &Board,
    filed: &[(Candidate, Option<AuthorIdentity>)],
) -> BTreeMap<PathBuf, Vec<Card>> {
    let candidates: Vec<Candidate> = filed
        .iter()
        .map(|(candidate, _)| candidate.clone())
        .collect();
    let by_branch = listing::filed(&candidates);
    let mut boards: BTreeMap<PathBuf, Vec<Card>> = board
        .projects
        .iter()
        .filter(|project| is_whole(project))
        .map(|project| (project.repository.clone(), Vec::new()))
        .collect();
    let projects: BTreeMap<&Path, &Project> = board
        .projects
        .iter()
        .map(|project| (project.repository.as_path(), project))
        .collect();
    for item in &board.items {
        let (Some(cards), Some(project)) = (
            boards.get_mut(&item.project),
            projects.get(item.project.as_path()),
        ) else {
            continue;
        };
        let filed = match &item.key {
            ItemKey::Branch(branch) => by_branch
                .get(&(item.project.as_path(), branch.as_str()))
                .map(|index| (&filed[*index].0, filed[*index].1.as_ref())),
            ItemKey::Worktree(_) => None,
        };
        cards.push(card(item, project, filed));
    }
    boards
}

fn is_whole(project: &Project) -> bool {
    project.scanned_at_unix_ms.is_some()
        && project.scan_error.is_none()
        && matches!(
            project.forge,
            Forge::NotGitHub | Forge::Synced { error: None, .. }
        )
}

fn card(
    item: &Item,
    project: &Project,
    filed: Option<(&Candidate, Option<&AuthorIdentity>)>,
) -> Card {
    let open_pull_request = item
        .pull_request
        .as_ref()
        .filter(|pull_request| pull_request.state == PullRequestState::Open);
    let over = item.pull_request.as_ref().is_some_and(|pull_request| {
        pull_request.state != PullRequestState::Open && pull_request.contains_local_head
    });
    let unread = item.error.is_some()
        || item.comparison.is_none()
            && project.base.is_some()
            && item
                .branch
                .as_deref()
                .is_some_and(|branch| !project.is_default_branch(branch));
    let filed_work = filed.map(|(candidate, _)| candidate);
    let place = if listing::listed(item, item.is_candidate(project), filed_work) {
        Place::Listed
    } else if over {
        Place::Over
    } else if unread {
        Place::Unread
    } else {
        Place::Unlisted
    };
    let key = match &item.key {
        ItemKey::Branch(branch) => format!("branch:{branch}"),
        ItemKey::Worktree(path) => format!("worktree:{}", path.to_string_lossy()),
    };
    // What was filed speaks for its branch until a pull request does.
    let filed_open = filed.filter(|(candidate, _)| listing::is_open(&candidate.state));
    let title = filed_open
        .filter(|_| item.pull_request.is_none())
        .map(|(candidate, _)| candidate.title.as_str())
        .or_else(|| item.words())
        .or(item.branch.as_deref())
        .map_or_else(
            || {
                item.worktree
                    .as_ref()
                    .and_then(|worktree| worktree.path.file_name())
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            },
            str::to_owned,
        );
    Card {
        key,
        pull_request: item
            .pull_request
            .as_ref()
            .map(|pull_request| pull_request.url.clone()),
        began_ms: item
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.created_at_unix_ms)
            .max(open_pull_request.and_then(|pull_request| pull_request.created_at_unix_ms())),
        place,
        sessions: item
            .sessions
            .iter()
            .map(|session| session.id)
            .chain(
                filed_open
                    .and_then(|(candidate, _)| candidate.author.as_ref())
                    .map(|author| author.session),
            )
            .collect(),
        candidate: NewCandidate {
            project: item.project.clone(),
            title,
            branch: item.branch.clone(),
            worktree: item.worktree.as_ref().map(|worktree| worktree.path.clone()),
            pull_request: open_pull_request.map(|pull_request| pull_request.url.clone()),
            filed_by: filed_open
                .and_then(|(_, author)| author)
                .and_then(|author| {
                    author
                        .title
                        .clone()
                        .or_else(|| author.provider.map(|provider| provider.label().to_owned()))
                }),
        },
    }
}

#[cfg(test)]
mod tests;
