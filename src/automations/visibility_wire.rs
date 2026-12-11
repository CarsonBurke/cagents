use super::*;

/// Postcard's structs are positional. Older peers use these exact layouts,
/// including when a definition is followed by more fields or list entries.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Definition", rename = "Definition")]
struct BaselineDefinition {
    name: String,
    prompt: String,
    agent: agent_execution::Spec,
    schedule: Schedule,
    session_mode: SessionMode,
    precheck: Option<Precheck>,
    #[serde(skip)]
    visibility: Option<Visibility>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Summary", rename = "Summary")]
struct BaselineSummary {
    id: Uuid,
    revision: u64,
    name: String,
    provider: crate::agent::Provider,
    directory: std::path::PathBuf,
    enabled: bool,
    next: Option<Occurrence>,
    active_firing: Option<Uuid>,
    last_state: Option<FiringState>,
    blocked: Option<String>,
    #[serde(skip, default = "baseline_visibility")]
    visibility: Visibility,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RunDetail", rename = "RunDetail")]
struct BaselineRunDetail {
    definition: Definition,
    firing: Firing,
    agent: Option<agent_execution::Agent>,
    run: Option<agent_execution::Run>,
    #[serde(skip)]
    chat_detached: bool,
}

fn baseline_visibility() -> Visibility {
    Visibility::Headless
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Automation", rename = "Automation")]
struct BaselineAutomation {
    id: Uuid,
    revision: u64,
    execution_revision: u64,
    definition: Definition,
    target_identity: DirectoryIdentity,
    enabled: bool,
    created_ms: u64,
    updated_ms: u64,
    next: Option<Occurrence>,
    active_firing: Option<Uuid>,
    reuse_agent: Option<crate::model::AgentId>,
    channel: Option<ChannelId>,
    blocked: Option<String>,
    #[serde(skip)]
    requested_by: Option<agent_execution::Lineage>,
}

impl Serialize for Automation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            Automation::serialize(self, serializer)
        } else {
            BaselineAutomation::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Automation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            Automation::deserialize(deserializer)
        } else {
            BaselineAutomation::deserialize(deserializer)
        }
    }
}

impl Serialize for Definition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            Definition::serialize(self, serializer)
        } else {
            BaselineDefinition::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Definition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            Definition::deserialize(deserializer)
        } else {
            BaselineDefinition::deserialize(deserializer)
        }
    }
}

impl Serialize for Summary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            Summary::serialize(self, serializer)
        } else {
            BaselineSummary::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Summary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            Summary::deserialize(deserializer)
        } else {
            BaselineSummary::deserialize(deserializer)
        }
    }
}

impl Serialize for RunDetail {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            RunDetail::serialize(self, serializer)
        } else {
            BaselineRunDetail::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for RunDetail {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            RunDetail::deserialize(deserializer)
        } else {
            BaselineRunDetail::deserialize(deserializer)
        }
    }
}

pub(super) fn saved_default() -> Option<Visibility> {
    Some(Visibility::default())
}
