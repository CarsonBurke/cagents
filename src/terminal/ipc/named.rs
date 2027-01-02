//! Capability-gated requests use the ordinary frame bounds and correlation.
//! Their wire names and payloads are independent of postcard enum positions.

use std::io::Read;

use crate::model::{CardId, HostSessionProof, TerminalId, TerminalSession};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    FrameError, MAX_FRAME_BYTES, ServerEnvelope, capabilities::Capability, read_frame_decoding,
};

/// What a request whose answer was lost is to the daemon that takes over from
/// the one it was sent to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// It reads, or leaves everything as the first time did.
    Again,
    /// It does something each time, so only the first daemon may be asked.
    Once,
    /// It concerns the connection or the daemon it was sent to. A connection
    /// that has asked it can't be replaced by one to another daemon.
    Here,
}

impl Asked {
    /// [`Self::Again`] for what only reads.
    pub fn reading(reads: bool) -> Self {
        if reads { Self::Again } else { Self::Once }
    }
}

/// Connects a capability's stable name to both ends of its wire contract.
pub trait Operation: Serialize + DeserializeOwned {
    const CAPABILITY: Capability;
    type Reply: Serialize + DeserializeOwned;

    /// Whether a client that lost the answer may ask the next daemon.
    fn asked(&self) -> Asked {
        Asked::Once
    }
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSequence;

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSequenceReply {
    pub identity: uuid::Uuid,
    pub sequence: u64,
}

impl Operation for WorkspaceSequence {
    const CAPABILITY: Capability = Capability::WorkspaceSequenceNamed;
    type Reply = WorkspaceSequenceReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Asks what an in-progress daemon shutdown is currently waiting on, if
/// anything. Answered without taking the host lock so `daemon stop` and
/// `daemon status` can report stalls while the daemon drains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonShutdownWaiting;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonShutdownWaitingReply {
    pub waiting: Option<String>,
}

impl Operation for DaemonShutdownWaiting {
    const CAPABILITY: Capability = Capability::DaemonShutdownWaiting;
    type Reply = DaemonShutdownWaitingReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Refreshes the selected device's stale usage for one registered account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingUsage {
    pub id: crate::account::AccountId,
    /// The UI's last known home, or None when the daemon resolves System.
    pub home: Option<std::path::PathBuf>,
}

impl Operation for RoutingUsage {
    const CAPABILITY: Capability = Capability::DeviceRoutingUsage;
    // Outcome is shared with the ordinary account probe; it uses JSON to
    // represent optional inventory fields.
    type Reply = String;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// The models each of these accounts can choose from now, by its ID in the
/// daemon's registry. The daemon answers from its cache while a list is
/// current and otherwise asks the account's CLI for it, never about usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountModels {
    pub accounts: Vec<crate::account::AccountId>,
}

/// What [`AccountModels`] found, without the accounts whose models could not
/// be read in time.
pub type ListedModels = std::collections::BTreeMap<
    crate::account::AccountId,
    crate::account::observations::CatalogObservation,
>;

impl Operation for AccountModels {
    const CAPABILITY: Capability = Capability::DeviceAccountModels;
    // `ListedModels` as JSON, whose optional fields postcard cannot leave out.
    type Reply = String;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Checks one of the device's accounts, as
/// [`crate::device_service::Operation::AccountProbe`] does, for a window that
/// says what it knows of a sign-in. The device finds the account in its own
/// registry, so the check reads its system login as its own windows do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCheck {
    pub id: crate::account::AccountId,
    /// The window's last known home, or `None` when the daemon resolves
    /// System.
    pub home: Option<std::path::PathBuf>,
    pub force: bool,
    pub sign_in: SignIn,
}

/// What the window asking for a check knows of a sign-in to the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignIn {
    /// Nothing: a disagreement about who is signed in stands.
    Unknown,
    /// The login may have changed, so what is cached of its plan is not its.
    Possible,
    /// A sign-in that cagents ran for the account has just finished, which
    /// also settles whose login it is.
    Finished,
}

/// As JSON, so what a check found can gain fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountCheckReply(#[serde(with = "automation_reply_json")] pub AccountChecked);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountChecked {
    pub outcome: crate::account::observations::Outcome,
    /// What a check that failed had learned by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned: Option<Box<crate::account::observations::Learned>>,
}

impl AccountChecked {
    pub fn new(outcome: crate::account::observations::Outcome) -> Self {
        use crate::account::observations::Outcome;
        let learned = match &outcome {
            Outcome::Failed(failure) => failure.learned.clone(),
            Outcome::Answered { .. } | Outcome::Busy => None,
        };
        Self { outcome, learned }
    }

    pub fn into_outcome(self) -> crate::account::observations::Outcome {
        use crate::account::observations::{Failure, Outcome};
        match self.outcome {
            Outcome::Failed(Failure { message, .. }) => Outcome::Failed(Failure {
                message,
                learned: self.learned,
            }),
            outcome => outcome,
        }
    }
}

impl Operation for AccountCheck {
    const CAPABILITY: Capability = Capability::AccountCheck;
    type Reply = AccountCheckReply;
}

/// Says whether the Codex account `key` that cagents made has settings of its
/// own rather than the shared ones, after making that so where `own` asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountOwnSettings {
    pub key: uuid::Uuid,
    pub own: Option<bool>,
    /// Goes back to the shared settings though the account's own differ.
    /// Without it such an account keeps them, and the reply says so.
    pub discard: bool,
}

impl Operation for AccountOwnSettings {
    const CAPABILITY: Capability = Capability::AccountOwnSettings;
    type Reply = crate::account::home::OwnSettings;
}

/// Chooses the account a native chat about to start runs on, by the capacity
/// of each of the provider's accounts given everything the daemon hosts, and
/// reserves it for `chat` until that conversation is hosted. Launches made
/// together then see each other's choices instead of all picking the account
/// that looked emptiest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAccountRoute {
    /// The identity the conversation starts under.
    pub chat: TerminalId,
    pub provider: crate::agent::Provider,
    /// The project's repository, whose account choice the route follows.
    pub repository: Option<std::path::PathBuf>,
    /// The account the draft would start on without routing. It remains the
    /// choice wherever evidence for another is lacking.
    pub preferred: crate::account::AccountId,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAccountRouteReply {
    pub account: crate::account::AccountId,
    /// Why it was chosen: [`crate::commands::RoutingReason::Capacity`] when
    /// it was compared with others, `SelectedAccount` when it was the only
    /// candidate or a project or global choice fixes it.
    pub reason: crate::commands::RoutingReason,
}

impl Operation for ChatAccountRoute {
    const CAPABILITY: Capability = Capability::ChatAccountRoute;
    type Reply = ChatAccountRouteReply;
}

/// Asks what `chats`, or every conversation where none is named, wait for
/// after a usage limit stopped them, once `change` is made to those named.
/// Only the person may send it. A window asks when it is told of a
/// conversation's limit, and is told again whenever the answer changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWaits {
    pub chats: Vec<TerminalId>,
    pub change: Option<LimitWaitChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitWaitChange {
    /// It stays stopped until the person says otherwise.
    Stop,
    /// It goes on by itself again.
    Again,
    /// It goes on now, whatever is known of its account.
    Start,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitWaitState {
    /// It goes on by itself.
    Waiting,
    /// The person said it doesn't.
    Ended,
    /// Usage has been back for so long that the person starts it.
    Overdue,
    /// It may have been asked to go on already, so the person looks first.
    Unsure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWaitView {
    /// The conversation, as the request named it.
    pub chat: TerminalId,
    pub state: LimitWaitState,
    /// When it can go on, in Unix milliseconds, where that is known.
    pub until_ms: Option<u64>,
    /// Whether that has passed.
    pub back: bool,
    /// Whether it waits for its own account alone.
    pub own: bool,
    /// The person's name for the account it waits for, if they gave it one.
    pub account: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWaitsReply {
    /// Those that wait. One about to go on, or that nothing stops, isn't here.
    pub waits: Vec<LimitWaitView>,
}

impl Operation for LimitWaits {
    const CAPABILITY: Capability = Capability::LimitWaits;
    type Reply = LimitWaitsReply;
}

/// Moves a conversation whose turn its account stopped to `account`, as the
/// person asked, and has it go on with that turn there. A usage limit stops
/// one, and so does an account that has to sign in again. It moves one that
/// keeps its account too, which then keeps `account`. Where the account it has
/// works again by then, the daemon refuses and says so.
///
/// The answer comes once the conversation was asked to go on, or was left
/// where it is, which the daemon says why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatContinueOn {
    pub chat: TerminalId,
    pub account: crate::account::AccountId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatContinueOnReply {
    /// It moved and goes on.
    Continued,
    /// It moved, but was not asked to go on: it may not have what its account
    /// refused, which the person sends again.
    Moved(Unsaved),
    /// The person stopped it, closed it or wrote to it meanwhile, and that
    /// was done instead.
    Withdrawn {
        /// Whether it is on the account they chose all the same.
        moved: bool,
    },
    /// It is on the account it had, but in another process, which may not
    /// have what its account refused.
    Stayed {
        unsaved: Unsaved,
        /// Why it didn't move. None where the person did something else
        /// about it meanwhile.
        why: Option<String>,
    },
}

/// The person's messages that a conversation may not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsaved {
    pub known: LastMessage,
    /// Which they are, the oldest first, as `ResumePoint::message_id` names
    /// them. Empty where the conversation never showed the one refused last.
    pub messages: Vec<String>,
}

/// What is known of a message that a conversation may not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LastMessage {
    /// The conversation doesn't have it.
    Missing,
    /// What its provider saved doesn't tell.
    Unknown,
}

impl Operation for ChatContinueOn {
    const CAPABILITY: Capability = Capability::ChatContinueOn;
    type Reply = ChatContinueOnReply;
}

/// Ends the Codex that a person runs by hand in `terminal`, so that its
/// conversation can go on in chat. The rest of the terminal ends with it. Codex run that
/// way keeps its conversation in its own process, which chat can't join. The
/// daemon refuses, and leaves it running, where it can't tell which one
/// conversation it holds, or while it works, unless `end_turn` says that the
/// person agreed to end its turn.
///
/// The answer comes once it ended, with what resumes the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndCodexForChat {
    pub terminal: TerminalId,
    pub end_turn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndCodexForChatReply {
    /// As [`crate::model::TerminalSession::resume_hint`] saves it.
    pub resume_hint: String,
}

impl Operation for EndCodexForChat {
    const CAPABILITY: Capability = Capability::EndCodexForChat;
    type Reply = EndCodexForChatReply;
}

/// Reads what runs in each of these terminals, for a question about closing
/// them; see [`crate::terminal::running`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalsRunning {
    pub terminals: Vec<TerminalId>,
}

/// Those that could be read. As JSON, so a terminal can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalsRunningReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::terminal::running::Running>,
);

impl Operation for TerminalsRunning {
    const CAPABILITY: Capability = Capability::TerminalsRunning;
    type Reply = TerminalsRunningReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Removes the name an agent gave a pane or channel, which then shows the
/// person's name if they gave it one, or else its automatic title. Only the
/// person may send it: an agent's connection is refused, and removes its own
/// name with an ordinary `Rename` and an empty name. Removing it doesn't stop
/// an agent from naming the pane or channel again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoveAgentName {
    Pane(CardId),
    Channel(crate::model::ChannelId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveAgentNameReply {
    /// Whether an agent had named it; there was nothing to remove when not.
    pub removed: bool,
    /// The name the person gave it, which shows whether or not an agent's
    /// name was removed.
    pub person: Option<String>,
    /// The model sequence that includes the removal.
    pub sequence: u64,
}

impl Operation for RemoveAgentName {
    const CAPABILITY: Capability = Capability::RemoveAgentName;
    type Reply = RemoveAgentNameReply;
}

/// Gives a project the person's name for it, which every window shows. Its
/// folder keeps its name, and opening the project again changes neither. Only
/// the person may send it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameProject {
    /// The open project's key in the registry.
    pub repository: std::path::PathBuf,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameProjectReply {
    /// What the project is called now.
    pub name: String,
    /// The model sequence that includes the name.
    pub sequence: u64,
}

impl Operation for RenameProject {
    const CAPABILITY: Capability = Capability::RenameProject;
    type Reply = RenameProjectReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Arranges the shared workspace as a window's drag would: a pane's place or
/// width in its strip, a channel's place in its project's sidebar list, or a
/// project's place among the projects. An agent arranges what it could
/// rename; see [`crate::workspace_model::arrange`].
impl Operation for crate::workspace_model::arrange::Arrangement {
    const CAPABILITY: Capability = Capability::Arrange;
    type Reply = crate::workspace_model::arrange::Arranged;
}

/// Plans one landed worktree of the many that `cagents work rm --landed`
/// clears. It only reads, as `work::Request::RemovalPlan` does.
impl Operation for crate::work::PlanClearing {
    const CAPABILITY: Capability = Capability::WorktreeClearing;
    type Reply = crate::work::ClearingPlan;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Checks whether the card's worktree is currently blocked from removal by
/// hosted work or a running process, attributed to the requesting caller with
/// the same rules as `work::Request::Remove`.
impl Operation for crate::work::RemovalBlocker {
    const CAPABILITY: Capability = Capability::WorktreeRemovalBlocker;
    type Reply = Option<String>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Makes a removed worktree again from the snapshot its removal kept.
impl Operation for crate::work::Restore {
    const CAPABILITY: Capability = Capability::WorktreeRestore;
    type Reply = crate::work::Restored;
}

/// Recheck one reviewed conversation immediately before an update stops work.
#[derive(Serialize, Deserialize)]
pub struct UpdateInterruptionImpact {
    pub chat: TerminalId,
    pub inventory_generation: u64,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateInterruptionImpactReply {
    pub session: crate::update::impact::SessionImpact,
    pub paired_input_pending: bool,
}

impl Operation for UpdateInterruptionImpact {
    const CAPABILITY: Capability = Capability::UpdateInterruptionImpact;
    /// No projection was possible within the supplied inventory generation.
    type Reply = Option<UpdateInterruptionImpactReply>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Earlier update sources always use the frozen lifecycle handshake.
pub(crate) const INTERRUPTION_IMPACT_HELLO_PROTOCOL: u16 = 298;

#[derive(Serialize, Deserialize)]
pub struct AccountsHistory;

impl Operation for AccountsHistory {
    const CAPABILITY: Capability = Capability::DeviceAccountsHistory;
    type Reply = crate::account::history::UsageHistory;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Carries the visibility setting alongside the original automation request.
#[derive(Serialize, Deserialize)]
pub struct AutomationWithVisibility {
    pub authority: crate::agent_execution::Authority,
    pub operation: crate::automations::Request,
    pub visibility: Option<crate::automations::Visibility>,
}

impl AutomationWithVisibility {
    pub fn applies_to(operation: &crate::automations::Request) -> bool {
        use crate::automations::Request;
        matches!(
            operation,
            Request::List { .. }
                | Request::Show { .. }
                | Request::Create { .. }
                | Request::Edit { .. }
                | Request::SetEnabled { .. }
                | Request::Propose { .. }
                | Request::Proposal { .. }
        )
    }
}

impl Operation for AutomationWithVisibility {
    const CAPABILITY: Capability = Capability::AutomationVisibility;
    type Reply = AutomationWithVisibilityReply;

    fn asked(&self) -> Asked {
        Asked::reading(self.operation.only_reads())
    }
}

/// Any automation request and its reply, whole, in their saved JSON form, so
/// a definition carries every field it has: what starts it, its visibility
/// and the built-in it is. Supersedes [`AutomationWithVisibility`], and is the
/// only way the requests about answering permission prompts travel.
#[derive(Serialize, Deserialize)]
pub struct AutomationJson {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_request_json")]
    pub operation: crate::automations::Request,
}

impl Operation for AutomationJson {
    const CAPABILITY: Capability = Capability::AutomationJson;
    type Reply = AutomationWithVisibilityReply;

    fn asked(&self) -> Asked {
        Asked::reading(self.operation.only_reads())
    }
}

/// Use the map-based representation so definitions and rows carry visibility.
#[derive(Serialize, Deserialize)]
pub struct AutomationWithVisibilityReply(
    #[serde(with = "automation_reply_json")] pub crate::automations::Response,
);

/// Reads a firing's saved definition, including its visibility.
#[derive(Serialize, Deserialize)]
pub struct AutomationRunDetail {
    pub authority: crate::agent_execution::Authority,
    pub lookup: AutomationRunLookup,
}

#[derive(Serialize, Deserialize)]
pub enum AutomationRunLookup {
    Firing(uuid::Uuid),
    Run(crate::model::RunId),
}

#[derive(Serialize, Deserialize)]
pub struct AutomationRunDetailReply(
    #[serde(with = "automation_reply_json")] pub Box<crate::automations::RunDetail>,
);

impl Operation for AutomationRunDetail {
    const CAPABILITY: Capability = Capability::AutomationRunDetail;
    type Reply = AutomationRunDetailReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Opens an exact automation conversation on explicit user request.
#[derive(Serialize, Deserialize)]
pub struct AutomationOpenPane {
    pub authority: crate::agent_execution::Authority,
    pub agent: crate::model::AgentId,
    pub source: crate::agent_execution::HostedSession,
}

impl Operation for AutomationOpenPane {
    const CAPABILITY: Capability = Capability::AutomationOpenPane;
    type Reply = OpenedPane;
}

/// The pane `AutomationOpenPane` opened, in the shape its capability
/// recorded (see [`v1_pane`]). A newly opened automation pane has no name
/// an agent gave it.
pub struct OpenedPane(pub crate::workspace_model::views::Pane);

impl Serialize for OpenedPane {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        v1_pane::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for OpenedPane {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        v1_pane::deserialize(deserializer).map(Self)
    }
}

/// A payload in the shape `PROTOCOL` encodes it in. A named capability's
/// payload never changes shape, and either side may be the older one, so an
/// operation answers with a baseline type a later protocol extended through
/// this, and a revision that carries the additions names the protocol that
/// made them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded<T, const PROTOCOL: u16>(pub T);

impl<T: Serialize, const PROTOCOL: u16> Serialize for Recorded<T, PROTOCOL> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        super::encoding_layout(PROTOCOL, || self.0.serialize(serializer))
    }
}

impl<'de, T: Deserialize<'de>, const PROTOCOL: u16> Deserialize<'de> for Recorded<T, PROTOCOL> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        super::decoding_from(PROTOCOL, || T::deserialize(deserializer)).map(Self)
    }
}

/// The protocol before sessions carried their work in the background, whose
/// sessions the first revision of each listing sends.
const BEFORE_BACKGROUND_WORK: u16 = super::BACKGROUND_WORK - 1;

/// A value holding a pane, in the shape a capability recorded before
/// [`AGENT_NAMES`](crate::terminal_ipc::AGENT_NAMES) added fields to a pane.
/// A named capability's payload never changes shape, and either side may be
/// the older one.
mod v1_pane {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    const PROTOCOL: u16 = crate::terminal_ipc::AGENT_NAMES - 1;

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        crate::terminal_ipc::encoding_layout(PROTOCOL, || value.serialize(serializer))
    }

    pub(super) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        crate::terminal_ipc::decoding_from(PROTOCOL, || T::deserialize(deserializer))
    }
}

mod automation_reply_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        response: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serde_json::to_string(response)
            .map_err(ser::Error::custom)?
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, T: serde::de::DeserializeOwned, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        let json = String::deserialize(deserializer)?;
        serde_json::from_str(&json).map_err(de::Error::custom)
    }
}

/// [`automation_reply_json`] for a request, carrying fields the positional
/// layout has no place for: the ID to create an automation under, and the
/// command revision the person was shown.
mod automation_request_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
    use serde_json::Value;
    use uuid::Uuid;

    use crate::automations::{Definition, Request};

    const SHOWN_COMMAND: &str = "shown_command";
    const EXTERNAL_TRIGGER: &str = "external";

    #[derive(Serialize)]
    enum WithId<'a> {
        Create {
            id: Uuid,
            definition: &'a Definition,
        },
    }

    #[derive(Deserialize)]
    enum IdOf {
        Create {
            #[serde(default)]
            id: Option<Uuid>,
        },
    }

    /// The fields of the request in `json`, which names its kind outside them.
    fn fields(json: &mut Value) -> Option<&mut serde_json::Map<String, Value>> {
        json.as_object_mut()?.values_mut().next()?.as_object_mut()
    }

    pub(super) fn serialize<S: Serializer>(
        request: &Request,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if let Request::Create {
            id: Some(id),
            definition,
        } = request
        {
            return super::automation_reply_json::serialize(
                &WithId::Create {
                    id: *id,
                    definition,
                },
                serializer,
            );
        }
        let shown = request.shown_command();
        let external = request.external_trigger();
        if shown.is_none() && external.is_none() {
            return super::automation_reply_json::serialize(request, serializer);
        }
        let mut json = serde_json::to_value(request).map_err(ser::Error::custom)?;
        if let Some(fields) = fields(&mut json) {
            if let Some(shown) = shown {
                fields.insert(SHOWN_COMMAND.into(), shown.into());
            }
            if let Some(external) = external {
                fields.insert(
                    EXTERNAL_TRIGGER.into(),
                    serde_json::to_value(external).map_err(ser::Error::custom)?,
                );
            }
        }
        json.to_string().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Request, D::Error> {
        let json = String::deserialize(deserializer)?;
        let mut request: Request = serde_json::from_str(&json).map_err(de::Error::custom)?;
        if let Request::Create { id, .. } = &mut request {
            let IdOf::Create { id: sent } =
                serde_json::from_str(&json).map_err(de::Error::custom)?;
            *id = sent;
        }
        let needs_extra =
            request.shown_command_mut().is_some() || request.external_trigger_mut().is_some();
        if needs_extra {
            let mut value: Value = serde_json::from_str(&json).map_err(de::Error::custom)?;
            if let Some(shown) = request.shown_command_mut() {
                *shown = fields(&mut value)
                    .and_then(|fields| fields.get(SHOWN_COMMAND))
                    .and_then(Value::as_u64);
            }
            if let Some(external) = request.external_trigger_mut() {
                *external = fields(&mut value)
                    .and_then(|fields| fields.get(EXTERNAL_TRIGGER))
                    .filter(|value| !value.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(de::Error::custom)?;
            }
        }
        Ok(request)
    }
}

/// Reads what stopped agents left unfinished, or settles it as the person;
/// see [`crate::chat::unfinished`]. As JSON, so a fact can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatUnfinished(
    #[serde(with = "automation_reply_json")] pub crate::chat::unfinished::Request,
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatUnfinishedReply(
    #[serde(with = "automation_reply_json")] pub crate::chat::unfinished::Reply,
);

impl Operation for ChatUnfinished {
    const CAPABILITY: Capability = Capability::ChatUnfinished;
    type Reply = ChatUnfinishedReply;

    fn asked(&self) -> Asked {
        Asked::reading(matches!(self.0, crate::chat::unfinished::Request::Read))
    }
}

/// Settles what stopped agents left unfinished, as the person, where it is
/// still what the person saw. [`ChatUnfinished`] names only the chats, and a
/// daemon that knows no more than that would refuse a request that says more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSettle(
    #[serde(with = "automation_reply_json")] pub Vec<crate::chat::unfinished::Seen>,
);

impl Operation for ChatSettle {
    const CAPABILITY: Capability = Capability::ChatSettle;
    type Reply = ChatUnfinishedReply;
}

/// Says that the person can resume `chat` after this connection closes it, as
/// after an update. Without it a close is for good, and ends the
/// conversation's schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatReopens {
    pub chat: TerminalId,
}

impl Operation for ChatReopens {
    const CAPABILITY: Capability = Capability::ChatReopens;
    type Reply = ();

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Reads what each chat was last asked and last said, as far as it changed;
/// see [`crate::chat::latest`]. As JSON, so an exchange can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLatest(#[serde(with = "automation_reply_json")] pub crate::chat::latest::Request);

/// None from a daemon that could not open its record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLatestReply(
    #[serde(with = "automation_reply_json")] pub Option<crate::chat::latest::Reply>,
);

impl Operation for ChatLatest {
    const CAPABILITY: Capability = Capability::ChatLatest;
    type Reply = ChatLatestReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads the commands agents run in the background, for a confirmation that
/// would stop them; see [`crate::chat::running_commands`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRunningCommands;

/// The chats that run any. As JSON, so a command can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRunningCommandsReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::chat::running_commands::Running>,
);

impl Operation for ChatRunningCommands {
    const CAPABILITY: Capability = Capability::ChatRunningCommands;
    type Reply = ChatRunningCommandsReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads what others gave the agent of a chat that still waits, or drops one
/// of it as the person; see [`crate::chat::waiting_work`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatWaitingWork(
    #[serde(with = "automation_reply_json")] pub crate::chat::waiting_work::Request,
);

/// In the order it goes; empty for a chat that is no agent's. As JSON, so an
/// entry can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatWaitingWorkReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::chat::waiting_work::Entry>,
);

impl Operation for ChatWaitingWork {
    const CAPABILITY: Capability = Capability::ChatWaitingWork;
    type Reply = ChatWaitingWorkReply;

    fn asked(&self) -> Asked {
        Asked::reading(matches!(
            self.0,
            crate::chat::waiting_work::Request::Read(_)
        ))
    }
}

/// Asks what became of a message whose answer was lost; see
/// [`crate::chat::sent`]. As JSON, so either side can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSent(#[serde(with = "automation_reply_json")] pub crate::chat::sent::Question);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSentReply(#[serde(with = "automation_reply_json")] pub crate::chat::sent::Became);

impl Operation for ChatSent {
    const CAPABILITY: Capability = Capability::ChatSent;
    type Reply = ChatSentReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Finds text in a conversation the client has attached and shown; see
/// [`crate::chat::find`]. As JSON, so a match can gain fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFind(#[serde(with = "automation_reply_json")] pub crate::chat::find::Request);

/// None where the process that holds the conversation predates the search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFindReply(
    #[serde(with = "automation_reply_json")] pub Option<crate::chat::find::Found>,
);

impl Operation for ChatFind {
    const CAPABILITY: Capability = Capability::ChatFind;
    type Reply = ChatFindReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Reads a conversation the client has attached and shown from a place of its
/// own; see [`crate::chat::own_window`]. The question is JSON, so it can gain
/// fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOwnWindow(#[serde(with = "automation_reply_json")] pub crate::chat::own_window::Ask);

impl Operation for ChatOwnWindow {
    const CAPABILITY: Capability = Capability::ChatOwnWindow;
    type Reply = crate::chat::own_window::Reply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Stops a conversation the client has attached, as
/// [`Command::Interrupt`](crate::chat::Command::Interrupt) does, for the turn
/// that was on screen. Where that turn has ended and a later one has started,
/// the later one runs on. A daemon without this capability is sent the plain
/// command, which stops whatever runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStop {
    pub chat: TerminalId,
    /// The [`Snapshot::generation`](crate::chat::Snapshot::generation) on
    /// screen as the person pressed Stop.
    pub seen: u64,
}

/// The Stop was dealt with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStopReply {
    /// Whether it came late: the turn on screen had ended, so nothing was
    /// stopped and the one after it runs on.
    pub late: bool,
}

impl Operation for ChatStop {
    const CAPABILITY: Capability = Capability::ChatStop;
    type Reply = ChatStopReply;
}

/// Stops one task an agent left running in a conversation the client has
/// attached, and nothing else that runs there: neither a turn nor another
/// task. A daemon without this capability is never asked, and its chats show
/// no control for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTaskStop {
    pub chat: TerminalId,
    /// The [`Task::item`](crate::agent::background::Task::item) of the task.
    /// None only asks whether this conversation's agent can stop one.
    pub item: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatTaskStopReply {
    /// Whether one task can be stopped here.
    Able(bool),
    Stop(crate::chat::TaskStop),
}

impl Operation for ChatTaskStop {
    const CAPABILITY: Capability = Capability::ChatTaskStop;
    type Reply = ChatTaskStopReply;
}

/// Asks whether a conversation the client has attached, whose provider stopped
/// by itself, can start again where it stopped. The daemon answers once the
/// provider is proved gone, or gives up on that: asked again later, it may
/// answer otherwise. A daemon without this capability is never asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResumesAfterStop {
    pub chat: TerminalId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResumesAfterStopReply {
    pub resumes: bool,
}

impl Operation for ChatResumesAfterStop {
    const CAPABILITY: Capability = Capability::ChatResumesAfterStop;
    type Reply = ChatResumesAfterStopReply;
}

/// Starts a conversation of its own from one the client has attached, holding
/// what came before one of the reader's messages, for the reader to send
/// another in its place. The attached one stays as it is. The reply names the
/// new one and the permission mode it opens in. A daemon without this
/// capability is never asked, and its chats don't offer it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBranchBefore {
    pub chat: TerminalId,
    pub ask: BranchAsk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BranchAsk {
    /// Only whether this conversation's agent can do that.
    Able,
    Before(BranchPlace),
    /// Nothing came before the message, so the client starts the new one
    /// itself. It asks which permission mode that is to have.
    First,
}

/// Where a conversation is branched, and what the new one is called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchPlace {
    /// The first [`Item::id`](crate::chat::Item::id) of the message.
    pub item: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatBranchBeforeReply {
    /// Whether that can be done here.
    Able(bool),
    Branched(crate::chat::BranchedBefore),
}

