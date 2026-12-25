//! Working through the steward queue: an item whose turn has come is looked
//! up on the Work board and given to the automation that takes it, in its own
//! worktree. Its run is claimed in the transaction that takes it off the wait,
//! so whatever stops the daemon in between, an item has one run or waits.
//!
//! An item that finished, or whose branch went away, before its turn ends
//! without a run. One the board can't speak for yet, as before a project's
//! first scan or while GitHub can't be read, waits.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use uuid::Uuid;

use super::merges::{BUSY_FALLBACK, RETRY};
use crate::{
    candidates::{
        items::ItemRef,
        steward::{State, Work, same_pull_request},
    },
    host::{
        agent_execution,
        model::steward_queue::{AUTOMATION_BLOCKED, PROJECT_CLOSED, Waiting, taker},
        state::SharedHost,
    },
    work::{Board, Forge, Item, ItemKey, PullRequestState},
};

/// How old what GitHub said of an item may be as its run starts: nobody wants
/// an agent sent to a pull request that merged since.
const RECENT: Duration = Duration::from_secs(2 * 60);

/// Why each item an automation couldn't start on last failed, so a failure
/// repeated at every look is reported once.
pub(super) type Failures = BTreeMap<Uuid, String>;

/// Starts whatever can start now. Answers whether anything waits for the
/// board, and how soon to look again regardless of it.
pub(super) fn tick(
    host: &SharedHost,
    failures: &mut Failures,
) -> Result<(bool, Option<Duration>), String> {
    let registry = agent_execution::registry(host)?;
    let registry = || registry.lock().unwrap_or_else(|p| p.into_inner());
    // Neither holds the other up.
    if let Err(error) = note_opened(host, super::service::now()?) {
        tracing::warn!(%error, "pull requests opened from stewarded branches could not be noted");
    }
    let mut stewards = registry().stewards()?;
    if stewards.is_empty() {
        // What they waited for means nothing with no automation to start.
        registry().steward_items_unsay(None, &WAITS)?;
        return Ok((false, None));
    }
    let waiting = registry().waiting_for_steward()?;
    failures.retain(|attempt, _| waiting.iter().any(|item| item.attempt == *attempt));
    if waiting.is_empty() {
        return Ok((false, None));
    }
    let (Some(work), Some(broker)) = (host.services().work(), host.services().automations()) else {
        return Ok((true, Some(RETRY)));
    };
    // A confirmed update takes no new work; the items still wait.
    if agent_execution::mailbox::defers_for_update(host) {
        return Ok((true, Some(RETRY)));
    }
    let mut next = None;
    let mut again = |after: Duration| next = Some(next.map_or(after, |n: Duration| n.min(after)));
    let mut boards = BTreeMap::new();
    // An automation that couldn't start on an item isn't given the ones after
    // it at this look, so they keep their order.
    let mut held_up = Vec::new();
    for item in &waiting {
        let project = &item.item.project;
        let steward = taker(&stewards, project).filter(|steward| !held_up.contains(&steward.id));
        let Some(steward) = steward else {
            // Not looked at, so what it waited for before may be over. A closed
            // project is closed still.
            registry().steward_items_unsay(Some(item.attempt), &WAITS[1..])?;
            continue;
        };
        if !steward.has_room {
            // Without either, only its turn is missing, whatever it said before.
            let now = super::service::now()?;
            let lingers = steward
                .holds_ended_ms
                .is_some_and(|ended| now.saturating_sub(ended) >= LINGERS_MS);
            let why = if steward.blocked {
                Some(AUTOMATION_BLOCKED)
            } else {
                lingers.then_some(RUN_LINGERS)
            };
            registry().steward_item_says(item.attempt, why)?;
            // A run ending wakes this through the automations changing; the
            // slow look is only in case that wake is missed.
            again(if steward.holds_ended_ms.is_some() {
                RETRY
            } else {
                BUSY_FALLBACK
            });
            continue;
        }
        let board = boards
            .entry(project.clone())
            .or_insert_with(|| work.last_read(host, project, RECENT).ok());
        if let Some((board, _)) = &board
            && let Some(why) = occupied(board, &item.item)
        {
            registry().steward_item_says(item.attempt, Some(why))?;
            // Its chat finishing wakes this.
            again(BUSY_FALLBACK);
            continue;
        }
        let work = match look(board.as_ref().map(|(board, _)| board), item) {
            Look::Work(work) => work,
            Look::Wait(why) => {
                registry().steward_item_says(item.attempt, why)?;
                again(RETRY);
                continue;
            }
            Look::Ended(state, note) => {
                registry().finish_unstarted_steward_item(
                    item.attempt,
                    state,
                    note,
                    super::service::now()?,
                )?;
                continue;
            }
        };
        if work.worktree.is_none() && work.root.is_none() && work.project != steward.repository {
            registry().finish_unstarted_steward_item(
                item.attempt,
                State::NeedsMe,
                "It has no worktree, and its project has no main checkout to work in",
                super::service::now()?,
            )?;
            continue;
        }
        // The ones after it may have a folder of their own.
        let checkout = checkout_of(work.folder(&steward.repository, &steward.directory));
        if registry()
            .steward_folders()?
            .iter()
            .any(|held| checkout_of(held) == checkout)
        {
            registry().steward_item_says(item.attempt, Some(FOLDER_IN_USE))?;
            again(BUSY_FALLBACK);
            continue;
        }
        // The board shows an agent a limit stopped as doing nothing, or not at
        // all after a restart, though it takes its work up again by itself.
        if let Some(worktree) = &work.worktree {
            let now = super::service::now()?;
            let waited_in = agent_execution::continuation::folders_waited_in(&registry(), now)?;
            if any_in_checkout(&waited_in, worktree) {
                registry().steward_item_says(item.attempt, Some(CHAT_GOES_ON))?;
                again(BUSY_FALLBACK);
                continue;
            }
        }
        if board.as_ref().is_none_or(|(_, current)| !current) {
            // GitHub is being asked, and its answer wakes this.
            again(RETRY);
            continue;
        }
        let (id, name) = (steward.id, steward.name.clone());
        match broker.fire_on_steward(id, steward.execution_revision, item.attempt, &work) {
            Ok(()) => {
                failures.remove(&item.attempt);
            }
            Err(error) => {
                again(RETRY);
                held_up.push(id);
                registry().steward_item_says(item.attempt, Some(&error))?;
                if failures.get(&item.attempt) != Some(&error) {
                    tracing::warn!(
                        %error,
                        automation = %id,
                        %name,
                        "an automation could not start on an item of the steward queue"
                    );
                    failures.insert(item.attempt, error);
                }
            }
        }
        stewards = registry().stewards()?;
    }
    Ok((true, next))
}

