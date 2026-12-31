//! Which of the board's cards the Candidates list has as work to go through,
//! given what was filed from them.

use std::{collections::HashMap, path::Path};

use super::{Candidate, State};
use crate::work::{Item, PullRequestState};

/// Whether a candidate still waits for a decision.
pub fn is_open(state: &State) -> bool {
    matches!(state, State::Open | State::Queued { .. })
}

/// The candidate that speaks for each branch, by project: the one still open,
/// else the one filed last.
pub fn filed(candidates: &[Candidate]) -> HashMap<(&Path, &str), usize> {
    let mut filed: HashMap<(&Path, &str), usize> = HashMap::with_capacity(candidates.len());
    let rank = |index: usize| {
        let candidate = &candidates[index];
        (is_open(&candidate.state), candidate.created_ms)
    };
    for (index, candidate) in candidates.iter().enumerate() {
        filed
            .entry((candidate.project.as_path(), candidate.branch.as_str()))
            .and_modify(|known| {
                if rank(index) > rank(*known) {
                    *known = index;
                }
            })
            .or_insert(index);
    }
    filed
}

/// Whether the list has `item`, given what was filed from it.
pub fn listed(item: &Item, is_candidate: bool, filed: Option<&Candidate>) -> bool {
    match filed {
        // Dismissed work stays out until someone commits to it again or
        // opens a pull request for it.
        Some(candidate) if candidate.state == State::Discarded => {
            is_candidate
                && (open_pull_request(item)
                    || item
                        .head
                        .as_ref()
                        .and_then(|head| head.committed_at_unix_ms)
                        .is_some_and(|at| at > candidate.updated_ms))
        }
        // Filed work is there to be read even where Git can't say how it
        // compares with the default branch.
        Some(candidate) if is_open(&candidate.state) => {
            is_candidate || (item.comparison.is_none() && item.pull_request.is_none())
        }
        Some(_) | None => is_candidate,
    }
}

pub fn open_pull_request(item: &Item) -> bool {
    item.pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.state == PullRequestState::Open)
}
