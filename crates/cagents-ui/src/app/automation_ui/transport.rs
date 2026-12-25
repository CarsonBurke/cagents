//! Capture the original request scope before dispatching background work.
use super::super::request_failure::{Activity, Failure};
use std::path::{Path, PathBuf};

use crate::{
    agent_execution::Authority,
    automations::{Request, Response},
    control::ControlClient,
};

#[derive(Clone)]
pub(in crate::app) struct Context {
    authority: Authority,
    remote: bool,
    no_start: bool,
}

/// One selected connection retains the captured caller for every request in a
/// multi-request operation, including proposal discovery followed by its read.
pub(in crate::app) struct Connection {
    client: ControlClient,
    authority: Authority,
}

impl Connection {
    /// A connection a fixture made itself, such as one whose daemon is gone.
    #[cfg(test)]
    pub(in crate::app) fn from_client(client: ControlClient, authority: Authority) -> Self {
        Self { client, authority }
    }

    pub(in crate::app) fn proof(&self) -> &crate::model::HostSessionProof {
        self.client.proof()
    }

    pub(in crate::app) fn workspace_registry_identity(&mut self) -> Result<uuid::Uuid, String> {
        self.client
            .workspace_registry_identity()
            .map_err(|error| error.to_string())
    }

    pub(in crate::app) fn request(
        &mut self,
        request: Request,
    ) -> Result<Response, crate::control::ControlError> {
        self.client.automation(self.authority.clone(), request)
    }

    pub(in crate::app) fn request_with_visibility(
        &mut self,
        request: Request,
    ) -> Result<Response, crate::control::ControlError> {
        self.client
            .automation_with_visibility(self.authority.clone(), request)
    }

    /// A request to read or decide a proposal, whose saved command only a
    /// daemon that takes whole definitions carries. Both take the one form, so
    /// that the receipt can be held to what was read.
    pub(in crate::app) fn proposal(
        &mut self,
        request: Request,
    ) -> Result<Response, crate::control::ControlError> {
        use crate::terminal_ipc::capabilities::Capability;
        if self.client.supports(Capability::AutomationJson) {
            self.request_with_visibility(request)
        } else {
            self.request(request)
        }
    }

    pub(in crate::app) fn automations_by_command(
        &mut self,
    ) -> Result<std::collections::BTreeMap<uuid::Uuid, Vec<String>>, crate::control::ControlError>
    {
        self.client.automations_by_command(self.authority.clone())
    }

    pub(in crate::app) fn open_automation_pane(
        &mut self,
        agent: crate::model::AgentId,
        session: crate::agent_execution::HostedSession,
    ) -> Result<bool, crate::control::ControlError> {
        self.client
            .open_automation_pane(self.authority.clone(), agent, session)
            .map(|pane| pane.is_some())
    }

    /// Whether `agent`'s chat is `automation`'s own background run, shown
    /// because it waited for the person, which reading must leave with the
    /// automation. A daemon that says nothing of a run's visibility has none.
    pub(in crate::app) fn background_run_keeps(
        &mut self,
        automation: uuid::Uuid,
        agent: crate::model::AgentId,
    ) -> Result<bool, crate::control::ControlError> {
        use crate::automations::Visibility;
        let Response::Automation(automation) =
            self.request_with_visibility(Request::Show { id: automation })?
        else {
            return Ok(false);
        };
        for id in automation.held() {
            let Response::Detail(detail) =
                self.request_with_visibility(Request::ShowFiring { id })?
            else {
                continue;
            };
            if detail.agent.as_ref().is_some_and(|run| run.id == agent) {
                return Ok(detail.definition.visibility == Some(Visibility::Headless)
                    && !detail.chat_detached
                    && (detail.firing.state.is_active() || detail.firing.release_pending));
            }
        }
        Ok(false)
    }

    pub(in crate::app) fn read_workspace_model(
        &mut self,
    ) -> Result<crate::workspace_model::WorkspaceModel, crate::control::ControlError> {
        self.client.read_workspace_model()
    }

    /// A saved-command request, with the captured caller's authority.
    pub(in crate::app) fn command(
        &mut self,
        request: crate::commands::Request,
    ) -> Result<crate::commands::Response, crate::control::ControlError> {
        self.client.command(self.authority.clone(), request)
    }