impl Operation for ChatBranchBefore {
    const CAPABILITY: Capability = Capability::ChatBranchBefore;
    type Reply = ChatBranchBeforeReply;
}

/// Lists the agents a conversation started through cagents: those whose
/// origin is its lineage, open or closed, newest first. The person's window
/// may read any conversation's; an agent session only its own lineage's.
/// A daemon without this capability is sent nothing; a window shows none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatChildren {
    pub authority: crate::agent_execution::Authority,
    /// Any session of the conversation, or its lineage.
    pub chat: TerminalId,
    /// At most this many, up to [`crate::agent_execution::children::MAX_LISTED`].
    pub limit: u16,
}

impl Operation for ChatChildren {
    const CAPABILITY: Capability = Capability::ChatChildren;
    type Reply = crate::agent_execution::children::Children;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Gives up what a trigger command of bot `id` found and no run took up, by
/// its [`crate::automations::TriggerNote::holds`]. Only the person may ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationDiscardFound {
    pub authority: crate::agent_execution::Authority,
    pub id: uuid::Uuid,
    pub found: String,
}

impl Operation for AutomationDiscardFound {
    const CAPABILITY: Capability = Capability::AutomationDiscardFound;
    type Reply = ();
}

/// Lists the automations related to a conversation: those it requested and
/// the person approved, those whose runs take place in it, and those whose
/// runs start in its channel; see [`crate::automations::RelatedAutomations`].
/// Authorized as [`ChatChildren`] is, and an agent session reads only from
/// its live session here and only automations of its own project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAutomations {
    pub authority: crate::agent_execution::Authority,
    /// Any session of the conversation, or its lineage.
    pub chat: TerminalId,
}

impl Operation for ChatAutomations {
    const CAPABILITY: Capability = Capability::ChatAutomations;
    type Reply = crate::automations::RelatedAutomations;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// A native chat's scheduling tool call, made by its agent session under
/// its own authority: see [`crate::agent_execution::schedule`]. The daemon
/// keeps the schedule for the session's lineage. Only a live native Claude
/// chat that schedules through cagents may ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSchedule {
    pub authority: crate::agent_execution::Authority,
    pub request: crate::agent_execution::schedule::Request,
}

impl Operation for AgentSchedule {
    const CAPABILITY: Capability = Capability::AgentSchedule;
    type Reply = crate::agent_execution::schedule::Outcome;

    fn asked(&self) -> Asked {
        Asked::reading(matches!(
            self.request,
            crate::agent_execution::schedule::Request::List
        ))
    }
}

/// Changes the model, reasoning effort or fast mode of an agent `authority`
/// owns, from its next turn on, through the chat commands its model picker
/// sends. Owner-only, as `Control` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSettings {
    pub authority: crate::agent_execution::Authority,
    pub agent: crate::model::AgentId,
    pub settings: crate::agent_execution::Settings,
}

impl Operation for AgentSettings {
    const CAPABILITY: Capability = Capability::AgentSettings;
    type Reply = crate::agent_execution::AppliedSettings;
}

/// Interrupts an agent `authority` owns, as `Control` does, and says which
/// waiting prompts that withdrew and what runs next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptAgent {
    pub authority: crate::agent_execution::Authority,
    pub agent: crate::model::AgentId,
    pub including_subagents: bool,
}

impl Operation for InterruptAgent {
    const CAPABILITY: Capability = Capability::InterruptAgent;
    type Reply = crate::agent_execution::Interrupted;
}

/// Leaves a message as `Deliver` does, under an ID its sender chose, and only
/// once: a sender whose answer was lost asks again with the same request, and
/// is told of the message it left the first time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOnce {
    pub authority: crate::agent_execution::Authority,
    pub id: crate::model::MessageId,
    pub outgoing: crate::agent_execution::mailbox::Outgoing,
}

impl Operation for SendOnce {
    const CAPABILITY: Capability = Capability::SendOnce;
    type Reply = Recorded<crate::agent_execution::mailbox::Handed, { super::BACKGROUND_WORK }>;
}

/// [`SendOnce`] that leaves nothing where the message would wake a session at
/// a cost worth asking its sender about; see
/// [`crate::agent_execution::directory::Member::asked_about`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAsking(pub SendOnce);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SendAskingReply {
    Handed(Box<<SendOnce as Operation>::Reply>),
    /// Nothing was left.
    Asks {
        session: crate::model::TerminalId,
        cost: crate::agent_execution::directory::WakeCost,
    },
}

impl Operation for SendAsking {
    const CAPABILITY: Capability = Capability::SendAsking;
    type Reply = SendAskingReply;
}

/// Reads what each open agent whose status `authority` may read lost when it
/// was cut off or crashed, in a line, until it works again or the person
/// settles it. An agent's last run may have succeeded with a command still
/// running, so its run alone doesn't say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsLost {
    pub authority: crate::agent_execution::Authority,
}

/// Only the agents that lost something. As JSON, so an entry can gain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsLostReply(#[serde(with = "automation_reply_json")] pub Vec<AgentLost>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLost {
    pub agent: crate::model::AgentId,
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How its provider ended, where its last run failed by that, as a
    /// [`crate::agent_execution::ProviderExit`] shows it. An older daemon
    /// doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
}

impl Operation for AgentsLost {
    const CAPABILITY: Capability = Capability::AgentsLost;
    type Reply = AgentsLostReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads what each hosted agent is doing, decided by the daemon from
/// everything it knows: what the provider reports, and whether the agent is
/// starting, stopping, out of usage, failed or out of reach. See
/// [`crate::agent::standing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStandings {
    pub authority: crate::agent_execution::Authority,
}

/// Every hosted agent, and each chat with no provider left that a usage limit
/// or a failure stopped. One left out is one the daemon says nothing of, never
/// an idle one. As JSON, so an entry can gain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStandingsReply(#[serde(with = "automation_reply_json")] pub Vec<AgentStanding>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStanding {
    pub session: TerminalId,
    /// A [`Standing::name`](crate::agent::standing::Standing::name).
    pub standing: String,
    /// What it asked to save or schedule that waits for the person, in a line
    /// such as `Save the command “Release notes”`. Its provider knows nothing
    /// of it, so it is among no pending requests, and it is decided only in
    /// the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_request: Option<String>,
}

impl Operation for AgentStandings {
    const CAPABILITY: Capability = Capability::AgentStandings;
    type Reply = AgentStandingsReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Asks how many agent slots are currently held across the daemon, and how
/// many of those are unacknowledged interrupted runs. As JSON, so occupancy
/// details can grow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSlots {
    pub authority: crate::agent_execution::Authority,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSlotsReply(
    #[serde(with = "automation_reply_json")] pub crate::agent_execution::concurrency::SlotOccupancy,
);

impl Operation for AgentSlots {
    const CAPABILITY: Capability = Capability::AgentSlots;
    type Reply = AgentSlotsReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Any saved command request and its reply, whole, in JSON, so run summaries
/// can carry optional fields (such as what an accepted run waits for and what
/// holds agent slots) without changing the positional baseline layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandJson {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub operation: crate::commands::Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandJsonReply(#[serde(with = "automation_reply_json")] pub crate::commands::Response);

impl Operation for CommandJson {
    const CAPABILITY: Capability = Capability::CommandJson;
    type Reply = CommandJsonReply;

    fn asked(&self) -> Asked {
        Asked::reading(self.operation.only_reads())
    }
}

/// Starts a new agent as `Submit` does, on the defaults the person set for
/// new chats ([`crate::new_agents::Defaults::are_set`]) wherever `request`
/// names no model, reasoning effort or permission mode, and says what stood
/// in for one that is gone. Where they set none, those are the provider's
/// own. To `Submit`, a missing model is always the provider's own, which a
/// phone offers as a choice. An agent's own request is served as `Submit` is.
///
/// JSON both ways, so either side may be the older one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartAgent {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub request: crate::agent_execution::Submit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartAgentReply {
    #[serde(with = "automation_reply_json")]
    pub accepted: crate::agent_execution::Accepted,
    /// What the agent started with in place of a choice, as sentences for
    /// the person. Empty where a repeated request found its agent.
    pub replaced: Vec<String>,
}

impl Operation for StartAgent {
    const CAPABILITY: Capability = Capability::StartAgent;
    type Reply = StartAgentReply;
}

/// Starts a new agent as `Submit` does, whose first message carries
/// `attachments`: images of this computer's store and files on it. They are
/// accepted with the request, so the message never goes without them, and a
/// repeat of the request finds its agent whatever it attaches. The person's
/// alone to ask.
///
/// JSON both ways, so either side may be the older one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartAttached {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub request: crate::agent_execution::Submit,
    #[serde(with = "automation_reply_json")]
    pub attachments: Vec<crate::chat::Attachment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartAttachedReply {
    #[serde(with = "automation_reply_json")]
    pub accepted: crate::agent_execution::Accepted,
}

impl Operation for StartAttached {
    const CAPABILITY: Capability = Capability::StartAttached;
    type Reply = StartAttachedReply;
}

/// A session listing, as `ls` or `ls --channel` reads it, that says how many
/// sessions of automations that answer permission prompts it left out, and
/// lists them too when `answerers` asks. Only `answerers` decides: a read of
/// [`Scope::All`](crate::agent_execution::directory::Scope::All) without it
/// leaves them out too. The baseline `SessionsWithPlacement` and `Members`
/// reads leave them out silently, except a `SessionsWithPlacement` read of
/// every project, which lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListing {
    pub authority: crate::agent_execution::Authority,
    pub listed: crate::agent_execution::directory::Listed,
    pub answerers: bool,
}

impl Operation for SessionListing {
    const CAPABILITY: Capability = Capability::SessionListing;
    type Reply =
        Recorded<crate::agent_execution::directory::ListingWithAnswerers, BEFORE_BACKGROUND_WORK>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// [`SessionListing`] with what each session left running or has scheduled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListingV2(pub SessionListing);

impl Operation for SessionListingV2 {
    const CAPABILITY: Capability = Capability::SessionListingV2;
    type Reply = Recorded<
        crate::agent_execution::directory::ListingWithAnswerers,
        { super::BACKGROUND_WORK },
    >;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads the part of a session's conversation that `wanted` asks for, where
/// the baseline `Transcript` reads a page of all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindInTranscript {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub wanted: crate::agent_execution::transcript::search::Wanted,
}

impl Operation for FindInTranscript {
    const CAPABILITY: Capability = Capability::FindInTranscript;
    type Reply =
        Recorded<crate::agent_execution::transcript::search::Found, { super::BACKGROUND_WORK }>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Carries a linked computer's sessions' mail: see
/// [`crate::device_trust::Relay`].
impl Operation for crate::device_trust::Relay {
    const CAPABILITY: Capability = Capability::DeviceRelay;
    type Reply = crate::device_trust::RelayReply;
}

/// Answers a device's waiting prompts with a linked computer's automations:
/// see [`crate::automations::prompts::remote`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePrompts(
    #[serde(with = "automation_reply_json")] pub crate::automations::prompts::remote::Request,
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePromptsReply(
    #[serde(with = "automation_reply_json")] pub crate::automations::prompts::remote::Reply,
);

impl Operation for DevicePrompts {
    const CAPABILITY: Capability = Capability::DevicePrompts;
    type Reply = DevicePromptsReply;

    fn asked(&self) -> Asked {
        use crate::automations::prompts::remote::Request;
        Asked::reading(matches!(
            self.0,
            Request::Watch { .. } | Request::Look { .. }
        ))
    }
}

/// Reads or stops the linked computers that answer a device's prompts: see
/// [`crate::automations::prompts::remote::Answering`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAnswerers(
    #[serde(with = "automation_reply_json")] pub crate::automations::prompts::remote::Answering,
);

/// Those that may answer now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAnswerersReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::automations::prompts::remote::Answerer>,
);

impl Operation for DeviceAnswerers {
    const CAPABILITY: Capability = Capability::DeviceAnswerers;
    type Reply = DeviceAnswerersReply;

    /// Stopping one again changes nothing.
    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Chooses which linked devices' prompts an automation answers: see
/// [`crate::automations::prompts::devices`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDevices(
    #[serde(with = "automation_reply_json")] pub crate::automations::prompts::devices::Request,
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDevicesReply(
    #[serde(with = "automation_reply_json")] pub crate::automations::prompts::devices::Reply,
);

impl Operation for PromptDevices {
    const CAPABILITY: Capability = Capability::PromptDevices;
    type Reply = PromptDevicesReply;

    /// Choosing the same devices again changes nothing.
    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Lists this computer's current mail-relay link states for linked devices:
/// see [`crate::device_trust::RelayStatuses`].
impl Operation for crate::device_trust::RelayStatuses {
    const CAPABILITY: Capability = Capability::DeviceRelayStatus;
    type Reply = Vec<crate::device_trust::DeviceRelayStatus>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Lists sessions on linked devices: see [`crate::device_trust::Sessions`].
impl Operation for crate::device_trust::Sessions {
    const CAPABILITY: Capability = Capability::DeviceSessions;
    type Reply = crate::device_trust::SessionsReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// [`crate::device_trust::Sessions`] with what waking each session costs.
impl Operation for crate::device_trust::SessionsV2 {
    const CAPABILITY: Capability = Capability::DeviceSessionsV2;
    type Reply = crate::device_trust::SessionsReplyV2;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRevision;

impl Operation for CandidateRevision {
    const CAPABILITY: Capability = Capability::CandidateRevision;
    type Reply = crate::candidates::Revision;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateList {
    pub filter: crate::candidates::ListFilter,
    pub before: Option<i64>,
    pub limit: u16,
}

impl Operation for CandidateList {
    const CAPABILITY: Capability = Capability::CandidateList;
    type Reply = crate::candidates::ListRowsPage;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Which session holds each card on the Work board of `scope`; see
/// [`crate::work::holders`]. JSON-encoded, so what is told of a holder can
/// grow. An older daemon knows no holders, and a caller then shows none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHolders {
    #[serde(with = "automation_reply_json")]
    pub scope: crate::work::Scope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHoldersReply(
    #[serde(with = "automation_reply_json")] pub crate::work::holders::Holders,
);

impl Operation for WorkHolders {
    const CAPABILITY: Capability = Capability::WorkHolders;
    type Reply = WorkHoldersReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// What became of the problems of the pull requests on the Work board of
/// `scope`; see [`crate::work::holders::SentBack`]. A window asks with each
/// board it is sent. [`WorkHolders`] says it too, but finds every holder and
/// has the board sent again whenever one of them changes. JSON-encoded as
/// that is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSentBack {
    #[serde(with = "automation_reply_json")]
    pub scope: crate::work::Scope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSentBackReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::work::holders::SentBack>,
);

impl Operation for WorkSentBack {
    const CAPABILITY: Capability = Capability::WorkSentBack;
    type Reply = WorkSentBackReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Asks about merging a pull request, or merges it, for the person or an agent
/// with Full approvals; see [`crate::github::merging`]. JSON, so a reason added
/// later is refused by name rather than misread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePullRequest(
    #[serde(with = "automation_reply_json")] pub cagents_repository::github::merging::Request,
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePullRequestReply(
    #[serde(with = "automation_reply_json")] pub cagents_repository::github::merging::Reply,
);

impl Operation for MergePullRequest {
    const CAPABILITY: Capability = Capability::PullRequestMerge;
    type Reply = MergePullRequestReply;
}

/// Has the background service start an update, for the person or an agent with
/// Full approvals; see [`crate::update::direct`]. What a chat or terminal runs
/// can't start one itself. JSON, so either side can gain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartUpdate(#[serde(with = "automation_reply_json")] pub StartUpdateRequest);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartUpdateRequest {
    /// The release to update to, or the newest.
    pub version: Option<String>,
    /// Go back to the version this computer came from, instead. `version` then
    /// says which one the person was shown, if they were.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub back: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartUpdateReply(
    #[serde(with = "automation_reply_json")] pub crate::update::direct::Answer,
);

impl Operation for StartUpdate {
    const CAPABILITY: Capability = Capability::StartUpdate;
    type Reply = StartUpdateReply;
}

/// Asks where updates stand, for the person or an agent with Full approvals,
/// and waits for news; see [`crate::update::face`]. JSON, so either side can
/// gain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus(#[serde(with = "automation_reply_json")] pub crate::update::face::Question);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusReply(
    #[serde(with = "automation_reply_json")] pub crate::update::face::Status,
);

impl Operation for UpdateStatus {
    const CAPABILITY: Capability = Capability::UpdateStatus;
    type Reply = UpdateStatusReply;
}

/// One pull request or card, and who worked on it; see
/// [`crate::work::show`]. JSON-encoded as [`WorkHolders`] is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkShow {
    /// Whose session the answer marks as the one that asks.
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub asked: crate::work::show::Asked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkShowReply(#[serde(with = "automation_reply_json")] pub crate::work::show::Shown);

impl Operation for WorkShow {
    const CAPABILITY: Capability = Capability::WorkShow;
    type Reply = WorkShowReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Fetches the remotes of the project `scope` names so work that landed
/// upstream counts as landed before `cagents work rm --landed --fetch` reads
/// the Work board and plans clearing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFetch {
    pub scope: crate::work::Scope,
}

impl Operation for WorkFetch {
    const CAPABILITY: Capability = Capability::WorkFetch;
    type Reply = ();
}

/// Reads and keeps what the person did with items of the Work board: the
/// comments they left and their last look. JSON, so a field added later is
/// left out by a peer that doesn't know it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateItems {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub request: crate::candidates::items::ItemRequest,
}

/// The record of each item the request names, in that order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateItemsReply(
    #[serde(with = "automation_reply_json")] pub Vec<crate::candidates::items::ItemRecord>,
);

impl Operation for CandidateItems {
    const CAPABILITY: Capability = Capability::CandidateItems;
    type Reply = CandidateItemsReply;

    fn asked(&self) -> Asked {
        Asked::reading(self.request.only_reads())
    }
}

/// Reads and changes the steward queue; see [`crate::candidates::steward`].
/// JSON, so a field added later is left out by a peer that doesn't know it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardQueue {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub request: crate::candidates::steward::Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardQueueReply(
    #[serde(with = "automation_reply_json")] pub crate::candidates::steward::Queue,
);

impl Operation for StewardQueue {
    const CAPABILITY: Capability = Capability::StewardQueue;
    type Reply = StewardQueueReply;

    fn asked(&self) -> Asked {
        Asked::reading(matches!(
            self.request,
            crate::candidates::steward::Request::Read
        ))
    }
}

/// Reads what every conversation this computer has records of used over a
/// period. JSON, so a field added later is left out by a peer that doesn't
/// know it. A daemon without this capability is sent nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub query: crate::usage::Query,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageReportReply(#[serde(with = "automation_reply_json")] pub crate::usage::Report);

impl Operation for UsageReport {
    const CAPABILITY: Capability = Capability::UsageReport;
    type Reply = UsageReportReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads account usage as [`crate::agent_execution::Operation::AccountInfo`]
/// does. That reply's positional fields can't say why a usage reset can't be
/// used; this one is JSON, which carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountReport {
    pub authority: crate::agent_execution::Authority,
    #[serde(with = "automation_reply_json")]
    pub query: crate::account::info::Query,
    /// Whether archived accounts are read too, each marked as one.
    pub archived: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountReportReply(
    #[serde(with = "automation_reply_json")] pub crate::account::info::Report,
);

impl Operation for AccountReport {
    const CAPABILITY: Capability = Capability::AccountReport;
    type Reply = AccountReportReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads the non-secret cached model catalogs across configured providers and
/// accounts, admitted under the same baseline read permission as
/// [`AccountReport`]. With `refresh`, asks installed CLIs for current model
/// lists without spending usage requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub authority: crate::agent_execution::Authority,
    pub provider: Option<crate::agent::Provider>,
    pub account: Option<crate::account::AccountId>,
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogReply(
    #[serde(with = "automation_reply_json")] pub crate::model_catalog::Report,
);

impl Operation for ModelCatalog {
    const CAPABILITY: Capability = Capability::ModelCatalog;
    type Reply = ModelCatalogReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// A root Antigravity hook reports whether the lead has a turn in progress.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalHookActivity {
    pub authority: crate::agent_execution::Authority,
    pub working: bool,
    pub take: bool,
    pub deadline_ms: u64,
}

impl Operation for TerminalHookActivity {
    const CAPABILITY: Capability = Capability::TerminalHookActivity;
    type Reply = Option<String>;
}

/// Mounts an exact saved Claude transcript without starting its provider.
#[derive(Serialize, Deserialize)]
pub struct ChatOpenHistory {
    pub session: crate::chat::Session,
}

#[derive(Serialize, Deserialize)]
pub struct ChatOpenHistoryReply {
    pub session: crate::chat::Session,
    #[serde(with = "v1_history_snapshot")]
    pub snapshot: crate::chat::Snapshot,
}

/// Saved readers have no live grants. Both ends of this named operation
/// expect the snapshot through `fork_made`, even on a newer connection.
/// Preserve an explicitly older layout when replaying historical frames.
mod v1_history_snapshot {
    use crate::terminal_ipc as ipc;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    const PROTOCOL: u16 = ipc::GRANTED_ACCESS - 1;

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if ipc::encoding_before(PROTOCOL) {
            value.serialize(serializer)
        } else {
            ipc::encoding_for(PROTOCOL, || value.serialize(serializer))
        }
    }

    pub(super) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        if ipc::decoding_before(PROTOCOL) {
            T::deserialize(deserializer)
        } else {
            ipc::decoding_from(PROTOCOL, || T::deserialize(deserializer))
        }
    }
}

impl Operation for ChatOpenHistory {
    const CAPABILITY: Capability = Capability::ChatOpenHistory;
    type Reply = ChatOpenHistoryReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Attaches to a conversation as [`ChatAttach`](super::ClientRequest::ChatAttach)
/// does, for a client that still has messages of it. After the reply comes the
/// answer to a plain attachment, under the same request ID and without those
/// messages. A daemon without this capability is asked plainly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatReattach {
    pub session: crate::chat::Session,
    #[serde(with = "automation_reply_json")]
    pub held: crate::chat::held::Held,
}

/// Where the client's own messages belong in the conversation that follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatReattachReply(
    #[serde(with = "automation_reply_json")] pub crate::chat::held::Places,
);

impl Operation for ChatReattach {
    const CAPABILITY: Capability = Capability::ChatReattach;
    type Reply = ChatReattachReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Resolves an authenticated conversation across daemon proofs without
/// starting a provider. Its result can be attached on the same connection.
#[derive(Serialize, Deserialize)]
pub struct ResolveExistingChat {
    pub source: crate::chat::Session,
}

impl Operation for ResolveExistingChat {
    const CAPABILITY: Capability = Capability::ResolveExistingChat;
    type Reply = crate::chat::Session;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Finds one conversation the daemon hosts, for a client that shows it without
/// a window. It also finds one whose provider the daemon let go while it was
/// idle, which [`ChatList`](super::ClientRequest::ChatList) leaves out. The
/// reply can be attached. A daemon without this capability is sent nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedChat {
    pub chat: TerminalId,
    /// Whether to resume such a conversation first, in its own pane and under
    /// its own account and settings. The reply is then the conversation that
    /// runs, whose ID can be new. Nothing is sent to its agent.
    pub resume: bool,
}

impl Operation for HostedChat {
    const CAPABILITY: Capability = Capability::HostedChat;
    type Reply = crate::chat::Session;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Restarts an ended provider for a reader allowed to start work. A reader
/// that may only wake an idle provider must use [`HostedChat`] instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartHostedChat {
    pub chat: TerminalId,
    /// The provider conversation the reader is still looking at.
    pub conversation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestartHostedChatReply {
    pub session: crate::chat::Session,
    /// What changed on the computer, such as messages moved to its draft.
    pub note: Option<String>,
}

impl Operation for RestartHostedChat {
    const CAPABILITY: Capability = Capability::RestartHostedChat;
    type Reply = RestartHostedChatReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Reopen a project only through the close this window observed at selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReopenObservedProject {
    pub repository: std::path::PathBuf,
    pub name: String,
    pub kind: crate::model::ProjectKind,
    pub observed: crate::workspace_model::ProjectCloseObservation,
}

impl Operation for ReopenObservedProject {
    const CAPABILITY: Capability = Capability::ReopenObservedProject;
    type Reply = ReopenObservedProjectReply;
}

/// The canonical project row, including when a peer already reopened it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct ReopenObservedProjectReply {
    pub identity: uuid::Uuid,
    pub sequence: u64,
    pub repository: std::path::PathBuf,
    pub name: String,
    pub kind: crate::model::ProjectKind,
    pub ordinal: u32,
}

impl ReopenObservedProjectReply {
    pub fn from_receipt(receipt: crate::workspace_model::delta::EditReceipt) -> Option<Self> {
        let [project]: [crate::workspace_model::ModelProject; 1] =
            receipt.effects.projects.try_into().ok()?;
        Some(Self {
            identity: receipt.identity,
            sequence: receipt.sequence,
            repository: project.repository,
            name: project.name,
            kind: project.kind,
            ordinal: project.ordinal,
        })
    }

    pub fn into_receipt(self) -> crate::workspace_model::delta::EditReceipt {
        use crate::workspace_model::{
            ModelProject,
            delta::{EditEffects, EditReceipt},
        };
        EditReceipt {
            identity: self.identity,
            sequence: self.sequence,
            effects: EditEffects {
                projects: vec![ModelProject {
                    repository: self.repository,
                    name: self.name,
                    kind: self.kind,
                    ordinal: self.ordinal,
                }],
                ..EditEffects::default()
            },
        }
    }
}

/// Asks which channel takes the panes a window holds outside any channel.
///
/// Every window that reopens after an update holds the same such panes and
/// asks at about the same time. The daemon answers all of them with one
/// channel: the one its startup repair would choose for the checkout, or else
/// a new one, which it makes for whichever window asked first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutChannel {
    /// The identity a new channel takes.
    pub id: crate::model::ChannelId,
    pub repository: std::path::PathBuf,
    /// The linked worktree, or `None` for the main checkout.
    pub checkout: Option<std::path::PathBuf>,
    /// The name a new channel starts with, empty for none.
    pub title: String,
}

impl Operation for CheckoutChannel {
    const CAPABILITY: Capability = Capability::CheckoutChannel;
    type Reply = CheckoutChannelReply;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutChannelReply {
    pub channel: crate::model::ChannelId,
    /// Whether it was made for this request.
    pub created: bool,
}

/// Inspection can return a retained worker. Only an explicit open can replay
/// a saved launch after the daemon proves that its previous worker is gone.
#[derive(Serialize, Deserialize)]
pub struct RecoverTerminal {
    pub source: TerminalSession,
    pub open: Option<Box<TerminalRecoveryOpen>>,
}

#[derive(Serialize, Deserialize)]
pub struct TerminalRecoveryOpen {
    pub explicit_retry: bool,
    pub options: super::TerminalSpawnOptions,
    #[serde(with = "v1_pane")]
    pub capture: Option<Box<crate::workspace_model::views::CapturedTerminalSource>>,
}

#[derive(Serialize, Deserialize)]
pub struct TerminalRecoveryAttachment {
    pub session: TerminalSession,
    pub worker: uuid::Uuid,
    pub completed: bool,
    pub started_here: bool,
}

impl Operation for RecoverTerminal {
    const CAPABILITY: Capability = Capability::RecoverTerminal;
    type Reply = Option<Box<TerminalRecoveryAttachment>>;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Confirm the individual worker under the host lock before subscribing to
/// its presentation. A matching terminal ID alone does not justify replay.
#[derive(Serialize, Deserialize)]
pub struct AttachCheckedTerminal {
    pub terminal_id: TerminalId,
    pub worker: uuid::Uuid,
    pub after_generation: u64,
    pub after_event_sequence: u64,
}

#[derive(Serialize, Deserialize)]
pub struct AttachCheckedTerminalReply {
    pub terminal: super::TerminalDescriptor,
    pub worker: uuid::Uuid,
}

impl Operation for AttachCheckedTerminal {
    const CAPABILITY: Capability = Capability::AttachCheckedTerminal;
    type Reply = AttachCheckedTerminalReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

#[derive(Serialize, Deserialize)]
pub struct PrepareTerminalTranscript {
    pub terminal: TerminalId,
    /// Applies the path during completion of this reservation on the same
    /// connection. An ordinary spawn puts the returned path in its session.
    pub pending_pane: Option<CardId>,
}

impl Operation for PrepareTerminalTranscript {
    const CAPABILITY: Capability = Capability::PrepareTerminalTranscript;
    type Reply = Option<std::path::PathBuf>;
}

/// A page the calling session shows in its own conversation, which the
/// daemon keeps a copy of ([`crate::artifact`]). Only an agent session may
/// send it: an authority naming no live session is refused.
///
/// Its frames are positional, so a field added to it or to its reply, such as
/// a kind other than HTML, comes as a `.v2` capability beside this one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactShow {
    /// The calling session's. Serialized as its `Option<String>`.
    pub authority: crate::agent_execution::Authority,
    pub title: String,
    /// The name of the file the page came from.
    pub source: String,
    /// The page, at most [`crate::artifact::MAX_PAGE_BYTES`].
    pub page: Vec<u8>,
}

impl Operation for ArtifactShow {
    const CAPABILITY: Capability = Capability::ArtifactShow;
    type Reply = crate::artifact::Shown;
}

/// The person's answer to the pending request `token` names
/// ([`crate::chat::Request::token`]), given outside the conversation without
/// attaching to it, as from a phone's notification. The conversation takes it
/// only while that exact request is still pending, for that request alone,
/// and until `expires_at_ms`; see [`crate::chat::PendingAnswer`]. Only the
/// person may send it: an agent's connection or authority is refused.
///
/// Refused with `TerminalNotFound` when that request is no longer pending,
/// `NotAdmitted` for a lasting or wider permission or an action that neither
/// allows nor refuses the request once, retryable
/// `TerminalUnavailable` when the answer was not given, and
/// `TerminalUnavailable` carrying [`crate::chat::ANSWER_UNCONFIRMED`] when the
/// conversation took it without confirming it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAnswerPending {
    /// The sender's own claim, refused when it names an agent session.
    /// Serialized as its `Option<String>`.
    pub authority: crate::agent_execution::Authority,
    pub chat_id: uuid::Uuid,
    pub token: String,
    pub action: String,
    pub answers: Vec<PendingFieldAnswer>,
    pub expires_at_ms: u64,
}

/// One field's answer in [`ChatAnswerPending`], kept apart from
/// [`crate::chat::Answer`] so this operation's layout is its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFieldAnswer {
    pub field: String,
    pub values: Vec<String>,
}

/// The conversation took the answer and confirmed it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChatAnswerPendingReply;

impl Operation for ChatAnswerPending {
    const CAPABILITY: Capability = Capability::ChatAnswerPending;
    type Reply = ChatAnswerPendingReply;
}

impl From<crate::chat::Answer> for PendingFieldAnswer {
    fn from(answer: crate::chat::Answer) -> Self {
        Self {
            field: answer.field,
            values: answer.values,
        }
    }
}

impl From<PendingFieldAnswer> for crate::chat::Answer {
    fn from(answer: PendingFieldAnswer) -> Self {
        Self {
            field: answer.field,
            values: answer.values,
        }
    }
}

/// Each waiting session's first pending request as the person reads it,
/// with what answers it from outside the conversation: the
/// [`ChatAnswerPending`] token and the one-tap answers its line offers. A
/// session listing carries only the line; a client that offers those
/// answers reads them here, and shows each request's line from here too,
/// so what the person reads is what the token names.
///
/// Admitted exactly as the baseline session listing it complements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatPendingRequests {
    /// As the baseline listing's. Serialized as its `Option<String>`.
    pub authority: crate::agent_execution::Authority,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatPendingRequestsReply {
    pub requests: Vec<PendingRequestLine>,
}

impl Operation for ChatPendingRequests {
    const CAPABILITY: Capability = Capability::ChatPendingRequests;
    type Reply = ChatPendingRequestsReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// Reads when each currently pending request was first observed, by chat and
/// request ID.
///
/// Admitted as the session listing it complements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequestTimes {
    pub authority: crate::agent_execution::Authority,
}

/// One entry per pending request with a known observation time. As JSON, so an
/// entry can gain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequestTimesReply(#[serde(with = "automation_reply_json")] pub Vec<ChatRequestTime>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequestTime {
    pub chat_id: TerminalId,
    pub request_id: String,
    pub asked_at_ms: u64,
}

impl Operation for ChatRequestTimes {
    const CAPABILITY: Capability = Capability::ChatRequestTimes;
    type Reply = ChatRequestTimesReply;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// A phone's session listing with answer tokens from the same read.
#[derive(Serialize, Deserialize)]
pub struct MobileSessions;

impl Operation for MobileSessions {
    const CAPABILITY: Capability = Capability::MobileSessions;
    // When the combined listing exceeds the frame limit, use the separate
    // baseline listing and ChatPendingRequests reads.
    type Reply = Recorded<Option<Vec<MobileSession>>, BEFORE_BACKGROUND_WORK>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

/// [`MobileSessions`] with what each session left running or has scheduled.
#[derive(Serialize, Deserialize)]
pub struct MobileSessionsV2;

impl Operation for MobileSessionsV2 {
    const CAPABILITY: Capability = Capability::MobileSessionsV2;
    type Reply = Recorded<Option<Vec<MobileSession>>, { super::BACKGROUND_WORK }>;

