//! The steward queue as this window has it: read from the daemon off the
//! update thread when the window connects and whenever automations changed,
//! which the queue's changes count as, and handed to the views that show it.
//! A daemon without one hides all of it.

use std::sync::Arc;

use super::{request_failure, work_ui::transport, *};
use crate::{
    candidates::steward::{Queue, Request},
    candidates_ui, design,
    steward_ui::Command,
};

#[derive(Debug, Default)]
pub(super) struct State {
    /// `None` until it is read, and from a daemon without one.
    pub(super) queue: crate::steward_ui::Shared,
    /// Counts the requests made; the latest whose answer is shown.
    asked: u64,
    shown: u64,
    /// A read is under way, and another is to follow it.
    reading: bool,
    owed: bool,
}

impl State {
    fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Whether to read now. While a read is under way, one more follows it.
    fn begin_read(&mut self) -> Option<u64> {
        if self.reading {
            self.owed = true;
            return None;
        }
        self.reading = true;
        self.owed = false;
        Some(self.ask())
    }

    /// Takes the answer to the request `ticket` counts, unless a later one's
    /// is already shown.
    fn show(&mut self, ticket: u64, queue: Option<Queue>) -> bool {
        if ticket <= self.shown {
            return false;
        }
        self.shown = ticket;
        self.queue = queue.map(Arc::new);
        true
    }
}

/// Where a change was asked for, which is told when it fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Candidates,
    /// The candidate's page opened as this visit.
    Candidate(u64),
    PullRequest(CardId),
}

#[derive(Debug, Clone)]
pub enum Action {
    Read(u64, Result<Option<Queue>, String>),
    Changed {
        ticket: u64,
        place: Place,
        result: Result<Option<Queue>, String>,
    },
    /// A run was asked to stop; the queue is read again as its item changes.
    Stopped {
        place: Place,
        result: Result<(), String>,
    },
}

impl Cagents {
    pub(super) fn read_steward_queue(&mut self) -> Task<Message> {
        match self.steward.begin_read() {
            Some(ticket) => request(Request::Read, move |result| Action::Read(ticket, result)),
            None => Task::none(),
        }
    }

    /// Does what the person asked of the queue at `place`.
    pub(super) fn steward_command(&mut self, command: Command, place: Place) -> Task<Message> {
        match command {
            Command::Ask(change) => {
                let ticket = self.steward.ask();
                request(change, move |result| Action::Changed {
                    ticket,
                    place,
                    result,
                })
            }
            Command::OpenAgent(agent) => {
                self.handle_chat_ui(chat_ui::Action::OpenAgent(agent.to_string()))
            }
            Command::StopRun { automation, firing } => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let context = super::automation_ui::transport::Context::capture();
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        context
                            .request(crate::automations::Request::Cancel {
                                id: automation,
                                firing,
                            })
                            .map(drop)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        let activity = request_failure::Activity::RunAutomations;
                        Err(request_failure::Failure::of(activity, error).into_text())
                    });
                    Message::Steward(Action::Stopped { place, result })
                })
            }
        }
    }

    pub(super) fn update_steward_ui(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Read(ticket, result) => {
                self.steward.reading = false;
                // One that failed leaves what was read before; the next
                // change or connection reads it again.
                if let Ok(queue) = result
                    && self.steward.show(ticket, queue)
                {
                    self.show_steward_queue();
                }
                if self.steward.owed {
                    self.read_steward_queue()
                } else {
                    Task::none()
                }
            }
            Action::Changed {
                ticket,
                place,
                result,
            } => match result {
                Ok(queue) => {
                    if self.steward.show(ticket, queue) {
                        self.show_steward_queue();
                        Task::none()
                    } else {
                        // What is shown may be from before this change.
                        self.read_steward_queue()
                    }
                }
                Err(error) => self.steward_change_failed(
                    place,
                    "The steward queue couldn’t be changed.",
                    error,
                ),
            },
            Action::Stopped { place, result } => match result {
                Ok(()) => self.read_steward_queue(),
                Err(error) => {
                    self.steward_change_failed(place, "The run couldn’t be stopped.", error)
                }
            },
        }
    }

    /// Hands the queue to every view that shows it.
    fn show_steward_queue(&mut self) {
        let queue = &self.steward.queue;
        self.candidates_ui.set_steward(queue.clone());
        self.automation_ui.offer_steward_queue(queue.is_some());
        for runtime in self.cards.values_mut() {
            if let CardRuntime::PullRequests(pane) = runtime {
                pane.review.set_steward(queue.clone());
            }
        }
    }

    fn steward_change_failed(
        &mut self,
        place: Place,
        what: &'static str,
        error: String,
    ) -> Task<Message> {
        match place {
            Place::Candidates => {
                self.status = Some(
                    TransientNotice::warning(Raised::Asked, what)
                        .with_details(design::failure_cause(&error)),
                );
            }
            Place::Candidate(visit) => {
                return self.update_candidates_ui(candidates_ui::Action::Answer(
                    visit,
                    candidates_ui::page::Action::StewardFailed { what, error },
                ));
            }
            Place::PullRequest(card) => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.review.report_steward_error(what, &error);
                }
            }
        }
        Task::none()
    }
}

/// Sends one request for the queue off the update thread. Only a change
/// starts a daemon: with none, nothing is queued to read.
fn request(
    request: Request,
    answer: impl FnOnce(Result<Option<Queue>, String>) -> Action + Send + 'static,
) -> Task<Message> {
    use request_failure::Activity;
    let (may_start, purpose, activity) = if request == Request::Read {
        (false, transport::Purpose::Read, Activity::ViewCandidates)
    } else {
        (
            true,
            transport::Purpose::Mutation,
            Activity::ChangeStewardQueue,
        )
    };
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut client = context.connect_for(may_start, purpose, activity)?;
            client
                .steward_queue(context.authority(), request)
                .map_err(|error| request_failure::message(error, activity, scoped))
        })
        .await
        .unwrap_or_else(|error| Err(request_failure::Failure::of(activity, error).into_text()));
        Message::Steward(answer(result))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_asked_for_while_one_is_under_way_follows_it() {
        let mut state = State::default();
        assert_eq!(state.begin_read(), Some(1));
        assert_eq!(state.begin_read(), None);
        assert_eq!(state.begin_read(), None);
        assert!(state.owed);
        state.reading = false;
        assert_eq!(state.begin_read(), Some(2));
        assert!(!state.owed);
    }

    #[test]
    fn an_answer_a_later_one_overtook_is_not_shown() {
        let mut state = State::default();
        let read = state.begin_read().unwrap();
        let change = state.ask();
        assert!(state.show(change, Some(Queue::default())));
        assert!(!state.show(read, None));
        assert!(state.queue.is_some());
        let next = state.ask();
        assert!(state.show(next, None), "a daemon without one hides it");
        assert!(state.queue.is_none());
    }

    #[test]
    fn the_queue_reaches_the_views_and_a_failed_read_keeps_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update_steward_ui(Action::Read(1, Ok(Some(Queue::default())))));
        assert!(app.steward.queue.is_some());
        drop(app.update_steward_ui(Action::Read(2, Err("The daemon is restarting.".into()))));
        assert!(app.steward.queue.is_some());
        drop(app.update_steward_ui(Action::Changed {
            ticket: 3,
            place: Place::Candidates,
            result: Err("Couldn't change the steward queue.".into()),
        }));
        assert!(app.steward.queue.is_some());
        assert!(app.status.is_some(), "the person is told");
    }
}
