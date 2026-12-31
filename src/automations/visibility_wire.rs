use super::*;

/// Postcard's structs are positional. Older peers use these exact layouts,
/// including when a definition is followed by more fields or list entries.
/// The baseline knows only schedules: a definition with another trigger
/// travels only as [`crate::terminal_ipc::named::AutomationJson`].
#[derive(Serialize)]
#[serde(rename = "Definition")]
struct BaselineDefinitionRef<'a> {
    name: &'a String,
    prompt: &'a String,
    agent: &'a agent_execution::Spec,
    schedule: &'a Schedule,
    session_mode: &'a SessionMode,
    precheck: &'a Option<Precheck>,
}

#[derive(Deserialize)]
#[serde(rename = "Definition")]
struct BaselineDefinition {
    name: String,
    prompt: String,
    agent: agent_execution::Spec,
    schedule: Schedule,
    session_mode: SessionMode,
    precheck: Option<Precheck>,
}

/// What an older peer is told when it reads a definition it has no layout for.
pub const NEEDS_NEWER_PEER: &str =
    "This automation starts on an event this version of cagents can't show; update cagents";

/// What an older peer is told of a request to change a saved bot, which it
/// would show as one for a new bot.
pub const NEEDS_NEWER_FOR_CHANGE: &str =
    "An agent asks to change a bot, which this version of cagents can't show; update cagents";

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
    #[serde(skip)]
    waiting: Option<String>,
    blocked: Option<String>,
    #[serde(skip)]
    paused_because: Option<String>,
    #[serde(skip)]
    failed_because: Option<String>,
    #[serde(skip)]
    trigger_notes: Vec<TriggerNote>,
    #[serde(skip, default = "baseline_visibility")]
    visibility: Visibility,
    #[serde(skip)]
    event: Option<When>,
    #[serde(skip)]
    other_triggers: Vec<When>,
    #[serde(skip)]
    builtin: Option<builtin::Reference>,
    #[serde(skip)]
    command: Option<Uuid>,
    #[serde(skip)]
    pinned: bool,
    #[serde(skip)]
    project_agnostic: bool,
    #[serde(skip)]
    trigger_label: Option<String>,
    #[serde(skip)]
    trigger_count: usize,
    #[serde(skip)]
    channel: Option<ChannelId>,
    #[serde(skip)]
    own_channel: bool,
    #[serde(skip)]
    reuse_agent: Option<AgentId>,
    #[serde(skip)]
    runs_by_hand: Option<bool>,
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
    #[serde(skip)]
    prompt: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Firing", rename = "Firing")]
struct BaselineFiring {
    id: Uuid,
    automation: Uuid,
    name: String,
    revision: u64,
    trigger: Trigger,
    state: FiringState,
    release_pending: bool,
    cancel_requested: bool,
    created_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    agent: Option<crate::model::AgentId>,
    run: Option<crate::model::RunId>,
    skip: Option<SkipReason>,
    diagnostic: Option<String>,
    skipped_occurrences: Option<SkippedOccurrences>,
    #[serde(skip)]
    account: Option<RunAccount>,
    #[serde(skip)]
    said: Option<String>,
    #[serde(skip)]
    stopped_by: Option<StartProblem>,
    #[serde(skip)]
    command: Option<String>,
    #[serde(skip)]
    agreed_command: Option<u64>,
    #[serde(skip)]
    trigger_source: Option<String>,
    #[serde(skip)]
    trigger_id: Option<TriggerId>,
}

/// One that changes a saved bot isn't sent to a peer that reads this, which
/// would show it as a new one.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Proposal", rename = "Proposal")]
struct BaselineProposal {
    id: Uuid,
    revision: u64,
    owner: agent_execution::Origin,
    requested: Definition,
    definition: Definition,
    target_identity: DirectoryIdentity,
    channel_title: Option<String>,
    created_ms: u64,
    #[serde(with = "proposal_state_wire")]
    state: ProposalState,
    #[serde(skip)]
    changes: Option<Box<ProposedChange>>,
}

/// One that changes a saved bot looks like any other here. Asking for the
/// request itself says that it needs a newer peer, and one that couldn't be
/// listed would take the others with it.
#[derive(Serialize, Deserialize)]
#[serde(remote = "ProposalSummary", rename = "ProposalSummary")]
struct BaselineProposalSummary {
    id: Uuid,
    revision: u64,
    repository: std::path::PathBuf,
    name: String,
    #[serde(skip)]
    changes: Option<Uuid>,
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
    #[serde(skip)]
    changed_by: Option<AgentChange>,
    #[serde(skip)]
    also_active: Vec<Uuid>,
    #[serde(skip)]
    paused_because: Option<String>,
    #[serde(skip)]
    trigger_notes: Vec<TriggerNote>,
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

impl Serialize for Proposal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            Proposal::serialize(self, serializer)
        } else if self.changes.is_some() {
            Err(serde::ser::Error::custom(NEEDS_NEWER_FOR_CHANGE))
        } else {
            BaselineProposal::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Proposal {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            Proposal::deserialize(deserializer)
        } else {
            BaselineProposal::deserialize(deserializer)
        }
    }
}

impl Serialize for ProposalSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            ProposalSummary::serialize(self, serializer)
        } else {
            BaselineProposalSummary::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for ProposalSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            ProposalSummary::deserialize(deserializer)
        } else {
            BaselineProposalSummary::deserialize(deserializer)
        }
    }
}

impl Serialize for Definition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            return Definition::serialize(self, serializer);
        }
        let Some(schedule) = self.when.schedule() else {
            return Err(serde::ser::Error::custom(NEEDS_NEWER_PEER));
        };
        BaselineDefinitionRef {
            name: &self.name,
            prompt: &self.prompt,
            agent: &self.agent,
            schedule,
            session_mode: &self.session_mode,
            precheck: &self.precheck,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Definition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            return Definition::deserialize(deserializer);
        }
        let baseline = BaselineDefinition::deserialize(deserializer)?;
        Ok(Definition {
            name: baseline.name,
            prompt: baseline.prompt,
            agent: baseline.agent,
            when: When::Schedule(baseline.schedule),
            session_mode: baseline.session_mode,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: baseline.precheck,
            visibility: None,
            builtin: None,
            bot: BotOptions::default(),
        })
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

impl Serialize for Firing {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            Firing::serialize(self, serializer)
        } else {
            BaselineFiring::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Firing {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            Firing::deserialize(deserializer)
        } else {
            BaselineFiring::deserialize(deserializer)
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
