//! The window's copy of the saved commands and of the commands agents asked
//! to save, read in the background whenever the daemon says either changed,
//! and the Commands view of the Automations pane that shows them.
//!
//! The palette reads only this copy, so typing never waits on the daemon.
use super::automation_ui::transport;
use super::request_failure::{self, Activity};
use super::*;
use crate::command_ui::{Catalog, Effect};
use crate::commands::{Follower, MAX_PAGE, Request, Response, Summary};
use crate::model::AgentId;

/// The automations that run each saved command.
pub(super) type Users = std::collections::BTreeMap<uuid::Uuid, Vec<Follower>>;

#[derive(Default)]
pub(super) struct Commands {
    pub(super) rows: Vec<Summary>,
    pub(super) catalog: Catalog,
    /// A read is in flight; another change while it is reads once more
    /// after it, rather than racing it.
    pub(super) reading: bool,
    pub(super) stale: bool,
    /// The automations that run each command, once the newest read of them
    /// has answered.
    users: Option<Users>,
    /// Numbers the reads of `users`, so that an older answer is told apart.
    users_read: u64,
    pub(super) pane: crate::command_ui::State,
}

impl Commands {
    pub(super) fn find(&self, id: uuid::Uuid) -> Option<&Summary> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// The automations that run the command `id`, or `None` while they aren't
    /// known.
    pub(super) fn users(&self, id: uuid::Uuid) -> Option<&[Follower]> {
        let users = self.users.as_ref()?;
        Some(users.get(&id).map_or(&[], Vec::as_slice))
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// The daemon's command list changed, or the window started watching it.
    Changed,
    Read(Arc<Result<Vec<Summary>, String>>),
    /// Which automations run each command was read.
    Users(u64, Arc<Result<Users, String>>),
    Pane(crate::command_ui::Action),
}

impl Action {
    /// Input from the reader, rather than a reply or a daemon's change.
    pub(super) fn is_from_reader(&self) -> bool {
        matches!(self, Self::Pane(action) if !action.background())
    }
}

/// Every page of a listing, read on one connection.
fn read_pages<T>(
    activity: Activity,
    page: impl Fn(Option<uuid::Uuid>) -> Request,
    rows: impl Fn(Response) -> Result<Vec<T>, String>,
    id: impl Fn(&T) -> uuid::Uuid,
) -> Result<Vec<T>, String> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    let mut client = context.connect_existing_for(activity)?;
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let response = client
            .command(page(after))
            .map_err(|error| request_failure::message(error, activity, scoped))?;
        let page = rows(response)?;
        let full = page.len() >= MAX_PAGE;
        after = page.last().map(&id);
        all.extend(page);
        if !full || after.is_none() {
            return Ok(all);
        }
    }
}

fn read_catalog() -> Result<Vec<Summary>, String> {
    read_pages(
        Activity::ViewCommands,
        |after| Request::List {
            after,
            limit: MAX_PAGE as u32,
        },
        |response| match response {
            Response::Listed(rows) => Ok(rows),
            Response::Refused(error) => Err(error.to_string()),
            _ => Err("The background service answered the command list with something else".into()),
        },
        |row| row.id,
    )
}

/// Reads the automations that run each saved command.
pub(super) fn read_users() -> Result<Users, String> {
    let activity = Activity::ViewAutomations;
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    context
        .connect_existing_for(activity)?
        .automations_by_command()
        .map_err(|error| request_failure::message(error, activity, scoped))
}

/// Runs a saved-command request off the UI thread, on a connection that may
/// start the daemon, as a request the reader made.
pub(super) fn send(request: Request) -> iced::Task<Result<Response, request_failure::Failure>> {
    let activity = Activity::command(&request);
    iced::Task::future(async move {
        tokio::task::spawn_blocking(move || {
            let context = transport::Context::capture();
            let scoped = context.is_scoped();
            context
                .connect(activity)?
                .command(request)
                .map_err(|error| request_failure::Failure::control(error, activity, scoped))
        })
        .await
        .unwrap_or_else(|error| Err(request_failure::Failure::of(activity, error)))
    })
}

fn background<T: Send + 'static>(
    read: fn() -> Result<T, String>,
    done: impl Fn(Arc<Result<T, String>>) -> Action + Send + 'static,
) -> Task<Message> {
    iced::Task::future(async move {
        tokio::task::spawn_blocking(read)
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
    })
    .map(move |result| cosmic::Action::App(Message::Commands(done(Arc::new(result)))))
}

