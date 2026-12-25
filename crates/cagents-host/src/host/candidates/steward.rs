//! Requests about the steward queue; see [`crate::candidates::steward`].

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use crate::{
    agent_execution::Authority,
    candidates::{
        items::ItemRef,
        steward::{MAX_ITEMS, Queue, Request, name},
    },
    host::{agent_execution::registry, automations::steward, state::SharedHost},
    terminal_ipc::ProtocolError,
    work::{Board, PullRequestState, Scope},
};

use super::{
    invalid,
    items::{act, admit_reviewer, now_ms, subject},
};

const NOT_A_REVIEWER: &str = "Only the person and agents with Full approvals can change the steward queue. \
     Read it with `cagents work steward`, or ask the person.";

/// Answers with the whole queue, as it is after the change asked for.
pub(in crate::host) fn process(
    host: &SharedHost,
    authority: &Authority,
    request: Request,
) -> Result<Queue, ProtocolError> {
    let registry = registry(host).map_err(invalid)?;
    let registry = || registry.lock().unwrap_or_else(|p| p.into_inner());
    match request {
        Request::Read => {}
        Request::Mark { items, mode } => {
            if items.is_empty() || items.len() > MAX_ITEMS {
                return Err(invalid(format!(
                    "Mark between 1 and {MAX_ITEMS} branches or pull requests at once"
                )));
            }
            // The board is asked before the admission below, as it can wait
            // for a project's first scan.
            drop(admit_reviewer(host, authority, NOT_A_REVIEWER)?);
            let items = on_board(host, items).map_err(invalid)?;
            let (_admitted, by) = admit_reviewer(host, authority, NOT_A_REVIEWER)?;
            registry()
                .mark_for_steward(&items, mode, by.map(|agent| agent.session), now_ms())
                .map_err(invalid)?;
        }
        Request::Move { id, before } => {
            let (_admitted, by) = admit_reviewer(host, authority, NOT_A_REVIEWER)?;
            let act = act(by, "move_in_steward_queue", [id]);
            let result = registry()
                .move_in_steward_queue(id, before)
                .map_err(invalid);
            act.end_with(&result);
            result?;
        }
        Request::Remove { ids } => {
            if ids.len() > MAX_ITEMS {
                return Err(invalid(format!("Take at most {MAX_ITEMS} off at once")));
            }
            let (_admitted, by) = admit_reviewer(host, authority, NOT_A_REVIEWER)?;
            let act = act(by, "remove_from_steward_queue", ids.iter().copied());
            let result = registry().remove_from_steward_queue(&ids).map_err(invalid);
            act.end_with(&result);
            result?;
        }
    }
    let mut queue = registry().steward_queue().map_err(invalid)?;
    for (id, address) in opened(host, &queue, now_ms()) {
        registry()
            .steward_item_opened(id, &address)
            .map_err(invalid)?;
        if let Some(entry) = queue.entries.iter_mut().find(|entry| entry.id == id) {
            entry.item.pull_request = Some(address);
        }
    }
    Ok(queue)
}

/// The pull requests opened from branches that were marked without one and
/// that a run has, or had within the last day. Known by it, the item is found
/// from the pull request's own page too.
fn opened(host: &SharedHost, queue: &Queue, now_ms: u64) -> Vec<(uuid::Uuid, String)> {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let Some(work) = host.services().work() else {
        return Vec::new();
    };
    let mut boards: BTreeMap<&PathBuf, Option<Board>> = BTreeMap::new();
    queue
        .entries
        .iter()
        .filter(|entry| entry.firing.is_some() && entry.item.pull_request.is_none())
        .filter(|entry| {
            entry
                .finished_at_unix_ms
                .is_none_or(|finished| now_ms.saturating_sub(finished) < DAY_MS)
        })
        .filter_map(|entry| {
            let project = &entry.item.project;
            // As it stands: nothing is waited for or read again.
            let board = boards
                .entry(project)
                .or_insert_with(|| {
                    let read = work.last_read(host, project, Duration::MAX);
                    read.ok().map(|(board, _)| board)
                })
                .as_ref()?;
            // One that is over may be of earlier work on a branch of that name.
            let card = steward::find(&board.items, &entry.item).filter(|card| {
                card.pull_request
                    .as_ref()
                    .is_some_and(|shown| shown.state == PullRequestState::Open)
            })?;
            Some((entry.id, ItemRef::of(card).pull_request?))
        })
        .collect()
}

/// The items as the board names them, so that one marked on its pull
/// request's page is the one its branch's row shows. Refuses what there is
/// nothing to do about.
fn on_board(host: &SharedHost, items: Vec<ItemRef>) -> Result<Vec<ItemRef>, String> {
    let work = host
        .services()
        .work()
        .ok_or("The Work board is unavailable")?;
    let mut boards: BTreeMap<PathBuf, Board> = BTreeMap::new();
    let mut found = Vec::with_capacity(items.len());
    for item in items {
        subject(&item)?;
        if !boards.contains_key(&item.project) {
            let scope = if item.project.as_os_str().is_empty() {
                Scope::All
            } else {
                Scope::Project(item.project.clone())
            };
            boards.insert(item.project.clone(), work.glance(host, &scope)?);
        }
        found.push(resolve(&boards[&item.project], &item)?);
    }
    Ok(found)
}

fn resolve(board: &Board, item: &ItemRef) -> Result<ItemRef, String> {
    let name = name(item);
    let card = steward::find(&board.items, item).ok_or_else(|| {
        format!("{name} isn't among the branches and pull requests of an open project")
    })?;
    if steward::finished(card, item).is_some() {
        return Err(format!("The pull request of {name} is already finished"));
    }
    let candidate = board
        .projects
        .iter()
        .any(|project| project.repository == card.project && card.is_candidate(project));
    if !candidate {
        return Err(format!("There is no work on {name} to steward"));
    }
    Ok(ItemRef {
        project: card.project.clone(),
        key: card.key.clone(),
        pull_request: item
            .pull_request
            .clone()
            .or_else(|| ItemRef::of(card).pull_request),
    })
}