/// Has each item that was marked without a pull request, and that a run has or
/// had lately, known by the one open from its branch since, or by another that
/// took that one's place. It is then found from the pull request's own page
/// too, rather than offered there to be queued again. Only what the Work board
/// already knows is used: nothing is waited for or read again.
fn note_opened(host: &SharedHost, now_ms: u64) -> Result<(), String> {
    let Some(work) = host.services().work() else {
        return Ok(());
    };
    let registry = agent_execution::registry(host)?;
    let registry = || registry.lock().unwrap_or_else(|p| p.into_inner());
    let items = registry().steward_items_to_note(now_ms)?;
    let mut boards = BTreeMap::new();
    for (id, item) in &items {
        let board = boards
            .entry(&item.project)
            .or_insert_with(|| work.as_it_stands(host, &item.project).ok());
        if let Some(address) = board.as_ref().and_then(|board| opened(board, item)) {
            registry().steward_item_opened(*id, &address)?;
        }
    }
    Ok(())
}

/// The address of the open pull request from the branch `item` names, whichever
/// it was known by before. One that is over may be of earlier work on a branch
/// of that name.
fn opened(board: &Board, item: &ItemRef) -> Option<String> {
    let branch = ItemRef {
        pull_request: None,
        ..item.clone()
    };
    let shown = find(&board.items, &branch)?.pull_request.as_ref()?;
    (shown.state == PullRequestState::Open).then(|| shown.url.clone())
}

const FOLDER_IN_USE: &str = "Waits for the run that works in the same folder";
const PROJECT_UNREAD: &str = "Its project can't be read. See the Candidates list";
const GITHUB_UNREAD: &str = "Its pull request can't be read from GitHub";
const CHAT_WORKS: &str = "Waits for an agent already working in its worktree";
const CHAT_ASKS: &str = "Waits for an agent in its worktree that needs you";
const CHAT_GOES_ON: &str = "Waits for a stopped agent in its worktree that goes on by itself";
const RUN_LINGERS: &str = "Waits for the run before it, whose agent still has work going on";
/// How long after a run ended its agent is let go of in the ordinary way.
const LINGERS_MS: u64 = 10_000;
/// What may keep an item waiting where an automation would take it.
const WAITS: [&str; 9] = [
    PROJECT_CLOSED,
    FOLDER_IN_USE,
    PROJECT_UNREAD,
    GITHUB_UNREAD,
    CHAT_WORKS,
    CHAT_ASKS,
    CHAT_GOES_ON,
    RUN_LINGERS,
    AUTOMATION_BLOCKED,
];