    fn asked(&self) -> Asked {
        Asked::Again
    }
}

#[derive(Serialize, Deserialize)]
pub struct MobileSession {
    // Member's wire layout is part of each recorded mobile.sessions
    // contract; Recorded keeps a revision to the protocol it was made at.
    member: crate::agent_execution::directory::Member,
    request: Option<PendingRequestLine>,
}

impl From<crate::agent_execution::directory::Member> for MobileSession {
    fn from(mut member: crate::agent_execution::directory::Member) -> Self {
        let request = member
            .request
            .take()
            .map(|request| PendingRequestLine::new(member.session.id, request));
        Self { member, request }
    }
}

impl From<MobileSession> for crate::agent_execution::directory::Member {
    fn from(
        MobileSession {
            mut member,
            request,
        }: MobileSession,
    ) -> Self {
        member.request = request
            .map(PendingRequestLine::into_summary)
            .filter(|(chat, _)| *chat == member.session.id)
            .map(|(_, summary)| summary);
        member
    }
}

/// One session's [`crate::chat::RequestSummary`], whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequestLine {
    pub chat_id: uuid::Uuid,
    pub kind: PendingRequestKind,
    pub summary: String,
    pub id: String,
    pub token: String,
    pub quick: Vec<PendingQuickAnswer>,
}

/// A [`crate::chat::RequestKind`], kept apart so this operation's layout is
/// its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingRequestKind {
    Approval,
    Question,
    Consent,
    Plan,
}

impl From<crate::chat::RequestKind> for PendingRequestKind {
    fn from(kind: crate::chat::RequestKind) -> Self {
        use crate::chat::RequestKind;
        match kind {
            RequestKind::Approval => Self::Approval,
            RequestKind::Question => Self::Question,
            RequestKind::Consent => Self::Consent,
            RequestKind::Plan => Self::Plan,
        }
    }
}

impl From<PendingRequestKind> for crate::chat::RequestKind {
    fn from(kind: PendingRequestKind) -> Self {
        match kind {
            PendingRequestKind::Approval => Self::Approval,
            PendingRequestKind::Question => Self::Question,
            PendingRequestKind::Consent => Self::Consent,
            PendingRequestKind::Plan => Self::Plan,
        }
    }
}

/// A [`crate::chat::QuickAnswer`], kept apart so this operation's layout is
/// its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuickAnswer {
    pub label: String,
    pub action: String,
    pub answers: Vec<PendingFieldAnswer>,
    pub declines: bool,
}

impl PendingRequestLine {
    pub fn new(chat_id: TerminalId, request: crate::chat::RequestSummary) -> Self {
        Self {
            chat_id: chat_id.as_uuid(),
            kind: request.kind.into(),
            summary: request.summary,
            id: request.id,
            token: request.token,
            quick: request
                .quick
                .into_iter()
                .map(|quick| PendingQuickAnswer {
                    label: quick.label,
                    action: quick.action,
                    answers: quick.answers.into_iter().map(Into::into).collect(),
                    declines: quick.declines,
                })
                .collect(),
        }
    }

    /// The session this line belongs to, and the summary it carries.
    pub fn into_summary(self) -> (TerminalId, crate::chat::RequestSummary) {
        let summary = crate::chat::RequestSummary {
            kind: self.kind.into(),
            summary: self.summary,
            id: self.id,
            token: self.token,
            quick: self
                .quick
                .into_iter()
                .map(|quick| crate::chat::QuickAnswer {
                    label: quick.label,
                    action: quick.action,
                    answers: quick.answers.into_iter().map(Into::into).collect(),
                    declines: quick.declines,
                })
                .collect(),
            asked_at_ms: None,
        };
        (TerminalId::from_uuid(self.chat_id), summary)
    }
}

/// Which paired phone this connection serves, and whether it is watching
/// its notices, so the daemon doesn't wake a phone that sees them live. The
/// mobile bridge sends it once the phone has proved its pairing key, and
/// again whenever the watch opens or closes.
///
/// The report holds only for the connection that sent it: closing that
/// connection ends it, as does [`PHONE_WATCHING_LEASE`] passing without
/// another report, so a phone that silently lost its network is woken again.
/// Only the person may send it: an agent's connection is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneWatching {
    /// The SHA-256 fingerprint of the phone's pairing key, as its push
    /// registration names it.
    pub phone: String,
    pub watching: bool,
}

/// The daemon holds the report until its connection closes or its lease ends.
#[derive(Debug, Serialize, Deserialize)]
pub struct PhoneWatchingReply;

impl Operation for PhoneWatching {
    const CAPABILITY: Capability = Capability::PhoneWatching;
    type Reply = PhoneWatchingReply;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Reads and changes which phones the person allowed, and answers a phone's
/// bridge: see [`crate::mobile::access`].
impl Operation for crate::mobile::access::Request {
    const CAPABILITY: Capability = Capability::PhoneAccess;
    type Reply = crate::mobile::access::Reply;
}

/// Reads and changes which projects chats on the daemon's computer trust: see
/// [`crate::device_service::project_trust`].
impl Operation for crate::device_service::project_trust::Request {
    const CAPABILITY: Capability = Capability::ProjectTrustV2;
    type Reply = crate::device_service::project_trust::Reply;
}

/// The same for a window that predates a project without an answer.
impl Operation for crate::device_service::project_trust::v1::Request {
    const CAPABILITY: Capability = Capability::ProjectTrust;
    type Reply = crate::device_service::project_trust::v1::Reply;
}

/// Reads and changes automatic finished-worktree deletion on the daemon's
/// computer: see [`crate::device_service::worktree_cleanup`].
impl Operation for crate::device_service::worktree_cleanup::Request {
    const CAPABILITY: Capability = Capability::WorktreeCleanup;
    type Reply = crate::device_service::worktree_cleanup::Reply;
}

/// Reads and changes the other settings the daemon goes by: see
/// [`crate::device_service::daemon_settings`].
impl Operation for crate::device_service::daemon_settings::Request {
    const CAPABILITY: Capability = Capability::DaemonSettings;
    type Reply = crate::device_service::daemon_settings::Reply;
}

/// How long a [`PhoneWatching`] report that the phone is watching holds
/// without being renewed. The bridge renews it while the phone keeps talking,
/// which the app does at least every 10 seconds while it shows the computer,
/// however busy the connection is. An app from before that renews only while
/// the computer is quiet, so on a busy connection its watch lapses and it is
/// woken as if it weren't watching, as before this report existed.
pub const PHONE_WATCHING_LEASE: std::time::Duration = std::time::Duration::from_secs(45);

/// The longest [`PhoneWatching::phone`] the daemon takes.
pub const MAX_PHONE_FINGERPRINT_BYTES: usize = 256;

/// One notice on its way from a device's daemon to the desktop it is shown on.
/// The event is JSON, as the attention journal keeps it, so a kind of notice
/// the receiving end predates is left out rather than failing the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedNotice {
    pub id: uuid::Uuid,
    pub event: String,
}

/// The longest [`CarriedNotice::event`] either end takes.
const MAX_CARRIED_EVENT_BYTES: usize = 32 * 1024;

/// How many notices one computer's desktop holds for a device at once.
pub const MAX_CARRIED_NOTICES: usize = 32;

impl CarriedNotice {
    pub fn new(notice: &crate::notifications::Notice) -> Option<Self> {
        let event = serde_json::to_string(&notice.event).ok()?;
        (event.len() <= MAX_CARRIED_EVENT_BYTES).then_some(Self {
            id: notice.id,
            event,
        })
    }

    /// The event, unless this end can't read it or it breaks the bounds every
    /// notice keeps.
    pub fn event(&self) -> Option<crate::notifications::Event> {
        if self.event.len() > MAX_CARRIED_EVENT_BYTES {
            return None;
        }
        serde_json::from_str::<crate::notifications::Event>(&self.event)
            .ok()
            .filter(|event| event.validate().is_ok())
    }
}

/// Offers a device's daemon the desktop of the computer its window is on, and
/// reads the notices that belong there now.
///
/// While an offer stands, the daemon leaves a notice off its own desktop and
/// hands it here instead, unless someone used one of the device's own windows
/// more recently. The offer lasts as long as the connection that made it, and
/// a new connection of the same window takes it over. A notice the window
/// names in [`Self::declined`], or doesn't name in [`Self::posted`] soon after
/// it is handed over, goes to the device's own desktop after all, so a window
/// that hangs or loses its network can't swallow one. Only the person may
/// offer: an agent's connection is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentNotices {
    /// The window, the same on each connection it makes.
    pub window: uuid::Uuid,
    /// How long ago the window last gained or lost the keyboard.
    pub idle_ms: u64,
    /// The [`crate::notifications::Preferences`] of the computer offering its
    /// desktop, as JSON, or `None` to withdraw the offer.
    pub preferences: Option<String>,
    /// The device's notices on that desktop now. A withdrawal leaves these
    /// where they are and gives the rest back.
    pub posted: Vec<uuid::Uuid>,
    /// Notices it was handed and won't show.
    pub declined: Vec<uuid::Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentNoticesReply {
    /// Every notice that belongs on that desktop now. One it shows that is
    /// missing here was read or replaced.
    pub notices: Vec<CarriedNotice>,
}

impl Operation for PresentNotices {
    const CAPABILITY: Capability = Capability::PresentNotices;
    type Reply = PresentNoticesReply;
}

/// Asks this computer's own daemon to show a device's notices on this
/// computer's desktop, in place of any it already shows for this connection.
/// They are withdrawn when the connection closes, since only the window that
/// asked can open what they are about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowDeviceNotices {
    /// The name this computer gave the device, which each notice shows.
    pub device: String,
    /// The window slot a click opens.
    pub window: String,
    pub notices: Vec<CarriedNotice>,
    /// Those of [`Self::notices`] an earlier daemon already posted, so that
    /// one started in its place doesn't announce them again.
    pub posted: Vec<uuid::Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowDeviceNoticesReply {
    /// Why this computer's desktop can't show them, or `None` once it does.
    pub problem: Option<String>,
    /// Those it leaves out: its settings turn them off, or it can't read them.
    pub declined: Vec<uuid::Uuid>,
}

impl Operation for ShowDeviceNotices {
    const CAPABILITY: Capability = Capability::ShowDeviceNotices;
    type Reply = ShowDeviceNoticesReply;
}

/// Asks whose windows are in use, now that another computer can show this
/// daemon's notices. A window left in front on the other side reads nothing by
/// itself, until someone presses something there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendedSide {
    /// Someone came back to a window that had the keyboard all along, which
    /// its presence can't say.
    pub used: Option<WindowUsed>,
}

/// A key or pointer press in one of this computer's own windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowUsed {
    /// The window's name in its [`crate::notifications::Presence`], which
    /// another of its connections publishes.
    pub window: String,
    pub ms_ago: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendedSideReply {
    /// `None` while no other computer offers its desktop, when nothing says.
    pub side: Option<crate::notifications::Side>,
}

impl Operation for AttendedSide {
    const CAPABILITY: Capability = Capability::AttendedSide;
    type Reply = AttendedSideReply;
}

/// A valid legacy envelope starts with a positive postcard protocol number.
/// Zero is reserved for this separate, capability-gated envelope.
const MARKER: u8 = 0;

#[derive(Serialize, Deserialize)]
pub struct NamedEnvelope {
    pub version: u16,
    pub request_id: u64,
    pub proof: HostSessionProof,
    name: String,
    payload: Vec<u8>,
}

impl std::fmt::Debug for NamedEnvelope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NamedEnvelope")
            .field("version", &self.version)
            .field("request_id", &self.request_id)
            .field("payload_bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

impl NamedEnvelope {
    pub fn new(
        version: u16,
        request_id: u64,
        proof: HostSessionProof,
        capability: Capability,
        payload: impl Serialize,
    ) -> Result<Self, FrameError> {
        Ok(Self {
            version,
            request_id,
            proof,
            name: capability.name().to_owned(),
            payload: super::with_peer_protocol(version, || postcard::to_allocvec(&payload))?,
        })
    }

    pub fn wire(&self) -> impl Serialize {
        (MARKER, self)
    }

    pub fn capability(&self) -> Option<Capability> {
        Capability::from_name(&self.name)
    }

    pub fn decode_payload<T: DeserializeOwned>(&self) -> Result<T, FrameError> {
        Ok(exact(&self.payload)?)
    }
}

/// The daemon's last word on a connection, before it closes it: what it has not
/// answered by then, it has not taken, so a client can ask the next daemon the
/// same without doing it twice. A connection that ends without this word leaves
/// open what became of the rest.
///
/// Only a client that offered [`Capability::DaemonLeaving`] is told. The name
/// says all of it: a reader leaves the payload alone, which can gain facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leaving;

impl Leaving {
    /// The frame that says it, which answers no request, on a connection that
    /// speaks `protocol`.
    pub fn envelope(protocol: u16, proof: HostSessionProof) -> Result<NamedEnvelope, FrameError> {
        NamedEnvelope::new(protocol, 0, proof, Capability::DaemonLeaving, Self)
    }

    pub fn is_said_by(frame: &NamedEnvelope) -> bool {
        frame.request_id == 0 && frame.capability() == Some(Capability::DaemonLeaving)
    }
}

pub enum Frame<T> {
    Baseline(T),
    Named(NamedEnvelope),
}

impl<T: DeserializeOwned> Frame<T> {
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        match bytes.strip_prefix(&[MARKER]) {
            Some(named) => Ok(Self::Named(exact(named)?)),
            None => Ok(Self::Baseline(postcard::from_bytes(bytes)?)),
        }
    }
}

impl Frame<ServerEnvelope> {
    /// This, or [`Leaving`] as the baseline says that a daemon ends: for a
    /// reader to which every last word is the same.
    pub fn plain_last_word(self) -> Self {
        match self {
            Self::Named(word) if Leaving::is_said_by(&word) => Self::Baseline(ServerEnvelope {
                version: word.version,
                request_id: None,
                proof: word.proof,
                message: super::ServerMessage::HostShuttingDown,
            }),
            frame => frame,
        }
    }

    /// The answer to a baseline request, or what a daemon says by itself.
    pub fn baseline(self) -> Result<ServerEnvelope, FrameError> {
        match self.plain_last_word() {
            Self::Baseline(envelope) => Ok(envelope),
            Self::Named(_) => Err(postcard::Error::DeserializeBadEncoding.into()),
        }
    }
}

fn exact<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, postcard::Error> {
    let (value, remaining) = postcard::take_from_bytes(bytes)?;
    if remaining.is_empty() {
        Ok(value)
    } else {
        Err(postcard::Error::DeserializeBadEncoding)
    }
}

/// Reads what the daemon sends a connection that asks named requests, with its
/// last word as [`Frame::plain_last_word`] has it.
pub fn read_response(reader: &mut impl Read) -> Result<Option<Frame<ServerEnvelope>>, FrameError> {
    let frame = read_frame_decoding(reader, MAX_FRAME_BYTES, Frame::decode)?;
    Ok(frame.map(Frame::plain_last_word))
}

/// One step of creating a worktree on the daemon's computer: a
/// `crate::worktree_creation::Request` as JSON, answered by its `Reply` as
/// JSON. Both omit optional fields, which this encoding cannot represent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreation(pub String);

impl Operation for WorktreeCreation {
    const CAPABILITY: Capability = Capability::WorktreeCreation;
    type Reply = String;
}

/// Hears of changes to files on the daemon's computer: a
/// `crate::file_watch::Request` as JSON, answered by its `Reply` as JSON once
/// something changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchFiles(pub String);

impl Operation for WatchFiles {
    const CAPABILITY: Capability = Capability::WatchFiles;
    type Reply = String;

    fn asked(&self) -> Asked {
        Asked::Here
    }
}

/// Searches a folder on the daemon's computer: a
/// `crate::file_search::Request` as JSON, answered by its `Reply` as JSON.
/// Closing the connection ends the search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFiles(pub String);

impl Operation for SearchFiles {
    const CAPABILITY: Capability = Capability::SearchFiles;
    type Reply = String;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::hex;
    use crate::terminal_ipc::{ClientEnvelope, write_frame};

