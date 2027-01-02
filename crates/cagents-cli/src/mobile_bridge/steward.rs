//! The steward queue from the phone ([`api::Feature::Steward`]): whether a
//! listed branch or pull request is in it, putting it there and taking it off.
//!
//! What the phone says of an entry is what the desktop says of it, from
//! [`cagents::candidates::steward`]. The phone marks only for stewarding that
//! leaves the merge to the person; one the desktop queued to be merged says so.

use cagents_mobile_api as api;

use cagents::{
    agent_execution::Authority,
    candidates::{
        items::ItemRef,
        steward::{self, Entry, Mode, Queue, State},
    },
    control::{ControlClient, ControlError},
    work::{Board, Item, Project},
};

use super::{
    board::{self, unavailable},
    work,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Read { item: String },
    Mark { item: String },
    Remove { item: String },
}

impl Request {
    /// What `call` asks of the queue; `None` for a call that asks nothing of
    /// it.
    pub fn of(call: api::Call) -> Option<Self> {
        Some(match call {
            api::Call::ReadStewarding { item } => Self::Read { item },
            api::Call::StewardWork { item } => Self::Mark { item },
            api::Call::UnstewardWork { item } => Self::Remove { item },
            _ => return None,
        })
    }

    pub fn run(self, control: &mut ControlClient) -> Result<api::Reply, api::Error> {
        let board = board::read(control)?;
        self.answer(&board, |request| {
            control.steward_queue(Authority::default(), request)
        })
    }

    /// Answers for an item of `board`, by what the daemon says to `ask`.
    fn answer(
        self,
        board: &Board,
        mut ask: impl FnMut(steward::Request) -> Result<Option<Queue>, ControlError>,
    ) -> Result<api::Reply, api::Error> {
        let (Self::Read { item } | Self::Mark { item } | Self::Remove { item }) = &self;
        let item = board::listed(board, item)?;
        let subject = ItemRef::of(item);
        let queue = ask(steward::Request::Read)
            .map_err(work::not_done)?
            .ok_or_else(too_old)?;
        let change = match (self, queue.of(&subject)) {
            // Marked elsewhere meanwhile, perhaps to be merged as well, which
            // marking it again would take back.
            (Self::Mark { .. }, Some(entry)) if !ended(entry) => None,
            (Self::Mark { .. }, _) => Some(steward::Request::Mark {
                items: vec![subject],
                mode: Mode::Soft,
            }),
            (Self::Remove { .. }, Some(entry)) => Some(steward::Request::Remove {
                ids: vec![entry.id],
            }),
            (Self::Read { .. }, _) | (Self::Remove { .. }, None) => None,
        };
        let queue = match change {
            Some(change) => ask(change)
                .map_err(|error| {
                    work::unsure(
                        error,
                        "The computer's answer was lost, so the steward queue may have changed",
                    )
                })?
                .ok_or_else(too_old)?,
            None => queue,
        };
        Ok(api::Reply {
            stewarding: Some(Box::new(stewarding(&queue, item, &board.projects))),
            ..Default::default()
        })
    }
}

/// How `item` stands in `queue`, in the desktop's words.
fn stewarding(queue: &Queue, item: &Item, projects: &[Project]) -> api::Stewarding {
    // The daemon refuses what is no work, as what was left in a project's main
    // checkout isn't.
    let is_work = projects
        .iter()
        .any(|project| project.repository == item.project && item.is_candidate(project));
    let Some(entry) = queue.of(&ItemRef::of(item)) else {
        return api::Stewarding {
            can_mark: is_work,
            ..Default::default()
        };
    };
    let landing = steward::landing(entry, item, projects);
    let mut notes = steward::notes(entry, landing);
    if entry.state == State::Queued && entry.automation.is_none() {
        // Instead of only that none does: the phone has no automations to turn on.
        notes[0] = NOTHING_STARTS.into();
    }
    api::Stewarding {
        state: Some(match entry.state {
            State::Queued => api::StewardState::Queued,
            State::Running => api::StewardState::Running,
            State::NeedsMe => api::StewardState::NeedsYou,
            State::Done => api::StewardState::Finished,
            State::Failed => api::StewardState::Failed,
        }),
        text: steward::line(queue, entry, landing),
        notes,
        can_mark: is_work && ended(entry),
        can_remove: !entry.is_held(),
    }
}

/// What to do about work that no automation takes, for a person who sees only
/// the phone.
const NOTHING_STARTS: &str = "Nothing works on it until you turn on PR merger on the \
     computer, or another automation that starts when the steward queue has items";

/// Nothing works on `entry` or will, so that marking its item queues it again.
fn ended(entry: &Entry) -> bool {
    entry.state != State::Queued && !entry.is_held()
}

fn too_old() -> api::Error {
    unavailable(&cagents::device_service::older_service_on_phone(
        "The cagents running in the background on the computer is too old to keep a steward queue.",
    ))
}

#[cfg(test)]
#[path = "steward_tests.rs"]
mod tests;