/// Why an item whose work isn't over can't start in its worktree yet: an
/// agent there is in the middle of what it was asked. One without a worktree
/// runs where its automation does, which starts beside other agents there.
fn occupied(board: &Board, item: &ItemRef) -> Option<&'static str> {
    let card = find(&board.items, item).filter(|card| finished(card, item).is_none())?;
    card.worktree.as_ref()?;
    let agents = || {
        card.sessions
            .iter()
            .filter(|session| session.provider.is_some())
            .map(|session| session.state)
    };
    if agents().any(|state| state.goes_on()) {
        Some(CHAT_WORKS)
    } else {
        agents()
            .any(|state| state.waits_on_user())
            .then_some(CHAT_ASKS)
    }
}

/// The checkout `folder` is in, as an automation may work in a part of one.
fn checkout_of(folder: &Path) -> &Path {
    folder
        .ancestors()
        .find(|above| above.join(".git").exists())
        .unwrap_or(folder)
}

/// Whether any of `folders` is in the checkout at `worktree`, however each
/// path is spelled.
fn any_in_checkout(folders: &[PathBuf], worktree: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let worktree = real(worktree);
    folders
        .iter()
        .any(|folder| checkout_of(&real(folder)) == checkout_of(&worktree))
}

#[derive(Debug, PartialEq, Eq)]
enum Look {
    Work(Work),
    /// Nothing says yet how it stands; why, where that may last.
    Wait(Option<&'static str>),
    Ended(State, &'static str),
}

/// How a waiting item stands on its project's board; `None` while the project
/// isn't open.
fn look(board: Option<&Board>, waiting: &Waiting) -> Look {
    let Some(board) = board else {
        return Look::Wait(Some(PROJECT_CLOSED));
    };
    let Some(project) = board
        .projects
        .iter()
        .find(|project| project.repository == waiting.item.project)
        .filter(|project| project.scanned_at_unix_ms.is_some())
    else {
        return Look::Wait(None);
    };
    let unread = matches!(
        project.forge,
        Forge::Unavailable { .. } | Forge::Synced { error: Some(_), .. }
    );
    if let Some(item) = find(&board.items, &waiting.item) {
        return match finished(item, &waiting.item) {
            Some(PullRequestState::Merged) => {
                Look::Ended(State::Done, "Its pull request merged before its turn")
            }
            Some(_) => Look::Ended(State::Done, "Its pull request was closed before its turn"),
            // It may have merged since it was last read.
            None if unread && item.pull_request.is_some() => Look::Wait(Some(GITHUB_UNREAD)),
            None => Look::Work(Work {
                project: item.project.clone(),
                root: project.root.clone(),
                worktree: item.worktree.as_ref().map(|worktree| worktree.path.clone()),
                branch: item.branch.clone(),
                pull_request: waiting
                    .item
                    .pull_request
                    .clone()
                    .or_else(|| ItemRef::of(item).pull_request),
                mode: waiting.mode,
            }),
        };
    }
    if project.scan_error.is_some() {
        return Look::Wait(Some(PROJECT_UNREAD));
    }
    if waiting.item.pull_request.is_none() {
        return Look::Ended(State::Failed, "Its branch was gone before its turn");
    }
    match &project.forge {
        Forge::Pending => Look::Wait(None),
        _ if unread => Look::Wait(Some(GITHUB_UNREAD)),
        _ => Look::Ended(
            State::NeedsMe,
            "Its pull request was no longer listed when its turn came",
        ),
    }
}

/// The card that shows the work `item` names, the one checked out first where
/// several do.
pub(in crate::host) fn find<'a>(items: &'a [Item], item: &ItemRef) -> Option<&'a Item> {
    items
        .iter()
        .filter(|card| match &item.pull_request {
            Some(address) => card
                .pull_request
                .as_ref()
                .is_some_and(|shown| same_pull_request(&shown.url, address)),
            None => card.project == item.project && card.key == item.key,
        })
        .max_by_key(|card| {
            (
                card.project == item.project,
                card.worktree.is_some(),
                matches!(card.key, ItemKey::Branch(_)),
            )
        })
}

/// How the pull request ended that has all of the work `item` names, if it
/// did.
pub(in crate::host) fn finished(card: &Item, item: &ItemRef) -> Option<PullRequestState> {
    let shown = card.pull_request.as_ref()?;
    let whole = item.pull_request.is_some() || ItemRef::of(card).pull_request.is_some();
    (whole && shown.state != PullRequestState::Open).then_some(shown.state)
}

#[cfg(test)]
mod tests;