impl Cagents {
    pub(super) fn update_commands(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Changed => {
                if self.commands.reading {
                    self.commands.stale = true;
                    return Task::none();
                }
                self.commands.reading = true;
                background(read_catalog, Action::Read)
            }
            Action::Read(result) => {
                self.commands.reading = false;
                let mut requests = Task::none();
                let mut users = Task::none();
                match &*result {
                    Ok(rows) => {
                        if self.commands.rows != *rows {
                            // An automation's page shows its command's text,
                            // and so does a request for one.
                            self.automation_ui.changed();
                            requests = self.requested_commands_changed();
                            // The open one's page says which automations its
                            // change leaves behind, and why.
                            if self.commands.pane.open_command().is_some() {
                                users = self.read_command_users();
                            }
                        }
                        self.commands.rows = rows.clone();
                        self.commands.catalog = Catalog::Read;
                    }
                    // A failed read keeps the commands last read: they are
                    // still what the daemon runs, most likely.
                    Err(error) if self.commands.rows.is_empty() => {
                        self.commands.catalog = Catalog::Failed(error.clone());
                    }
                    Err(error) => tracing::debug!(%error, "command list read failed"),
                }
                let effect = self
                    .commands
                    .pane
                    .set_catalog(&self.commands.rows, self.commands.catalog.clone());
                self.automation_ui.set_commands(&self.commands.rows);
                // An open palette lists the commands as they are now.
                self.show_read_commands();
                let reread = if std::mem::take(&mut self.commands.stale) {
                    self.update_commands(Action::Changed)
                } else {
                    Task::none()
                };
                Task::batch([reread, requests, users, self.command_pane_effect(effect)])
            }
            Action::Users(read, _) if read != self.commands.users_read => Task::none(),
            Action::Users(_, result) => {
                self.commands.users = match &*result {
                    Ok(users) => Some(users.clone()),
                    Err(error) => {
                        tracing::debug!(%error, "could not tell which automations run commands");
                        None
                    }
                };
                Task::none()
            }
            Action::Pane(action) => {
                if matches!(action, crate::command_ui::Action::Run) && self.refuse_workspace_write()
                {
                    return Task::none();
                }
                // The accounts and models an editor offers are read as it
                // opens, not on every keystroke in it.
                if matches!(
                    action,
                    crate::command_ui::Action::New
                        | crate::command_ui::Action::Edit
                        | crate::command_ui::Action::EditSaved(_)
                        | crate::command_ui::Action::Select(_)
                ) {
                    self.refresh_command_choices();
                }
                // What a change or removal reaches is said as it is asked for.
                let users = if matches!(
                    action,
                    crate::command_ui::Action::Edit
                        | crate::command_ui::Action::EditSaved(_)
                        | crate::command_ui::Action::Remove
                ) {
                    self.read_command_users()
                } else {
                    Task::none()
                };
                let settles = matches!(
                    action,
                    crate::command_ui::Action::Save | crate::command_ui::Action::Received { .. }
                );
                let effect = self.commands.pane.update(action);
                if settles {
                    self.save_unsent_text();
                }
                let saved = self.save_unsent_text_soon();
                Task::batch([users, self.command_pane_effect(effect), saved])
            }
        }
    }

    /// Reads which automations run each command, behind what is shown. What
    /// was read before no longer counts: until this answers, nobody knows.
    pub(super) fn read_command_users(&mut self) -> Task<Message> {
        self.commands.users = None;
        self.reread_command_users()
    }

    /// An automation changed: who follows a command is read again where a
    /// person may be about to change one, in the review of an agent's edit or
    /// with the command open. What is on screen stays until that answers.
    pub(super) fn command_users_changed(&mut self) -> Task<Message> {
        if self.reviews_command_edit() || self.commands.pane.open_command().is_some() {
            self.reread_command_users()
        } else {
            Task::none()
        }
    }

    fn reread_command_users(&mut self) -> Task<Message> {
        self.commands.users_read += 1;
        let read = self.commands.users_read;
        background(read_users, move |result| Action::Users(read, result))
    }

    fn refresh_command_choices(&mut self) {
        self.commands.pane.set_choices(
            self.automation_account_choices(),
            self.automation_models(),
            self.account_ui.turned_off().collect(),
        );
    }

    /// A run of `command` started, from the palette or the pane.
    pub(super) fn command_ran(&mut self, command: uuid::Uuid) -> Task<Message> {
        let effect = self.commands.pane.ran(command);
        self.command_pane_effect(effect)
    }

    pub(super) fn command_pane_effect(&mut self, effect: Option<Effect>) -> Task<Message> {
        match effect {
            None => Task::none(),
            Some(Effect::Request { sequence, request }) => send(*request).map(move |result| {
                cosmic::Action::App(Message::Commands(Action::Pane(
                    crate::command_ui::Action::Received {
                        sequence,
                        result: Arc::new(result.map_err(request_failure::Failure::into_text)),
                    },
                )))
            }),
            Some(Effect::Run(command)) => self.start_command_run(
                super::palette_ui::command_run::Chosen::from_command(&command),
            ),
            Some(Effect::OpenAgent(id)) => self.open_command_agent(id),
            Some(Effect::Show(section)) => self.update_automation_ui(section.enter()),
            Some(Effect::Reload) => {
                self.commands.catalog = Catalog::Reading;
                let _ = self
                    .commands
                    .pane
                    .set_catalog(&self.commands.rows, Catalog::Reading);
                self.update_commands(Action::Changed)
            }
            Some(Effect::ReviewProposal { id, revision }) => {
                self.update_automation_approval(super::automation_approval::Action::Open {
                    id,
                    revision,
                })
            }
            Some(Effect::Focus(id)) => iced::widget::operation::focus(id).map(cosmic::Action::App),
        }
    }

    /// The session of an agent whose pane was closed, as far as this window
    /// remembers it.
    fn closed_agent_session(&self, id: AgentId) -> Option<TerminalId> {
        let card = CardId::from_uuid(id.as_uuid());
        let closed = match self.card_state(card) {
            Some(state) => (!state.existence.is_open()).then_some(state),
            None => self
                .recently_closed
                .iter()
                .rev()
                .map(|(state, _)| state)
                .find(|state| state.id == card),
        };
        closed.and_then(notification_ui::card_session)
    }

    /// Opens the agent of a past run, bringing back its chat if that was
    /// closed since.
    fn open_command_agent(&mut self, id: AgentId) -> Task<Message> {
        if let Some(session) = self.closed_agent_session(id) {
            return self.open_session_link(session.to_string());
        }
        let agent = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.id == id)
            .cloned();
        let Some(agent) = agent else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This run's agent was closed, and this window has no record of its chat.",
            ));
            return Task::none();
        };
        self.open_agent_pane(&agent, " Its run stays in the command's history.")
            .unwrap_or_else(Task::none)
    }

    /// Shows the Automations pane on its Commands view, opening the pane if
    /// it is closed.
    pub(super) fn show_commands(&mut self) -> Task<Message> {
        self.automation_ui.show_commands();
        self.refresh_command_choices();
        let _ = self
            .commands
            .pane
            .set_catalog(&self.commands.rows, self.commands.catalog.clone());
        self.sync_pending_proposal_views();
        let open = self.open_utility_card(CardKind::Automations);
        // A window that has not read the list yet, or failed to, reads it now.
        let read = if self.commands.catalog == Catalog::Read {
            Task::none()
        } else {
            self.update_commands(Action::Changed)
        };
        let proposals = if self.automation_approval.has_read_commands() {
            Task::none()
        } else {
            self.command_requests_changed()
        };
        // Which automations run a command is said on its page.
        Task::batch([open, read, proposals, self.read_command_users()])
    }

    /// Opens the Commands view on a new command's editor.
    pub(super) fn new_command(&mut self) -> Task<Message> {
        let show = self.show_commands();
        let effect = self.commands.pane.start_new();
        Task::batch([show, self.command_pane_effect(effect)])
    }

    /// Opens the Commands view on a new command with what was written in a
    /// chat as its instructions.
    pub(super) fn save_as_command(&mut self, written: crate::command_ui::Written) -> Task<Message> {
        let show = self.show_commands();
        let effect = self.commands.pane.start_from(written);
        Task::batch([show, self.command_pane_effect(effect)])
    }

    /// Opens the Commands view on one command's editor.
    pub(super) fn edit_command(&mut self, id: uuid::Uuid) -> Task<Message> {
        let show = self.show_commands();
        let effect = self.commands.pane.edit_saved(id);
        Task::batch([show, self.command_pane_effect(effect)])
    }

    pub(super) fn command_pane_view(&self) -> Element<'_, Message> {
        let pane = &self.commands.pane;
        let users = pane
            .open_command()
            .and_then(|command| self.commands.users(command));
        pane.view(users)
            .map(|action| Message::Commands(Action::Pane(action)))
    }
}

#[cfg(test)]
mod tests;
