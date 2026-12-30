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

    pub(in crate::app) fn discard_found(
        &mut self,
        id: uuid::Uuid,
        found: String,
    ) -> Result<(), crate::control::ControlError> {
        self.client.discard_found(self.authority.clone(), id, found)
    }

    /// Reads or chooses the linked devices whose prompts an automation answers;
    /// `None` from a daemon that predates that.
    pub(in crate::app) fn prompt_devices(
        &mut self,
        request: crate::automations::prompts::devices::Request,
    ) -> Result<Option<crate::automations::prompts::devices::Devices>, crate::control::ControlError>
    {
        use crate::automations::prompts::devices::Reply;
        match self.client.prompt_devices(request)? {
            Some(Reply::Devices(devices)) => Ok(Some(devices)),
            None => Ok(None),
            Some(Reply::Linked(_)) => Err(crate::control::ControlError::UnexpectedResponse {
                expected: "linked devices",
                actual: "another device reply",
            }),
        }
    }

    /// The devices linked here, for an automation that answers none of them.
    pub(in crate::app) fn linked_devices(
        &mut self,
    ) -> Result<crate::automations::prompts::devices::Devices, crate::control::ControlError> {
        use crate::{
            automations::prompts::devices::{Device, Devices, Standing},
            device_trust::{Reply, Request},
        };
        let Reply::Links(links) = self.client.device_trust(Request::Links)? else {
            return Err(crate::control::ControlError::UnexpectedResponse {
                expected: "device links",
                actual: "another device reply",
            });
        };
        let devices = links.into_iter().map(|link| Device {
            device: link.device,
            standing: Standing::NotChosen,
            connection: None,
        });
        Ok(Devices {
            every: false,
            devices: devices.collect(),
        })
    }

    /// Whether `automation` is still there to keep the chats of its runs that
    /// are only read. Those the person took over are no longer its own, which
    /// the workspace model says.
    pub(in crate::app) fn has_automation(
        &mut self,
        automation: uuid::Uuid,
    ) -> Result<bool, crate::control::ControlError> {
        Ok(matches!(
            self.request_with_visibility(Request::Show { id: automation })?,
            Response::Automation(_)
        ))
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

    pub(in crate::app) fn request(self, request: Request) -> Result<Response, String> {
        let activity = Activity::automation(&request);
        let scoped = self.is_scoped();
        self.connect(activity)?
            .request_with_visibility(request)
            .map_err(|error| super::super::request_failure::message(error, activity, scoped))
    }

    pub(in crate::app) fn command(
        self,
        request: crate::commands::Request,
    ) -> Result<crate::commands::Response, String> {
        let activity = Activity::command(&request);
        let scoped = self.is_scoped();
        self.connect(activity)?
            .command(request)
            .map_err(|error| super::super::request_failure::message(error, activity, scoped))
    }

    /// The linked devices whose prompts `automation` answers: none on a daemon
    /// that predates them.
    pub(in crate::app) fn answered_devices(
        self,
        automation: uuid::Uuid,
    ) -> Result<crate::automations::prompts::devices::Devices, String> {
        use crate::automations::prompts::devices::Request;
        let activity = Activity::ReadBotDevices;
        let scoped = self.is_scoped();
        self.connect(activity)?
            .prompt_devices(Request::Read { automation })
            .map(Option::unwrap_or_default)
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
