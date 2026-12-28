//! Requests about the steward queue; see [`crate::candidates::steward`].

use std::{collections::BTreeMap, path::PathBuf};

use crate::{
    agent_execution::Authority,
    candidates::{
        items::ItemRef,
        steward::{MAX_ITEMS, Queue, Request, name},
    },
    host::{agent_execution::registry, automations::steward, state::SharedHost},
    terminal_ipc::ProtocolError,
    work::{Board, Scope},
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
    registry().steward_queue().map_err(invalid)
}

/// The items as the board names them, so that one marked on its pull
/// request's page is the one its branch's row shows. Refuses what there is
/// nothing to do about.
fn on_board(host: &SharedHost, items: Vec<ItemRef>) -> Result<Vec<ItemRef>, String> {
    let work = host
        .services()
        .work()
        .ok_or("The list of branches and pull requests is unavailable")?;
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