    /// As [`Self::command`], for the person's own change to a command, or
    /// their approval of one. They were `told` which automations follow it, or
    /// that any might, so those go on with it. One that can't stops at its
    /// next run, which says why.
    pub(in crate::app) fn change_command(
        &mut self,
        request: crate::commands::Request,
        told: Option<&[String]>,
    ) -> Result<crate::commands::Response, crate::control::ControlError> {
        use crate::commands::{Change, ProposalState, Response};
        let response = self.command(request)?;
        let changed = match &response {
            Response::Command(command) => Some((command.id, command.revision)),
            Response::Proposal(proposal) => match (proposal.change, proposal.state) {
                (Change::Edit { command, .. }, ProposalState::Approved { revision, .. }) => {
                    Some((command, revision))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some((command, revision)) = changed
            && told.is_none_or(|told| !told.is_empty())
            && let Err(error) =
                self.client
                    .follow_command(self.authority.clone(), command, revision, told)
        {
            tracing::warn!(%command, %error, "could not have automations follow a changed command");
        }
        Ok(response)
    }

    /// Every live session the captured caller may list, with the lineage
    /// each continues.
    pub(in crate::app) fn directory(
        &mut self,
    ) -> Result<crate::agent_execution::directory::Directory, crate::control::ControlError> {
        use crate::agent_execution::{Operation, Reply, directory::Scope};
        match self
            .client
            .agent(self.authority.clone(), Operation::Directory(Scope::All))?
        {
            Reply::Directory(directory) => Ok(directory),
            _ => Err(crate::control::ControlError::UnexpectedResponse {
                expected: "session directory",
                actual: "another agent reply",
            }),
        }
    }

    /// Stable agent names, read on the same captured connection, so an
    /// explicit Open names its agent before adoption.
    pub(in crate::app) fn read_agent_labels(
        &mut self,
    ) -> Result<Vec<(crate::model::AgentId, String)>, crate::control::ControlError> {
        self.client.read_agent_labels().map(|(_, labels)| labels)
    }
}

impl Context {
    pub(in crate::app) fn capture() -> Self {
        Self {
            authority: Authority::from_environment(),
            remote: crate::device::is_remote(),
            no_start: crate::control::daemon_autostart_disabled(),
        }
    }

    pub(in crate::app) fn proposal(self, request: Request) -> Result<Response, String> {
        let activity = Activity::automation(&request);
        let scoped = self.is_scoped();
        self.connect(activity)?
            .proposal(request)
            .map_err(|error| super::super::request_failure::message(error, activity, scoped))
    }

    /// See [`Connection::change_command`].
    pub(in crate::app) fn change_command(
        self,
        request: crate::commands::Request,
        told: Option<&[String]>,
    ) -> Result<crate::commands::Response, String> {
        let activity = Activity::command(&request);
        let scoped = self.is_scoped();
        self.connect(activity)?
            .change_command(request, told)
            .map_err(|error| super::super::request_failure::message(error, activity, scoped))
    }

    pub(in crate::app) fn is_scoped(&self) -> bool {
        self.authority.token().is_some()
    }

    pub(in crate::app) fn connect(self, activity: Activity) -> Result<Connection, String> {
        let scoped = self.is_scoped();
        self.connect_with(
            activity,
            || {
                crate::terminal::existing_daemon_socket_path()
                    .map_err(|error| Failure::of(activity, error).into_text())
            },
            || super::super::request_failure::connect_ready(activity),
            |socket| {
                ControlClient::connect(socket).map_err(|error| {
                    super::super::request_failure::message(error, activity, scoped)
                })
            },
        )
    }

    /// Notification reads observe the selected host and never start one.
    pub(in crate::app) fn connect_existing(self) -> Result<Connection, String> {
        self.connect_existing_for(Activity::ViewLifecycle)
    }

    /// A background read for `activity`, from the selected host only.
    pub(in crate::app) fn connect_existing_for(
        mut self,
        activity: Activity,
    ) -> Result<Connection, String> {
        self.no_start = true;
        self.connect(activity)
    }

    #[cfg(test)]
    fn request_with(
        self,
        request: Request,
        selected: impl FnOnce() -> Result<PathBuf, String>,
        start: impl FnOnce() -> Result<ControlClient, String>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, String>,
    ) -> Result<Response, String> {
        self.connect_with(Activity::automation(&request), selected, start, connect)?
            .request(request)
            .map_err(|error| error.to_string())
    }

    /// `start` connects to a daemon it may start, on the connection that
    /// proved it ready; `connect` reaches the `selected` one.
    fn connect_with(
        self,
        activity: Activity,
        selected: impl FnOnce() -> Result<PathBuf, String>,
        start: impl FnOnce() -> Result<ControlClient, String>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, String>,
    ) -> Result<Connection, String> {
        // Resolving a remote socket can establish an SSH bridge. Refuse before
        // either resolver, not merely before sending the business request.
        if self.remote && self.authority.token().is_some() {
            return Err(Failure::remote(activity));
        }
        let client = if self.authority.token().is_some() || self.no_start {
            connect(&selected()?)?
        } else {
            start()?
        };
        // Automation carries its authority in the existing request envelope.
        // A refusal or lost connection never retries with User authority.
        Ok(Connection {
            client,
            authority: self.authority,
        })
    }
}

#[cfg(test)]
mod tests;