    #[test]
    fn a_daemon_that_leaves_says_so_as_recorded() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/daemon-leaving.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        assert_eq!(fixture["feature"], Capability::DaemonLeaving.name());
        let leaving = Leaving::envelope(331, proof.clone()).unwrap();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &leaving.wire()).unwrap();
        assert_eq!(hex(&bytes), fixture["event"].as_str().unwrap());
        let Some(Frame::Baseline(word)) = read_response(&mut bytes.as_slice()).unwrap() else {
            panic!("a last word like any other expected");
        };
        assert_eq!((word.request_id, &word.proof), (None, &proof));
        assert!(matches!(
            word.message,
            super::super::ServerMessage::HostShuttingDown
        ));

        let said = |request_id, capability| {
            // What a later daemon may add doesn't change what the name says.
            let later = "and when the next one is there";
            let frame = NamedEnvelope::new(331, request_id, proof.clone(), capability, later);
            Leaving::is_said_by(&frame.unwrap())
        };
        assert!(said(0, Capability::DaemonLeaving));
        assert!(!said(1, Capability::DaemonLeaving), "a reply to a request");
        assert!(!said(0, Capability::WorkspaceSequenceNamed));
    }

    #[test]
    fn work_fetch_roundtrips_through_named_envelope() {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let request = WorkFetch {
            scope: crate::work::Scope::Project("/project".into()),
        };
        let frame = NamedEnvelope::new(
            crate::terminal_ipc::PROTOCOL_VERSION,
            49,
            proof.clone(),
            WorkFetch::CAPABILITY,
            &request,
        )
        .unwrap();
        assert_eq!(frame.capability(), Some(Capability::WorkFetch));
        assert_eq!(frame.decode_payload::<WorkFetch>().unwrap(), request);

        let reply = NamedEnvelope::new(
            crate::terminal_ipc::PROTOCOL_VERSION,
            49,
            proof,
            WorkFetch::CAPABILITY,
            (),
        )
        .unwrap();
        assert_eq!(reply.capability(), Some(Capability::WorkFetch));
        reply.decode_payload::<()>().unwrap();
    }

    #[test]
    fn routing_usage_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.accounts.routing_usage.v1.json"
        )).unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = RoutingUsage::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = RoutingUsage {
            id: "codex/system".parse().unwrap(),
            home: None,
        };
        let outcome = serde_json::to_string(&crate::account::observations::Outcome::Busy).unwrap();
        for (name, envelope) in [
            (
                "request",
                NamedEnvelope::new(297, 41, proof.clone(), feature, &request).unwrap(),
            ),
            (
                "response",
                NamedEnvelope::new(297, 41, proof.clone(), feature, &outcome).unwrap(),
            ),
        ] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            if name == "request" {
                assert_eq!(decoded.decode_payload::<RoutingUsage>().unwrap(), request);
            } else {
                assert_eq!(decoded.decode_payload::<String>().unwrap(), outcome);
            }
        }
    }

    #[test]
    fn account_models_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/device.accounts.models.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AccountModels::CAPABILITY;
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        let asked = AccountModels {
            accounts: vec!["codex/system".parse().unwrap()],
        };
        let listed = serde_json::to_string(&ListedModels::default()).unwrap();
        let request = NamedEnvelope::new(319, 46, proof.clone(), feature, &asked).unwrap();
        assert_eq!(request.decode_payload::<AccountModels>().unwrap(), asked);
        let response = NamedEnvelope::new(319, 46, proof, feature, &listed).unwrap();
        assert_eq!(response.decode_payload::<String>().unwrap(), listed);
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn device_prompts_frames_match_the_recording() {
        use crate::automations::prompts::{
            Outcome, PromptContext, Ruling, Said,
            remote::{
                Answer, Answered, Decider, Look, Named, Reply, Request, Verdict, Waiting, Waits,
            },
        };

        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // a field added later must be one an older peer can go without.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/device.prompts.v3.json");
        let id = uuid::Uuid::from_u128;
        let by = id(3);
        let request = crate::chat::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "permission-1".into(),
            title: "Run a command".into(),
            description: "cargo test".into(),
            fields: Vec::new(),
            actions: vec![crate::chat::Choice {
                id: "allow".into(),
                label: "Allow".into(),
                description: String::new(),
            }],
            subject: None,
        };
        let prompt = Named {
            session: TerminalId::from_uuid(id(1)),
            digest: "digest".into(),
        };
        let context = PromptContext {
            device: None,
            request: request.clone(),
            provider: crate::agent::Provider::Claude,
            directory: "/work/parser".into(),
            worktree: None,
            runs_in_worktree: None,
            also_in_worktree: None,
            main_checkout: None,
            unread: false,
            named_unread: false,
            permission_mode: Some("default".into()),
            title: Some("Fix the parser".into()),
        };
        // Said beside the rest, which reads the same without it.
        let told = PromptContext {
            worktree: Some(true),
            runs_in_worktree: Some(false),
            also_in_worktree: Some(false),
            main_checkout: Some("/work/parser".into()),
            unread: true,
            named_unread: true,
            ..context.clone()
        };
        let mut sent = serde_json::to_value(&told).unwrap();
        assert_eq!(
            serde_json::from_value::<PromptContext>(sent.clone()).unwrap(),
            told
        );
        for added in [
            "worktree",
            "runs_in_worktree",
            "also_in_worktree",
            "main_checkout",
            "unread",
            "named_unread",
        ] {
            sent.as_object_mut().unwrap().remove(added).unwrap();
        }
        assert_eq!(
            serde_json::from_value::<PromptContext>(sent).unwrap(),
            context
        );
        // As every release writes and reads a decision, whatever a run replied.
        let refusable = crate::chat::Request {
            actions: [("allow", "Allow"), ("deny", "Deny")]
                .map(|(id, label)| crate::chat::Choice {
                    id: id.into(),
                    label: label.into(),
                    description: String::new(),
                })
                .into(),
            ..request.clone()
        };
        let said = Said {
            ruling: Ruling::Allow,
            reason: "It only runs the tests".into(),
        };
        let verdict = Verdict::of(&refusable, &said).unwrap();
        assert_eq!(verdict.said(&refusable), Ok(said));
        let requests = vec![
            Request::SetAllowed {
                peer: id(4),
                deciders: vec![Decider {
                    automation: by,
                    name: "Permission reviewer".into(),
                    choice: id(6),
                }],
            },
            Request::Watch {
                by,
                seen: Some("seen".into()),
            },
            Request::Look {
                by,
                prompt: prompt.clone(),
            },
            Request::Answer(Answer {
                id: id(2),
                by,
                prompt: prompt.clone(),
                look: id(5),
                verdict: verdict.clone(),
            }),
            Request::Leave {
                by,
                prompt: prompt.clone(),
                why: Some("Its run failed".into()),
            },
        ];
        let waits = Waits { prompt, request };
        let waiting = Reply::Waiting(Waiting {
            seen: "seen".into(),
            prompts: vec![waits.clone()],
        });
        let replies = vec![
            Reply::Set,
            Reply::Stopped(vec![by]),
            Reply::NotAllowed,
            waiting.clone(),
            Reply::Unchanged,
            Reply::Look(Box::new(Look { id: id(5), context })),
            Reply::Gone,
            Reply::Unread,
            Reply::Answered(Answered {
                outcome: Outcome::Deferred,
                action: None,
                reason: "Unsure".into(),
            }),
            Reply::DecideAgain,
            Reply::Left,
        ];
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = DevicePrompts::CAPABILITY;
        let framed = |envelope: &NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests: Vec<String> = requests
            .into_iter()
            .map(|request| {
                let payload = DevicePrompts(request.clone());
                let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, payload).unwrap();
                assert_eq!(sent.decode_payload::<DevicePrompts>().unwrap().0, request);
                framed(&sent)
            })
            .collect();
        let responses: Vec<String> = replies
            .into_iter()
            .map(|reply| {
                let payload = DevicePromptsReply(reply.clone());
                let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, payload).unwrap();
                assert_eq!(
                    sent.decode_payload::<DevicePromptsReply>().unwrap().0,
                    reply
                );
                framed(&sent)
            })
            .collect();
        let current = serde_json::json!({
            "feature": feature.name(),
            "requests": requests,
            "responses": responses,
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);

        // A prompt of a kind only a newer cagents knows holds up no other, nor
        // does what a newer one says beside it.
        let mut newer = serde_json::to_value(&waiting).unwrap();
        let prompts = newer["Waiting"]["prompts"].as_array_mut().unwrap();
        let mut unknown = prompts[0].clone();
        unknown["request"]["kind"] = "Telepathy".into();
        prompts.insert(0, unknown);
        prompts[1]["added_later"] = true.into();
        let Reply::Waiting(read) = serde_json::from_value(newer).unwrap() else {
            panic!("a waiting reply");
        };
        assert_eq!(read.prompts, [waits]);
    }

    #[test]
    fn rename_project_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/workspace.project.rename.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = RenameProject::CAPABILITY;
        let asked = RenameProject {
            repository: "/project".into(),
            name: "Field notes".into(),
        };
        let answered = RenameProjectReply {
            name: "Field notes".into(),
            sequence: 9,
        };
        let request = NamedEnvelope::new(336, 45, proof.clone(), feature, &asked).unwrap();
        assert_eq!(request.decode_payload::<RenameProject>().unwrap(), asked);
        let response = NamedEnvelope::new(336, 45, proof, feature, &answered).unwrap();
        assert_eq!(
            response.decode_payload::<RenameProjectReply>().unwrap(),
            answered
        );
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn remove_agent_name_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/workspace.agent_name.remove.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = RemoveAgentName::CAPABILITY;
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        let pane = RemoveAgentName::Pane(CardId::from_uuid(uuid::Uuid::from_u128(1)));
        let channel =
            RemoveAgentName::Channel(crate::model::ChannelId::from_uuid(uuid::Uuid::from_u128(2)));
        let reply = RemoveAgentNameReply {
            removed: true,
            person: Some("Release notes".into()),
            sequence: 9,
        };
        // A pane's request is recorded; a channel's differs only in its
        // variant, the payload's first byte after the capability name.
        let channel_envelope =
            NamedEnvelope::new(311, 44, proof.clone(), feature, channel).unwrap();
        assert_eq!(
            channel_envelope
                .decode_payload::<RemoveAgentName>()
                .unwrap(),
            channel
        );
        let request = NamedEnvelope::new(311, 44, proof.clone(), feature, pane).unwrap();
        assert_eq!(request.decode_payload::<RemoveAgentName>().unwrap(), pane);
        let response = NamedEnvelope::new(311, 44, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<RemoveAgentNameReply>().unwrap(),
            reply
        );
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_settle_frames_match_the_recording() {
        use crate::chat::unfinished::{FAILED, Reply, Seen};
        let session = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        exchange_matches_its_recording(
            322,
            &ChatSettle(vec![Seen {
                session,
                kind: FAILED.into(),
                at_ms: Some(1),
            }]),
            &ChatUnfinishedReply(Reply {
                settled: vec![session],
                ..Reply::default()
            }),
        );
    }

    #[test]
    fn chat_reopens_frames_match_the_recording() {
        exchange_matches_its_recording(
            330,
            &ChatReopens {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            },
            &(),
        );
    }

    #[test]
    fn chat_unfinished_frames_match_the_recording() {
        use crate::chat::unfinished::{CUT_OFF, Chat, Fact, Reply, Request};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // a fact can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.unfinished.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let session = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        let read = ChatUnfinished(Request::Read);
        let framed =
            NamedEnvelope::new(319, 46, proof.clone(), ChatUnfinished::CAPABILITY, &read).unwrap();
        assert_eq!(framed.decode_payload::<ChatUnfinished>().unwrap(), read);
        let settle = ChatUnfinished(Request::Settle(vec![session]));
        let reply = ChatUnfinishedReply(Reply {
            chats: vec![Chat {
                session,
                provider: crate::agent::Provider::Claude,
                conversation: Some("conversation".into()),
                title: None,
                fact: Fact {
                    kind: CUT_OFF.into(),
                    words: "cut off".into(),
                    unfinished: true,
                    at_ms: Some(1),
                    detail: crate::chat::unfinished::still_running(&["Build".into()]),
                    restarted_at_ms: None,
                    pull_request: None,
                },
            }],
            unchecked: Vec::new(),
            settled: Vec::new(),
            waiting: Vec::new(),
            waiting_for_newer: Vec::new(),
        });
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), ChatUnfinished::CAPABILITY.name().into());
        let request =
            NamedEnvelope::new(319, 46, proof.clone(), ChatUnfinished::CAPABILITY, &settle)
                .unwrap();
        assert_eq!(request.decode_payload::<ChatUnfinished>().unwrap(), settle);
        let response =
            NamedEnvelope::new(319, 46, proof, ChatUnfinished::CAPABILITY, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<ChatUnfinishedReply>().unwrap(),
            reply
        );
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_latest_frames_match_the_recording() {
        use crate::chat::latest::{Chat, Latest, Mark, Reply, Request};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // an exchange can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.latest.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let mark = Mark {
            daemon: uuid::Uuid::from_u128(1),
            change: 7,
        };
        let all = ChatLatest(Request::default());
        let framed =
            NamedEnvelope::new(319, 46, proof.clone(), ChatLatest::CAPABILITY, &all).unwrap();
        assert_eq!(framed.decode_payload::<ChatLatest>().unwrap(), all);
        let since = ChatLatest(Request { since: Some(mark) });
        let reply = ChatLatestReply(Some(Reply {
            mark,
            all: false,
            chats: vec![Chat {
                session: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                latest: Latest {
                    asked: "Rank the results".into(),
                    said: "Recency wins.".into(),
                    started_at: Some(1),
                    finished_at: Some(2),
                },
            }],
        }));
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), ChatLatest::CAPABILITY.name().into());
        let request =
            NamedEnvelope::new(319, 46, proof.clone(), ChatLatest::CAPABILITY, &since).unwrap();
        assert_eq!(request.decode_payload::<ChatLatest>().unwrap(), since);
        let response = NamedEnvelope::new(319, 46, proof, ChatLatest::CAPABILITY, &reply).unwrap();
        assert_eq!(response.decode_payload::<ChatLatestReply>().unwrap(), reply);
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn terminals_running_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The reply is JSON, so a
        // terminal can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/terminal.running.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = TerminalsRunning::CAPABILITY;
        let terminal = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        let asked = TerminalsRunning {
            terminals: vec![terminal],
        };
        let running = TerminalsRunningReply(vec![crate::terminal::running::Running {
            terminal,
            programs: vec!["npm run dev".into()],
        }]);
        let request = NamedEnvelope::new(337, 46, proof.clone(), feature, &asked).unwrap();
        assert_eq!(request.decode_payload::<TerminalsRunning>().unwrap(), asked);
        let response = NamedEnvelope::new(337, 46, proof, feature, &running).unwrap();
        assert_eq!(
            response.decode_payload::<TerminalsRunningReply>().unwrap(),
            running
        );
        let bytes = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let current = serde_json::json!({
            "feature": feature.name(),
            "request": bytes(request),
            "response": bytes(response),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_running_commands_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The reply is JSON, so a
        // command can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.running_commands.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let reply = ChatRunningCommandsReply(vec![crate::chat::running_commands::Running {
            session: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            commands: vec!["Build".into(), String::new()],
        }]);
        let request = NamedEnvelope::new(
            319,
            46,
            proof.clone(),
            ChatRunningCommands::CAPABILITY,
            &ChatRunningCommands,
        )
        .unwrap();
        assert_eq!(
            request.decode_payload::<ChatRunningCommands>().unwrap(),
            ChatRunningCommands
        );
        let response =
            NamedEnvelope::new(319, 46, proof, ChatRunningCommands::CAPABILITY, &reply).unwrap();
        assert_eq!(
            response
                .decode_payload::<ChatRunningCommandsReply>()
                .unwrap(),
            reply
        );
        let mut frames = serde_json::Map::new();
        frames.insert(
            "feature".into(),
            ChatRunningCommands::CAPABILITY.name().into(),
        );
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_sent_frames_match_the_recording() {
        use crate::chat::sent::{Became, Question};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. Both payloads are JSON,
        // so they can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.sent.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let question = ChatSent(Question {
            key: uuid::Uuid::from_u128(1),
            service: proof.clone().into(),
        });
        let reply = ChatSentReply(Became::NotSent);
        let request =
            NamedEnvelope::new(319, 46, proof.clone(), ChatSent::CAPABILITY, &question).unwrap();
        assert_eq!(request.decode_payload::<ChatSent>().unwrap(), question);
        let response = NamedEnvelope::new(319, 46, proof, ChatSent::CAPABILITY, &reply).unwrap();
        assert_eq!(response.decode_payload::<ChatSentReply>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), ChatSent::CAPABILITY.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_reattach_frames_match_the_recording() {
        let held = serde_json::json!({
            "items": {"each": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"},
            "subagents": {"agent": {"whole": "ICEiIyQlJicoKSorLC0uLw"}},
        });
        let places = serde_json::json!({
            "items": [{"held": {"first": 0, "count": 2}}, {"sent": 1}],
            "subagents": {"agent": [{"held": {"first": 0, "count": 3}}]},
        });
        exchange_matches_its_recording(
            337,
            &ChatReattach {
                session: saved_history_session().1,
                held: serde_json::from_value(held).unwrap(),
            },
            &ChatReattachReply(serde_json::from_value(places).unwrap()),
        );
    }

    #[test]
    fn chat_own_window_frames_match_the_recording() {
        use crate::chat::{
            find::Earlier,
            own_window::{Ask, Held, Reply, Scope},
        };
        exchange_matches_its_recording(
            330,
            &ChatOwnWindow(Ask {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                rows: 256,
                from: Some("first".into()),
                before: Some("middle".into()),
                after: Some(7),
                more: true,
                held: Some(Held {
                    last: "last".into(),
                    rows: 5,
                }),
            }),
            &Reply {
                scope: Scope::Own {
                    full: true,
                    earlier: Earlier::Loading,
                    rows: 5,
                },
                // Whatever the protocol's own encoding of a transcript is, it
                // is passed on as it came.
                response: vec![1, 2, 3],
            },
        );
    }

    #[test]
    fn chat_stop_frames_match_the_recording() {
        exchange_matches_its_recording(
            326,
            &ChatStop {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                seen: 300,
            },
            &ChatStopReply { late: true },
        );
    }

    #[test]
    fn send_once_frames_match_the_recording() {
        use crate::agent_execution::{
            Lineage,
            mailbox::{
                Delivery, Handed, Handoff, Message, Outgoing, Party, Reach, Sent, State, To,
            },
        };
        let id = crate::model::MessageId::from_uuid(uuid::Uuid::from_u128(1));
        let body = "Which test fails?";
        let lineage = Lineage(TerminalId::from_uuid(uuid::Uuid::from_u128(2)));
        exchange_matches_its_recording(
            330,
            &SendOnce {
                authority: Default::default(),
                id,
                outgoing: Outgoing {
                    to: To::Session("reviewer".into()),
                    body: body.into(),
                    wait_ms: Some(90_000),
                },
            },
            &Recorded(Handed {
                delivery: Delivery {
                    sent: Sent {
                        message: Message {
                            id,
                            from: Party::user(),
                            to: Party {
                                lineage: Some(lineage),
                                title: Some("Review".into()),
                                ..Party::user()
                            },
                            reply_to: None,
                            body: body.into(),
                            wait_until_ms: Some(91_000),
                            state: State::Pending,
                            created_ms: 1_000,
                        },
                        reach: Reach::Conversation,
                    },
                    recipient: None,
                    taken: None,
                },
                agent: Some(Handoff::Behind {
                    agent: crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(3)),
                }),
            }),
        );
    }

    #[test]
    fn send_asking_frames_match_the_recording() {
        use crate::agent_execution::{
            Lineage,
            directory::WakeCost,
            mailbox::{Delivery, Handed, Message, Outgoing, Party, Reach, Sent, State, To},
        };
        let id = crate::model::MessageId::from_uuid(uuid::Uuid::from_u128(1));
        let session = TerminalId::from_uuid(uuid::Uuid::from_u128(2));
        let body = "The tests pass now";
        let handed = SendAskingReply::Handed(Box::new(Recorded(Handed {
            delivery: Delivery {
                sent: Sent {
                    message: Message {
                        id,
                        from: Party::user(),
                        to: Party {
                            lineage: Some(Lineage(session)),
                            ..Party::user()
                        },
                        reply_to: None,
                        body: body.into(),
                        wait_until_ms: None,
                        state: State::Pending,
                        created_ms: 1_000,
                    },
                    reach: Reach::Conversation,
                },
                recipient: None,
                taken: None,
            },
            agent: None,
        })));
        let asks = SendAskingReply::Asks {
            session,
            cost: WakeCost {
                inactive_ms: 50_400_000,
                context_tokens: 160_000,
            },
        };
        exchanges_match_their_recording(
            333,
            &[SendAsking(SendOnce {
                authority: Default::default(),
                id,
                outgoing: Outgoing {
                    to: To::Session("reviewer".into()),
                    body: body.into(),
                    wait_ms: None,
                },
            })],
            &[handed, asks],
        );
    }

    #[test]
    fn chat_task_stop_frames_match_the_recording() {
        exchange_matches_its_recording(
            330,
            &ChatTaskStop {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                item: Some("call".into()),
            },
            &ChatTaskStopReply::Stop(crate::chat::TaskStop::Refused("no".into())),
        );
    }

    #[test]
    fn chat_resumes_after_stop_frames_match_the_recording() {
        exchange_matches_its_recording(
            332,
            &ChatResumesAfterStop {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            },
            &ChatResumesAfterStopReply { resumes: true },
        );
    }

    #[test]
    fn chat_branch_before_frames_match_the_recording() {
        exchange_matches_its_recording(
            332,
            &ChatBranchBefore {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                ask: BranchAsk::Before(BranchPlace {
                    item: "message:0".into(),
                    name: "Name (edited)".into(),
                }),
            },
            &ChatBranchBeforeReply::Branched(crate::chat::BranchedBefore::Refused("no".into())),
        );
    }

    #[test]
    fn automation_discard_found_frames_match_the_recording() {
        exchange_matches_its_recording(
            332,
            &AutomationDiscardFound {
                authority: crate::agent_execution::Authority::default(),
                id: uuid::Uuid::from_u128(1),
                found: "c0ffee".into(),
            },
            &(),
        );
    }

    #[test]
    fn hosted_chat_frames_match_the_recording() {
        // The session's encoding follows the protocol, which is pinned here.
        let version = 330;
        super::super::peer_encoding::encoding_for(version, || {
            super::super::peer_encoding::decoding_from(version, || {
                let session = crate::chat::Session {
                    id: TerminalId::from_uuid(uuid::Uuid::from_u128(2)),
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Codex,
                        recipe: crate::model::LaunchRecipe {
                            program: "codex".into(),
                            arguments: vec!["--remote".into(), "unix://".into()],
                            working_directory: "/saved".into(),
                            environment: Default::default(),
                            unset_environment: Default::default(),
                        },
                        session_id: Some("abcdabcd-abcd-4abc-8abc-abcdabcdabcd".into()),
                        draft_model: None,
                    },
                    proof: Some(HostSessionProof {
                        host_session_id: "session".into(),
                        boot_id: "boot".into(),
                        host_incarnation: "incarnation".into(),
                    }),
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: crate::chat::NativeContinuity::Durable {
                        provider_version: "0.166.0".into(),
                    },
                };
                let chat = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
                exchange_matches_its_recording(
                    version,
                    &HostedChat { chat, resume: true },
                    &session,
                );
                exchange_matches_its_recording(
                    version,
                    &RestartHostedChat {
                        chat,
                        conversation: session.launch.session_id.clone().unwrap(),
                    },
                    &RestartHostedChatReply {
                        session,
                        note: Some("Moved to the draft.".into()),
                    },
                );
            });
        });
    }

    #[test]
    fn chat_find_frames_match_the_recording() {
        use crate::chat::find::{Earlier, Found, Match, Place, Request, Start};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // a match can gain fields without changing how these frames read.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.find.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let place = Place {
            item: -7,
            inside: Some((1, 4096)),
            seen: 0,
        };
        let newest = ChatFind(Request {
            chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            query: "linker".into(),
            from: Start::Newest,
            directory: "/project".into(),
            home: Some("/home/person".into()),
            retry: false,
            known: Some("item".into()),
            words: false,
            message: None,
        });
        let framed =
            NamedEnvelope::new(319, 46, proof.clone(), ChatFind::CAPABILITY, &newest).unwrap();
        assert_eq!(framed.decode_payload::<ChatFind>().unwrap(), newest);
        let before = ChatFind(Request {
            from: Start::Before(place),
            ..newest.0
        });
        let reply = ChatFindReply(Some(Found {
            matches: vec![Match {
                item: "item".into(),
                index: 3,
                hidden: Some("… the linker exited …".into()),
                ..Match::default()
            }],
            start: 5,
            end: 3,
            next: place,
            known: Some(3),
            newest: Some(place),
            since: Some(1_700_000_000_000),
            done: false,
            earlier: Earlier::Loading,
            words: false,
        }));
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), ChatFind::CAPABILITY.name().into());
        let request =
            NamedEnvelope::new(319, 46, proof.clone(), ChatFind::CAPABILITY, &before).unwrap();
        assert_eq!(request.decode_payload::<ChatFind>().unwrap(), before);
        let response = NamedEnvelope::new(319, 46, proof, ChatFind::CAPABILITY, &reply).unwrap();
        assert_eq!(response.decode_payload::<ChatFindReply>().unwrap(), reply);
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn arrange_frames_match_the_recording() {
        use crate::workspace_model::arrange::{Arranged, ArrangedItem, Arrangement, Place};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/workspace.arrange.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Arrangement::CAPABILITY;
        let pane = CardId::from_uuid(uuid::Uuid::from_u128(1));
        let request = Arrangement::PaneOrder {
            pane: None,
            place: Place::After(pane),
        };
        // Every other arrangement round-trips through the same framing.
        for other in [
            Arrangement::PaneWidth {
                pane: Some(pane),
                fraction: 0.5,
            },
            Arrangement::ChannelOrder {
                channel: None,
                place: Place::First,
            },
            Arrangement::ProjectOrder {
                repository: "/work/project".into(),
                place: Place::Before("/work/other".into()),
            },
        ] {
            let framed = NamedEnvelope::new(312, 45, proof.clone(), feature, &other).unwrap();
            assert_eq!(framed.decode_payload::<Arrangement>().unwrap(), other);
        }
        let framed = NamedEnvelope::new(312, 45, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<Arrangement>().unwrap(), request);
        let reply = Arranged {
            target: pane.to_string(),
            order: vec![ArrangedItem {
                id: pane.to_string(),
                name: "Review".into(),
            }],
            width: None,
            changed: true,
            sequence: 9,
        };
        let response = NamedEnvelope::new(312, 45, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<Arranged>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", framed), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn limit_waits_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.limit_waits.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = LimitWaits::CAPABILITY;
        let chat = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        let asked = LimitWaits {
            chats: vec![chat],
            change: Some(LimitWaitChange::Start),
        };
        let request = NamedEnvelope::new(308, 41, proof.clone(), feature, &asked).unwrap();
        assert_eq!(request.decode_payload::<LimitWaits>().unwrap(), asked);
        let reply = LimitWaitsReply {
            waits: vec![LimitWaitView {
                chat,
                state: LimitWaitState::Unsure,
                until_ms: Some(1_000_000),
                back: true,
                own: false,
                account: Some("Work".into()),
            }],
        };
        let response = NamedEnvelope::new(308, 41, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<LimitWaitsReply>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_account_route_frames_match_the_recording() {
        use crate::commands::{RoutingReason, ScoredWindow};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.account_route.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatAccountRoute::CAPABILITY;
        let route = ChatAccountRoute {
            chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            provider: crate::agent::Provider::Codex,
            repository: Some("/repo".into()),
            preferred: "codex/system".parse().unwrap(),
            model: Some("gpt-5.5".into()),
            reasoning_effort: Some("high".into()),
        };
        let request = NamedEnvelope::new(308, 41, proof.clone(), feature, &route).unwrap();
        assert_eq!(request.decode_payload::<ChatAccountRoute>().unwrap(), route);
        let reply = ChatAccountRouteReply {
            account: "codex/00000000-0000-0000-0000-000000000002"
                .parse()
                .unwrap(),
            reason: RoutingReason::Capacity {
                remaining_basis_points: 6_200,
                committed_basis_points: 1_200,
                risk_basis_points: 300,
                risk_window: ScoredWindow::Weekly,
                safe: true,
                reset_ms: Some(1_000_000),
            },
        };
        let response = NamedEnvelope::new(308, 41, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<ChatAccountRouteReply>().unwrap(),
            reply
        );
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn end_codex_for_chat_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/terminal.end_codex.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = EndCodexForChat::CAPABILITY;
        let asked = EndCodexForChat {
            terminal: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            end_turn: true,
        };
        let ended = EndCodexForChatReply {
            resume_hint: "hint".into(),
        };
        let request = NamedEnvelope::new(319, 41, proof.clone(), feature, asked).unwrap();
        assert_eq!(request.decode_payload::<EndCodexForChat>().unwrap(), asked);
        let response = NamedEnvelope::new(319, 41, proof, feature, &ended).unwrap();
        assert_eq!(
            response.decode_payload::<EndCodexForChatReply>().unwrap(),
            ended
        );
        let bytes = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let current = serde_json::json!({
            "feature": feature.name(),
            "request": bytes(request),
            "response": bytes(response),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_continue_on_frames_match_the_recording() {
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/chat.continue_on.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatContinueOn::CAPABILITY;
        let asked = ChatContinueOn {
            chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            account: "claude/00000000-0000-0000-0000-000000000002"
                .parse()
                .unwrap(),
        };
        let request = NamedEnvelope::new(319, 41, proof.clone(), feature, &asked).unwrap();
        assert_eq!(request.decode_payload::<ChatContinueOn>().unwrap(), asked);
        let bytes = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            bytes
        };
        // The recording holds the first answer. The others differ in how
        // they end, which names which it is.
        let answers = [
            ChatContinueOnReply::Continued,
            ChatContinueOnReply::Moved(Unsaved {
                known: LastMessage::Missing,
                messages: vec!["m".into()],
            }),
            ChatContinueOnReply::Withdrawn { moved: true },
            ChatContinueOnReply::Stayed {
                unsaved: Unsaved {
                    known: LastMessage::Unknown,
                    messages: Vec::new(),
                },
                why: None,
            },
        ]
        .map(|reply| {
            let response = NamedEnvelope::new(319, 41, proof.clone(), feature, &reply).unwrap();
            assert_eq!(
                response.decode_payload::<ChatContinueOnReply>().unwrap(),
                reply
            );
            bytes(response)
        });
        let ends: [&[u8]; 4] = [&[0], &[1, 0, 1, 1, b'm'], &[2, 1], &[3, 1, 0, 0]];
        for (answer, end) in answers.iter().zip(ends) {
            assert!(answer.ends_with(end), "{answer:?} ends with {end:?}");
        }
        let current = serde_json::json!({
            "feature": feature.name(),
            "request": hex(&bytes(request)),
            "response": hex(&answers[0]),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn agent_settings_frames_match_the_recording() {
        use crate::agent_execution::{AppliedSettings, Authority, Settings};
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/agent.settings.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AgentSettings::CAPABILITY;
        let request = AgentSettings {
            authority: Authority::session("00000000-0000-0000-0000-000000000000".into()),
            agent: crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(1)),
            settings: Settings {
                model: Some("opus".into()),
                reasoning_effort: Some("high".into()),
                fast: Some(false),
            },
        };
        let framed = NamedEnvelope::new(311, 41, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<AgentSettings>().unwrap(), request);
        let reply = AppliedSettings {
            model: Some("opus".into()),
            reasoning_effort: Some("high".into()),
            fast: Some(false),
            confirmed: true,
            reopened: false,
            busy: true,
        };
        let response = NamedEnvelope::new(311, 41, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<AppliedSettings>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", framed), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn start_agent_frames_match_the_recording() {
        use crate::{
            agent::Provider,
            agent_execution::{
                Accepted, Agent, Authority, Destination, Origin, Placement, ResultSummary, Run,
                Spec, State, Submit, Surface, Target,
            },
        };
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards, though its JSON may gain fields.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/agent.start.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let spec = Spec {
            provider: Provider::Codex,
            account: None,
            target: Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        };
        let feature = StartAgent::CAPABILITY;
        let request = StartAgent {
            authority: Authority::default(),
            request: Submit {
                name: None,
                destination: Destination::New(spec.clone()),
                prompt: "Fix the totals.".into(),
                idempotency_key: "key".into(),
            },
        };
        let framed = NamedEnvelope::new(322, 45, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<StartAgent>().unwrap(), request);
        let agent = crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(1));
        let reply = StartAgentReply {
            accepted: Accepted {
                agent: Agent {
                    name: None,
                    id: agent,
                    origin: Origin::User,
                    spec: Spec {
                        permission_mode: Some("read-only".into()),
                        ..spec
                    },
                    placement: Placement::Channel(crate::model::ChannelId::from_uuid(
                        uuid::Uuid::from_u128(2),
                    )),
                    session: None,
                    console: None,
                    created_ms: 1_000,
                    closed: false,
                },
                run: Run {
                    id: crate::model::RunId::from_uuid(uuid::Uuid::from_u128(3)),
                    agent,
                    state: State::Accepted,
                    revision: 1,
                    accepted_ms: 1_000,
                    started_ms: None,
                    finished_ms: None,
                    provider_key: None,
                    result: ResultSummary::default(),
                },
                created: true,
            },
            replaced: vec!["Codex no longer offers gpt-5.2.".into()],
        };
        let response = NamedEnvelope::new(322, 45, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<StartAgentReply>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", framed), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn start_attached_frames_match_the_recording() {
        use crate::{
            agent::Provider,
            agent_execution::{
                Accepted, Agent, Authority, Destination, Origin, Placement, ResultSummary, Run,
                Spec, State, Submit, Surface, Target,
            },
        };
        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1; the payload never
        // changes shape afterwards, though its JSON may gain fields.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/agent.start_attached.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let spec = Spec {
            provider: Provider::Codex,
            account: None,
            target: Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        };
        let feature = StartAttached::CAPABILITY;
        let request = StartAttached {
            authority: Authority::default(),
            request: Submit {
                name: None,
                destination: Destination::New(spec.clone()),
                prompt: "Fix the totals.".into(),
                idempotency_key: "key".into(),
            },
            attachments: vec![crate::chat::Attachment::file("/uploads/1/notes.pdf")],
        };
        let framed = NamedEnvelope::new(322, 45, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<StartAttached>().unwrap(), request);
        let agent = crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(1));
        let reply = StartAttachedReply {
            accepted: Accepted {
                agent: Agent {
                    name: None,
                    id: agent,
                    origin: Origin::User,
                    spec: Spec {
                        permission_mode: Some("read-only".into()),
                        ..spec
                    },
                    placement: Placement::Channel(crate::model::ChannelId::from_uuid(
                        uuid::Uuid::from_u128(2),
                    )),
                    session: None,
                    console: None,
                    created_ms: 1_000,
                    closed: false,
                },
                run: Run {
                    id: crate::model::RunId::from_uuid(uuid::Uuid::from_u128(3)),
                    agent,
                    state: State::Accepted,
                    revision: 1,
                    accepted_ms: 1_000,
                    started_ms: None,
                    finished_ms: None,
                    provider_key: None,
                    result: ResultSummary::default(),
                },
                created: true,
            },
        };
        let response = NamedEnvelope::new(322, 45, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<StartAttachedReply>().unwrap(),
            reply
        );
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", framed), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn accounts_history_frames_match_the_recording() {
        use crate::account::history::UsageHistory;

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.accounts.history.v1.json"
        ))
        .unwrap();
        let history: UsageHistory = serde_json::from_value(serde_json::json!({
            "version": 1,
            "accounts": { "codex:/device": {
                "login": null,
                "windows": { "weekly": {
                    "kind": "Weekly", "label": "Weekly", "span_secs": 604_800,
                    "points": [
                        { "from": 1_000, "until": 1_600, "used": 2_500, "resets_at": 19_000 },
                        { "from": 1_700, "until": 1_700, "used": 3_500, "resets_at": null }
                    ]
                } }
            } }
        }))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AccountsHistory::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this capability was introduced beside.
        let request = NamedEnvelope::new(296, 41, proof.clone(), feature, AccountsHistory).unwrap();
        let reply = NamedEnvelope::new(296, 41, proof, feature, &history).unwrap();
        assert_eq!(reply.decode_payload::<UsageHistory>().unwrap(), history);
        for (name, envelope) in [("request", request), ("response", reply)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
    }

    #[test]
    fn automation_open_pane_frames_match_the_recording() {
        use crate::agent_execution::{Authority, HostedSession};
        use crate::model::{AgentId, CardKind, LaunchRecipe, TerminalContinuity};
        use crate::terminal_ipc::{
            PROTOCOL_VERSION, ServerMessage, ServerResponse, capabilities::Capabilities, read_frame,
        };
        use crate::workspace_model::views::Pane;
        use std::{os::unix::net::UnixStream, time::Duration};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/automation.open_pane.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let agent = AgentId::from_uuid(uuid::Uuid::from_u128(1));
        let session = TerminalSession {
            id: TerminalId::from_uuid(uuid::Uuid::from_u128(2)),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let request = AutomationOpenPane {
            authority: Authority::default(),
            agent,
            source: HostedSession::Terminal(session.clone()),
        };
        let pane = Pane {
            id: CardId::from_uuid(agent.as_uuid()),
            title: "Review".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Terminal(session.clone()),
            scope: Some("/repo".into()),
        };
        let feature = AutomationOpenPane::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = NamedEnvelope::new(298, 41, proof.clone(), feature, request).unwrap();
        let response =
            NamedEnvelope::new(298, 41, proof.clone(), feature, OpenedPane(pane.clone())).unwrap();
        assert_eq!(response.decode_payload::<OpenedPane>().unwrap().0, pane);
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }

        for negotiated in [false, true] {
            let (client, mut daemon) = UnixStream::pair().unwrap();
            daemon
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = proof.clone();
            let expected = pane.clone();
            let session = session.clone();
            let source = HostedSession::Terminal(session.clone());
            let server = std::thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
                let welcome = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                };
                if !negotiated {
                    write_frame(&mut daemon, &welcome).unwrap();
                    assert_eq!(daemon.read_to_end(&mut Vec::new()).unwrap(), 0);
                    return;
                }
                write_frame(
                    &mut daemon,
                    &Capabilities::only(feature).with_frame(welcome),
                )
                .unwrap();
                let frame: Frame<ClientEnvelope> =
                    read_frame_decoding(&mut daemon, MAX_FRAME_BYTES, Frame::decode)
                        .unwrap()
                        .unwrap();
                let Frame::Named(frame) = frame else {
                    panic!("expected a named Open")
                };
                assert_eq!(frame.capability(), Some(feature));
                let request: AutomationOpenPane = frame.decode_payload().unwrap();
                assert_eq!(request.authority, Authority::default());
                assert_eq!(request.agent, agent);
                assert_eq!(request.source, HostedSession::Terminal(session));
                let reply = NamedEnvelope::new(
                    PROTOCOL_VERSION,
                    frame.request_id,
                    proof,
                    feature,
                    OpenedPane(expected),
                )
                .unwrap();
                write_frame(&mut daemon, &reply.wire()).unwrap();
            });
            let mut client = crate::control::ControlClient::from_stream(client).unwrap();
            assert_eq!(
                client
                    .open_automation_pane(Authority::default(), agent, source)
                    .unwrap(),
                negotiated.then(|| pane.clone()),
            );
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn automation_visibility_frames_match_the_recording() {
        use crate::automations::{Request, Response, Summary, Visibility};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/automation.visibility.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AutomationWithVisibility::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = AutomationWithVisibility {
            authority: crate::agent_execution::Authority::default(),
            operation: Request::List {
                after: None,
                limit: 2,
            },
            visibility: None,
        };
        let rows = Response::Listed(vec![Summary {
            id: uuid::Uuid::nil(),
            revision: 2,
            name: "Review".into(),
            provider: crate::agent::Provider::Omp,
            directory: "/repo".into(),
            enabled: false,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: None,
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
            visibility: Visibility::Headfull,
            event: None,
            command: None,
            builtin: None,
            pinned: false,
            project_agnostic: false,
            repository: None,
            trigger_label: None,
            trigger_count: 0,
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
            channel: None,
            reuse_agent: None,
        }]);
        let request = NamedEnvelope::new(298, 41, proof.clone(), feature, request).unwrap();
        let response = NamedEnvelope::new(
            298,
            41,
            proof,
            feature,
            AutomationWithVisibilityReply(rows.clone()),
        )
        .unwrap();
        assert_eq!(
            response
                .decode_payload::<AutomationWithVisibilityReply>()
                .unwrap()
                .0,
            rows
        );
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
    }

    /// Releases 0.2.22 and 0.2.23 read and write a trigger's note without what
    /// it holds, which a window then offers nothing for.
    #[test]
    fn a_trigger_note_reads_the_same_without_what_it_holds() {
        use crate::automations::TriggerNote;
        let note = |holds| TriggerNote {
            index: 1,
            said: "It waits".into(),
            holds,
        };
        let released = serde_json::json!({"index": 1, "said": "It waits"});
        assert_eq!(serde_json::to_value(note(None)).unwrap(), released);
        assert_eq!(
            serde_json::from_value::<TriggerNote>(released).unwrap(),
            note(None)
        );
        let held = serde_json::to_value(note(Some("c0ffee".into()))).unwrap();
        #[derive(serde::Deserialize)]
        struct Released {
            index: usize,
            said: String,
        }
        let read: Released = serde_json::from_value(held).unwrap();
        assert_eq!((read.index, read.said.as_str()), (1, "It waits"));
    }

    /// What tells a bot's triggers apart goes by these names from 0.2.25 on, and
    /// is left out for a bot, row or run that earlier releases know all of.
    #[test]
    fn a_bots_triggers_are_told_apart_under_these_names() {
        use crate::automations::{BotOptions, Firing, PromptScope, Summary, When};
        use serde_json::{from_value, json, to_value};

        let options = json!({"trigger_ids": [2, 5], "last_trigger_id": 6});
        let told = BotOptions {
            trigger_ids: vec![2, 5],
            last_trigger_id: 6,
            ..BotOptions::default()
        };
        assert_eq!(to_value(&told).unwrap(), options);
        assert_eq!(from_value::<BotOptions>(options).unwrap(), told);
        assert_eq!(to_value(BotOptions::default()).unwrap(), json!({}));

        let id = "00000000-0000-0000-0000-000000000001";
        let released = json!({
            "id": id, "revision": 2, "name": "Review", "provider": "Codex",
            "directory": "/repo", "enabled": false, "next": null,
            "active_firing": null, "last_state": null, "blocked": null,
            "visibility": "headfull",
        });
        let mut row: Summary = from_value(released.clone()).unwrap();
        assert!(row.other_triggers.is_empty());
        assert_eq!(to_value(&row).unwrap(), released);
        row.other_triggers = vec![
            When::External { label: None },
            When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            },
        ];
        let mut sent = released;
        sent["other_triggers"] = json!([
            {"external": {}},
            {"permission_prompt": {"scope": "everywhere"}},
        ]);
        assert_eq!(to_value(&row).unwrap(), sent);
        assert_eq!(from_value::<Summary>(sent).unwrap(), row);

        let released = json!({
            "id": id, "automation": id, "name": "Review", "revision": 2,
            "trigger": {"manual": {"request": id}}, "state": "running", "release_pending": false,
            "cancel_requested": false, "created_ms": 1, "started_ms": null,
            "finished_ms": null, "agent": null, "run": null, "skip": null,
            "diagnostic": null, "skipped_occurrences": null,
        });
        let mut run: Firing = from_value(released.clone()).unwrap();
        assert_eq!(run.trigger_id, None);
        assert_eq!(to_value(&run).unwrap(), released);
        run.trigger_id = Some(5);
        let mut sent = released;
        sent["trigger_id"] = json!(5);
        assert_eq!(to_value(&run).unwrap(), sent);
        assert_eq!(from_value::<Firing>(sent).unwrap(), run);
    }

    /// The command revision a person was shown travels with what they agreed
    /// to, and only there.
    #[test]
    fn a_shown_command_travels_in_the_json_request_alone() {
        use crate::automations::Request;
        let run = |shown_command| Request::RunNow {
            id: uuid::Uuid::from_u128(1),
            execution_revision: 2,
            request: uuid::Uuid::from_u128(3),
            confirmed: true,
            shown_command,
            external: None,
        };
        let enable = |shown_command| Request::SetEnabled {
            id: uuid::Uuid::from_u128(1),
            revision: 2,
            enabled: true,
            confirmed: true,
            shown_command,
        };
        for (shown, plain) in [(run(Some(7)), run(None)), (enable(Some(7)), enable(None))] {
            for operation in [&shown, &plain] {
                let bytes = postcard::to_allocvec(&AutomationJson {
                    authority: crate::agent_execution::Authority::default(),
                    operation: operation.clone(),
                })
                .unwrap();
                let read: AutomationJson = postcard::from_bytes(&bytes).unwrap();
                assert_eq!(read.operation, *operation);
            }
            let bytes = postcard::to_allocvec(&shown).unwrap();
            assert_eq!(bytes, postcard::to_allocvec(&plain).unwrap());
            assert_eq!(postcard::from_bytes::<Request>(&bytes).unwrap(), plain);
        }

        let triggered = Request::RunNow {
            id: uuid::Uuid::from_u128(1),
            execution_revision: 2,
            request: uuid::Uuid::from_u128(3),
            confirmed: true,
            shown_command: None,
            external: Some(crate::automations::ExternalTrigger {
                input: Some("@ai check deploy".into()),
                source: Some("WhatsApp · Alex".into()),
            }),
        };
        let bytes = postcard::to_allocvec(&AutomationJson {
            authority: crate::agent_execution::Authority::default(),
            operation: triggered.clone(),
        })
        .unwrap();
        let read: AutomationJson = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(read.operation, triggered);
        assert_eq!(
            postcard::from_bytes::<Request>(&postcard::to_allocvec(&triggered).unwrap()).unwrap(),
            run(None)
        );
    }

    /// Either side may be the older one, which neither sends nor reads the ID.
    #[test]
    fn an_automation_is_created_under_the_id_sent_with_it() {
        use crate::automations::{Request, builtin};

        let definition = builtin::default_at(
            builtin::PERMISSION_REVIEWER,
            1,
            crate::agent_execution::Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
        )
        .unwrap();
        for id in [None, Some(uuid::Uuid::from_u128(7))] {
            let operation = Request::Create {
                id,
                definition: definition.clone(),
            };
            let sent = postcard::to_stdvec(&AutomationJson {
                authority: crate::agent_execution::Authority::default(),
                operation: operation.clone(),
            })
            .unwrap();
            let read: AutomationJson = postcard::from_bytes(&sent).unwrap();
            assert_eq!(read.operation, operation);

            let (_, json): (crate::agent_execution::Authority, String) =
                postcard::from_bytes(&sent).unwrap();
            assert_eq!(
                serde_json::from_str::<Request>(&json).unwrap(),
                Request::Create {
                    id: None,
                    definition: definition.clone(),
                },
                "an older daemon still creates it"
            );
        }
    }
    #[test]
    fn automation_json_frames_match_the_recording() {
        use crate::automations::{
            Request, Response, builtin,
            prompts::{Coverage, Status},
        };

        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1, as the protocol's own
        // wire format is; the payload never changes shape afterwards.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/automation.json.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AutomationJson::CAPABILITY;
        // An event definition, which only this capability carries, at the
        // built-in's version 1 it was recorded with: recorded frames are
        // immutable, and a later version of the default must not change them.
        let mut definition = builtin::default_at(
            builtin::PERMISSION_REVIEWER,
            1,
            crate::agent_execution::Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
        )
        .unwrap();
        // It was kept out of the window then; every run is shown now.
        definition.visibility = Some(crate::automations::Visibility::Headless);
        let operation = Request::Create {
            id: None,
            definition,
        };
        let request = NamedEnvelope::new(
            305,
            41,
            proof.clone(),
            feature,
            AutomationJson {
                authority: crate::agent_execution::Authority::default(),
                operation: operation.clone(),
            },
        )
        .unwrap();
        assert_eq!(
            request
                .decode_payload::<AutomationJson>()
                .unwrap()
                .operation,
            operation
        );
        let status = Response::PromptAnswering(Status {
            sessions: vec![Coverage {
                session: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                automation: builtin::PERMISSION_REVIEWER_ID,
                name: "Permission reviewer".into(),
                on: false,
            }],
            left: Vec::new(),
            deciding: Vec::new(),
            retrying: Vec::new(),
        });
        let response = NamedEnvelope::new(
            305,
            41,
            proof,
            feature,
            AutomationWithVisibilityReply(status.clone()),
        )
        .unwrap();
        assert_eq!(
            response
                .decode_payload::<AutomationWithVisibilityReply>()
                .unwrap()
                .0,
            status
        );
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            println!("{}\n{text}", path.display());
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    /// A session with everything there is to say of one that worked on a
    /// card. A field added later needs a default, so that either side may be
    /// the older one.
    fn contributor() -> crate::work::holders::Contributor {
        use crate::{
            agent::Provider,
            agent_execution::{
                Lineage,
                directory::{PromptCache, TtlBasis, UsageLimit},
            },
            work::{
                Relation,
                holders::{Contributor, Standing},
            },
        };
        Contributor {
            session: TerminalId::from_uuid(uuid::Uuid::from_u128(2)),
            lineage: Lineage(TerminalId::from_uuid(uuid::Uuid::from_u128(1))),
            provider: Some(Provider::Claude),
            title: Some("Fix the login page".into()),
            state: Standing::Limited,
            account: Some("claude/system".parse().unwrap()),
            limit: Some(UsageLimit {
                summary: "Claude weekly limit reached".into(),
                reset: None,
                resets_at: Some(1_800_000_000),
            }),
            cache: Some(PromptCache {
                requested_at: 1_799_000_000_000,
                ttl_ms: 3_600_000,
                basis: TtlBasis::Reported,
                context_tokens: 120_000,
            }),
            relation: Relation::Pushed,
            first_at_unix_ms: 1_798_000_000_000,
            last_at_unix_ms: 1_799_000_000_000,
            by_subagent: true,
            moved_on: false,
        }
    }

    #[test]
    fn work_holders_frames_match_the_recording() {
        use crate::work::{
            ItemKey, Scope,
            holders::{Held, Holders},
        };
        exchange_matches_its_recording(
            318,
            &WorkHolders {
                scope: Scope::Project("/work/project/.git".into()),
            },
            &WorkHoldersReply(Holders {
                cards: vec![Held {
                    project: "/work/project/.git".into(),
                    key: ItemKey::Branch("fix/login".into()),
                    holder: contributor(),
                }],
                reading: true,
                sent_back: Vec::new(),
            }),
        );
    }

    #[test]
    fn work_sent_back_frames_match_the_recording() {
        use crate::work::{
            Scope,
            holders::{SendBack, SentBack},
        };
        let sent = |number, state| SentBack {
            project: "/work/project/.git".into(),
            number,
            state,
        };
        exchange_matches_its_recording(
            318,
            &WorkSentBack { scope: Scope::All },
            &WorkSentBackReply(vec![
                sent(
                    7,
                    SendBack::Fails {
                        check: "test".into(),
                        tries: 2,
                    },
                ),
                sent(12, SendBack::AgentClosed),
            ]),
        );
    }

    #[test]
    fn merge_pull_request_frames_match_the_recording() {
        use crate::github_identity::{GitHubRepoKey, PullRequestKey};
        use cagents_repository::github::{
            Objection,
            merging::{Against, Confirmed, MergeMessage, MergeMethod, Reply, Request},
        };
        let repository = GitHubRepoKey::new("github.com", None, "acme", "app").unwrap();
        exchange_matches_its_recording(
            318,
            &MergePullRequest(Request::Merge(Box::new(Confirmed {
                pull_request: PullRequestKey::new(repository, 7).unwrap(),
                head: "a".repeat(40),
                base: "main".into(),
                method: MergeMethod::Squash,
                message: Some(MergeMessage {
                    title: "Fix the login page (#7)".into(),
                    body: "It loads again.".into(),
                }),
                despite: vec![
                    Against::Objection(Objection {
                        review: "PRR_1".into(),
                        number: Some(7),
                        by: "ann".into(),
                        head: Some("b".repeat(40)),
                        commits_since: Some(2),
                    }),
                    Against::FailedCheck("test".into()),
                    Against::RunningCheck("lint".into()),
                    Against::Checks,
                ],
            }))),
            &MergePullRequestReply(Reply::Failed("It conflicts with main.".into())),
        );
    }

    #[test]
    fn start_update_frames_match_the_recording() {
        use crate::update::direct::Answer;
        exchange_matches_its_recording(
            331,
            &StartUpdate(StartUpdateRequest {
                version: Some("0.2.21".into()),
                back: false,
            }),
            &StartUpdateReply(Answer::Newest),
        );
    }

    #[test]
    fn update_status_frames_match_the_recording() {
        use crate::update::face::{Computer, Here, Offer, Question, Status};
        exchange_matches_its_recording(
            331,
            &UpdateStatus(Question {
                known: Some("5f0c-1".into()),
                told: None,
                hold_seconds: 120,
            }),
            &UpdateStatusReply(Status {
                revision: "5f0c-2".into(),
                here: Here {
                    running: "0.2.20".into(),
                    ..Here::default()
                },
                offer: Some(Offer {
                    version: "0.2.21".into(),
                    ..Offer::default()
                }),
                computers: vec![Computer {
                    name: "laptop".into(),
                    state: Computer::ASLEEP.into(),
                    says: None,
                }],
            }),
        );
    }

    #[test]
    fn work_show_frames_match_the_recording() {
        use crate::{
            agent_execution::Authority,
            github_identity::GitHubRepoKey,
            work::{
                CheckOutcome, Column, PullRequestState, Relation, Review, Scope,
                holders::{Contributor, Standing},
                show::{Asked, Occupant, Place, PullRequest, Shown, Subject},
            },
        };
        let holder = contributor();
        exchange_matches_its_recording(
            318,
            &WorkShow {
                authority: Authority::session("token".into()),
                asked: Asked {
                    scope: Scope::All,
                    subject: Subject::PullRequest {
                        repository: Some(
                            GitHubRepoKey::new("github.com", None, "acme", "app").unwrap(),
                        ),
                        number: 7,
                    },
                },
            },
            &WorkShowReply(Shown {
                project: Some(Place {
                    repository: "/work/project/.git".into(),
                    name: "project".into(),
                    root: Some("/work/project".into()),
                }),
                branch: Some("fix/login".into()),
                worktree: Some("/work/project/.worktrees/login".into()),
                column: Some(Column::InReview),
                pull_request: Some(PullRequest {
                    number: 7,
                    title: Some("Fix the login page".into()),
                    url: Some("https://github.com/acme/app/pull/7".into()),
                    state: Some(PullRequestState::Open),
                    draft: true,
                    checks: Some(CheckOutcome::Passing),
                    review: Some(Review::Required),
                    // As recorded: daemons up to 0.2.22 don't say.
                    merges: None,
                }),
                others: vec![Contributor {
                    relation: Relation::Reviewed,
                    ..holder.clone()
                }],
                present: vec![Occupant {
                    session: holder.session,
                    lineage: holder.lineage,
                    provider: holder.provider,
                    title: holder.title.clone(),
                    state: Standing::Working,
                }],
                asker: Some(holder.lineage),
                holder: Some(holder),
                reading: true,
                forge_error: Some("GitHub did not answer".into()),
            }),
        );
    }

    #[test]
    fn candidate_items_frames_match_the_recording() {
        use crate::{
            agent_execution::Authority,
            candidates::items::{
                Comment, Given, ItemRecord, ItemRef, ItemRequest, Lines, Look, Place, Side, Spot,
            },
            work::ItemKey,
        };

        let id = uuid::Uuid::from_u128(1);
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let text = "Say which of these ran out";
        let place = Place::File {
            path: "src/quota.rs".into(),
            lines: Some(Lines {
                side: Side::New,
                first: 41,
                last: 42,
                quote: Some("return None;\n}".into()),
            }),
            commit: Some(head.into()),
        };
        let request = CandidateItems {
            authority: Authority::default(),
            request: ItemRequest::Comment {
                item: ItemRef {
                    project: "/repo/.git".into(),
                    key: ItemKey::Branch("fix/quota".into()),
                    pull_request: Some("https://github.com/owner/repo/pull/7".into()),
                },
                id,
                text: text.into(),
                place: Some(place.clone()),
                head: Some(head.into()),
            },
        };
        let reply = CandidateItemsReply(vec![ItemRecord {
            item: None,
            seen: Some(Look {
                at_unix_ms: 1_000,
                head: Some(head.into()),
            }),
            comments: vec![
                Comment {
                    id,
                    at_unix_ms: 2_000,
                    text: text.into(),
                    revision: 0,
                    place: Some(place),
                    head: Some(head.into()),
                    by: None,
                    pull_request: Some("https://github.com/owner/repo/pull/7".into()),
                    given: None,
                },
                Comment {
                    id: uuid::Uuid::from_u128(2),
                    at_unix_ms: 3_000,
                    text: "Too close to the edge".into(),
                    revision: 1,
                    place: Some(Place::Picture {
                        address: "https://github.com/owner/repo/after.png".into(),
                        description: Some("After".into()),
                        spot: Some(Spot {
                            across: 62,
                            down: 30,
                        }),
                    }),
                    head: None,
                    by: None,
                    pull_request: Some("https://github.com/owner/repo/pull/6".into()),
                    given: Some(Given {
                        revision: 0,
                        at_unix_ms: 4_000,
                        session: Some(id.into()),
                    }),
                },
            ],
        }]);
        exchange_matches_its_recording(318, &request, &reply);
    }

    #[test]
    fn steward_queue_frames_match_the_recording() {
        use crate::{
            candidates::{
                items::ItemRef,
                steward::{Entry, Mode, Queue, Request, State, Taker},
            },
            work::ItemKey,
        };

        let item = ItemRef {
            project: "/repo/.git".into(),
            key: ItemKey::Branch("fix/quota".into()),
            pull_request: Some("https://github.com/owner/repo/pull/7".into()),
        };
        let request = StewardQueue {
            authority: crate::agent_execution::Authority::default(),
            request: Request::Mark {
                items: vec![item.clone()],
                mode: Mode::Merge,
            },
        };
        let reply = StewardQueueReply(Queue {
            entries: vec![
                Entry {
                    id: uuid::Uuid::from_u128(1),
                    item: item.clone(),
                    mode: Mode::Merge,
                    state: State::NeedsMe,
                    queued_at_unix_ms: 1_000,
                    queued_by: None,
                    finished_at_unix_ms: Some(2_000),
                    automation: Some(Taker {
                        id: uuid::Uuid::from_u128(2),
                        name: "Steward".into(),
                    }),
                    firing: Some(uuid::Uuid::from_u128(3)),
                    agent: Some(uuid::Uuid::from_u128(4).into()),
                    note: Some("Its outcome is uncertain".into()),
                },
                Entry {
                    id: uuid::Uuid::from_u128(5),
                    item,
                    mode: Mode::Soft,
                    state: State::Queued,
                    queued_at_unix_ms: 3_000,
                    queued_by: None,
                    finished_at_unix_ms: None,
                    automation: None,
                    firing: None,
                    agent: None,
                    note: None,
                },
            ],
        });
        exchange_matches_its_recording(329, &request, &reply);
    }

    #[test]
    fn usage_report_frames_match_the_recording() {
        use crate::{agent::Provider, usage::*};

        let figures = Figures {
            share: 0.75,
            helpers_share: 0.5,
            conversations: 2,
            outside: 1,
            helpers: 6,
            responses: 40,
            tokens: Tokens {
                input: 1_000,
                cached: 90_000,
                cache_written: 8_000,
                output: 2_000,
            },
            reported_microusd: Some(120_000),
            estimated_microusd: Some(45_000),
            unpriced_tokens: 7,
        };
        let request = UsageReport {
            authority: crate::agent_execution::Authority::default(),
            query: Query {
                days: vec![1_000, 86_401_000, 172_801_000],
                by: Breakdown::Project,
                account: Some("claude/system".into()),
                outside: false,
            },
        };
        let reply = UsageReportReply(Report {
            coverage: Coverage {
                at_ms: Some(172_800_000),
                since_ms: Some(86_400_000),
                left: 3,
            },
            total: figures,
            groups: vec![Group {
                name: "shop".into(),
                directory: Some("/shop".into()),
                provider: None,
                figures,
                days: vec![0.25, 0.5],
                parts: vec![Part {
                    kind: PartKind::Worktree,
                    name: "cart".into(),
                    figures,
                    others: 0,
                }],
                others: 0,
            }],
            conversations: vec![Conversation {
                provider: Provider::Claude,
                session: "11111111-1111-4111-8111-111111111111".into(),
                title: Some("Keep the cart after signing in".into()),
                hosted: true,
                project: "shop".into(),
                worktree: Some("cart".into()),
                models: vec!["claude-opus-5-6".into()],
                from_ms: 86_400_000,
                until_ms: 90_000_000,
                figures,
            }],
            accounts: vec![Account {
                id: Some("claude/system".parse().unwrap()),
                key: "claude:/home/reader/.claude".into(),
                provider: Provider::Claude,
                figures,
                week: Some(Week {
                    used: 0.4,
                    resets_at_ms: Some(400_000_000),
                    split: Split::Explained {
                        groups: vec![("shop".into(), 0.3)],
                        elsewhere: 0.1,
                    },
                }),
            }],
            missing: vec![Missing {
                provider: Provider::Antigravity,
                reason: MissingReason::NotKept,
                conversations: 1,
            }],
            unpriced: vec!["house-model".into()],
        });
        exchange_matches_its_recording(322, &request, &reply);
    }

    /// What a failed check learned crosses beside it, where the failure is
    /// still the words an older version reads.
    #[test]
    fn a_failed_check_carries_what_it_learned() {
        use crate::account::{
            Identity,
            observations::{Failure, Outcome},
        };

        let failure = Failure::after(
            "Claude Code could not read usage just now",
            Some(Identity {
                email: Some("me@example.test".into()),
                plan: Some("max".into()),
                ..Default::default()
            }),
            None,
        );
        let outcome = Outcome::Failed(failure);
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            serde_json::json!({"Failed": "Claude Code could not read usage just now"})
        );
        let sent = postcard::to_allocvec(&AccountCheckReply(AccountChecked::new(outcome.clone())));
        let AccountCheckReply(read) = postcard::from_bytes(&sent.unwrap()).unwrap();
        assert_eq!(read.into_outcome(), outcome);
    }

    #[test]
    fn account_check_frames_match_the_recording() {
        let request = AccountCheck {
            id: "claude/system".parse().unwrap(),
            home: Some("/home/device/.claude".into()),
            force: true,
            sign_in: SignIn::Finished,
        };
        let reply = AccountCheckReply(AccountChecked::new(
            crate::account::observations::Outcome::Busy,
        ));
        exchange_matches_its_recording(326, &request, &reply);
    }

    #[test]
    fn account_own_settings_frames_match_the_recording() {
        exchange_matches_its_recording(
            332,
            &AccountOwnSettings {
                key: uuid::Uuid::from_u128(1),
                own: Some(false),
                discard: true,
            },
            &crate::account::home::OwnSettings {
                own: true,
                differs: true,
            },
        );
    }

    #[test]
    fn account_report_frames_match_the_recording() {
        use crate::account::{
            UsageReset, UsageSource, UsageStatus,
            info::{AccountInfo, Query, Report, UsageReading},
            resets::{ResetKind, ResetRestriction, ResetScope},
        };

        let request = AccountReport {
            authority: crate::agent_execution::Authority::default(),
            query: Query {
                provider: Some(crate::agent::Provider::Claude),
                account: Some("claude/system".parse().unwrap()),
                refresh: true,
            },
            archived: true,
        };
        let paused = UsageReset {
            id: "weekly".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count: 1,
            expires_at: Some(1_900_000_000),
            usable: false,
            unused_limit_hold: None,
            restriction: Some(ResetRestriction::Paused),
            claude_usage: None,
            read_at: None,
        };
        let reply = AccountReportReply(Report {
            sampled_at: 1_800_000_000_000,
            caller: None,
            accounts: vec![AccountInfo {
                id: "claude/system".parse().unwrap(),
                provider: crate::agent::Provider::Claude,
                label: Some("Work".into()),
                registered_identity: None,
                observed_identity: None,
                identity_conflict: false,
                selected_by_caller: false,
                default_for_new_chats: true,
                archived: false,
                usage: Some(UsageReading {
                    resets: vec![paused],
                    windows: Vec::new(),
                    credits: None,
                    status: UsageStatus::Ok,
                    ordinary_usage_allowed: None,
                    observed_at: 1_799_999_990_000,
                    source: UsageSource::Cache,
                    plan: Some("max".into()),
                    plan_display_name: None,
                    rate_limit_tier: None,
                    detail: None,
                    resets_explained: false,
                }),
                remaining: Vec::new(),
                credits: None,
                credits_remaining_fraction: None,
                credits_remaining: None,
                age_ms: Some(10_000),
                stale: false,
                detail: None,
            }],
            diagnostics: Vec::new(),
        });
        exchange_matches_its_recording(319, &request, &reply);
    }

    /// Checks one of each kind of an operation's requests and replies.
    fn exchanges_match_their_recording<R>(version: u16, requests: &[R], replies: &[R::Reply])
    where
        R: Operation + PartialEq + std::fmt::Debug,
        R::Reply: PartialEq + std::fmt::Debug,
    {
        let feature = R::CAPABILITY;
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let framed = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests: Vec<_> = requests
            .iter()
            .map(|request| {
                let sent =
                    NamedEnvelope::new(version, 46, proof.clone(), feature, request).unwrap();
                assert_eq!(&sent.decode_payload::<R>().unwrap(), request);
                framed(sent)
            })
            .collect();
        let responses: Vec<_> = replies
            .iter()
            .map(|reply| {
                let sent = NamedEnvelope::new(version, 46, proof.clone(), feature, reply).unwrap();
                assert_eq!(&sent.decode_payload::<R::Reply>().unwrap(), reply);
                framed(sent)
            })
            .collect();
        let current = serde_json::json!({
            "feature": feature.name(),
            "requests": requests,
            "responses": responses,
        });
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities")
            .join(format!("{}.json", feature.name()));
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    /// Frames an exchange under protocol `version` and compares it with the
    /// recording named after its capability, which never changes once made.
    /// CAGENTS_RECORD_WIRE_FORMAT=1 makes it.
    fn exchange_matches_its_recording<R>(version: u16, request: &R, reply: &R::Reply)
    where
        R: Operation + PartialEq + std::fmt::Debug,
        R::Reply: PartialEq + std::fmt::Debug,
    {
        exchange_matches_the_recording_of(R::CAPABILITY, version, request, reply);
    }

    /// The same for what `R` answers only a client that offered `recorded`.
    fn exchange_matches_the_recording_of<R>(
        recorded: Capability,
        version: u16,
        request: &R,
        reply: &R::Reply,
    ) where
        R: Operation + PartialEq + std::fmt::Debug,
        R::Reply: PartialEq + std::fmt::Debug,
    {
        let feature = R::CAPABILITY;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities")
            .join(format!("{}.json", recorded.name()));
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let framed = NamedEnvelope::new(version, 46, proof.clone(), feature, request).unwrap();
        assert_eq!(&framed.decode_payload::<R>().unwrap(), request);
        let response = NamedEnvelope::new(version, 46, proof, feature, reply).unwrap();
        assert_eq!(&response.decode_payload::<R::Reply>().unwrap(), reply);
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), recorded.name().into());
        for (name, envelope) in [("request", framed), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            println!("{}\n{text}", path.display());
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn interruption_impact_frames_match_the_recording() {
        use crate::update::impact::{Disposition, SessionImpact, SessionKind};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/update.interruption_impact.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let chat = TerminalId::from_uuid(uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f));
        let feature = UpdateInterruptionImpact::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = UpdateInterruptionImpact {
            chat,
            inventory_generation: 9,
        };
        let session = SessionImpact {
            id: chat,
            kind: SessionKind::NativeChat,
            title: "Chat".into(),
            identity: "owner".into(),
            disposition: Disposition::Interrupted,
            reason: "Stopping work".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: vec!["child".into()],
        };
        let sent = NamedEnvelope::new(298, 42, proof.clone(), feature, request).unwrap();
        let answered = NamedEnvelope::new(
            298,
            42,
            proof,
            feature,
            Some(UpdateInterruptionImpactReply {
                session: session.clone(),
                paired_input_pending: true,
            }),
        )
        .unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        let decoded = answered
            .decode_payload::<<UpdateInterruptionImpact as Operation>::Reply>()
            .unwrap()
            .unwrap();
        assert_eq!(decoded.session, session);
        assert!(decoded.paired_input_pending);
    }

    /// Two linked computers' daemons may be of different releases, so the
    /// relay's frames are pinned: a watch and the mail it returns carry the
    /// most, and every other request and reply round-trips.
    #[test]
    fn device_relay_frames_match_the_recording() {
        use crate::{
            agent_execution::Lineage,
            device_trust::{Relay, RelayReply, RelayedMail},
            model::MessageId,
        };

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.relay.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let id = uuid::Uuid::from_u128;
        let lineage = Lineage(TerminalId::from_uuid(id(1)));
        let message = MessageId::from_uuid(id(2));
        let feature = Relay::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let mail = RelayReply::Mail(vec![RelayedMail {
            lineage,
            id: message,
            sender_lineage: Some(Lineage(TerminalId::from_uuid(id(4)))),
            sender_title: Some("Review".into()),
            reply_to: Some(MessageId::from_uuid(id(6))),
            body: "Done".into(),
            waiting_ms: Some(9),
        }]);
        let watch = Relay::Watch {
            refused: vec![Lineage(TerminalId::from_uuid(id(8)))],
        };
        let sent = NamedEnvelope::new(298, 42, proof.clone(), feature, watch).unwrap();
        let answered = NamedEnvelope::new(298, 42, proof.clone(), feature, mail.clone()).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(answered.decode_payload::<RelayReply>().unwrap(), mail);

        for request in [
            Relay::Authenticate {
                peer: id(3),
                proof: [7; 32],
            },
            Relay::Acknowledge {
                lineage,
                ids: vec![message],
            },
            Relay::Reply {
                id: MessageId::from_uuid(id(7)),
                lineage,
                title: Some("Fix".into()),
                reply_to: message,
                body: "Thanks".into(),
                wait_ms: Some(30_000),
            },
        ] {
            let sent =
                NamedEnvelope::new(298, 42, proof.clone(), feature, request.clone()).unwrap();
            assert_eq!(sent.decode_payload::<Relay>().unwrap(), request);
        }
        for reply in [
            RelayReply::Authenticated,
            RelayReply::Acknowledged,
            RelayReply::Replied {
                reach: crate::device_trust::RelayReach::Conversation,
                waits: true,
            },
        ] {
            let answered =
                NamedEnvelope::new(298, 42, proof.clone(), feature, reply.clone()).unwrap();
            assert_eq!(answered.decode_payload::<RelayReply>().unwrap(), reply);
        }
        // Pin postcard variant discriminants for frozen `RelayReach` so future
        // mailbox `Reach` changes cannot silently shift `device.relay.v1` bytes.
        for (reach, wire_index) in [
            (crate::device_trust::RelayReach::Conversation, 0u8),
            (crate::device_trust::RelayReach::Inbox, 1u8),
            (crate::device_trust::RelayReach::Offline, 2u8),
            (crate::device_trust::RelayReach::Hooked, 3u8),
        ] {
            let reply = RelayReply::Replied { reach, waits: true };
            let encoded = postcard::to_allocvec(&reply).unwrap();
            assert_eq!(encoded, vec![3, wire_index, 1]);
            assert_eq!(postcard::from_bytes::<RelayReply>(&encoded).unwrap(), reply);
        }
    }

    #[test]
    fn device_answerers_frames_match_the_recording() {
        use crate::automations::prompts::remote::{Answerer, Answering};

        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // a field added later must be one an older peer can go without.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/device.answerers.v1.json");
        let peer = uuid::Uuid::from_u128(1);
        let reply = vec![Answerer {
            peer,
            computer: "workstation".into(),
            automations: vec!["Permission reviewer".into()],
        }];
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = DeviceAnswerers::CAPABILITY;
        let framed = |envelope: &NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests = [Answering::Read, Answering::Stop { peer }].map(|request| {
            let payload = DeviceAnswerers(request.clone());
            let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, payload).unwrap();
            assert_eq!(sent.decode_payload::<DeviceAnswerers>().unwrap().0, request);
            framed(&sent)
        });
        let payload = DeviceAnswerersReply(reply.clone());
        let sent = NamedEnvelope::new(311, 42, proof, feature, payload).unwrap();
        assert_eq!(
            sent.decode_payload::<DeviceAnswerersReply>().unwrap().0,
            reply
        );
        let current = serde_json::json!({
            "feature": feature.name(),
            "requests": requests,
            "responses": [framed(&sent)],
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recorded, current);
    }

    #[test]
    fn prompt_devices_frames_match_the_recording() {
        use crate::{
            automations::prompts::devices::{Device, Devices, Linked, Reply, Request, Standing},
            device_trust::RelayState,
        };

        // Recorded with CAGENTS_RECORD_WIRE_FORMAT=1. The payload is JSON, so
        // a field added later must be one an older peer can go without.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/automation.prompt_devices.v1.json");
        let automation = uuid::Uuid::from_u128(1);
        let requests = [
            Request::Read { automation },
            Request::Choose {
                automation,
                every: true,
                devices: vec!["laptop".into()],
                again: Vec::new(),
            },
            Request::Linked {
                device: "laptop".into(),
            },
        ];
        let device = |standing, connection| Device {
            device: format!("{standing:?}"),
            standing,
            connection,
        };
        let replies = [
            Reply::Devices(Devices {
                every: true,
                devices: vec![
                    device(Standing::NotChosen, None),
                    device(Standing::Unconfirmed, None),
                    device(Standing::Telling, Some(RelayState::NeedsUpdate)),
                    device(Standing::Allowed, Some(RelayState::Connected)),
                    device(Standing::Stopped, None),
                ],
            }),
            Reply::Linked(Linked {
                automations: vec!["Permission reviewer".into()],
                confirmed: true,
                paused: false,
            }),
        ];
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = PromptDevices::CAPABILITY;
        let framed = |envelope: &NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests: Vec<String> = requests
            .into_iter()
            .map(|request| {
                let payload = PromptDevices(request.clone());
                let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, payload).unwrap();
                assert_eq!(sent.decode_payload::<PromptDevices>().unwrap().0, request);
                framed(&sent)
            })
            .collect();
        let responses: Vec<String> = replies
            .into_iter()
            .map(|reply| {
                let payload = PromptDevicesReply(reply.clone());
                let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, payload).unwrap();
                assert_eq!(
                    sent.decode_payload::<PromptDevicesReply>().unwrap().0,
                    reply
                );
                framed(&sent)
            })
            .collect();
        let current = serde_json::json!({
            "feature": feature.name(),
            "requests": requests,
            "responses": responses,
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recorded, current);
    }

    #[test]
    fn device_relay_status_frames_match_the_recording() {
        use crate::device_trust::{DeviceRelayStatus, RelayState, RelayStatuses};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.relay_status.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = RelayStatuses::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let statuses = vec![
            DeviceRelayStatus {
                device: "buildbox".into(),
                state: RelayState::Connected,
            },
            DeviceRelayStatus {
                device: "lab".into(),
                state: RelayState::BackingOff {
                    reason: "connection refused".into(),
                },
            },
            DeviceRelayStatus {
                device: "legacy".into(),
                state: RelayState::NeedsUpdate,
            },
            DeviceRelayStatus {
                device: "starting".into(),
                state: RelayState::Connecting,
            },
        ];
        let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, RelayStatuses).unwrap();
        let answered =
            NamedEnvelope::new(311, 42, proof.clone(), feature, statuses.clone()).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(
            answered.decode_payload::<Vec<DeviceRelayStatus>>().unwrap(),
            statuses
        );
    }

    /// Two linked computers' daemons may be of different releases, and so may
    /// a CLI and its daemon, so both lists of sessions are pinned.
    #[test]
    fn device_sessions_frames_match_the_recordings() {
        use crate::{
            agent_execution::{Authority, Lineage},
            device_trust::{
                DeviceSessions, DirectoryRow, ElsewhereRow, RelayDirectory, RelayNews, RelayState,
                RelayWatch, RelayedMail, RowCache, RowCacheBasis, RowContext, RowOwner, RowRest,
                RowState, Sessions, SessionsReply, SessionsReplyV2, SessionsV2,
            },
            model::{AgentId, MessageId, RunId},
        };

        let session = |number| TerminalId::from_uuid(uuid::Uuid::from_u128(number));
        let yours = DirectoryRow {
            session: session(10),
            lineage: Lineage(session(11)),
            agent: Some(AgentId::from_uuid(uuid::Uuid::from_u128(12))),
            run: Some(RunId::from_uuid(uuid::Uuid::from_u128(13))),
            name: Some("tests".into()),
            provider: Some("codex".into()),
            title: Some("Fix login".into()),
            project: Some("cagents".into()),
            terminal: true,
            state: RowState::Working,
            owner: RowOwner::Yours(Lineage(session(1))),
            rest: None,
        };
        let other = DirectoryRow {
            session: session(14),
            lineage: Lineage(session(14)),
            agent: None,
            run: None,
            name: None,
            provider: None,
            title: None,
            project: None,
            terminal: false,
            state: RowState::Stopping,
            owner: RowOwner::Other,
            rest: Some(RowRest {
                active_at: Some(20),
                context: Some(RowContext {
                    tokens: 21,
                    budget: Some(22),
                }),
                cache: Some(RowCache {
                    requested_at: 23,
                    ttl_ms: 24,
                    basis: RowCacheBasis::Observed,
                    context_tokens: 25,
                }),
            }),
        };
        let news = (
            Sessions::Watch(RelayWatch {
                refused: vec![Lineage(session(8))],
                seen: Some([5; 32]),
            }),
            SessionsReply::News(RelayNews {
                mail: vec![RelayedMail {
                    lineage: Lineage(session(1)),
                    id: MessageId::from_uuid(uuid::Uuid::from_u128(2)),
                    sender_lineage: Some(Lineage(session(4))),
                    sender_title: Some("Review".into()),
                    reply_to: Some(MessageId::from_uuid(uuid::Uuid::from_u128(6))),
                    body: "Done".into(),
                    waiting_ms: Some(9),
                }],
                directory: Some(RelayDirectory {
                    digest: [7; 32],
                    rows: vec![yours.clone(), other.clone()],
                    left_out: 3,
                }),
            }),
        );
        let elsewhere = (
            Sessions::Elsewhere {
                authority: Authority::default(),
            },
            SessionsReply::Elsewhere(vec![
                DeviceSessions {
                    device: "buildbox".into(),
                    state: RelayState::Connected,
                    rows: vec![
                        ElsewhereRow {
                            row: yours,
                            yours: true,
                        },
                        ElsewhereRow {
                            row: other,
                            yours: false,
                        },
                    ],
                    left_out: 3,
                },
                DeviceSessions {
                    device: "lab".into(),
                    state: RelayState::BackingOff {
                        reason: "connection refused".into(),
                    },
                    rows: Vec::new(),
                    left_out: 0,
                },
            ]),
        );

        // The replies as they are read back. Recorded with
        // CAGENTS_RECORD_WIRE_FORMAT=1.
        fn read<T: Operation + PartialEq + std::fmt::Debug>(
            exchanges: [(T, T::Reply); 2],
        ) -> [T::Reply; 2] {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let feature = T::CAPABILITY;
            let framed = |envelope: &NamedEnvelope| {
                let mut bytes = Vec::new();
                write_frame(&mut bytes, &envelope.wire()).unwrap();
                hex(&bytes)
            };
            let (mut requests, mut responses) = (Vec::new(), Vec::new());
            let replies = exchanges.map(|(request, reply)| {
                let sent = NamedEnvelope::new(311, 42, proof.clone(), feature, &request).unwrap();
                let answered = NamedEnvelope::new(311, 42, proof.clone(), feature, &reply).unwrap();
                requests.push(framed(&sent));
                responses.push(framed(&answered));
                assert_eq!(sent.decode_payload::<T>().unwrap(), request);
                answered.decode_payload::<T::Reply>().unwrap()
            });
            let current = serde_json::json!({
                "feature": feature.name(),
                "requests": requests,
                "responses": responses,
            });
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/wire-formats/capabilities")
                .join(format!("{}.json", feature.name()));
            if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
                let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
                std::fs::write(&path, text).unwrap();
            } else {
                let recorded: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert_eq!(current, recorded);
            }
            replies
        }

        // The first revision has no place for what waking a session costs.
        let without = |reply: &SessionsReply| {
            let mut reply = reply.clone();
            match &mut reply {
                SessionsReply::News(news) => {
                    for row in &mut news.directory.as_mut().unwrap().rows {
                        row.rest = None;
                    }
                }
                SessionsReply::Elsewhere(devices) => {
                    for row in devices.iter_mut().flat_map(|device| &mut device.rows) {
                        row.row.rest = None;
                    }
                }
            }
            reply
        };
        let first = read([news.clone(), elsewhere.clone()]);
        assert_eq!(first, [without(&news.1), without(&elsewhere.1)]);

        let second = |(request, reply): &(Sessions, SessionsReply)| {
            (
                SessionsV2(request.clone()),
                SessionsReplyV2::of(reply.clone(), 30),
            )
        };
        let second = read([second(&news), second(&elsewhere)]).map(|reply| reply.into_reply(30));
        assert_eq!(second, [news.1, elsewhere.1]);
    }

    #[test]
    fn chat_activity_frames_match_the_recordings() {
        use crate::{
            agent_execution::{
                Authority, Placement, State, Surface,
                children::{Child, ChildRun, Children},
            },
            automations::{
                FiringState, Occurrence, RelatedAutomation, RelatedAutomations, Relation,
            },
            model::{AgentId, ChannelId, RunId},
        };

        fn check<R: Operation>(fixture: &str, request: R, reply: R::Reply) {
            let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let feature = R::CAPABILITY;
            assert_eq!(fixture["feature"], feature.name());
            let request = NamedEnvelope::new(299, 41, proof.clone(), feature, request).unwrap();
            let reply = NamedEnvelope::new(299, 41, proof, feature, reply).unwrap();
            for (name, envelope) in [("request", &request), ("response", &reply)] {
                let mut bytes = Vec::new();
                write_frame(&mut bytes, &envelope.wire()).unwrap();
                assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
            }
        }

        let id = |n: u128| uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e00 + n);
        let chat = TerminalId::from_uuid(id(1));
        check(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/agent.chat_children.v1.json"
            ),
            ChatChildren {
                authority: Authority::default(),
                chat,
                limit: 50,
            },
            Children {
                children: vec![Child {
                    agent: AgentId::from_uuid(id(2)),
                    name: Some("reviewer".into()),
                    task: Some("Review the race fix".into()),
                    provider: crate::agent::Provider::Claude,
                    model: Some("haiku".into()),
                    reasoning_effort: Some("low".into()),
                    surface: Surface::Chat,
                    placement: Placement::Channel(ChannelId::from_uuid(id(3))),
                    session: Some(TerminalId::from_uuid(id(4))),
                    created_ms: 5,
                    closed: false,
                    run: ChildRun {
                        id: RunId::from_uuid(id(6)),
                        state: State::Waiting,
                        accepted_ms: 7,
                        started_ms: Some(8),
                        finished_ms: None,
                        report: "Found it".into(),
                        report_truncated: true,
                        diagnostic: None,
                        input_tokens: 9,
                        output_tokens: 10,
                    },
                }],
                truncated: true,
            },
        );
        check(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/automation.chat_related.v1.json"
            ),
            ChatAutomations {
                authority: Authority::session("00000000-0000-0000-0000-000000000000".into()),
                chat,
            },
            RelatedAutomations {
                automations: vec![RelatedAutomation {
                    id: id(11),
                    revision: 2,
                    name: "Nightly review".into(),
                    enabled: true,
                    next: Some(Occurrence {
                        due_ms: 12,
                        local: "2026-12-11T09:00".into(),
                    }),
                    active_firing: None,
                    last_state: Some(FiringState::Succeeded),
                    blocked: None,
                    relation: Relation::Requested,
                }],
                truncated: false,
            },
        );
    }

    /// A member that left a command running, which only the second revision
    /// of a listing says; the first says it is idle, as it was before.
    fn member_with_background(
        request: Option<crate::chat::RequestSummary>,
    ) -> crate::agent_execution::directory::Member {
        use crate::{
            agent::{
                ActivityState, Provider,
                background::{Background, Task, Tasks},
            },
            agent_execution::{Lineage, directory},
        };
        let id = TerminalId::from_uuid(uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f));
        directory::Member {
            session: directory::Entry {
                id,
                surface: directory::Surface::Chat,
                provider: Some(Provider::Claude),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::LeftRunning,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: directory::Relation::Peer,
                lineage: Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request,
            background: Some(Background {
                tasks: Tasks::new([Task::new(None, "Build", true)]),
                ..Background::default()
            }),
            standing: None,
        }
    }

    /// `member` as a listing from before background work says it.
    fn without_background(
        mut member: crate::agent_execution::directory::Member,
    ) -> crate::agent_execution::directory::Member {
        member.session.state = crate::agent::ActivityState::Idle;
        member.background = None;
        member
    }

    /// Checks one capability's request and response frames against its
    /// recording, or records them with CAGENTS_RECORD_WIRE_FORMAT=1. The
    /// payload never changes shape afterwards.
    fn check_recorded_frames(
        feature: Capability,
        request: &NamedEnvelope,
        response: &NamedEnvelope,
    ) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities")
            .join(format!("{}.json", feature.name()));
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn chat_waiting_work_frames_match_the_recording() {
        use crate::chat::waiting_work::{Entry, For, Request, Sender};
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatWaitingWork::CAPABILITY;
        let request = ChatWaitingWork(Request::Read(TerminalId::from_uuid(uuid::Uuid::from_u128(
            1,
        ))));
        let framed = NamedEnvelope::new(319, 47, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<ChatWaitingWork>().unwrap(), request);
        let entry = |id, from: Option<Sender>, text: &str, files, waits| Entry {
            id: uuid::Uuid::from_u128(id),
            after_person: from == Some(Sender::Cagents),
            from,
            text: text.into(),
            files,
            waits,
            slots: None,
        };
        let reply = ChatWaitingWorkReply(vec![
            entry(2, Some(Sender::Person), "Go on", 0, For::Turn),
            entry(3, Some(Sender::Cagents), "Merged", 0, For::Slot),
            entry(
                4,
                Some(Sender::Chat {
                    title: Some("Lead".into()),
                }),
                "",
                2,
                For::Usage,
            ),
            entry(5, None, "Check", 0, For::Turn),
            entry(6, None, "Test", 0, For::Access),
        ]);
        let response = NamedEnvelope::new(319, 47, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<ChatWaitingWorkReply>().unwrap(),
            reply
        );
        check_recorded_frames(feature, &framed, &response);
    }

    #[test]
    fn interrupt_agent_frames_match_the_recording() {
        use crate::agent_execution::{Authority, Interrupted};
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let run = |id| crate::model::RunId::from_uuid(uuid::Uuid::from_u128(id));
        let feature = InterruptAgent::CAPABILITY;
        let request = InterruptAgent {
            authority: Authority::session("00000000-0000-0000-0000-000000000000".into()),
            agent: crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(1)),
            including_subagents: true,
        };
        let framed = NamedEnvelope::new(311, 41, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<InterruptAgent>().unwrap(), request);
        let reply = Interrupted {
            withdrawn: vec![run(2)],
            next: Some(run(3)),
        };
        let response = NamedEnvelope::new(311, 41, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<Interrupted>().unwrap(), reply);
        check_recorded_frames(feature, &framed, &response);
    }

    #[test]
    fn agents_lost_frames_match_the_recording() {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AgentsLost::CAPABILITY;
        let request = AgentsLost {
            authority: crate::agent_execution::Authority::session(
                "00000000-0000-0000-0000-000000000000".into(),
            ),
        };
        let framed = NamedEnvelope::new(319, 47, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<AgentsLost>().unwrap(), request);
        let reply = AgentsLostReply(vec![AgentLost {
            agent: crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(1)),
            why: "cut off; 1 command was still running: Build".into(),
            name: None,
            exit: None,
        }]);
        let response = NamedEnvelope::new(319, 47, proof, feature, &reply).unwrap();
        assert_eq!(response.decode_payload::<AgentsLostReply>().unwrap(), reply);
        check_recorded_frames(feature, &framed, &response);
    }

    #[test]
    fn agent_standings_frames_match_the_recording() {
        use crate::agent::standing::{Failure, Standing};
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AgentStandings::CAPABILITY;
        let request = AgentStandings {
            authority: crate::agent_execution::Authority::session(
                "00000000-0000-0000-0000-000000000000".into(),
            ),
        };
        let framed = NamedEnvelope::new(319, 47, proof.clone(), feature, &request).unwrap();
        assert_eq!(framed.decode_payload::<AgentStandings>().unwrap(), request);
        let reply = AgentStandingsReply(vec![AgentStanding {
            session: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            standing: Standing::Failed(Failure::CutOff).name().into(),
            saved_request: None,
        }]);
        let response = NamedEnvelope::new(319, 47, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<AgentStandingsReply>().unwrap(),
            reply
        );
        check_recorded_frames(feature, &framed, &response);
    }

    /// A client reads what an agent asked to save, and an older one the rest.
    #[test]
    fn an_agent_standing_names_the_saved_request_it_waits_on() {
        #[derive(Deserialize)]
        struct Older {
            standing: String,
        }
        let waits = AgentStanding {
            session: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            standing: "approval".into(),
            saved_request: Some("Save the command “Release notes”".into()),
        };
        let sent = serde_json::to_string(&waits).unwrap();
        assert_eq!(serde_json::from_str::<AgentStanding>(&sent).unwrap(), waits);
        let older: Older = serde_json::from_str(&sent).unwrap();
        assert_eq!(older.standing, "approval");
    }

    #[test]
    fn chat_request_times_frames_match_the_recording() {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatRequestTimes::CAPABILITY;
        let request = ChatRequestTimes {
            authority: crate::agent_execution::Authority::session(
                "00000000-0000-0000-0000-000000000000".into(),
            ),
        };
        let framed = NamedEnvelope::new(332, 47, proof.clone(), feature, &request).unwrap();
        assert_eq!(
            framed.decode_payload::<ChatRequestTimes>().unwrap(),
            request
        );
        let reply = ChatRequestTimesReply(vec![ChatRequestTime {
            chat_id: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            request_id: "r0123456789abcdef0123456789abcdef".into(),
            asked_at_ms: 1_700_000_000_000,
        }]);
        let response = NamedEnvelope::new(332, 47, proof, feature, &reply).unwrap();
        assert_eq!(
            response.decode_payload::<ChatRequestTimesReply>().unwrap(),
            reply
        );
        check_recorded_frames(feature, &framed, &response);
    }

    #[test]
    fn find_in_transcript_frames_match_the_recording() {
        use crate::agent_execution::transcript::{
            Content, Entry, Page, Text,
            search::{Bound, Found, Mark, Pattern, Sender, Wanted},
        };
        let request = FindInTranscript {
            authority: Default::default(),
            wanted: Wanted {
                session: "1a2b".into(),
                before: Some("5199ced19c".into()),
                since: Some(Bound::At(1_798_600_000_000)),
                until: Some(Bound::Entry("0a1b2c3d4e".into())),
                from: Some(Sender::Session("reviewer".into())),
                find: Some(Pattern {
                    text: "cache".into(),
                    regex: true,
                }),
                context: 2,
                first: true,
                limit: 20,
                bytes: 24_576,
                tools: true,
                full: true,
            },
        };
        let reply = Recorded(Found {
            page: Page {
                session: member_with_background(None),
                entries: vec![Entry {
                    id: "msg_1:0".into(),
                    at: Some(1_798_600_001_000),
                    content: Content::User(Text {
                        text: "…drop the cache".into(),
                        omitted: 40,
                    }),
                }],
                earlier: Some("msg_0:0".into()),
            },
            marks: vec![Mark {
                matched: true,
                apart: false,
            }],
            later: Some("msg_1:0".into()),
            out_of_time: true,
            reached: Some(1_798_600_000_500),
        });
        exchange_matches_its_recording(332, &request, &reply);
    }

    #[test]
    fn session_listing_frames_match_the_recording() {
        use crate::agent_execution::{
            Authority,
            directory::{Listed, Listing, ListingWithAnswerers, Members},
        };
        // A capability fixture holds one request and one response, so this
        // records the channel form; the scope form's `Listed::Scope` and
        // `Listing::Sessions` are the baseline reads' own types.
        // `answerers_left_out` is sent whatever `answerers` asked; it counts
        // only what a read without them left out.
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let channel = crate::model::ChannelId::from_uuid(uuid::Uuid::from_u128(1));
        let request = SessionListing {
            authority: Authority::default(),
            listed: Listed::Channel(Some(channel)),
            answerers: true,
        };
        let listing = |sessions| ListingWithAnswerers {
            listing: Listing::Members(Members {
                channel,
                caller: None,
                sessions,
            }),
            answerers_left_out: 2,
        };

        let feature = SessionListing::CAPABILITY;
        let sent = NamedEnvelope::new(305, 41, proof.clone(), feature, request.clone()).unwrap();
        let answer = |sessions| {
            let reply: <SessionListing as Operation>::Reply = Recorded(listing(sessions));
            NamedEnvelope::new(305, 41, proof.clone(), feature, reply).unwrap()
        };
        check_recorded_frames(feature, &sent, &answer(Vec::new()));
        // Its members keep the shape they had when it was recorded.
        let member = member_with_background(None);
        let Recorded(read) = answer(vec![member.clone()])
            .decode_payload::<<SessionListing as Operation>::Reply>()
            .unwrap();
        assert_eq!(read, listing(vec![without_background(member.clone())]));

        let feature = SessionListingV2::CAPABILITY;
        let sent =
            NamedEnvelope::new(324, 41, proof.clone(), feature, SessionListingV2(request)).unwrap();
        let reply: <SessionListingV2 as Operation>::Reply = Recorded(listing(vec![member]));
        let answered = NamedEnvelope::new(324, 41, proof.clone(), feature, reply.clone()).unwrap();
        check_recorded_frames(feature, &sent, &answered);
        assert_eq!(
            answered
                .decode_payload::<<SessionListingV2 as Operation>::Reply>()
                .unwrap(),
            reply
        );
    }

    #[test]
    fn agent_schedule_frames_match_the_recording() {
        use crate::{
            agent_execution::{
                Authority,
                schedule::{Outcome, Request},
            },
            chat::ScheduledJob,
        };
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/agent.schedule.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = AgentSchedule::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = NamedEnvelope::new(
            302,
            41,
            proof.clone(),
            feature,
            AgentSchedule {
                authority: Authority::session("00000000-0000-0000-0000-000000000000".into()),
                request: Request::Create {
                    cron: "7 * * * *".into(),
                    prompt: "check CI".into(),
                    recurring: true,
                },
            },
        )
        .unwrap();
        // Recorded at 302, before a job said whether it was missed.
        let reply = super::super::peer_encoding::encoding_for(302, || {
            NamedEnvelope::new(
                302,
                41,
                proof,
                feature,
                Outcome::Created(ScheduledJob {
                    id: "4cdd16d5".into(),
                    cron: "7 * * * *".into(),
                    description: "Every hour at :07".into(),
                    prompt: "check CI".into(),
                    recurring: true,
                    durable: false,
                    next_at: Some(1),
                    expires_at: Some(2),
                    missed: false,
                }),
            )
            .unwrap()
        });
        for (name, envelope) in [("request", &request), ("response", &reply)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
    }

    #[test]
    fn candidate_read_frames_match_the_recordings() {
        use crate::candidates::{
            Activity, AuthorIdentity, Candidate, DiffStat, ListFilter, ListRow, ListRowsPage,
            ListState, Revision, State,
        };

        fn check<R: Operation>(fixture: &str, request: R, reply: R::Reply) {
            let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let feature = R::CAPABILITY;
            assert_eq!(fixture["feature"], feature.name());
            let request = NamedEnvelope::new(295, 41, proof.clone(), feature, request).unwrap();
            let reply = NamedEnvelope::new(295, 41, proof, feature, reply).unwrap();
            for (name, envelope) in [("request", request), ("response", reply)] {
                let mut bytes = Vec::new();
                write_frame(&mut bytes, &envelope.wire()).unwrap();
                assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
            }
        }

        let identity = uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f);
        check(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/candidate.revision.v1.json"
            ),
            CandidateRevision,
            Revision {
                epoch: identity,
                sequence: 12,
            },
        );
        check(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/candidate.list.v1.json"
            ),
            CandidateList {
                filter: ListFilter {
                    project: Some("/fixture/.git".into()),
                    state: Some(ListState::Active),
                    has_pull_request: Some(false),
                },
                before: Some(21),
                limit: 50,
            },
            ListRowsPage {
                rows: vec![ListRow {
                    candidate: Candidate {
                        id: identity,
                        title: "Change".into(),
                        description: "Notes".into(),
                        project: "/fixture/.git".into(),
                        worktree: "/fixture/work".into(),
                        branch: "work".into(),
                        base_branch: "refs/heads/main".into(),
                        author: None,
                        created_ms: 1,
                        updated_ms: 2,
                        state: State::Open,
                        channel: None,
                        last_viewed_ms: None,
                        worktree_gone: false,
                        session_ended: false,
                    },
                    author_identity: Some(AuthorIdentity {
                        title: Some("Agent title".into()),
                        provider: None,
                    }),
                    diff_stat: Some(DiffStat {
                        files: 2,
                        additions: 3,
                        deletions: 4,
                    }),
                    activity: Some(Activity::Waiting),
                }],
                earlier: Some(20),
            },
        );
    }

    #[test]
    fn existing_chat_resolution_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/chat.resolve_existing.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "successor".into(),
        };
        let source = crate::chat::Session {
            id: "00010203-0405-0607-0809-0a0b0c0d0e0f".parse().unwrap(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: crate::model::LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec!["--remote".into(), "unix://".into()],
                    working_directory: "/saved".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("abcdabcd-abcd-4abc-8abc-abcdabcdabcd".into()),
                draft_model: None,
            },
            proof: Some(HostSessionProof {
                host_incarnation: "predecessor".into(),
                ..proof.clone()
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::Durable {
                provider_version: "0.166.0".into(),
            },
        };
        let mut resolved = source.clone();
        resolved.proof = Some(proof.clone());
        let feature = ResolveExistingChat::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let version = 291;
        let (request, reply) = super::super::peer_encoding::encoding_for(version, || {
            let request = NamedEnvelope::new(
                version,
                41,
                proof.clone(),
                feature,
                ResolveExistingChat {
                    source: source.clone(),
                },
            )
            .unwrap();
            let reply = NamedEnvelope::new(version, 41, proof, feature, &resolved).unwrap();
            (request, reply)
        });
        for (name, envelope) in [("request", &request), ("response", &reply)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        super::super::peer_encoding::decoding_from(version, || {
            assert_eq!(
                request
                    .decode_payload::<ResolveExistingChat>()
                    .unwrap()
                    .source,
                source
            );
            assert_eq!(
                reply.decode_payload::<crate::chat::Session>().unwrap(),
                resolved
            );
        });
    }

    fn saved_history_session() -> (HostSessionProof, crate::chat::Session) {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let session = crate::chat::Session {
            id: "00010203-0405-0607-0809-0a0b0c0d0e0f".parse().unwrap(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/saved".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("abcdabcd-abcd-4abc-8abc-abcdabcdabcd".into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        (proof, session)
    }

    #[test]
    fn saved_history_named_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/chat.open_history.v1.json"
        ))
        .unwrap();
        let (proof, session) = saved_history_session();
        let mut attached = session.clone();
        attached.proof = Some(proof.clone());
        let snapshot = crate::chat::Snapshot {
            generation: 5,
            ready: true,
            exited: true,
            session_id: attached.launch.session_id.clone(),
            read_only_reason: Some("saved history".into()),
            ..Default::default()
        };
        let feature = ChatOpenHistory::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = NamedEnvelope::new(
            284,
            41,
            proof.clone(),
            feature,
            ChatOpenHistory {
                session: session.clone(),
            },
        )
        .unwrap();
        // Replay this historical frame in its original 284 layout.
        let response = super::super::peer_encoding::encoding_for(284, || {
            NamedEnvelope::new(
                284,
                41,
                proof,
                feature,
                ChatOpenHistoryReply {
                    session: attached.clone(),
                    snapshot: snapshot.clone(),
                },
            )
        })
        .unwrap();
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.request_id, 41);
            if name == "request" {
                let decoded: ChatOpenHistory = decoded.decode_payload().unwrap();
                assert_eq!(decoded.session, session);
            } else {
                let decoded: ChatOpenHistoryReply =
                    super::super::peer_encoding::decoding_from(284, || decoded.decode_payload())
                        .unwrap();
                assert_eq!(decoded.session, attached);
                assert_eq!(decoded.snapshot, snapshot);
            }
        }
    }

    #[test]
    fn saved_history_named_reply_reads_both_ways_across_335() {
        use crate::chat::permission_mode::{GrantHolder, GrantedAccess};
        use crate::chat::{Session, Snapshot};
        use crate::terminal_ipc::{decoding_from, encoding_for};

        let (proof, mut session) = saved_history_session();
        session.proof = Some(proof.clone());
        let snapshot = Snapshot {
            next_permission_mode: Some("readOnly".into()),
            ..Default::default()
        };
        let reply = ChatOpenHistoryReply {
            session: session.clone(),
            snapshot: Snapshot {
                granted_access: Some(GrantedAccess {
                    holder: GrantHolder::Subagents,
                    turn_mode: None,
                    workspace_edits: false,
                }),
                ..snapshot.clone()
            },
        };
        let feature = ChatOpenHistory::CAPABILITY;
        for protocol in [332, 334] {
            // Earlier builds wrote the two fields directly, without a
            // version adapter. Read each payload with the other reader.
            let old = encoding_for(protocol, || {
                NamedEnvelope::new(protocol, 41, proof.clone(), feature, (&session, &snapshot))
            })
            .unwrap();
            let current = NamedEnvelope::new(protocol, 41, proof.clone(), feature, &reply).unwrap();
            let decoded: ChatOpenHistoryReply = old.decode_payload().unwrap();
            assert_eq!(decoded.session, session);
            assert_eq!(decoded.snapshot, snapshot);
            let (old_session, old_snapshot): (Session, Snapshot) =
                decoding_from(protocol, || current.decode_payload()).unwrap();
            assert_eq!(old_session, session);
            assert_eq!(old_snapshot, snapshot);
            assert_eq!(current.payload, old.payload);
        }
    }

    #[test]
    fn terminal_hook_activity_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/terminal.hook_activity.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = TerminalHookActivity::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = TerminalHookActivity {
            authority: Default::default(),
            working: true,
            take: true,
            deadline_ms: 1500,
        };
        let response = Some("From lead".to_string());
        let sent = NamedEnvelope::new(293, 41, proof.clone(), feature, &request).unwrap();
        let answered = NamedEnvelope::new(293, 41, proof, feature, &response).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(
            sent.decode_payload::<TerminalHookActivity>().unwrap(),
            request
        );
        assert_eq!(
            answered.decode_payload::<Option<String>>().unwrap(),
            response
        );
    }

    #[test]
    fn workspace_sequence_named_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/workspace.sequence.named.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = WorkspaceSequence::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // The fixture fixes the header at the baseline where this feature
        // was introduced, even after future protocol changes.
        let version = 283;
        let request =
            NamedEnvelope::new(version, 41, proof.clone(), feature, WorkspaceSequence).unwrap();
        let identity = uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f);
        let response = NamedEnvelope::new(
            version,
            41,
            proof.clone(),
            feature,
            WorkspaceSequenceReply {
                identity,
                sequence: 12,
            },
        )
        .unwrap();

        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.proof, proof);
            assert_eq!(decoded.request_id, 41);
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &response.wire()).unwrap();
        let Frame::Named(decoded) = read_response(&mut frame.as_slice()).unwrap().unwrap() else {
            panic!("expected a named response");
        };
        let reply: <WorkspaceSequence as Operation>::Reply = decoded.decode_payload().unwrap();
        assert_eq!((reply.identity, reply.sequence), (identity, 12));
    }

    #[test]
    fn observed_project_reopen_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/workspace.project.reopen_observed.v1.json"
        ))
        .unwrap();
        let feature = ReopenObservedProject::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let registry = uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f);
        let request = ReopenObservedProject {
            repository: "/project".into(),
            name: "Working tree".into(),
            kind: crate::model::ProjectKind::Folder,
            observed: crate::workspace_model::ProjectCloseObservation {
                registry,
                through: 7,
            },
        };
        let response = ReopenObservedProjectReply {
            identity: registry,
            sequence: 8,
            repository: request.repository.clone(),
            name: request.name.clone(),
            kind: request.kind,
            ordinal: 3,
        };
        let request_frame = NamedEnvelope::new(283, 41, proof.clone(), feature, &request).unwrap();
        let reply_frame = NamedEnvelope::new(283, 41, proof.clone(), feature, &response).unwrap();
        for (name, envelope) in [("request", &request_frame), ("response", &reply_frame)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.proof, proof);
            assert_eq!(decoded.request_id, 41);
        }
        assert_eq!(
            request_frame
                .decode_payload::<ReopenObservedProject>()
                .unwrap(),
            request
        );
        assert_eq!(
            reply_frame
                .decode_payload::<ReopenObservedProjectReply>()
                .unwrap(),
            response
        );
    }

    #[test]
    fn checkout_channel_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/workspace.checkout_channel.v1.json"
        ))
        .unwrap();
        let feature = CheckoutChannel::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let request = CheckoutChannel {
            id: crate::model::ChannelId::from_uuid(uuid::Uuid::from_u128(1)),
            repository: "/project/.git".into(),
            checkout: Some("/feature".into()),
            title: "feature".into(),
        };
        let response = CheckoutChannelReply {
            channel: crate::model::ChannelId::from_uuid(uuid::Uuid::from_u128(2)),
            created: false,
        };
        let request_frame = NamedEnvelope::new(326, 45, proof.clone(), feature, &request).unwrap();
        let reply_frame = NamedEnvelope::new(326, 45, proof, feature, response).unwrap();
        for (name, envelope) in [("request", &request_frame), ("response", &reply_frame)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(
            request_frame.decode_payload::<CheckoutChannel>().unwrap(),
            request
        );
        assert_eq!(
            reply_frame
                .decode_payload::<CheckoutChannelReply>()
                .unwrap(),
            response
        );
    }

    #[test]
    fn terminal_recovery_named_frames_match_the_recordings() {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let id = TerminalId::from_uuid(uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f));
        let worker = uuid::Uuid::from_u128(0x101112131415161718191a1b1c1d1e1f);
        let launch = crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let mut terminal = super::super::TerminalDescriptor::relaunchable(id, launch, None);
        terminal.session.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        terminal.generation = 128;
        terminal.event_sequence = 2;
        terminal.attached = true;

        let discovered = recorded_exchange(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/terminal.recover.v1.json"
            ),
            &proof,
            RecoverTerminal {
                source: terminal.session.clone(),
                open: None,
            },
            Some(Box::new(TerminalRecoveryAttachment {
                session: terminal.session.clone(),
                worker,
                completed: false,
                started_here: false,
            })),
        )
        .expect("the inspection found its worker");
        assert_eq!(discovered.session, terminal.session);
        assert_eq!(discovered.worker, worker);
        let attached = recorded_exchange(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/terminal.attach_checked.v1.json"
            ),
            &proof,
            AttachCheckedTerminal {
                terminal_id: id,
                worker,
                after_generation: 128,
                after_event_sequence: 2,
            },
            AttachCheckedTerminalReply {
                terminal: terminal.clone(),
                worker,
            },
        );
        assert_eq!(attached.worker, worker);
        assert_eq!(attached.terminal, terminal);
    }

    fn recorded_exchange<R: Operation>(
        fixture: &str,
        proof: &HostSessionProof,
        request: R,
        response: R::Reply,
    ) -> R::Reply {
        let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let capability = R::CAPABILITY;
        assert_eq!(fixture["feature"], capability.name());
        let frame = |name, envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame")
            };
            assert_eq!(decoded.capability(), Some(capability));
            assert_eq!(&decoded.proof, proof);
            assert_eq!(decoded.request_id, 41);
            decoded
        };
        let request = frame(
            "request",
            NamedEnvelope::new(283, 41, proof.clone(), capability, request).unwrap(),
        );
        request.decode_payload::<R>().unwrap();
        frame(
            "response",
            NamedEnvelope::new(283, 41, proof.clone(), capability, response).unwrap(),
        )
        .decode_payload::<R::Reply>()
        .unwrap()
    }

    #[test]
    fn device_terminal_file_frames_match_the_recording() {
        use crate::device_service::file_upload::{StagedFile, TerminalFilePart};

        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let response = StagedFile {
            received: 1,
            path: Some("/uploads/note.txt".into()),
        };
        assert_eq!(
            recorded_exchange(
                include_str!(
                    "../../../tests/fixtures/wire-formats/capabilities/device.terminal_file.part.v1.json"
                ),
                &proof,
                TerminalFilePart {
                    upload: uuid::Uuid::nil(),
                    name: "note.txt".into(),
                    total: 1,
                    sha256: "559aead08264d5795d3909718cdd05abd49572e84fe55590eef31a88a08fdffd"
                        .into(),
                    offset: 0,
                    bytes: b"A".to_vec(),
                },
                response.clone(),
            ),
            response
        );
    }

    #[test]
    fn device_file_replace_frames_match_the_recording() {
        use crate::device_service::{
            editor::Saved,
            file_replace::{Reply, Request},
        };

        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let revision = |inode| {
            serde_json::from_value(serde_json::json!({
                "device": 3, "inode": inode, "changed_seconds": 7, "changed_nanoseconds": 9,
            }))
            .unwrap()
        };
        let response = Reply::Replaced(Saved {
            revision: Some(revision(5)),
            durability_error: None,
        });
        assert_eq!(
            recorded_exchange(
                include_str!(
                    "../../../tests/fixtures/wire-formats/capabilities/device.file.replace.v1.json"
                ),
                &proof,
                Request::Replace {
                    root: "/project".into(),
                    path: "logo.png".into(),
                    expected: crate::digest::sha256_hex("A"),
                    revision: revision(4),
                    staged: Some("/uploads/logo.png".into()),
                    sha256: crate::digest::sha256_hex("B"),
                },
                response.clone(),
            ),
            response
        );
    }

    #[test]
    fn device_editor_frames_match_the_recording() {
        use crate::device_service::editor::{Reply, Request, Saved};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.editor.file.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let revision = |inode| {
            serde_json::from_value(serde_json::json!({
                "device": 3, "inode": inode, "changed_seconds": 7, "changed_nanoseconds": 9,
            }))
            .unwrap()
        };
        let feature = Request::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Freeze the header at the baseline where this operation shipped.
        let request = NamedEnvelope::new(
            284,
            41,
            proof.clone(),
            feature,
            Request::Write {
                root: "/project".into(),
                path: "note.txt".into(),
                expected: "A".into(),
                revision: revision(4),
                content: "A".into(),
            },
        )
        .unwrap();
        let response = NamedEnvelope::new(
            284,
            41,
            proof.clone(),
            feature,
            Reply::Saved(Saved {
                revision: Some(revision(5)),
                durability_error: None,
            }),
        )
        .unwrap();
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.proof, proof);
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.request_id, 41);
            if name == "request" {
                let Request::Write {
                    revision: prior,
                    expected,
                    content,
                    ..
                } = decoded.decode_payload().unwrap()
                else {
                    panic!("expected a version-fenced write");
                };
                assert_eq!(prior, revision(4));
                assert_eq!((expected.as_str(), content.as_str()), ("A", "A"));
            } else {
                let Reply::Saved(saved) = decoded.decode_payload().unwrap() else {
                    panic!("expected a versioned save receipt");
                };
                assert_eq!(saved.revision, Some(revision(5)));
            }
        }
    }

    #[test]
    fn device_draft_commands_frames_match_the_recording() {
        use crate::chat::draft_commands::{Place, Request};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.draft_commands.v2.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 332;
        let request = Request(Place {
            provider: crate::agent::Provider::Antigravity,
            account: "/home/a/.gemini/antigravity-cli".into(),
            folder: "/work".into(),
        });
        let response = crate::chat::draft_commands::Offered {
            commands: vec![crate::chat::SlashCommand {
                name: "teamwork".into(),
                description: "Invoke a team".into(),
            }],
            skills: vec![crate::chat::Skill {
                name: "docs:match".into(),
                description: "Match it".into(),
                invocation: "/docs:match".into(),
            }],
            here: true,
        };
        for (name, envelope) in [
            (
                "request",
                NamedEnvelope::new(version, 41, proof.clone(), feature, &request).unwrap(),
            ),
            (
                "response",
                NamedEnvelope::new(version, 41, proof.clone(), feature, &response).unwrap(),
            ),
        ] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            if name == "request" {
                assert_eq!(decoded.decode_payload::<Request>().unwrap(), request);
            } else {
                assert_eq!(
                    decoded
                        .decode_payload::<<Request as Operation>::Reply>()
                        .unwrap(),
                    response
                );
            }
        }
    }

    #[test]
    fn device_stored_image_frames_match_the_recording() {
        use crate::chat::attachment_assets::{ReadError, ReadErrorKind};
        use crate::device_service::stored_image::Request;

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/device.read_image_asset.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 288;
        let request = Request {
            reference: crate::chat::ImageReference {
                id: uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f),
                number: 3,
                device: uuid::Uuid::from_u128(0x101112131415161718191a1b1c1d1e1f),
                name: "a.png".into(),
                sha256: "ab".into(),
                extension: "png".into(),
            },
            offset: 300,
        };
        // A refusal names which, in the order `ReadErrorKind` declares; a
        // part of the image is `Ok`, before it.
        let refusal: ReadError = serde_json::from_value(serde_json::json!({
            "kind": ReadErrorKind::TooLarge { limit: 300 },
            "message": "Image 3 is too large.",
        }))
        .unwrap();
        let replies: [(&str, <Request as Operation>::Reply); 1] = [("response", Err(refusal))];
        let mut exchange = vec![(
            "request",
            NamedEnvelope::new(version, 41, proof.clone(), feature, &request).unwrap(),
        )];
        for (name, reply) in &replies {
            exchange.push((
                *name,
                NamedEnvelope::new(version, 41, proof.clone(), feature, reply).unwrap(),
            ));
        }
        for (name, envelope) in &exchange {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[*name].as_str().unwrap(), "{name}");
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.request_id, 41);
        }
        assert_eq!(exchange[0].1.decode_payload::<Request>().unwrap(), request);
        for ((_, reply), (_, envelope)) in replies.iter().zip(&exchange[1..]) {
            assert_eq!(
                &envelope
                    .decode_payload::<<Request as Operation>::Reply>()
                    .unwrap(),
                reply
            );
        }
    }

    #[test]
    fn terminal_prepare_transcript_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/terminal.prepare_transcript.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = PrepareTerminalTranscript::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let terminal = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        let pane = CardId::from_uuid(uuid::Uuid::from_u128(2));
        let path = Some(std::path::PathBuf::from(format!(
            "/device/data/transcripts/{terminal}.log"
        )));
        let request = NamedEnvelope::new(
            283,
            41,
            proof.clone(),
            feature,
            PrepareTerminalTranscript {
                terminal,
                pending_pane: Some(pane),
            },
        )
        .unwrap();
        let response = NamedEnvelope::new(283, 41, proof, feature, path.clone()).unwrap();
        for (key, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[key].as_str().unwrap());
        }
        let decoded: <PrepareTerminalTranscript as Operation>::Reply =
            response.decode_payload().unwrap();
        assert_eq!(decoded, path);
    }

    #[test]
    fn chat_answer_pending_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/chat.answer_pending.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatAnswerPending::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 286;
        let answer = ChatAnswerPending {
            authority: crate::agent_execution::Authority::default(),
            chat_id: uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f),
            token: "tok".into(),
            action: "allow".into(),
            answers: vec![PendingFieldAnswer {
                field: "reason".into(),
                values: vec!["ci".into()],
            }],
            expires_at_ms: 1_700_000_030_000,
        };
        let request = NamedEnvelope::new(version, 42, proof.clone(), feature, &answer).unwrap();
        let response =
            NamedEnvelope::new(version, 42, proof.clone(), feature, ChatAnswerPendingReply)
                .unwrap();
        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &request.wire()).unwrap();
        let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&frame[4..]).unwrap() else {
            panic!("expected a named frame");
        };
        assert_eq!(decoded.capability(), Some(feature));
        assert_eq!(
            decoded.decode_payload::<ChatAnswerPending>().unwrap(),
            answer
        );
    }

    #[test]
    fn chat_pending_requests_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/chat.pending_requests.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ChatPendingRequests::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 286;
        let request = ChatPendingRequests {
            authority: crate::agent_execution::Authority::default(),
        };
        let reply = ChatPendingRequestsReply {
            requests: vec![PendingRequestLine {
                chat_id: uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f),
                kind: PendingRequestKind::Approval,
                summary: "Run ls".into(),
                id: "call-1".into(),
                token: "tok".into(),
                quick: vec![PendingQuickAnswer {
                    label: "Allow".into(),
                    action: "allow".into(),
                    answers: vec![PendingFieldAnswer {
                        field: "reason".into(),
                        values: vec!["ci".into()],
                    }],
                    declines: false,
                }],
            }],
        };
        let sent = NamedEnvelope::new(version, 42, proof.clone(), feature, &request).unwrap();
        let answered = NamedEnvelope::new(version, 42, proof, feature, &reply).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(
            answered
                .decode_payload::<ChatPendingRequestsReply>()
                .unwrap(),
            reply
        );
        // The line carries the summary whole, which a listing doesn't.
        let (chat, summary) = reply.requests[0].clone().into_summary();
        assert_eq!(chat.as_uuid(), reply.requests[0].chat_id);
        assert_eq!(PendingRequestLine::new(chat, summary), reply.requests[0]);
    }

    #[test]
    fn mobile_sessions_frames_match_the_recording() {
        use crate::{
            agent::{ActivityState, Provider},
            agent_execution::{Lineage, directory},
            chat::{QuickAnswer, RequestKind, RequestSummary},
        };

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/mobile.sessions.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let id = TerminalId::from_uuid(uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f));
        let member = directory::Member {
            session: directory::Entry {
                id,
                surface: directory::Surface::Chat,
                provider: Some(Provider::Claude),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Approval,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: directory::Relation::Peer,
                lineage: Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: Some(RequestSummary {
                kind: RequestKind::Approval,
                summary: "Run ls".into(),
                id: "call-1".into(),
                token: "tok".into(),
                quick: vec![QuickAnswer {
                    label: "Allow".into(),
                    action: "allow".into(),
                    answers: Vec::new(),
                    declines: false,
                }],
                asked_at_ms: None,
            }),
            background: None,
            standing: None,
        };
        let feature = MobileSessions::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let sent = NamedEnvelope::new(298, 42, proof.clone(), feature, MobileSessions).unwrap();
        let reply: <MobileSessions as Operation>::Reply =
            Recorded(Some(vec![MobileSession::from(member.clone())]));
        let answered = NamedEnvelope::new(298, 42, proof.clone(), feature, reply).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        let sessions = answered
            .decode_payload::<<MobileSessions as Operation>::Reply>()
            .unwrap()
            .0
            .unwrap();
        assert_eq!(
            sessions
                .into_iter()
                .map(directory::Member::from)
                .collect::<Vec<_>>(),
            [member.clone()]
        );

        // The first revision keeps the shape it was recorded in, whatever a
        // member has come to carry; the second says what goes on for it.
        let background = member_with_background(member.request);
        let first: <MobileSessions as Operation>::Reply =
            Recorded(Some(vec![background.clone().into()]));
        let first = NamedEnvelope::new(298, 42, proof.clone(), feature, first).unwrap();
        let sessions = first
            .decode_payload::<<MobileSessions as Operation>::Reply>()
            .unwrap()
            .0
            .unwrap();
        assert_eq!(
            sessions
                .into_iter()
                .map(directory::Member::from)
                .collect::<Vec<_>>(),
            [without_background(background.clone())]
        );
        let feature = MobileSessionsV2::CAPABILITY;
        let sent = NamedEnvelope::new(324, 42, proof.clone(), feature, MobileSessionsV2).unwrap();
        let second: <MobileSessionsV2 as Operation>::Reply =
            Recorded(Some(vec![background.clone().into()]));
        let second = NamedEnvelope::new(324, 42, proof, feature, second).unwrap();
        check_recorded_frames(feature, &sent, &second);
        let sessions = second
            .decode_payload::<<MobileSessionsV2 as Operation>::Reply>()
            .unwrap()
            .0
            .unwrap();
        assert_eq!(
            sessions
                .into_iter()
                .map(directory::Member::from)
                .collect::<Vec<_>>(),
            [background]
        );
    }

    #[test]
    fn artifact_show_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/conversation.artifact.show.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = ArtifactShow::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 289;
        let request = ArtifactShow {
            authority: crate::agent_execution::Authority::default(),
            title: "Bytes saved".into(),
            source: "report.html".into(),
            page: b"<p>hi</p>".to_vec(),
        };
        let reply = crate::artifact::Shown {
            id: uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f),
            title: "Bytes saved".into(),
            path: "/d/artifacts/x.html".into(),
            bytes: 9,
        };
        let sent = NamedEnvelope::new(version, 43, proof.clone(), feature, &request).unwrap();
        let answered = NamedEnvelope::new(version, 43, proof, feature, &reply).unwrap();
        for (name, envelope) in [("request", &sent), ("response", &answered)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        assert_eq!(sent.decode_payload::<ArtifactShow>().unwrap(), request);
        assert_eq!(
            answered.decode_payload::<crate::artifact::Shown>().unwrap(),
            reply
        );
    }

    #[test]
    fn phone_watching_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/mobile.phone_watching.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = PhoneWatching::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // Fixed at the baseline this feature was introduced beside.
        let version = 286;
        let report = PhoneWatching {
            phone: "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg".into(),
            watching: true,
        };
        let request = NamedEnvelope::new(version, 42, proof.clone(), feature, &report).unwrap();
        let response = NamedEnvelope::new(version, 42, proof, feature, PhoneWatchingReply).unwrap();
        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &request.wire()).unwrap();
        let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&frame[4..]).unwrap() else {
            panic!("expected a named frame");
        };
        assert_eq!(decoded.capability(), Some(feature));
        assert_eq!(decoded.decode_payload::<PhoneWatching>().unwrap(), report);
    }

    /// Checks `request` and `reply` against the frames recorded for their
    /// operation, and that the recorded request reads back as `request`.
    fn assert_recorded<R: Operation + PartialEq + std::fmt::Debug>(
        fixture: &str,
        request: &R,
        reply: &R::Reply,
    ) {
        let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        assert_eq!(fixture["feature"], R::CAPABILITY.name());
        let request_frame =
            NamedEnvelope::new(300, 42, proof.clone(), R::CAPABILITY, request).unwrap();
        let reply_frame = NamedEnvelope::new(300, 42, proof, R::CAPABILITY, reply).unwrap();
        for (name, envelope) in [("request", &request_frame), ("response", &reply_frame)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &request_frame.wire()).unwrap();
        let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&frame[4..]).unwrap() else {
            panic!("expected a named frame");
        };
        assert_eq!(&decoded.decode_payload::<R>().unwrap(), request);
    }

    #[test]
    fn device_notice_frames_match_the_recording() {
        let id: uuid::Uuid = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let carried = CarriedNotice {
            id,
            event: "{}".into(),
        };
        assert_recorded(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/notifications.presenter.v1.json"
            ),
            &PresentNotices {
                window: id,
                idle_ms: 300,
                preferences: Some("{}".into()),
                posted: vec![id],
                declined: vec![id],
            },
            &PresentNoticesReply {
                notices: vec![carried.clone()],
            },
        );
        assert_recorded(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/notifications.device.v1.json"
            ),
            &ShowDeviceNotices {
                device: "build-host".into(),
                window: "device-0123456789abcdef".into(),
                notices: vec![carried],
                posted: vec![id],
            },
            &ShowDeviceNoticesReply {
                problem: Some("no desktop".into()),
                declined: vec![id],
            },
        );
        assert_recorded(
            include_str!(
                "../../../tests/fixtures/wire-formats/capabilities/notifications.attended.v1.json"
            ),
            &AttendedSide {
                used: Some(WindowUsed {
                    window: "main".into(),
                    ms_ago: 300,
                }),
            },
            &AttendedSideReply {
                side: Some(crate::notifications::Side::Away),
            },
        );
    }

    #[test]
    fn a_carried_notice_keeps_its_event_and_drops_one_this_end_cannot_read() {
        let notice = crate::notifications::Notice {
            id: uuid::Uuid::new_v4(),
            event: crate::notifications::Event {
                target: crate::notifications::Target::Session(TerminalId::new()),
                source_session: None,
                provider: Some(crate::agent::Provider::Codex),
                directory: Some("/srv/project".into()),
                destination: None,
                evidence: crate::notifications::Evidence {
                    key: "turn".into(),
                    kind: crate::notifications::Kind::Succeeded,
                },
                content: None,
            },
            delivered: false,
            acknowledged: false,
            window: None,
        };
        let carried = CarriedNotice::new(&notice).unwrap();
        assert_eq!(carried.event(), Some(notice.event));
        for event in [
            carried.event.replace("Succeeded", "FromTheFuture"),
            carried.event.replace("turn", &"k".repeat(2000)),
            "x".repeat(MAX_CARRIED_EVENT_BYTES + 1),
        ] {
            assert_eq!(
                CarriedNotice {
                    id: carried.id,
                    event
                }
                .event(),
                None
            );
        }
    }

    #[test]
    fn phone_access_frames_match_the_recording() {
        use crate::mobile::access::{Ability, Allowed, AllowedPhone, Claim, Reply, Request};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/mobile.phone_access.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        // Fixed at the baseline this feature was introduced beside.
        let version = 319;
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let phone = || "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg".to_owned();
        // As recorded, whatever pairing asks about since.
        let starting = || -> Allowed { [Ability::StartWork].into_iter().collect() };
        let requests = [
            Request::List,
            Request::Allow {
                phone: phone(),
                allowed: starting(),
            },
            Request::Remove { phone: phone() },
            Request::Connect {
                claim: Claim::Phone(phone()),
            },
            Request::Connect {
                claim: Claim::Unnamed(Allowed::follow()),
            },
        ];
        let replies = [
            Reply::Phones(vec![AllowedPhone {
                phone: phone(),
                allowed: Allowed::follow(),
            }]),
            Reply::Recorded,
            Reply::Connected(starting()),
        ];
        let recording = serde_json::json!({
            "feature": feature.name(),
            "requests": requests.iter().map(|request| {
                frame(NamedEnvelope::new(version, 42, proof.clone(), feature, request).unwrap())
            }).collect::<Vec<_>>(),
            "responses": replies.iter().map(|reply| {
                frame(NamedEnvelope::new(version, 42, proof.clone(), feature, reply).unwrap())
            }).collect::<Vec<_>>(),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recording, recorded);
    }

    #[test]
    fn project_trust_frames_for_an_older_window_match_the_recording() {
        use crate::device_service::project_trust::{
            self,
            v1::{Answers, InForce, Reply, Request},
        };

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/project.trust.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        // Fixed at the baseline this feature was introduced beside.
        let version = 322;
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests = [
            project_trust::Request::Read,
            project_trust::Request::SetAutomatic(false),
            project_trust::Request::SetProject {
                project: "/work/example".into(),
                trusted: true,
            },
        ]
        .map(Request);
        let replies = [
            Reply::Answers(Answers {
                automatic: true,
                projects: [
                    (
                        "/work/example".to_owned(),
                        InForce {
                            trusted: false,
                            off_with: Some("/work".into()),
                        },
                    ),
                    (
                        "/work/other".to_owned(),
                        InForce {
                            trusted: true,
                            off_with: None,
                        },
                    ),
                ]
                .into(),
            }),
            Reply::Unusable,
        ];
        let recording = serde_json::json!({
            "feature": feature.name(),
            "requests": requests.iter().map(|request| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, request).unwrap())
            }).collect::<Vec<_>>(),
            "responses": replies.iter().map(|reply| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, reply).unwrap())
            }).collect::<Vec<_>>(),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recording, recorded);
    }

    #[test]
    fn project_trust_frames_match_the_recording() {
        use crate::device_service::project_trust::{Answers, InForce, Reply, Request};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/project.trust.v2.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        // Fixed at the baseline this feature was introduced beside.
        let version = 322;
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests = [
            Request::Read,
            Request::SetAutomatic(false),
            Request::SetProject {
                project: "/work/example".into(),
                trusted: true,
            },
        ];
        let replies = [
            Reply::Answers(Answers {
                automatic: true,
                projects: [
                    (
                        "/work/example".to_owned(),
                        InForce {
                            trusted: Some(false),
                            off_with: Some("/work".into()),
                        },
                    ),
                    (
                        "/work/other".to_owned(),
                        InForce {
                            trusted: Some(true),
                            off_with: None,
                        },
                    ),
                    (
                        "/work/unanswered".to_owned(),
                        InForce {
                            trusted: None,
                            off_with: None,
                        },
                    ),
                ]
                .into(),
            }),
            Reply::Unusable,
        ];
        let recording = serde_json::json!({
            "feature": feature.name(),
            "requests": requests.iter().map(|request| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, request).unwrap())
            }).collect::<Vec<_>>(),
            "responses": replies.iter().map(|reply| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, reply).unwrap())
            }).collect::<Vec<_>>(),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recording, recorded);
    }

    #[test]
    fn worktree_cleanup_frames_match_the_recording() {
        use crate::device_service::worktree_cleanup::{Policy, Reply, Request};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/worktree.cleanup.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        // Fixed at the baseline this feature was introduced beside.
        let version = 332;
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests = [
            Request::Read,
            Request::SetEnabled(true),
            Request::SetAfterHours(12),
            Request::Apply {
                enabled: false,
                after_hours: 72,
            },
        ];
        let replies = [
            Reply::Policy(Policy {
                supported: true,
                enabled: true,
                after_hours: 24,
            }),
            Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: 24,
            }),
            Reply::Unusable,
        ];
        let recording = serde_json::json!({
            "feature": feature.name(),
            "requests": requests.iter().map(|request| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, request).unwrap())
            }).collect::<Vec<_>>(),
            "responses": replies.iter().map(|reply| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, reply).unwrap())
            }).collect::<Vec<_>>(),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recording, recorded);
    }

    #[test]
    fn daemon_settings_frames_match_the_recording() {
        use crate::device_service::daemon_settings::{Change, Reply, Request, Settings};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/settings.daemon.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = Request::CAPABILITY;
        // The recording is of this protocol.
        let version = 332;
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let requests = [
            Request::Read,
            Request::Change(Change::NotifyMergedWorktrees(true)),
            Request::Change(Change::ManagedWorktreeDirectory("../trees".into())),
            Request::Change(Change::WorkStaleAfterDays(30)),
            Request::Change(Change::CreditCagentsInCommits(true)),
            Request::Change(Change::SendProblemsBack(false)),
            Request::Change(Change::ResumeSessionsAfterReboot(true)),
        ];
        let settings = Settings {
            notify_merged_worktrees: false,
            managed_worktree_directory: ".worktrees/".into(),
            work_stale_after_days: 7,
            credit_cagents_in_commits: true,
            send_problems_back: true,
            resume_sessions_after_reboot: false,
            outdated_git: None,
        };
        let replies = [
            Reply::Settings(settings.clone()),
            Reply::Settings(Settings {
                outdated_git: Some("2.43".into()),
                ..settings
            }),
            Reply::Unusable,
        ];
        let recording = serde_json::json!({
            "feature": feature.name(),
            "requests": requests.iter().map(|request| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, request).unwrap())
            }).collect::<Vec<_>>(),
            "responses": replies.iter().map(|reply| {
                frame(NamedEnvelope::new(version, 48, proof.clone(), feature, reply).unwrap())
            }).collect::<Vec<_>>(),
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(recording, recorded);
    }

    #[test]
    fn device_worktree_removal_frames_match_the_recording() {
        use crate::device_service::worktree_removal::{
            CheckOutcome, CheckoutIdentity, Reply, Request,
        };

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/device.worktree.removal.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let revision = |inode| {
            serde_json::from_value(serde_json::json!({
                "device": 3, "inode": inode, "changed_seconds": 7, "changed_nanoseconds": 9,
            }))
            .unwrap()
        };
        let identity = CheckoutIdentity {
            checkout_path: "/project/.worktrees/feature".into(),
            checkout_device: 3,
            checkout_inode: 11,
            gitfile: revision(12),
            common_dir: "/project/.git".into(),
            common_device: 3,
            common_inode: 13,
            admin_dir: "/project/.git/worktrees/feature".into(),
            admin_device: 3,
            admin_inode: 14,
            admin_gitdir: revision(15),
        };
        let feature = Request::CAPABILITY;
        let check = Request::Check {
            root: "/project".into(),
            name: "feature".into(),
        };
        let remove = Request::Remove {
            root: "/project".into(),
            name: "feature".into(),
            expected: identity.clone(),
            close_sessions: true,
        };
        for other in [&check, &remove] {
            let framed = NamedEnvelope::new(318, 46, proof.clone(), feature, other).unwrap();
            assert_eq!(framed.decode_payload::<Request>().unwrap(), *other);
        }
        let checked = Reply::Checked(CheckOutcome::Removable(identity));
        for other in [
            &checked,
            &Reply::Checked(CheckOutcome::Refused("dirty".into())),
            &Reply::Removed,
        ] {
            let framed = NamedEnvelope::new(318, 46, proof.clone(), feature, other).unwrap();
            assert_eq!(framed.decode_payload::<Reply>().unwrap(), *other);
        }
        let request = NamedEnvelope::new(318, 46, proof.clone(), feature, &remove).unwrap();
        let response = NamedEnvelope::new(318, 46, proof, feature, &checked).unwrap();
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn worktree_deletion_frames_match_the_recording() {
        use crate::worktree_deletion::{
            Confirmed, Content, Deleted, Reply, Request, Review, Session, SessionKind,
        };

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities/worktree.deletion.v1.json");
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let session = Session {
            id: TerminalId::from_uuid(uuid::Uuid::from_u128(7)),
            kind: SessionKind::Chat,
            working: true,
        };
        let snapshot = crate::worktree_content::Snapshot {
            refname: "refs/cagents/snapshots/1-0123456789ab".into(),
            oid: "0".repeat(40),
        };
        let inspection = crate::worktree_content::Inspection {
            path: "/project/.worktrees/feature".into(),
            branch: Some("feature".into()),
            head: Some("1".repeat(40)),
            verdict: crate::worktree_content::Verdict::Unsaved {
                uncommitted: true,
                unreachable: false,
                beyond_snapshot: true,
            },
            landed_in: None,
            staged: 1,
            modified: 2,
            untracked: 3,
            untracked_bytes: 4,
            filtered: vec!["notes.ipynb".into()],
            nested: vec!["vendor/".into()],
            ignored: vec![crate::worktree_content::IgnoredEntry {
                path: ".env".into(),
                directory: false,
            }],
            ignored_total: 1,
            token: Some("token".into()),
        };
        let feature = Request::CAPABILITY;
        let review = Request::Review {
            repository: "/project".into(),
            path: "/project/.worktrees/feature".into(),
        };
        let delete = Request::Delete(Box::new(Confirmed {
            repository: "/project".into(),
            path: "/project/.worktrees/feature".into(),
            token: "token".into(),
            sessions: vec![session],
            discard: true,
            delete_branch: false,
        }));
        let reviewed = |content| {
            Reply::Reviewed(Box::new(Review {
                content,
                merged_pull_request: Some(12),
                unpushed: Some(2),
                sessions: vec![session],
            }))
        };
        let inspected = reviewed(Content::Inspected(inspection));
        let missing = reviewed(Content::Missing {
            branch: None,
            token: "missing".into(),
        });
        let changed = Reply::Changed {
            reason: "changed".into(),
        };
        let deleted = Reply::Deleted(Box::new(Deleted {
            worktree: Some(crate::worktree_cleanup::RemovedWorktree {
                common_dir: "/project/.git".into(),
                admin_dir: "/project/.git/worktrees/feature".into(),
                path: "/project/.worktrees/feature".into(),
                branch: Some("refs/heads/feature".into()),
            }),
            snapshot: Some(snapshot),
            deleted_branch: None,
            branch_error: Some("kept".into()),
        }));
        let mut frames = serde_json::Map::new();
        frames.insert("feature".into(), feature.name().into());
        for request in [&review, &delete] {
            let framed = NamedEnvelope::new(319, 47, proof.clone(), feature, request).unwrap();
            assert_eq!(framed.decode_payload::<Request>().unwrap(), *request);
        }
        for reply in [&inspected, &missing, &changed, &deleted] {
            let framed = NamedEnvelope::new(319, 47, proof.clone(), feature, reply).unwrap();
            assert_eq!(framed.decode_payload::<Reply>().unwrap(), *reply);
        }
        let request = NamedEnvelope::new(319, 47, proof.clone(), feature, &delete).unwrap();
        let response = NamedEnvelope::new(319, 47, proof, feature, &inspected).unwrap();
        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            frames.insert(name.into(), hex(&bytes).into());
        }
        let current = serde_json::Value::Object(frames);
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn a_review_of_a_disconnected_worktree_matches_its_recording() {
        use crate::worktree_deletion::{Content, Reply, Request, Review};

        let request = Request::Review {
            repository: "/project".into(),
            path: "/project/.worktrees/feature".into(),
        };
        let reply = Reply::Reviewed(Box::new(Review {
            content: Content::Disconnected {
                branch: Some("feature".into()),
                token: "missing".into(),
            },
            merged_pull_request: None,
            unpushed: Some(2),
            sessions: Vec::new(),
        }));
        exchange_matches_the_recording_of(Capability::WorktreeDisconnected, 330, &request, &reply);
    }

    #[test]
    fn a_review_that_names_discards_matches_its_recording() {
        use crate::{
            worktree_content::{Inspection, Verdict},
            worktree_deletion::{Content, Reply, Request, Review},
        };

        let request = Request::Review {
            repository: "/project".into(),
            path: "/project/.worktrees/feature".into(),
        };
        let content = Content::WithDiscards {
            inspection: Inspection {
                path: "/project/.worktrees/feature".into(),
                branch: Some("feature".into()),
                head: Some("1".repeat(40)),
                verdict: Verdict::CommitsKept,
                landed_in: None,
                staged: 0,
                modified: 0,
                untracked: 0,
                untracked_bytes: 0,
                filtered: Vec::new(),
                nested: Vec::new(),
                ignored: Vec::new(),
                ignored_total: 0,
                token: Some("token".into()),
            },
            discarded: "discarded".into(),
        };
        let reply = Reply::Reviewed(Box::new(Review {
            content,
            merged_pull_request: None,
            unpushed: Some(2),
            sessions: Vec::new(),
        }));
        exchange_matches_the_recording_of(Capability::WorktreeDiscards, 330, &request, &reply);
    }

    #[test]
    fn worktree_restore_frames_match_the_recording() {
        let request = crate::work::Restore {
            project: "/project".into(),
            snapshot: "refs/cagents/snapshots/1-0123456789ab".into(),
        };
        let reply = crate::work::Restored {
            path: "/project/.worktrees/feature".into(),
            branch: Some("feature".into()),
            note: Some("moved".into()),
        };
        exchange_matches_its_recording(329, &request, &reply);
    }

    #[test]
    fn worktree_removal_blocker_frames_match_the_recording() {
        let request = crate::work::RemovalBlocker {
            scope: crate::work::Scope::Project("/project".into()),
            item: "/project/.worktrees/feature".into(),
        };
        let reply = Some(String::from("blocked"));
        exchange_matches_its_recording(332, &request, &reply);
    }

    #[test]
    fn agent_slots_frames_match_the_recording() {
        let request = AgentSlots {
            authority: crate::agent_execution::Authority::default(),
        };
        let reply = AgentSlotsReply(crate::agent_execution::concurrency::SlotOccupancy {
            running: 4,
            limit: 4,
            interrupted: 3,
            your_interrupted: 1,
        });
        exchange_matches_its_recording(332, &request, &reply);
    }

    #[test]
    fn command_json_frames_match_the_recording() {
        let command = uuid::Uuid::from_u128(1);
        let request = CommandJson {
            authority: crate::agent_execution::Authority::default(),
            operation: crate::commands::Request::History {
                command,
                before: None,
                limit: 25,
            },
        };
        let reply = CommandJsonReply(crate::commands::Response::History(vec![
            crate::commands::RunSummary {
                id: crate::model::RunId::from_uuid(uuid::Uuid::from_u128(2)),
                agent: crate::model::AgentId::from_uuid(uuid::Uuid::from_u128(3)),
                provenance: crate::commands::CommandRun {
                    command,
                    revision: 1,
                    hook: None,
                    cause_chain: Default::default(),
                },
                origin: crate::agent_execution::Origin::User,
                subject: None,
                input: None,
                project: std::path::PathBuf::from("/work/app"),
                session: crate::commands::Session::Foreground,
                routing: None,
                accepted_ms: 1000,
                state: crate::agent_execution::State::Accepted,
                waits: Some(crate::commands::RunWait::Slot),
                slots: Some(crate::agent_execution::concurrency::SlotOccupancy {
                    running: 4,
                    limit: 4,
                    interrupted: 3,
                    your_interrupted: 1,
                }),
                unlisted: None,
            },
        ]));
        exchange_matches_its_recording(332, &request, &reply);
    }

    #[test]
    fn worktree_clearing_frames_match_the_recording() {
        use crate::work::{ClearingPlan, PlanClearing, RemovalPlan, Scope};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/worktree.clearing.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let request = PlanClearing {
            scope: Scope::Project("/project".into()),
            item: "/project/.worktrees/feature".into(),
        };
        let reply = ClearingPlan {
            plan: RemovalPlan {
                project: "/project".into(),
                project_name: "project".into(),
                item: "feature".into(),
                inspection: crate::worktree_content::Inspection {
                    path: "/project/.worktrees/feature".into(),
                    branch: Some("feature".into()),
                    head: Some("1".repeat(40)),
                    verdict: crate::worktree_content::Verdict::Landed,
                    landed_in: Some("main".into()),
                    staged: 0,
                    modified: 0,
                    untracked: 0,
                    untracked_bytes: 0,
                    filtered: Vec::new(),
                    nested: Vec::new(),
                    ignored: vec![crate::worktree_content::IgnoredEntry {
                        path: ".env".into(),
                        directory: false,
                    }],
                    ignored_total: 1,
                    token: Some("token".into()),
                },
                merged_pull_request: Some(12),
            },
            stays: Some("kept".into()),
        };
        let feature = PlanClearing::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let request = NamedEnvelope::new(319, 47, proof.clone(), feature, request).unwrap();
        let response = NamedEnvelope::new(319, 47, proof, feature, reply).unwrap();
        for (name, envelope) in [("request", request), ("response", response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }
    }

    /// What a device window and the device's daemon say to each other about
    /// worktrees and files.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn device_work_frames_match_the_recordings() {
        use crate::{file_search, file_watch, worktree_creation};

        json_exchanges_match_their_recording(
            WorktreeCreation,
            &[
                r#"{"Project":{"repository":"/project"}}"#,
                r#"{"Branches":{"repository":"/project"}}"#,
                r#"{"Compare":{"repository":"/project","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","with":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
                r#"{"Resolve":{"input":{"repository":"/project","input":"feature","base":"main","managed_directory":".worktrees","destination":"","operation_id":"00000000-0000-0000-0000-000000000007"},"consent":null}}"#,
                r#"{"Start":{"request":{"repository":"/project","managed_root":"/project/.worktrees","managed_ignore_root":"/project/.worktrees","destination":"/project/.worktrees/feature","branch":"feature","base":{"kind":"local_branch","value":"main"},"track":false,"operation_id":"00000000-0000-0000-0000-000000000007","setup_intent":null},"consent":null}}"#,
                r#"{"Follow":{"operation":"00000000-0000-0000-0000-000000000007","seen":"RunningGit"}}"#,
                r#"{"Cancel":{"operation":"00000000-0000-0000-0000-000000000007"}}"#,
                r#"{"Operations":{"settled":true}}"#,
            ],
            |text| worktree_creation::Request::decode(text)?.encode(),
            &[
                r#"{"Project":{"managed_directory":".worktrees","setup":{"Ok":null}}}"#,
                r#"{"Branches":{"directory":"/project","refs":{"local":[{"name":"refs/heads/main","oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","upstream":"refs/remotes/origin/main","head":true}],"remote":[{"name":"refs/remotes/origin/main","oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","remote":"origin","branch":"main"}],"remote_heads":[{"remote":"origin","target":"refs/remotes/origin/main"}]},"remotes":[{"name":"origin","fetch_url":null,"push_url":null}],"default_base":{"kind":"remote_ref","value":"refs/remotes/origin/main"},"in_use":["main"]}}"#,
                r#"{"Compared":{"ahead":0,"behind":2}}"#,
                r#""Trusted""#,
                r#"{"Resolved":{"Err":{"Other":"No such branch."}}}"#,
                r#"{"Progress":{"Running":"RunningGit"}}"#,
                r#"{"Progress":"Unknown"}"#,
                r#"{"Operations":[{"Finished":{"report":{"operation_id":"00000000-0000-0000-0000-000000000007","generation":1,"request":null,"state":"created","outcome":null,"detail":"created","created_at_unix_ms":5},"setup_waits":true}}]}"#,
            ],
            |text| worktree_creation::Reply::decode(text)?.encode(),
        );
        json_exchanges_match_their_recording(
            WatchFiles,
            &[
                r#"{"targets":[{"target":{"File":"/project/notes.md"},"seen":null},{"target":{"Folder":"/project"},"seen":{"At":"1"}},{"target":{"Checkout":"/project"},"seen":{"Unwatched":"too large"}}],"hold_seconds":120}"#,
            ],
            |text| file_watch::Request::decode(text)?.encode(),
            &[r#"{"observed":[{"At":"2"},"Waiting",{"Unwatched":"too large"}]}"#],
            |text| file_watch::Reply::decode(text)?.encode(),
        );
        json_exchanges_match_their_recording(
            SearchFiles,
            &[r#"{"Names":{"root":"/project","query":"plan","limit":200}}"#],
            |text| file_search::Request::decode(text)?.encode(),
            &[
                r#"{"Names":{"paths":["src/plan.rs"],"hidden":3,"coverage":{"stopped":{"Entries":50000},"skipped_folders":false}}}"#,
            ],
            |text| file_search::Reply::decode(text)?.encode(),
        );
    }

    /// Frames each of an operation's JSON requests and replies, which are
    /// read and written again first: a type that no longer reads or writes
    /// what a released cagents does fails here.
    #[cfg(any(feature = "ui", feature = "host"))]
    fn json_exchanges_match_their_recording<R: Operation<Reply = String>>(
        operation: fn(String) -> R,
        requests: &[&str],
        rewrite_request: fn(&str) -> Result<String, String>,
        replies: &[&str],
        rewrite_reply: fn(&str) -> Result<String, String>,
    ) {
        let feature = R::CAPABILITY;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wire-formats/capabilities")
            .join(format!("{}.json", feature.name()));
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let frame = |envelope: NamedEnvelope| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            hex(&bytes)
        };
        let mut framed_requests = Vec::new();
        for text in requests {
            assert_eq!(rewrite_request(text).as_deref(), Ok(*text));
            let request = operation((*text).to_owned());
            framed_requests.push(frame(
                NamedEnvelope::new(322, 48, proof.clone(), feature, &request).unwrap(),
            ));
        }
        let mut framed_replies = Vec::new();
        for text in replies {
            assert_eq!(rewrite_reply(text).as_deref(), Ok(*text));
            framed_replies.push(frame(
                NamedEnvelope::new(322, 48, proof.clone(), feature, text).unwrap(),
            ));
        }
        let current = serde_json::json!({
            "feature": feature.name(),
            "requests": framed_requests,
            "responses": framed_replies,
        });
        if std::env::var_os("CAGENTS_RECORD_WIRE_FORMAT").is_some() {
            let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current, recorded);
    }

    #[test]
    fn named_operations_withhold_newer_providers_from_older_peers_and_keep_them_for_current_peers()
    {
        use crate::agent::{Activity, ActivityState, Provider};
        use crate::terminal_ipc::{BACKGROUND_WORK, MISTRAL_VIBE, OPENCODE, PROTOCOL_VERSION};

        let proof = HostSessionProof {
            host_session_id: "named-provider".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        for (provider, introduced, account, program) in [
            (Provider::OpenCode, OPENCODE, "opencode/system", "opencode"),
            (Provider::Vibe, MISTRAL_VIBE, "vibe/system", "vibe"),
        ] {
            let route = ChatAccountRoute {
                chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
                provider,
                repository: Some("/repo".into()),
                preferred: account.parse().unwrap(),
                model: None,
                reasoning_effort: None,
            };
            assert!(
                NamedEnvelope::new(
                    introduced - 1,
                    1,
                    proof.clone(),
                    ChatAccountRoute::CAPABILITY,
                    &route,
                )
                .is_err(),
                "older peers must not receive {provider:?} in a named operation"
            );
            let current = NamedEnvelope::new(
                PROTOCOL_VERSION,
                1,
                proof.clone(),
                ChatAccountRoute::CAPABILITY,
                &route,
            )
            .unwrap();
            assert_eq!(current.decode_payload::<ChatAccountRoute>().unwrap(), route);

            // Fixed-layout `Recorded<T, PROTOCOL>` replies still allow newer
            // providers for current peers while withholding them from older peers.
            let recorded = Recorded::<ChatAccountRoute, BACKGROUND_WORK>(route.clone());
            assert!(
                NamedEnvelope::new(
                    introduced - 1,
                    2,
                    proof.clone(),
                    SessionListingV2::CAPABILITY,
                    &recorded,
                )
                .is_err()
            );
            let current_recorded = NamedEnvelope::new(
                PROTOCOL_VERSION,
                2,
                proof.clone(),
                SessionListingV2::CAPABILITY,
                &recorded,
            )
            .unwrap();
            assert_eq!(
                current_recorded
                    .decode_payload::<Recorded<ChatAccountRoute, BACKGROUND_WORK>>()
                    .unwrap()
                    .0,
                route
            );

            // Optional provider-bearing fields marked `absent_where_unknown`
            // encode as absent for older peers on named operations too.
            let launch = crate::model::LaunchRecipe {
                program: program.into(),
                arguments: Vec::new(),
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            let mut terminal = super::super::TerminalDescriptor::relaunchable(
                TerminalId::from_uuid(uuid::Uuid::from_u128(3)),
                launch,
                None,
            );
            terminal.agent_activity = Some(Activity::new(provider, ActivityState::Working));
            let reply = AttachCheckedTerminalReply {
                terminal: terminal.clone(),
                worker: uuid::Uuid::from_u128(4),
            };
            let older_frame = NamedEnvelope::new(
                introduced - 1,
                3,
                proof.clone(),
                AttachCheckedTerminal::CAPABILITY,
                &reply,
            )
            .unwrap();
            assert_eq!(
                older_frame
                    .decode_payload::<AttachCheckedTerminalReply>()
                    .unwrap()
                    .terminal
                    .agent_activity,
                None
            );
            let current_frame = NamedEnvelope::new(
                PROTOCOL_VERSION,
                3,
                proof.clone(),
                AttachCheckedTerminal::CAPABILITY,
                &reply,
            )
            .unwrap();
            assert_eq!(
                current_frame
                    .decode_payload::<AttachCheckedTerminalReply>()
                    .unwrap()
                    .terminal
                    .agent_activity,
                terminal.agent_activity
            );
        }
    }

    /// A report lists every provider there is. A client from before one of
    /// them is sent the others, in the binary layout and in the JSON text that
    /// some replies carry alike.
    #[test]
    fn named_reports_leave_out_providers_the_client_predates() {
        use crate::{
            account::info::{AccountInfo, Report as Accounts},
            agent::Provider,
            model_catalog::{ProviderModels, Report as Models},
            terminal_ipc::{OPENCODE, PROTOCOL_VERSION},
        };

        let proof = HostSessionProof {
            host_session_id: "named-reports".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let accounts = AccountReportReply(Accounts {
            sampled_at: 1,
            caller: None,
            accounts: Provider::ALL
                .into_iter()
                .map(|provider| AccountInfo {
                    id: crate::account::Account::system(provider).id(),
                    provider,
                    label: None,
                    registered_identity: None,
                    observed_identity: None,
                    identity_conflict: false,
                    selected_by_caller: false,
                    default_for_new_chats: true,
                    archived: false,
                    usage: None,
                    remaining: Vec::new(),
                    credits: None,
                    credits_remaining_fraction: None,
                    credits_remaining: None,
                    age_ms: None,
                    stale: false,
                    detail: None,
                })
                .collect(),
            diagnostics: Vec::new(),
        });
        let models = ModelCatalogReply(Models {
            sampled_at: 1,
            providers: Provider::ALL
                .into_iter()
                .map(|provider| ProviderModels {
                    provider,
                    installed: true,
                    accounts: 1,
                    available_accounts: 1,
                    observed_at: None,
                    default_model: None,
                    models: Vec::new(),
                })
                .collect(),
            diagnostics: Vec::new(),
        });
        for protocol in [OPENCODE - 1, PROTOCOL_VERSION] {
            let known: Vec<_> = Provider::ALL
                .into_iter()
                .filter(|provider| {
                    protocol == PROTOCOL_VERSION
                        || !matches!(provider, Provider::OpenCode | Provider::Vibe)
                })
                .collect();
            let listed: AccountReportReply = NamedEnvelope::new(
                protocol,
                1,
                proof.clone(),
                AccountReport::CAPABILITY,
                &accounts,
            )
            .unwrap()
            .decode_payload()
            .unwrap();
            assert_eq!(
                listed
                    .0
                    .accounts
                    .iter()
                    .map(|account| account.provider)
                    .collect::<Vec<_>>(),
                known
            );
            let listed: ModelCatalogReply = NamedEnvelope::new(
                protocol,
                2,
                proof.clone(),
                ModelCatalog::CAPABILITY,
                &models,
            )
            .unwrap()
            .decode_payload()
            .unwrap();
            assert_eq!(
                listed
                    .0
                    .providers
                    .iter()
                    .map(|models| models.provider)
                    .collect::<Vec<_>>(),
                known
            );
        }
    }
}
