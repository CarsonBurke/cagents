//! Narrow authoritative metadata reads. None loads views or conversations.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::ModelProject;
use crate::agent_execution::Agent;
use crate::model::AgentId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Query {
    Identity,
    Projects,
    Agents,
    AgentLabels,
    /// The model's identity and sequence, which every edit advances, so a
    /// reader holding a model can tell whether it is still current. Only a
    /// daemon from [`WORKSPACE_SEQUENCE_PROTOCOL`] on answers it.
    ///
    /// [`WORKSPACE_SEQUENCE_PROTOCOL`]: crate::terminal_ipc::WORKSPACE_SEQUENCE_PROTOCOL
    Sequence,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Identity(Uuid),
    Projects {
        identity: Uuid,
        projects: Vec<ModelProject>,
    },
    Agents {
        identity: Uuid,
        #[serde(serialize_with = "crate::agent::for_older::known_entries")]
        agents: Vec<Agent>,
    },
    AgentLabels {
        identity: Uuid,
        labels: Vec<(AgentId, String)>,
    },
    Sequence {
        identity: Uuid,
        sequence: u64,
    },
}
