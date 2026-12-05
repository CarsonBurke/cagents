//! The window's copy of the saved commands and of the commands agents asked
//! to save, read in the background whenever the daemon says either changed,
//! and the Commands view of the Automations pane that shows them.
//!
//! The palette reads only this copy, so typing never waits on the daemon.
use super::automation_ui::transport;
use super::request_failure::{self, Activity};
use super::*;
use crate::command_ui::{Catalog, Effect, Leave};
use crate::commands::{MAX_PAGE, ProposalSummary, Request, Response, Summary};

#[derive(Default)]
pub(super) struct Commands {
    pub(super) rows: Vec<Summary>,
    pub(super) catalog: Catalog,
    proposals: Vec<ProposalSummary>,
    /// A read is in flight; another change while it is reads once more
    /// after it, rather than racing it.
    reading: bool,
    stale: bool,
    reading_proposals: bool,
    stale_proposals: bool,
    /// Whether the Automations pane shows its Commands view.
    shown: bool,
    pub(super) pane: crate::command_ui::State,
}

impl Commands {
    pub(super) fn shown(&self) -> bool {
        self.shown
    }

    pub(super) fn find(&self, id: uuid::Uuid) -> Option<&Summary> {
        self.rows.iter().find(|row| row.id == id)
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// The daemon's command list changed, or the window started watching it.
    Changed,
    ProposalsChanged,
    Read(Arc<Result<Vec<Summary>, String>>),
    ProposalsRead(Arc<Result<Vec<ProposalSummary>, String>>),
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
            _ => Err("The daemon answered the command list with something else".into()),
        },
        |row| row.id,
    )
}

fn read_proposals() -> Result<Vec<ProposalSummary>, String> {
    read_pages(
        Activity::ViewCommands,
        |after| Request::Proposals {
            after,
            limit: MAX_PAGE as u32,
        },
        |response| match response {
            Response::Proposals(rows) => Ok(rows),
            // Only the user approves; a window an agent runs in has none to
            // show.
            Response::Refused(crate::commands::RunError::PermissionDenied(_)) => Ok(Vec::new()),
            Response::Refused(error) => Err(error.to_string()),
            _ => Err("The daemon answered the command requests with something else".into()),
        },
        |row| row.id,
    )
}

/// Runs a saved-command request off the UI thread, on a connection that may
/// start the daemon, as a request the reader made.
pub(super) fn send(request: Request) -> iced::Task<Result<Response, String>> {
    iced::Task::future(async move {
        tokio::task::spawn_blocking(move || {
            let activity = Activity::command(&request);
            let context = transport::Context::capture();
            let scoped = context.is_scoped();
            context
                .connect(activity)?
                .command(request)
                .map_err(|error| request_failure::message(error, activity, scoped))
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
    })
}

fn background<T: Send + 'static>(
    read: fn() -> Result<T, String>,
    done: fn(Arc<Result<T, String>>) -> Action,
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
            Action::ProposalsChanged => {
                if self.commands.reading_proposals {
                    self.commands.stale_proposals = true;
                    return Task::none();
                }
                self.commands.reading_proposals = true;
                background(read_proposals, Action::ProposalsRead)
            }
            Action::Read(result) => {
                self.commands.reading = false;
                match &*result {
                    Ok(rows) => {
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
                // An open palette lists the commands as they are now.
                self.refresh_palette();
                let reread = if std::mem::take(&mut self.commands.stale) {
                    self.update_commands(Action::Changed)
                } else {
                    Task::none()
                };
                Task::batch([reread, self.command_pane_effect(effect)])
            }
            Action::ProposalsRead(result) => {
                self.commands.reading_proposals = false;
                match &*result {
                    Ok(rows) => self.commands.proposals = rows.clone(),
                    Err(error) => tracing::debug!(%error, "command request read failed"),
                }
                self.commands.pane.set_proposals(&self.commands.proposals);
                self.automation_ui
                    .set_command_requests(self.commands.proposals.len());
                if std::mem::take(&mut self.commands.stale_proposals) {
                    self.update_commands(Action::ProposalsChanged)
                } else {
                    Task::none()
                }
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
                        | crate::command_ui::Action::Select(_)
                        | crate::command_ui::Action::SelectProposal(_)
                ) {
                    self.refresh_command_choices();
                }
                let effect = self.commands.pane.update(action);
                self.command_pane_effect(effect)
            }
        }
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
                        result: Arc::new(result),
                    },
                )))
            }),
            Some(Effect::Run(command)) => self.start_command_run(
                super::palette_ui::command_run::Chosen::from_command(&command),
            ),
            Some(Effect::Leave(leave)) => {
                self.commands_hidden();
                self.update_automation_ui(match leave {
                    Leave::Automations => crate::automation_ui::Action::Browse,
                    Leave::RunHistory => crate::automation_ui::Action::AllHistory,
                })
            }
            Some(Effect::Reload) => {
                self.commands.catalog = Catalog::Reading;
                let _ = self
                    .commands
                    .pane
                    .set_catalog(&self.commands.rows, Catalog::Reading);
                self.update_commands(Action::Changed)
            }
            Some(Effect::Focus(id)) => iced::widget::operation::focus(id).map(cosmic::Action::App),
        }
    }

    /// Shows the Automations pane on its Commands view, opening the pane if
    /// it is closed.
    pub(super) fn show_commands(&mut self) -> Task<Message> {
        self.commands.shown = true;
        self.refresh_command_choices();
        let _ = self
            .commands
            .pane
            .set_catalog(&self.commands.rows, self.commands.catalog.clone());
        self.commands.pane.set_proposals(&self.commands.proposals);
        let open = self.open_utility_card(CardKind::Automations);
        // A window that has not read the list yet, or failed to, reads it now.
        let read = if self.commands.catalog == Catalog::Read {
            Task::none()
        } else {
            self.update_commands(Action::Changed)
        };
        Task::batch([open, read])
    }

    /// The Automations pane goes back to its own views.
    pub(super) fn commands_hidden(&mut self) {
        self.commands.shown = false;
    }

    /// Opens the Commands view on a new command's editor.
    pub(super) fn new_command(&mut self) -> Task<Message> {
        let show = self.show_commands();
        let effect = self.commands.pane.start_new();
        Task::batch([show, self.command_pane_effect(effect)])
    }

    /// Opens the Commands view on one command's page.
    pub(super) fn edit_command(&mut self, id: uuid::Uuid) -> Task<Message> {
        let show = self.show_commands();
        let effect = self.commands.pane.select(id);
        Task::batch([show, self.command_pane_effect(effect)])
    }

    pub(super) fn command_pane_view(&self) -> Element<'_, Message> {
        self.commands
            .pane
            .view()
            .map(|action| Message::Commands(Action::Pane(action)))
    }
}

#[cfg(test)]
mod tests;
