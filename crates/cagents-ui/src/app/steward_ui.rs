//! The steward queue as this window has it: read from the daemon off the
//! update thread when the window connects and whenever automations changed,
//! which the queue's changes count as, and handed to the views that show it.
//! A daemon without one hides all of it.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{request_failure, work_ui::transport, *};
use crate::{
    candidates::{
        items::ItemRef,
        steward::{Mode, Queue, Request},
    },
    candidates_ui, design,
    steward_ui::Command,
    work_ui::CardRef,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The list, for these of the rows selected there.
    Candidates(Vec<CardRef>),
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
        asked: Request,
        result: Result<Option<Queue>, String>,
    },
    /// The work of the worktree at `path`, called `label`, was marked from its
    /// menu.
    Marked {
        ticket: u64,
        path: PathBuf,
        label: String,
        result: Result<(Queue, ItemRef), String>,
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
                let asked = change.clone();
                request(change, move |result| Action::Changed {
                    ticket,
                    place,
                    asked,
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

    /// Queues the work of the worktree at `path`, called `label`, as its menu
    /// asks. The queue names work as the Work board does, which only the
    /// daemon knows, so it is looked up there first.
    pub(super) fn steward_worktree(
        &mut self,
        repository: PathBuf,
        path: PathBuf,
        label: String,
        mode: Mode,
    ) -> Task<Message> {
        const ACTIVITY: request_failure::Activity = request_failure::Activity::ChangeStewardQueue;
        let ticket = self.steward.ask();
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::StewardWorktree(path.clone()),
            format!("Queuing “{label}”…"),
        ));
        let context = transport::Context::capture();
        cosmic::task::future(async move {
            let at = path.clone();
            let result = tokio::task::spawn_blocking(move || {
                mark_worktree(&context, ACTIVITY, repository, &at, mode)
            })
            .await
            .unwrap_or_else(|error| Err(request_failure::Failure::of(ACTIVITY, error).into_text()));
            Message::Steward(Action::Marked {
                ticket,
                path,
                label,
                result,
            })
        })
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
                asked,
                result,
            } => match result {
                Ok(queue) => {
                    if let (Place::Candidates(rows), Some(queue)) = (&place, &queue) {
                        self.candidates_ui.steward_answered(rows, &asked, queue);
                    }
                    self.steward_queue_changed(ticket, queue)
                }
                Err(error) => self.steward_change_failed(
                    place,
                    "The steward queue couldn’t be changed.",
                    error,
                ),
            },
            Action::Marked {
                ticket,
                path,
                label,
                result,
            } => {
                // Nothing on screen need show the queue, so it is said.
                let notice = match &result {
                    Ok((queue, item)) => marked_notice(&label, queue, item),
                    Err(error) => TransientNotice::warning(
                        Raised::Asked,
                        format!("“{label}” couldn’t be queued for stewarding."),
                    )
                    .with_details(design::failure_cause(error)),
                };
                self.status = Some(notice.with_key(NoticeKey::StewardWorktree(path)));
                match result {
                    Ok((queue, _)) => self.steward_queue_changed(ticket, Some(queue)),
                    Err(_) => Task::none(),
                }
            }
            Action::Stopped { place, result } => match result {
                Ok(()) => self.read_steward_queue(),
                Err(error) => {
                    self.steward_change_failed(place, "The run couldn’t be stopped.", error)
                }
            },
        }
    }

    /// Shows the queue as the change `ticket` counts left it.
    fn steward_queue_changed(&mut self, ticket: u64, queue: Option<Queue>) -> Task<Message> {
        if self.steward.show(ticket, queue) {
            self.show_steward_queue();
            Task::none()
        } else {
            // What is shown may be from before this change.
            self.read_steward_queue()
        }
    }

    /// Hands the queue to every view that shows it.
    fn show_steward_queue(&mut self) {
        let queue = &self.steward.queue;
        self.candidates_ui.set_steward(queue.clone());
        self.automation_ui.offer_steward_queue(queue.is_some());
        self.worktrees_ui.offer_steward_queue(queue.is_some());
        self.sidebar_model.steward_queue = queue.is_some();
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
            Place::Candidates(_) => {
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

/// What marking a worktree's work came to: which automation takes it, or why
/// it isn't on its way. The daemon refuses what a run already has.
fn marked_notice(label: &str, queue: &Queue, item: &ItemRef) -> TransientNotice {
    let warning = |text: String| TransientNotice::warning(Raised::Asked, text);
    match queue.of(item) {
        Some(entry) => {
            let how = match entry.mode {
                Mode::Soft => "",
                Mode::Merge => ", to be merged as well",
            };
            match (&entry.automation, &entry.note) {
                (Some(automation), None) => TransientNotice::success(
                    Raised::Asked,
                    format!("Queued “{label}” for “{}”{how}.", automation.name),
                ),
                (Some(automation), Some(note)) => warning(format!(
                    "Queued “{label}” for “{}”{how}, but it can’t be taken yet.",
                    automation.name
                ))
                .with_details(note.clone()),
                (None, _) => warning(format!(
                    "Queued “{label}”{how}, but no automation that is on takes it."
                )),
            }
        }
        // Taken off again before the answer was read.
        None => warning(format!("“{label}” is no longer in the steward queue.")),
    }
}

/// Finds the worktree at `path` on the Work board and marks it, answering
/// with the queue and what the worktree's work is called there.
fn mark_worktree(
    context: &transport::Context,
    activity: request_failure::Activity,
    repository: PathBuf,
    path: &Path,
    mode: Mode,
) -> Result<(Queue, ItemRef), String> {
    use crate::work;
    use cagents_work_client::{BOARD_TIMEOUT, FRESH_BOARD_TIMEOUT, request};
    let failed = |error| request_failure::message(error, activity, context.is_scoped());
    let mut client = context.connect_for(true, transport::Purpose::Mutation, activity)?;
    // A worktree made a moment ago is only on a board read since.
    for (fresh, timeout) in [(false, BOARD_TIMEOUT), (true, FRESH_BOARD_TIMEOUT)] {
        let board = work::Request::Board {
            scope: work::Scope::Project(repository.clone()),
            fresh,
        };
        let work::Response::Board(board) = request(&mut client, board, timeout).map_err(failed)?
        else {
            return Err("The background service sent an unexpected answer.".to_owned());
        };
        let Some(item) = board
            .items
            .iter()
            .find(|item| item.worktree.as_ref().is_some_and(|it| it.path == path))
            .map(ItemRef::of)
        else {
            continue;
        };
        let mark = Request::Mark {
            items: vec![item.clone()],
            mode,
        };
        let queue = client
            .steward_queue(context.authority(), mark)
            .map_err(failed)?
            .ok_or("The background service has no steward queue. Update cagents there first.")?;
        return Ok((queue, item));
    }
    Err("Work doesn’t list this worktree.".to_owned())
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
            place: Place::Candidates(Vec::new()),
            asked: Request::Read,
            result: Err("Couldn't change the steward queue.".into()),
        }));
        assert!(app.steward.queue.is_some());
        assert!(app.status.is_some(), "the person is told");
    }

    /// Rows that were stewarded together are let go of once the queue has
    /// them, and stay selected where nothing came of it.
    #[test]
    fn the_rows_marked_together_are_let_go_of_once_the_queue_has_them() {
        use crate::{
            candidates::steward::{Entry, State as At},
            candidates_ui::test_support as list,
            work::ItemKey,
        };
        let name = |number: usize| ItemRef {
            project: "/atlas/.git".into(),
            key: ItemKey::Branch(format!("fix/{number}")),
            pull_request: None,
        };
        let entry = |number, mode, firing| Entry {
            id: uuid::Uuid::new_v4(),
            item: name(number),
            mode,
            state: At::Queued,
            queued_at_unix_ms: 1,
            finished_at_unix_ms: None,
            automation: None,
            firing,
            agent: None,
            note: None,
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let items: Vec<_> = (0..3).map(name).collect();
        let listed = (0..3)
            .map(|number| list::branch("atlas", &format!("fix/{number}"), "Zoom", 1))
            .collect();
        app.candidates_ui = list::viewing(list::board(&["atlas"], listed), Vec::new());
        let selected = |app: &Cagents| app.candidates_ui.selected().len();
        drop(app.candidates_ui.update(candidates_ui::Action::SelectAll));
        assert_eq!(selected(&app), 3);
        let rows = app.candidates_ui.selected();
        let answered = |ticket, result| Action::Changed {
            ticket,
            place: Place::Candidates(rows.clone()),
            asked: Request::Mark {
                items: items.clone(),
                mode: Mode::Merge,
            },
            result,
        };
        drop(app.update_steward_ui(answered(1, Err("The daemon is restarting.".into()))));
        assert_eq!(selected(&app), 3, "a lost request leaves them all");
        drop(app.update_steward_ui(answered(2, Ok(None))));
        assert_eq!(selected(&app), 3, "a daemon without a queue took none");
        // A run already works on the last, leaving its merge to the person.
        let entries = vec![
            entry(0, Mode::Merge, None),
            entry(1, Mode::Merge, None),
            entry(2, Mode::Soft, Some(uuid::Uuid::new_v4())),
        ];
        drop(app.update_steward_ui(answered(3, Ok(Some(Queue { entries })))));
        let left = app.candidates_ui.selected();
        let keys: Vec<_> = left.iter().map(|row| &row.key).collect();
        assert_eq!(keys, [&ItemKey::Branch("fix/2".into())]);
    }

    #[test]
    fn marking_a_worktree_says_what_takes_it_or_why_nothing_does() {
        use crate::{
            candidates::steward::{Entry, State as At, Taker},
            work::ItemKey,
        };
        let item = ItemRef {
            project: "/src/atlas".into(),
            key: ItemKey::Branch("fix/zoom".into()),
            pull_request: None,
        };
        let mut entry = Entry {
            id: uuid::Uuid::new_v4(),
            item: item.clone(),
            mode: Mode::Soft,
            state: At::Queued,
            queued_at_unix_ms: 1,
            finished_at_unix_ms: None,
            automation: None,
            firing: None,
            agent: None,
            note: None,
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        assert!(!app.sidebar_model.steward_queue);
        let mut ticket = 0;
        let mut said = |entry: &Entry| {
            ticket += 1;
            let entries = vec![entry.clone()];
            drop(app.update_steward_ui(Action::Marked {
                ticket,
                path: "/src/atlas-zoom".into(),
                label: "fix/zoom".into(),
                result: Ok((Queue { entries }, item.clone())),
            }));
            assert!(app.sidebar_model.steward_queue, "its menu offers it");
            app.status.take().expect("the person is told").message
        };
        assert_eq!(
            said(&entry),
            "Queued “fix/zoom”, but no automation that is on takes it."
        );
        entry.automation = Some(Taker {
            id: uuid::Uuid::new_v4(),
            name: "Take the marked work".into(),
        });
        assert_eq!(
            said(&entry),
            "Queued “fix/zoom” for “Take the marked work”."
        );
        entry.mode = Mode::Merge;
        assert_eq!(
            said(&entry),
            "Queued “fix/zoom” for “Take the marked work”, to be merged as well."
        );
        entry.note = Some("Its account is out of usage".into());
        assert_eq!(
            said(&entry),
            "Queued “fix/zoom” for “Take the marked work”, to be merged as well, \
             but it can’t be taken yet."
        );
    }
}
