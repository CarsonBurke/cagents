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
    terminal_ipc::capabilities::Capability,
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
    /// Whether the daemon can start bots for new candidates.
    new_candidates: bool,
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

/// What the daemon said when the queue was read.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    /// `None` from a daemon without one.
    queue: Option<Queue>,
    /// Whether it can start bots for new candidates.
    new_candidates: bool,
}

#[derive(Debug, Clone)]
pub enum Action {
    Read(u64, Result<Answer, String>),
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
    /// A finished steward run's chat was looked up in saved chats or on the
    /// background service.
    OpenedRun {
        place: Place,
        result: Result<OpenedRun, String>,
    },
}

#[derive(Debug, Clone)]
pub enum OpenedRun {
    Saved(Box<crate::persistence::SavedConversation>),
    Run {
        agent: Box<crate::agent_execution::Agent>,
        active: bool,
    },
    Unavailable(&'static str),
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
                    result: result.map(|answer| answer.queue),
                })
            }
            Command::OpenAgent(agent) => self.open_steward_agent(agent, place),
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
                if let Ok(answer) = result {
                    self.steward.new_candidates = answer.new_candidates;
                    self.steward.show(ticket, answer.queue);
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
            Action::OpenedRun { place, result } => match result {
                Ok(opened) => self.show_opened_run(opened),
                Err(error) => {
                    self.steward_change_failed(place, "The run’s chat couldn’t be opened.", error)
                }
            },
        }
    }

    /// Shows the chat a run was found to have, or says why it has none.
    pub(super) fn show_opened_run(&mut self, opened: OpenedRun) -> Task<Message> {
        match opened {
            OpenedRun::Saved(entry) => {
                if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
                    Task::none()
                } else {
                    self.resume_saved_conversation(*entry)
                }
            }
            OpenedRun::Run { agent, active } => {
                if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
                    Task::none()
                } else {
                    let card_id = CardId::from_uuid(agent.id.as_uuid());
                    let returning_as_chat = matches!(
                        agent.session,
                        Some(crate::agent_execution::HostedSession::Chat(_))
                    ) && agent.console.is_none();
                    if let Some(closed) = self
                        .closed_pane(card_id)
                        .filter(|card| {
                            !(if returning_as_chat {
                                cagents_window_store::card_may_return_as_chat(card)
                            } else {
                                cagents_window_store::chat_may_return(card)
                            })
                        })
                        .cloned()
                    {
                        if active || self.steward_run_is_active(agent.id) {
                            if let Some(task) = self.reveal_closed_chat_elsewhere(&closed) {
                                task
                            } else {
                                self.status = Some(TransientNotice::warning(
                                    Raised::Asked,
                                    "This agent's pane was closed in this window.",
                                ));
                                Task::none()
                            }
                        } else if let Some(saved) = self.saved_chat_of_agent(&agent) {
                            self.resume_saved_conversation(saved)
                        } else if let Some(task) = self.try_reopen_closed_chat(&closed, true) {
                            task
                        } else {
                            self.status = Some(TransientNotice::warning(
                                Raised::Asked,
                                "This agent's pane was closed in this window.",
                            ));
                            Task::none()
                        }
                    } else {
                        self.open_agent_pane(&agent, "").unwrap_or_else(Task::none)
                    }
                }
            }
            OpenedRun::Unavailable(reason) => {
                self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                Task::none()
            }
        }
    }

    /// Whether this window still considers the steward run of `agent` active
    /// and potentially writing to its conversation.
    fn steward_run_is_active(&self, agent: crate::model::AgentId) -> bool {
        let card_id = CardId::from_uuid(agent.as_uuid());
        let known_agent = self
            .workspace_model
            .agents
            .iter()
            .find(|listed| listed.id == agent)
            .or_else(|| self.withdrawn_automation_agent(card_id));
        let entry_held = self.steward.queue.as_deref().and_then(|queue| {
            queue
                .entries
                .iter()
                .find(|entry| entry.agent == Some(agent))
                .map(crate::candidates::steward::Entry::is_held)
        });
        known_agent.map_or(entry_held.unwrap_or(false), |listed| {
            !listed.closed && entry_held.unwrap_or(true)
        })
    }

    /// Opens the chat of a steward run's agent: live panes and locally saved
    /// chats open at once; a finished run that was never opened in
    /// this window is fetched from the background service like Run history.
    fn open_steward_agent(&mut self, agent: crate::model::AgentId, place: Place) -> Task<Message> {
        let prefix = agent.to_string();
        let card_id = CardId::from_uuid(agent.as_uuid());
        let firing = self.steward.queue.as_deref().and_then(|queue| {
            queue
                .entries
                .iter()
                .find(|entry| entry.agent == Some(agent))
                .and_then(|entry| entry.firing)
        });
        let run_active = self.steward_run_is_active(agent);
        if run_active {
            let returning_as_chat = self
                .workspace_model
                .agents
                .iter()
                .find(|listed| listed.id == agent)
                .or_else(|| self.withdrawn_automation_agent(card_id))
                .is_some_and(|listed| {
                    matches!(
                        listed.session,
                        Some(crate::agent_execution::HostedSession::Chat(_))
                    ) && listed.console.is_none()
                });
            if let Some(closed) = self
                .closed_pane(card_id)
                .filter(|card| {
                    !(if returning_as_chat {
                        cagents_window_store::card_may_return_as_chat(card)
                    } else {
                        cagents_window_store::chat_may_return(card)
                    })
                })
                .cloned()
            {
                if let Some(why) = self.session_link_held() {
                    self.status = Some(TransientNotice::warning(Raised::Asked, why));
                    return Task::none();
                }
                if let Some(task) = self.reveal_closed_chat_elsewhere(&closed) {
                    return task;
                }
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "This agent's pane was closed in this window.",
                ));
                return Task::none();
            }
            if let Some(task) = self.try_open_agent_in_window(&prefix) {
                return task;
            }
        } else if let Some(closed) = self
            .closed_pane(card_id)
            .or_else(|| {
                if self.card_state(card_id).is_some() {
                    None
                } else {
                    self.recently_closed
                        .iter()
                        .rev()
                        .map(|(state, _)| state)
                        .find(|state| state.id == card_id)
                }
            })
            .cloned()
        {
            if let Some(why) = self.session_link_held() {
                self.status = Some(TransientNotice::warning(Raised::Asked, why));
                return Task::none();
            }
            if let Some(task) = self.try_reopen_closed_chat(&closed, true) {
                return task;
            }
            if let Some(saved) = self
                .workspace_model
                .agents
                .iter()
                .find(|listed| listed.id == agent)
                .or_else(|| self.withdrawn_automation_agent(card_id))
                .and_then(|listed| self.saved_chat_of_agent(listed))
            {
                return self.resume_saved_conversation(saved);
            }
            if firing.is_none() {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "This agent's pane was closed in this window.",
                ));
                return Task::none();
            }
        } else if let Some(task) = self.try_open_agent_in_window(&prefix) {
            return task;
        }
        let Some(firing) = firing else {
            return self.open_agent_tab(&prefix);
        };
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let context = super::automation_ui::transport::Context::capture();
        let opens_writable_pane = !self.workspace_write_held();
        let allow_saved = !run_active;
        iced::Task::future(async move {
            tokio::task::spawn_blocking(move || {
                find_run_chat(
                    store.as_deref(),
                    context,
                    card_id,
                    firing,
                    opens_writable_pane,
                    allow_saved,
                )
            })
            .await
            .unwrap_or_else(|error| {
                let activity = request_failure::Activity::ViewAutomations;
                Err(request_failure::Failure::of(activity, error).into_text())
            })
        })
        .then(move |outcome| match outcome {
            Ok((opened, labels, opened_model)) => seen_with_run(labels, opened_model).chain(
                cosmic::task::message(Message::Steward(Action::OpenedRun {
                    place: place.clone(),
                    result: Ok(opened),
                })),
            ),
            Err(error) => cosmic::task::message(Message::Steward(Action::OpenedRun {
                place: place.clone(),
                result: Err(error),
            })),
        })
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
        self.automation_ui
            .offer_starts(crate::automation_ui::DaemonStarts {
                steward_queue: queue.is_some(),
                new_candidates: self.steward.new_candidates,
            });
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
                    format!(
                        "Queued “{label}” for “{}”{how}.",
                        crate::hidden_text::shown_line(&automation.name)
                    ),
                ),
                (Some(automation), Some(note)) => warning(format!(
                    "Queued “{label}” for “{}”{how}, but it can’t be taken yet.",
                    crate::hidden_text::shown_line(&automation.name)
                ))
                .with_details(note.clone()),
                (None, _) => warning(format!(
                    "Queued “{label}”{how}, but no bot that is on takes it."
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

pub(super) type RunChatLookup = (
    OpenedRun,
    Vec<(crate::model::AgentId, String)>,
    Option<crate::workspace_model::WorkspaceModel>,
);

/// Takes in what was read along with a run's chat, which has to be here before
/// that is shown.
pub(super) fn seen_with_run(
    labels: Vec<(crate::model::AgentId, String)>,
    opened_model: Option<crate::workspace_model::WorkspaceModel>,
) -> Task<Message> {
    use super::workspace_model_sync::ModelUpdate;
    let observed =
        |update| cosmic::task::message(Message::WorkspaceModelObserved(Box::new(update)));
    let labels = if labels.is_empty() {
        Task::none()
    } else {
        observed(ModelUpdate::AgentLabels(labels))
    };
    labels.chain(opened_model.map_or_else(Task::none, |model| observed(ModelUpdate::Read(model))))
}

/// Looks up a run's chat off the update thread: first in this window's saved
/// chats, then via the background service's firing detail so finished runs that
/// were never opened in this window can still be opened.
pub(super) fn find_run_chat(
    store: Option<&crate::persistence::StateStore>,
    context: super::automation_ui::transport::Context,
    card_id: CardId,
    firing: uuid::Uuid,
    opens_writable_pane: bool,
    allow_saved: bool,
) -> Result<RunChatLookup, String> {
    if allow_saved
        && let Some(store) = store
        && let Ok(saved) = store.saved_conversations()
        && let Some(entry) = saved
            .into_iter()
            .find(|entry| !entry.open && entry.card == card_id)
    {
        return Ok((OpenedRun::Saved(Box::new(entry)), Vec::new(), None));
    }
    let (response, labels, opened_model, _) = super::automation_ui::open_run_on_client(
        context,
        crate::automations::Request::ShowFiring { id: firing },
        true,
        opens_writable_pane,
    )?;
    let crate::automations::Response::Detail(detail) = response else {
        return Err("The background service sent an unexpected answer.".to_owned());
    };
    let Some(agent) = crate::automation_ui::openable_run_agent(&detail).cloned() else {
        if let Some(agent) = &detail.agent
            && (agent.closed || !detail.firing.state.is_active())
            && let Some(saved) =
                super::resume_ui::saved_chat_of_agent(agent, detail.firing.name.clone())
        {
            return Ok((OpenedRun::Saved(Box::new(saved)), Vec::new(), None));
        }
        return Ok((
            OpenedRun::Unavailable(unavailable_steward_run(&detail)),
            Vec::new(),
            None,
        ));
    };
    Ok((
        OpenedRun::Run {
            agent: Box::new(agent),
            active: detail.firing.state.is_active(),
        },
        labels,
        opened_model,
    ))
}

fn unavailable_steward_run(detail: &crate::automations::RunDetail) -> &'static str {
    if let Some(agent) = &detail.agent
        && agent.closed
    {
        return "This agent was closed and has no saved chat to open.";
    }
    if detail.firing.state.is_active() {
        return "This run's chat is still starting.";
    }
    match &detail.agent {
        None => {
            "This run ended before its chat started. Its details are in Run history under Bots."
        }
        Some(_) => "This run has no saved chat to open. Its details are in Run history under Bots.",
    }
}

/// Sends one request for the queue off the update thread. Only a change
/// starts a daemon: with none, nothing is queued to read.
fn request(
    request: Request,
    answer: impl FnOnce(Result<Answer, String>) -> Action + Send + 'static,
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
            let queue = client
                .steward_queue(context.authority(), request)
                .map_err(|error| request_failure::message(error, activity, scoped))?;
            Ok(Answer {
                queue,
                new_candidates: client.supports(Capability::NewCandidates),
            })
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
        drop(app.update_steward_ui(Action::Read(
            1,
            Ok(Answer {
                queue: Some(Queue::default()),
                new_candidates: true,
            }),
        )));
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
            queued_by: None,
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
            queued_by: None,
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
            "Queued “fix/zoom”, but no bot that is on takes it."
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

    fn closed_chat_card(directory: &Path, session_id: Option<&str>) -> CardState {
        let mut session = crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            directory.to_path_buf(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap();
        session.launch.session_id = session_id.map(str::to_owned);
        CardState {
            id: CardId::new(),
            generation: 1,
            title: "Steward PR #42".into(),
            width_fraction: 0.5,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: None,
                },
            },
            kind: CardKind::Chat(session),
        }
    }

    #[test]
    fn opening_a_finished_steward_runs_chat_resumes_its_closed_session() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_chat_card(directory.path(), Some("steward-saved-session"));
        let agent = crate::model::AgentId::from_uuid(closed.id.as_uuid());
        Arc::make_mut(&mut app.durable).cards.push(closed);

        drop(app.steward_command(Command::OpenAgent(agent), Place::PullRequest(CardId::new())));

        assert!(
            app.status.is_none(),
            "resuming a closed steward run's saved chat should not warn: {:?}",
            app.status
        );
        assert!(
            app.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(
                        &card.kind,
                        CardKind::Chat(session)
                            if session.launch.session_id.as_deref() == Some("steward-saved-session")
                    )
            }),
            "a resumed open chat card should be placed for the finished steward run"
        );
    }

    #[test]
    fn opening_a_finished_steward_run_without_a_saved_chat_warns_clearly() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let failed = closed_chat_card(directory.path(), None);
        let agent = crate::model::AgentId::from_uuid(failed.id.as_uuid());
        Arc::make_mut(&mut app.durable).cards.push(failed);

        drop(app.steward_command(Command::OpenAgent(agent), Place::Candidates(Vec::new())));
        let notice = app.status.take().expect("the person is told");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
        assert!(
            !notice.message.contains("device"),
            "avoid 'device' in user-facing copy: {}",
            notice.message
        );

        drop(app.steward_command(
            Command::OpenAgent(crate::model::AgentId::new()),
            Place::Candidates(Vec::new()),
        ));
        let missing = app.status.take().expect("the person is told");
        assert_eq!(missing.severity, NoticeSeverity::Warning);
        assert!(
            missing.message.contains("no saved chat"),
            "{}",
            missing.message
        );
        assert!(
            !missing.message.contains("device"),
            "avoid 'device' in user-facing copy: {}",
            missing.message
        );
    }

    #[test]
    fn opening_a_steward_run_from_background_lookup_resumes_or_warns_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_chat_card(directory.path(), Some("steward-stored-session"));
        let CardKind::Chat(session) = closed.kind else {
            unreachable!()
        };
        let saved = crate::persistence::SavedConversation {
            card: closed.id,
            title: closed.title,
            session,
            open: false,
            updated_at_unix_ms: 1,
        };
        drop(app.update_steward_ui(Action::OpenedRun {
            place: Place::Candidates(Vec::new()),
            result: Ok(OpenedRun::Saved(Box::new(saved))),
        }));
        assert!(app.status.is_none());
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("steward-stored-session")
                )
        }));

        let unavailable =
            "This run ended before its chat started. Its details are in Run history under Bots.";
        drop(app.update_steward_ui(Action::OpenedRun {
            place: Place::Candidates(Vec::new()),
            result: Ok(OpenedRun::Unavailable(unavailable)),
        }));
        let notice = app.status.take().expect("unavailable run warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(notice.message, unavailable);
        assert!(!notice.message.contains("device"));
    }

    #[test]
    fn opening_a_closed_steward_automation_run_reopens_its_closed_pane() {
        use crate::{
            agent_execution::{Agent, HostedSession, Origin},
            candidates::steward::{Entry, State as At},
            model::{AgentId, ChannelId},
            work::ItemKey,
        };

        let directory = tempfile::tempdir().unwrap();
        let automation = uuid::Uuid::new_v4();

        // A finished steward run whose automation agent is closed and whose
        // pane was closed in this window reopens instead of being refused.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_chat_card(directory.path(), Some("steward-automation-session"));
        let card_id = closed.id;
        let CardKind::Chat(session) = closed.kind.clone() else {
            unreachable!()
        };
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        let agent_id = AgentId::from_uuid(card_id.as_uuid());
        agent.id = agent_id;
        agent.origin = Origin::Automation { id: automation };
        agent.closed = true;
        agent.session = Some(HostedSession::Chat(session));
        app.workspace_model.agents.push(agent);
        Arc::make_mut(&mut app.durable).cards.push(closed);
        assert_eq!(app.automation_for_card(card_id), Some(automation));

        drop(app.steward_command(Command::OpenAgent(agent_id), Place::Candidates(Vec::new())));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("steward-automation-session")
                )
        }));

        // When the closed pane predates learning the conversation ID, fall back
        // to the closed steward agent's saved chat session.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let tombstone = closed_chat_card(directory.path(), None);
        let agent_id = AgentId::from_uuid(tombstone.id.as_uuid());
        let CardKind::Chat(saved_session) =
            closed_chat_card(directory.path(), Some("steward-agent-fallback")).kind
        else {
            unreachable!()
        };
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.id = agent_id;
        agent.origin = Origin::Automation { id: automation };
        agent.closed = true;
        agent.session = Some(HostedSession::Chat(saved_session));
        app.workspace_model.agents.push(agent);
        Arc::make_mut(&mut app.durable).cards.push(tombstone);

        drop(app.steward_command(
            Command::OpenAgent(agent_id),
            Place::PullRequest(CardId::new()),
        ));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("steward-agent-fallback")
                )
        }));

        // A closed pane kept only in recently_closed for a closed automation
        // agent also reopens when opened from the steward queue.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let recent = closed_chat_card(directory.path(), Some("steward-recent-session"));
        let card_id = recent.id;
        let agent_id = AgentId::from_uuid(card_id.as_uuid());
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.id = agent_id;
        agent.origin = Origin::Automation { id: automation };
        agent.closed = true;
        app.workspace_model.agents.push(agent);
        app.recently_closed.push((recent, None));
        assert!(app.closed_pane(card_id).is_none());

        drop(app.steward_command(Command::OpenAgent(agent_id), Place::Candidates(Vec::new())));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("steward-recent-session")
                )
        }));

        // An active steward run whose pane was closed still refuses to reopen a
        // second writer, then reopens once the queue records that the run ended.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_chat_card(directory.path(), Some("steward-active-then-done"));
        let agent_id = AgentId::from_uuid(closed.id.as_uuid());
        let CardKind::Chat(session) = closed.kind.clone() else {
            unreachable!()
        };
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.id = agent_id;
        agent.origin = Origin::Automation { id: automation };
        agent.closed = false;
        agent.session = Some(HostedSession::Chat(session));
        app.workspace_model.agents.push(agent);
        Arc::make_mut(&mut app.durable).cards.push(closed);
        let mut entry = Entry {
            id: uuid::Uuid::new_v4(),
            item: ItemRef {
                project: "/src/atlas".into(),
                key: ItemKey::Branch("fix/steward".into()),
                pull_request: None,
            },
            mode: Mode::Soft,
            state: At::Running,
            queued_at_unix_ms: 1,
            queued_by: None,
            finished_at_unix_ms: None,
            automation: None,
            firing: Some(uuid::Uuid::new_v4()),
            agent: Some(agent_id),
            note: None,
        };
        app.steward.queue = Some(Arc::new(Queue {
            entries: vec![entry.clone()],
        }));

        drop(app.steward_command(Command::OpenAgent(agent_id), Place::Candidates(Vec::new())));
        let notice = app.status.take().expect("active closed run warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
        assert!(
            !app.durable
                .cards
                .iter()
                .any(|card| card.existence.is_open())
        );

        entry.state = At::Done;
        entry.finished_at_unix_ms = Some(2);
        app.steward.queue = Some(Arc::new(Queue {
            entries: vec![entry],
        }));

        drop(app.steward_command(Command::OpenAgent(agent_id), Place::Candidates(Vec::new())));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("steward-active-then-done")
                )
        }));

        // Even when workspace_model.agents does not yet list an active held
        // steward run, an explicit close tombstone refuses rather than opening
        // a second writer, and an active OpenedRun::Run answer also refuses.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_chat_card(directory.path(), Some("steward-held-not-in-model"));
        let agent_id = AgentId::from_uuid(closed.id.as_uuid());
        let CardKind::Chat(session) = closed.kind.clone() else {
            unreachable!()
        };
        Arc::make_mut(&mut app.durable).cards.push(closed);
        app.steward.queue = Some(Arc::new(Queue {
            entries: vec![Entry {
                id: uuid::Uuid::new_v4(),
                item: ItemRef {
                    project: "/src/atlas".into(),
                    key: ItemKey::Branch("fix/steward-race".into()),
                    pull_request: None,
                },
                mode: Mode::Soft,
                state: At::Running,
                queued_at_unix_ms: 1,
                queued_by: None,
                finished_at_unix_ms: None,
                automation: None,
                firing: Some(uuid::Uuid::new_v4()),
                agent: Some(agent_id),
                note: None,
            }],
        }));

        drop(app.steward_command(Command::OpenAgent(agent_id), Place::Candidates(Vec::new())));
        let notice = app.status.take().expect("held run absent from model warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
        assert!(
            !app.durable
                .cards
                .iter()
                .any(|card| card.existence.is_open())
        );

        app.steward.queue = None;
        let mut live_agent = Agent::fixture_placed_in(ChannelId::new());
        live_agent.id = agent_id;
        live_agent.origin = Origin::Automation { id: automation };
        live_agent.closed = false;
        live_agent.session = Some(HostedSession::Chat(session));
        drop(app.update_steward_ui(Action::OpenedRun {
            place: Place::Candidates(Vec::new()),
            result: Ok(OpenedRun::Run {
                agent: Box::new(live_agent),
                active: true,
            }),
        }));
        let notice = app.status.take().expect("active OpenedRun::Run warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
        assert!(
            !app.durable
                .cards
                .iter()
                .any(|card| card.existence.is_open())
        );
    }
}
