//! Authenticated retained Claude helper and bounded attachment transport.
use super::super::{
    ALREADY_TAKEN, IDLE_CLOSE_CHANGED, IDLE_CLOSE_UNREADY, IdleClose, IdleCloseOutcome,
    LocalHandle, QueueRefusal, Rejection, RetainedObserver, Unread, Update,
};
pub use super::final_snapshot::{RetirementInspection, VerifiedRetirement};
use super::journal::Journal;
use super::journal::{ContinuityLoss, InputIdentity, InputReceipt, InputState, OutboxEntry};
use super::{
    MAX_FRAME, deadline_io, final_snapshot, journal,
    reading::{self, Reading},
};
use crate::{
    agent::{ActivityState, background::Background},
    agent_execution::{
        mailbox::{Recognizer, RetainedRecognition, Seal},
        permission::{Ceiling, Confinement, Restriction},
    },
    chat::{
        self, Command, Snapshot,
        protocol::{ExecutionContext, ProcessSpec, TransportSpec},
    },
    daemon::{
        child_events::ChildEvents,
        holder_registry::{self as registry, Kind, Process, Record},
        owned_children::DetachedWork,
    },
    model::HostSessionProof,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Command as ChildCommand, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[path = "startup_observation.rs"]
pub mod startup_observation;

mod commands;
mod saved;
pub use commands::RetirementUnconfirmed;
mod server;
use server::Server;
mod wire;
pub(crate) use wire::run_helper_if_requested;
use wire::*;

const ARGUMENT: &str = "--cagents-native-actor";
pub(super) const PROTOCOL: u32 = chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL;

pub use crate::chat::{requires_uuid_session_id, supports_retained_json_lines};

/// The installed native-continuity capability reported for a retained helper
/// hosting `provider`.
pub fn retained_continuity(provider: crate::agent::Provider) -> chat::NativeContinuity {
    if supports_retained_json_lines(provider) {
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
    } else {
        chat::NativeContinuity::ReconnectOnly
    }
}

const CAPABILITY: &str = registry::RETAINED_CLAUDE_CAPABILITY;
const STARTUP_EXIT_CAPABILITY: &str = "retained-actor-startup-exit";
#[cfg(target_os = "macos")]
const SCOPED_CLOSE: &str = "retained-close-scope-1";
const PROVIDER_RETIREMENT: &str = "retained-provider-retirement-1";
/// The key of the `close` argument that says who closed the chat, so the
/// helper's actor can attribute the turn the close stops. A helper from a
/// version without it reads only the arguments it knows, and still draws
/// the marker that says the person stopped the turn.
pub(super) const CLOSE_CAUSE: &str = "stopped_by";
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a helper that hung up has to turn out dead. One killed closes its
/// sockets moments before it exits; one still running gave this attachment up.
const HELPER_EXIT: Duration = Duration::from_secs(2);
/// Explicit close waits for the provider to acknowledge interruption and exit,
/// then allows time for the helper to reap orphans and publish the final state.
const CLOSE_TIMEOUT: Duration = chat::INTERRUPT_TIMEOUT
    .saturating_add(chat::TERMINATE_GRACE)
    .saturating_add(Duration::from_secs(8));
/// How often the serve loop checks admitted inputs for completion.
const INPUT_COMPLETION_POLL: Duration = Duration::from_millis(20);
/// How long a caller waits for an input's acknowledgement before reporting
/// its outcome as unknown.
const ACKNOWLEDGEMENT_WAIT: Duration = Duration::from_secs(10);
/// Delay before the second retransmission of an input whose `input` call
/// failed. Later delays double, up to `TIMEOUT`.
const RETRANSMIT_DELAY: Duration = Duration::from_millis(100);
/// How long before its caller stops waiting an unconfirmed input is settled,
/// so a caller still waiting hears the outcome.
const SETTLE_MARGIN: Duration = Duration::from_secs(1);
/// How many times the helper may refuse to settle an unconfirmed input for
/// now, as a busy or full journal does, before new input stops waiting on it.
/// Retries back off to `TIMEOUT`, so this spans up to about a minute. The
/// helper is still asked afterwards, every `OVERDUE_RETRY`, since nothing
/// later reaches it in order until it settles the input. A refusal its
/// journal gives for good ends the asking at once.
const SETTLE_ATTEMPTS: u32 = 12;
/// How long new input waits on a helper that does not answer requests to
/// settle an unconfirmed input. Missed answers are not counted toward
/// `SETTLE_ATTEMPTS`, as the helper may return and settle it, but a helper
/// that is alive and never answers in time, such as one wedged on its
/// journal, would otherwise fence input for good. After this, new input is
/// refused at once while the helper is still asked, backing off to
/// `OVERDUE_RETRY` between requests.
const SETTLE_LIMIT: Duration = Duration::from_secs(120);
/// The longest wait between requests to settle an input once new input no
/// longer waits for it. Each request can occupy the helper, and this pump, for up to
/// `TIMEOUT`, so a slow helper is not kept from serving state meanwhile.
const OVERDUE_RETRY: Duration = Duration::from_secs(60);
/// How long a transcript or changed-files read may take, including retries.
/// The requesting connection waits outside the daemon's control gate.
/// A timed-out transcript read schedules another attempt (see [`PRESENTATION_RETRY`]).
const READ_WAIT: Duration = TIMEOUT;
/// How long the helper may go without answering for its state before the
/// reader is asked to read, so a reader showing what the helper last
/// published learns that it no longer answers.
const STATE_SILENCE: Duration = Duration::from_secs(10);
/// How long after a read failed while the helper was alive the reader is
/// asked to read again, so a failure clears once the helper answers.
const PRESENTATION_RETRY: Duration = Duration::from_secs(3);
// These reach the person through the chat pane, attached to a message, a
// model choice or a stop. They say what happened to it and what to do; the
// helper's own reasons stay in the logs.
use crate::chat::failure::delivery::{
    CLOSING_INPUT, CROWDED_INPUT, DAMAGED_INPUT, DISCONTINUOUS_INPUT, HANDOVER_INPUT,
    OVERSIZED_INPUT, RECONNECTING_INPUT, RETIRING_INPUT, STOPPED_INPUT, UNACKNOWLEDGED_ANSWER,
    UNACKNOWLEDGED_INPUT, UNACKNOWLEDGED_STOP, UNAVAILABLE_INPUT, UNCONFIRMED_INPUT,
    UNRESOLVABLE_INPUT, UNSETTLEABLE_INPUT, UNSETTLED_INPUT, UNSUPPORTED_INPUT,
};
/// The outcome of an admitted input the actor's queue would not take.
fn unrun_input_outcome(refusal: QueueRefusal) -> &'static str {
    match refusal {
        QueueRefusal::Closed => CLOSING_INPUT,
        QueueRefusal::Full => CROWDED_INPUT,
    }
}
/// A helper's answer to a request it does not implement, such as an older
/// helper asked to settle an input.
const UNKNOWN_METHOD: &str = "Unknown retained actor method/version";
fn courier_entry(steer: bool) -> super::super::CourierEntry {
    if steer {
        super::super::CourierEntry::Steer
    } else {
        super::super::CourierEntry::Prompt
    }
}
pub(super) fn payload_digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

/// A stop's cause, where it is one this version knows: a later daemon's
/// still stops the turn, as no one's.
fn known_stop_cause<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<chat::StopCause>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .and_then(|cause| serde_json::from_value(cause).ok()))
}

#[derive(Serialize, Deserialize)]
enum InputPayload {
    /// `steer` asks the courier's prompt into the running turn instead; a
    /// helper that does not publish [`Resident::steers_courier`] is never
    /// asked, and omitting it keeps the frame an older helper reads.
    IdlePrompt {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    IdleCompact,
    TrackedCompact(uuid::Uuid),
    SendLimitHeldQueueNow,
    Command {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
        /// See [`super::super::ActorCommand::Provider`]. The daemon checks
        /// the request before it sends this, and the helper checks it again.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        by_agent: bool,
    },
    Mailbox {
        run: Option<crate::model::RunId>,
        text: String,
        // Older resident helpers still use this to verify their live echo.
        evidence: crate::agent_execution::mailbox::FrameEvidence,
        /// As for [`InputPayload::IdlePrompt`]; never with a run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    /// `by_owner` says someone asked for it; a helper that predates it stops
    /// the turn and leaves the queue as it did. `by` says who; a helper that
    /// predates it passes over it and draws the marker it always drew, which
    /// says the person stopped the turn. One a later version names is no one.
    Interrupt {
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        by_owner: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "known_stop_cause"
        )]
        by: Option<chat::StopCause>,
    },
    /// Stops the parent turn with this [`CloseObservation::turn_generation`],
    /// and nothing once another began. Only a helper that publishes
    /// [`Resident::stops_one_turn`] is sent it.
    InterruptTurn {
        generation: u64,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "known_stop_cause"
        )]
        by: Option<chat::StopCause>,
    },
    /// Stops one task left running. Only a helper that publishes
    /// [`Resident::stops_one_task`] is sent it.
    StopTask(String),
    /// Starts a conversation from before the reader's message `item`. Only a
    /// helper that publishes [`Resident::branches_before`] is sent it.
    BranchBefore {
        item: String,
        name: String,
    },
    /// An answer given in the person's place. A helper that predates it
    /// refuses it as unsupported, which leaves the request for the person.
    Reviewed(Box<chat::ReviewedAnswer>),
    /// A row the daemon adds to the conversation, which starts no work. A
    /// helper that predates it refuses it as unsupported and goes without.
    Note(Box<chat::Item>),
    /// The person's answer from outside the conversation. A helper that
    /// predates it refuses it as unsupported, which leaves the request
    /// for them to answer in the conversation.
    Pending(Box<chat::PendingAnswer>),
    /// `input`, unless the helper already took one under any of these names.
    /// A daemon can stop once the helper has an input and before it noted
    /// that; the next one then gives it again under the same names, and it
    /// still runs once. Only a helper that publishes
    /// [`Resident::takes_once`] is sent it.
    Once {
        names: Vec<String>,
        input: Box<InputPayload>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorIdentity {
    pub instance: uuid::Uuid,
    pub record: Record,
}
/// Immutable retirement evidence, never current account read/delete authority.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetirementReceipt {
    /// Legacy private receipts always projected installed capability.
    #[serde(default = "legacy_installed", skip_serializing_if = "is_installed")]
    pub installed: bool,
    pub identity: ActorIdentity,
    pub proof: HostSessionProof,
    pub source: chat::Session,
    pub previous_sources: Vec<chat::Session>,
    pub launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    pub confirmed_session: Option<String>,
    pub paired_holder: Option<crate::terminal::holder::Record>,
    #[cfg(target_os = "macos")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detached_cleanup_proved: bool,
}
pub(super) fn legacy_installed() -> bool {
    true
}
fn default_true() -> bool {
    true
}
pub(super) fn is_installed(value: &bool) -> bool {
    *value
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CloseObservation {
    pub actor_id: uuid::Uuid,
    pub turn_generation: u64,
    /// As [`Resident::activity`].
    pub activity: crate::agent::ActivityState,
    pub ready: bool,
    pub exited: bool,
    pub completed: bool,
    pub closing: bool,
    pub owns_work: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Resident {
    pub provider_process: Option<Process>,
    pub generation: u64,
    pub session_id: Option<String>,
    pub title: Option<String>,
    /// See [`chat::Snapshot::provider_title_cleared`]. A helper that predates
    /// it reports false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_title_cleared: bool,
    #[serde(default)]
    pub opening_title: Option<chat::OpeningTitle>,
    pub ready: bool,
    pub busy: bool,
    pub waiting: bool,
    pub working: bool,
    /// Never `Background` or `Scheduled`, which a daemon from before them
    /// cannot read, and one can adopt a newer helper: such a conversation is
    /// idle here, or working while anything it was asked for goes on. See
    /// [`Resident::status`].
    pub activity: crate::agent::ActivityState,
    /// What goes on for an agent that does nothing itself, which the state is
    /// told from. A helper that predates it reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<Background>,
    /// Whether that is only a turn scheduled to start by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    scheduled: bool,

    pub usage: chat::Usage,
    pub native_continuity: chat::NativeContinuity,
    pub requests: Vec<chat::Request>,
    /// How the provider reads each pending request; see
    /// [`chat::Snapshot::request_readings`]. A helper that predates it
    /// reports none, so its requests offer nothing in one tap.
    #[serde(default)]
    pub request_readings: BTreeMap<String, chat::RequestReading>,
    /// Unix milliseconds when each pending request was first observed; see
    /// [`chat::Snapshot::request_asked_at`]. A helper that predates it
    /// reports none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_asked_at: BTreeMap<String, u64>,
    /// Whether the helper shows and takes its requests under ids cagents
    /// makes. One that predates them reports false and uses its provider's
    /// own, which the attachment replaces before anyone reads them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binds_requests: bool,
    /// The provider's own id for each request of such a helper, by the id it
    /// is shown under.
    #[serde(skip)]
    raw_requests: BTreeMap<String, String>,
    /// Always empty. The helper words each notice itself, when it records it,
    /// and no daemon has read these; but every released daemon refuses a
    /// reply without the field, and one can adopt a newer helper.
    pub notification_content: Vec<(crate::notifications::Kind, crate::notifications::Content)>,
    prompt_revision: u64,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_parked: bool,
    pub owns_work: bool,
    pub installed: bool,
    pub close: CloseObservation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attention_turn: Option<(u64, u64)>,
    pub idle: bool,
    /// Whether the provider holds messages the person queued, which go
    /// before the courier's. A helper that predates it reports none.
    #[serde(default)]
    pub queued_input: bool,
    /// See [`Handle::limit_held_queue`](super::super::Handle::limit_held_queue).
    /// A helper that predates it reports false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limit_held_queue: bool,
    /// Whether the courier may steer messages into the running turn; see
    /// [`Handle::courier_entry`](super::super::Handle::courier_entry). A
    /// helper that predates it reports false, so it is never asked to.
    #[serde(default)]
    pub steers_courier: bool,
    /// See [`Handle::takes_courier_steers`](super::super::Handle::takes_courier_steers).
    /// A helper that predates it reports false, and gives a message no way
    /// into a turn that answers a run either.
    #[serde(default)]
    pub takes_courier_steers: bool,
    /// Absent on helpers without the idle-checked compaction command.
    #[serde(default)]
    pub compact: Option<bool>,
    pub failure: Option<String>,
    /// When the latest turn finished, in Unix milliseconds. A helper that
    /// predates it reports none.
    #[serde(default)]
    pub finished_at: Option<u64>,
    pub confirmed_session: Option<String>,
    pub background_subagents: Vec<String>,
    pub interrupt_subagents: Vec<String>,
    /// Whether the provider can stop a background subagent on its own; see
    /// [`chat::Capabilities::stop_subagent`]. Legacy protocol-2 helpers ran
    /// Claude only, so absent defaults to `true`.
    #[serde(default = "default_true")]
    pub stop_subagent: bool,
    /// Whether the provider's interrupt also stops background subagents; see
    /// [`chat::Capabilities::interrupt_stops_background`]. Legacy protocol-2
    /// helpers ran Claude only, so absent defaults to `true`.
    #[serde(default = "default_true")]
    pub interrupt_stops_background: bool,
    /// See [`chat::Snapshot::background_tasks`]. A helper that predates it
    /// reports none.
    #[serde(default)]
    pub background_tasks: Option<usize>,
    /// See [`chat::Snapshot::background_commands`]. A helper that predates
    /// it reports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_commands: Vec<String>,
    /// See [`chat::Snapshot::worked_at_exit`]. A helper that predates it
    /// reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worked_at_exit: Option<bool>,
    /// See [`chat::Snapshot::latest`]. Worded once, when it changed, not for
    /// each reply. A helper that predates it knows none.
    #[serde(default)]
    pub latest: Arc<chat::latest::Latest>,
    /// Until when what the provider scheduled may still start a turn; see
    /// [`chat::Schedule::pending_until`]. A helper that predates it reports
    /// none, as does one with nothing scheduled.
    #[serde(default)]
    pub schedule_pending_until: Option<u64>,
    /// What the provider will run by itself, as its outline (see
    /// [`chat::Schedule::outline`]), which every subscriber is told of. A
    /// helper that predates it reports nothing scheduled.
    #[serde(default)]
    pub schedule: chat::Schedule,
    /// Whether cagents keeps the conversation's schedule; see
    /// [`chat::Capabilities::stops_schedule`]. A helper that predates it
    /// reports false, and is sent no schedule.
    #[serde(default)]
    pub stops_schedule: bool,
    /// Whether the current turn (`close.turn_generation`) was started by a
    /// scheduled run ([`chat::Command::RunScheduled`]). A helper that
    /// predates it reports none.
    #[serde(default)]
    pub scheduled_turn: Option<bool>,
    /// See [`chat::Snapshot::turn_outcome`]. A helper that predates it
    /// reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_outcome: Option<crate::notifications::Kind>,
    /// Whether the conversation's own turn is under way, which `busy` also
    /// says of a subagent waiting for a decision. A helper that predates it
    /// reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn: Option<bool>,
    /// Whether the helper can be asked to stop only one turn
    /// ([`InputPayload::InterruptTurn`]). One that predates it reports false,
    /// and is never asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stops_one_turn: bool,
    /// Whether the helper can be asked to stop one task left running
    /// ([`InputPayload::StopTask`]). One that predates it reports false, and
    /// is never asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stops_one_task: bool,
    /// Whether the helper can be asked for a conversation from before one of
    /// the reader's messages ([`InputPayload::BranchBefore`]). One that
    /// predates it reports false, and is never asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub branches_before: bool,
    /// Whether the helper remembers inputs by name and takes each one only
    /// once ([`InputPayload::Once`]). One that predates it reports false, and
    /// is given them without their names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takes_once: bool,
    /// The last confirmed turn known to have ended. A helper that predates
    /// it reports none, so no Stop is held back from its conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_turn: Option<chat::EndedTurn>,
    /// What the running provider process was started to keep to beyond its
    /// mode, which the agents this conversation starts keep to as well. A
    /// helper that predates it reports none of it; see
    /// [`RemoteActor::confinement`].
    #[serde(
        default,
        deserialize_with = "reading::restrictions",
        skip_serializing_if = "Option::is_none"
    )]
    pub delegation_restrictions: Option<Vec<Restriction>>,
    /// Whether that process runs without the sandbox its provider otherwise
    /// keeps, as Muse's does where it allows everything. A helper that
    /// predates it says nothing, and the sandbox counts as on; see
    /// [`RemoteActor::predates_full_access`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_lifted: Option<bool>,
    /// How often the conversation's record changed for a follower that had
    /// read it. A helper that predates it reports none, and serves none.
    #[serde(default)]
    pub record_changes: u64,
    /// Whether the provider can be started again with the permission rules it
    /// runs under, which an Antigravity conversation is only parked with. A
    /// helper that predates it reports false.
    #[serde(default)]
    pub preserves_tool_rules: bool,
    /// What holds the conversation, by name. A helper that predates it
    /// reports none; see [`Resident::work_hold`].
    #[serde(default)]
    work_hold: Option<chat::WorkHold>,
    pub account_reports: Vec<Update>,
    /// The latest answers to side questions, which a poll hands on once.
    /// A helper that predates them reports none.
    #[serde(default)]
    pub side_answers: Vec<chat::SideAnswer>,
    /// How the provider addresses the conversation's subagents. A helper
    /// that predates them reports none.
    #[serde(default)]
    pub agent_addresses: Vec<chat::AgentAddress>,
    #[serde(default)]
    pub active_model: Option<chat::ActiveModel>,
    #[serde(default)]
    pub active_model_revision: u64,
    /// The conversation's prompt cache activity. A helper that predates it
    /// reports none.
    #[serde(default)]
    pub prompt_cache: chat::prompt_cache::Activity,
    next_input: u64,
    acknowledged_input_count: usize,
    /// A helper that can retire unknown outcomes also publishes them here.
    #[serde(default)]
    terminal_input_count: Option<usize>,
    pub continuity_loss: Option<ContinuityLoss>,
    pub retained_runs: Vec<crate::model::RunId>,
    pub outbox_ack: u64,
    pub outbox_latest: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting_attention: Option<super::journal::WaitingAttention>,
    /// Local compatibility evidence from successive authenticated old-helper
    /// publications. A helper never sets this bit.
    #[serde(skip)]
    legacy_waiting_settled: bool,
    /// The proxy found the helper's process gone. A helper never sets it.
    #[serde(skip)]
    pub helper_lost: bool,
    /// The proxy lost its attachment, whether or not the helper lives on, so
    /// nothing here says what the provider does. A helper never sets it.
    #[serde(skip)]
    pub attachment_lost: bool,
    changed: u64,
}
impl Resident {
    /// Shows a helper's requests under ids made for `actor`'s provider
    /// process, when the helper doesn't.
    fn bind_requests(&mut self, actor: uuid::Uuid) {
        if !self.binds_requests {
            let provider = self.provider_name(actor);
            self.raw_requests = super::super::request_ids::bind_published(
                &provider,
                &mut self.requests,
                &mut self.request_readings,
                &mut self.request_asked_at,
            );
        }
    }
    /// As [`Self::bind_requests`], for what the same helper said of its
    /// conversation in a transcript.
    fn bind_snapshot(&self, actor: uuid::Uuid, snapshot: &mut Snapshot) {
        if !self.binds_requests {
            super::super::request_ids::bind_published(
                &self.provider_name(actor),
                &mut snapshot.requests,
                &mut snapshot.request_readings,
                &mut snapshot.request_asked_at,
            );
        }
    }
    fn provider_name(&self, actor: uuid::Uuid) -> String {
        match &self.provider_process {
            Some(process) => format!("{actor}:{}:{}", process.pid, process.start),
            None => actor.to_string(),
        }
    }
    /// The id the helper knows the request shown as `shown` by. One that
    /// binds its requests judges that itself.
    fn helper_request(&self, shown: &str) -> Option<String> {
        if self.binds_requests {
            Some(shown.to_owned())
        } else {
            self.raw_requests.get(shown).cloned()
        }
    }
    /// What the conversation is doing, with what goes on for an agent that
    /// does nothing itself.
    pub(crate) fn status(&self) -> (ActivityState, Option<Background>) {
        let Some(background) = &self.background else {
            return (self.activity, None);
        };
        let state = match self.activity {
            ActivityState::Working => ActivityState::Background,
            ActivityState::Idle if self.scheduled => ActivityState::Scheduled,
            ActivityState::Idle => ActivityState::LeftRunning,
            activity => return (activity, None),
        };
        (state, Some(background.clone()))
    }

    fn completed_without_work(&self) -> bool {
        self.completed && !self.owns_work
    }

    fn legacy_activity_is_settled(&self) -> bool {
        self.waiting_attention.is_none()
            && !self.waiting
            && self.requests.is_empty()
            && matches!(self.activity, ActivityState::Idle | ActivityState::Working)
    }

    fn waiting_state_cursor(&self) -> u64 {
        // A conditional request is otherwise suppressed by an old helper
        // whose settled state has not changed since the first observation.
        if self.legacy_activity_is_settled() && !self.legacy_waiting_settled {
            self.changed ^ (1u64 << 63)
        } else {
            self.changed
        }
    }

    fn has_retirable_inputs(&self) -> bool {
        self.terminal_input_count
            .unwrap_or(self.acknowledged_input_count)
            > 0
    }

    /// What holds the conversation. A helper that predates names reports its
    /// background subagents only as running ones it cannot name; it never
    /// reports one waiting.
    pub(crate) fn work_hold(&self) -> chat::WorkHold {
        self.work_hold.clone().unwrap_or_else(|| chat::WorkHold {
            turn: self.busy || self.waiting || !self.requests.is_empty(),
            subagents: self
                .background_subagents
                .iter()
                .map(|_| chat::HeldSubagent {
                    name: String::new(),
                    waiting: false,
                })
                .collect(),
        })
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ActorInspection {
    pub identity: ActorIdentity,
    pub source: chat::Session,
    pub previous_sources: Vec<chat::Session>,
    pub execution_console: Option<crate::model::LaunchRecipe>,
    pub paired_holder: Option<crate::terminal::holder::Record>,
    #[serde(deserialize_with = "reading::told")]
    pub state: Resident,
    pub launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    pub execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    pub recovery_environment: BTreeMap<String, String>,
}
#[derive(Serialize, Deserialize)]
struct ClosePublication {
    #[serde(deserialize_with = "reading::told")]
    snapshot: Snapshot,
    /// The newest messages, where the window in `snapshot` ends before them.
    /// Absent from an older helper.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reading::newest"
    )]
    newest: Option<final_snapshot::Newest>,
    #[serde(deserialize_with = "reading::told")]
    resident: Resident,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    detached_cleanup_proved: bool,
}
/// Additive private operation: older protocol-2 helpers refuse the method.
/// A retryable generation mismatch must never be inferred from an error string.
#[derive(Serialize, Deserialize)]
enum ConditionalClosePublication {
    Changed,
    Closed(Box<ClosePublication>),
}
#[derive(Serialize, Deserialize)]
struct Startup {
    protocol: u32,
    source: chat::Session,
    /// The launch the adapter was prepared from, where a restored mode,
    /// model or environment differs from the source's.
    #[serde(default)]
    launch: Option<chat::Launch>,
    program: String,
    arguments: Vec<String>,
    /// Claude-only prepared launch identity. `Option<T>` serializes `Some(v)`
    /// identically to `v` in JSON, preserving wire compatibility with older
    /// helpers while letting non-Claude `JsonLines` providers omit it.
    #[serde(default)]
    prepared_identity: Option<chat::protocol::claude::PreparedIdentity>,
    /// What preparing an Antigravity or Muse conversation decided.
    #[serde(default)]
    acp: Option<chat::protocol::acp::Prepared>,
    environment: BTreeMap<String, String>,
    working_directory: PathBuf,
    directory_fd: Option<RawFd>,
    directory_identity: Option<crate::agent_execution::DirectoryIdentity>,
    mailbox_recognition: Option<StartupRecognition>,
    #[serde(default)]
    mailbox_batches: usize,
    provider_directory_observed: bool,
    recovery_environment: BTreeMap<String, String>,
    /// Rows the conversation opens with, which only the daemon could word.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    opening: Vec<chat::Item>,
}

/// The startup payload can change independently of the resident protocol.
/// Before executable pinning, a running daemon could launch the newly
/// installed helper and send just the key, followed by its receipt batches.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StartupRecognition {
    Scoped {
        receipt_lookup_v2: RetainedRecognition,
    },
    Legacy([u8; 32]),
}

impl StartupRecognition {
    fn into_recognizer(
        self,
        control: &UnixStream,
        legacy_batches: usize,
    ) -> Result<Recognizer, String> {
        match self {
            Self::Scoped { receipt_lookup_v2 } => Ok(receipt_lookup_v2.into_recognizer()),
            Self::Legacy(key) => {
                // The old daemon finishes writing these before reading our
                // reply. Drain them without building an in-memory receipt map.
                let deadline = Instant::now() + Duration::from_secs(30);
                for _ in 0..legacy_batches {
                    deadline_io::receive_bytes_until(control, deadline)?;
                }
                Ok(Seal::new(key).recognizer())
            }
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Invocation {
    proof: HostSessionProof,
    epoch: Option<uuid::Uuid>,
    method: String,
    args: Value,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Attached {
    protocol: u32,
    close_only: bool,
    identity: ActorIdentity,
    epoch: uuid::Uuid,
    #[serde(deserialize_with = "reading::told")]
    resident: Resident,
    source: chat::Session,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    recovery_environment: BTreeMap<String, String>,
}
/// What restricts the agents that `source` starts, where its helper predates
/// saying so. Claude Code's sandbox is one of its settings, which its agent
/// can have edited by now; nothing tells it of any other provider.
fn untold_restrictions(source: &chat::Session, resident: &Resident) -> Vec<Restriction> {
    use crate::agent::Provider;
    match source.launch.provider {
        Provider::Claude if resident.delegation_restrictions.is_some() => Vec::new(),
        Provider::Claude => {
            Ceiling::conversation_running_sandbox(Provider::Claude, &source.launch.recipe)
                .into_iter()
                .collect()
        }
        _ => vec![Restriction::UnreadableSettings],
    }
}

#[derive(Clone)]
pub(crate) struct RemoteActor(Arc<Remote>);

pub(in crate::chat::runtime) struct WeakRemote(std::sync::Weak<Remote>);

impl WeakRemote {
    pub(in crate::chat::runtime) fn upgrade(&self) -> Option<RemoteActor> {
        self.0.upgrade().map(RemoteActor)
    }
}
struct Pending {
    identity: InputIdentity,
    payload: Value,
    bytes: usize,
    reply: Option<crossbeam_channel::Sender<Result<(), Rejection>>>,
}
/// The newest input whose delivery is unconfirmed. It fences admission until
/// a helper receipt resolves it.
struct UncertainInput {
    identity: InputIdentity,
    /// When its caller stops waiting and reports the outcome as unknown.
    acknowledgement_deadline: Instant,
    /// Set once the original `input` call has failed.
    retransmit: Option<Retransmit>,
    /// The helper's latest refusal of the input, given without a receipt.
    refusal: Option<String>,
    /// How many requests to settle the input the helper has refused.
    settle_failures: u32,
    /// When the helper was first asked to settle the input.
    settling_since: Option<Instant>,
    /// New input is refused at once rather than waiting for this one: the
    /// helper cannot settle it, or has not answered for `SETTLE_LIMIT`. A
    /// receipt for it still lifts the fence.
    unsettleable: bool,
}
impl UncertainInput {
    /// When the helper is asked to settle the input rather than receive it
    /// again.
    fn settle_at(&self) -> Instant {
        self.acknowledgement_deadline
            .checked_sub(SETTLE_MARGIN)
            .unwrap_or(self.acknowledgement_deadline)
    }
}
struct Retransmit {
    next: Instant,
    delay: Duration,
}
struct Remote {
    close_only: bool,
    source: chat::Session,
    identity: ActorIdentity,
    epoch: uuid::Uuid,
    proof: HostSessionProof,
    socket: PathBuf,
    state: Mutex<Arc<Resident>>,
    publication: Mutex<()>,
    final_snapshot: Mutex<Option<Arc<Snapshot>>>,
    /// The newest messages the helper left, unless they are unknown: the
    /// final snapshot's window can end before them, and readers move it off
    /// them. Set before the snapshot is.
    final_newest: Mutex<Option<Arc<final_snapshot::Newest>>>,
    /// The final snapshot as it was published, where its window ended before
    /// the newest messages: readers move the one above between the two.
    final_left: Mutex<Option<Arc<Snapshot>>>,
    /// Reads the rest of the conversation once its helper ended.
    saved: saved::Saved,
    environment: Mutex<crate::terminal_ipc::ChatExecutionEnvironment>,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    recovery_environment: BTreeMap<String, String>,
    desired_visible: Mutex<Option<bool>>,
    wake: Arc<push::Wake>,
    binary_codec: std::sync::OnceLock<bool>,
    /// Whether the helper gives a reader a window of its own in the daemon's
    /// encoding, or `None` when it predates that read.
    own_window_codec: std::sync::OnceLock<Option<bool>>,
    /// Open inline frames for a helper built before their current format.
    frames: std::sync::OnceLock<Arc<crate::agent_execution::mailbox::Recognizer>>,
    receipt_presentation: Mutex<Arc<binary::ReceiptPresentation>>,
    /// The same for the windows of readers' own.
    receipt_own_window: Mutex<Arc<binary::ReceiptPresentation>>,
    /// The newest generation a snapshot read from the helper carried, which
    /// can be ahead of the last published state.
    presented_generation: std::sync::atomic::AtomicU64,
    /// What restricts the agents its conversation starts, for a helper that
    /// predates saying so.
    untold_restrictions: Vec<Restriction>,
    record_reads: Mutex<RecordReads>,
    desired_observe: AtomicBool,
    notified_prompt_revision: std::sync::atomic::AtomicU64,
    input_sequence: Mutex<u64>,
    uncertain_input: Mutex<Option<UncertainInput>>,
    /// Signalled when the uncertain input settles, input recovery clears,
    /// retirement frees room, or the attachment stops waiting.
    input_settled: std::sync::Condvar,
    pending: Mutex<Vec<Pending>>,
    retiring_inputs: Mutex<Vec<InputIdentity>>,
    recovering_inputs: AtomicBool,
    /// After a lost retirement reply, cached idle metadata cannot authorize
    /// more input until the helper answers a state read past the deadline.
    retirement_unconfirmed: AtomicBool,
    /// Pre-attach account reports or side answers were present on the
    /// handshake snapshot and have not yet been delivered via `"state"`.
    pending_initial_reports: AtomicBool,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    stop: AtomicBool,
    /// Set when this daemon is handing over to a successor, so callers
    /// waiting to admit an input fail cleanly before the connection closes.
    parting: AtomicBool,
    installed: AtomicBool,
    preserved: AtomicBool,
    /// Whether `close` asks the helper to spare the work the provider
    /// already detached. See [`DetachedWork`].
    spare_detached: AtomicBool,
    /// Who closes the chat, once the daemon has decided. See
    /// [`crate::chat::runtime::Handle::decide_close_cause`].
    close_cause: Mutex<Option<chat::StopCause>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    startup: Mutex<Option<StartupConnection>>,
    /// When the reader is next asked to read the conversation again, after a
    /// read failed while the helper was alive.
    reread_at: Mutex<Option<Instant>>,
}
/// What this attachment's follower has read of the conversation's record.
#[derive(Default)]
struct RecordReads {
    received: u64,
    /// It was served what the helper left when it ended.
    ended: bool,
}
struct StartupOwner {
    terminal: crate::model::TerminalId,
    control: Mutex<Option<UnixStream>>,
    cancelled: AtomicBool,
    progress: Mutex<StartupProgress>,
    finished: std::sync::Condvar,
    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    observed: Option<startup_observation::Signals>,
}

#[derive(Default)]
struct StartupProgress {
    outcome: chat::protocol::LaunchOutcome,
    ordinary_exit: bool,
    exit: Option<HelperExit>,
    reaped: bool,
    /// The helper, from its creation on. It leads a session of its own, which
    /// its provider stays in, so this is enough to tell whether anything of
    /// it is left.
    helper: Option<Process>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum HelperExit {
    PrivateStartup = 73,
    SemanticClosure = 74,
}

impl HelperExit {
    fn from_status(status: std::process::ExitStatus) -> Option<Self> {
        [Self::PrivateStartup, Self::SemanticClosure]
            .into_iter()
            .find(|exit| status.code() == Some(i32::from(*exit as u8)))
    }
}

struct StartupConnection {
    control: Option<UnixStream>,
    owner: Arc<StartupOwner>,
    committing: bool,
}

impl StartupConnection {
    fn release_control(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl StartupOwner {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(control) = self
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = control.shutdown(std::net::Shutdown::Both);
        }
    }
}
struct StartupAttempt {
    owner: Arc<StartupOwner>,
    handed_off: bool,
}
impl Drop for StartupAttempt {
    fn drop(&mut self) {
        if !self.handed_off {
            self.owner.cancel();
        }
    }
}
impl chat::protocol::LaunchCleanup for StartupOwner {
    fn request_startup_cancel(&self) {
        self.cancel();
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ordinary_exit = true;
        self.finished.notify_all();
    }

    fn startup_cleanup_proof(&self) -> Option<chat::protocol::LaunchOutcome> {
        self.progress
            .try_lock()
            .ok()
            .map(|progress| progress.outcome)
    }

    fn startup_reaped(&self) -> bool {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reaped
    }

    fn killed_startup(&self) -> Option<chat::protocol::KilledStartup> {
        let progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        (progress.reaped && progress.exit.is_none()).then(|| chat::protocol::KilledStartup {
            terminal: self.terminal,
            helper: progress.helper.clone(),
        })
    }

    fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
        self.cancel();
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        while progress.outcome == chat::protocol::LaunchOutcome::Uncertain {
            if progress.ordinary_exit {
                return Err("Daemon shutdown is waiting for the original retained helper".into());
            }
            if progress.reaped {
                return Err("The conversation's Cagents helper was killed while it started, and what it ran may still be running".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Retained actor startup cleanup remains unconfirmed; its exact owner is retained".into());
            }
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            if let Some(observed) = &self.observed {
                let _ = observed.waiting_for_cleanup.try_send(());
            }
            progress = self
                .finished
                .wait_timeout(progress, remaining)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(progress.outcome)
    }
}
#[cfg(all(test, target_os = "linux"))]
fn fixture_preserve_and_join(actor: &RemoteActor) {
    actor.preserve().unwrap();
    // Model the old daemon's exit before rotating its lease. Preserve stops
    // the observer asynchronously; its last authentication request can still
    // briefly probe the lease after it drops. Join only that fixture observer,
    // retaining the actual helper/provider and the old proxy's epoch checks.
    let worker = actor.0.worker.lock().unwrap().take();
    if let Some(worker) = worker {
        worker.join().expect("preserved fixture observer panicked");
    }
}
#[cfg(any(test, feature = "test-support"))]
pub fn fixture_source() -> chat::Session {
    let id = crate::model::TerminalId::new();
    chat::Session {
        id,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: "/var/tmp".into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_session_id: crate::model::HostSessionId::new("fixture"),
            host_incarnation: crate::model::HostIncarnation::new("fixture"),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}
impl RemoteActor {
    pub(in crate::chat::runtime) fn downgrade(&self) -> WeakRemote {
        WeakRemote(Arc::downgrade(&self.0))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture() -> Self {
        Self::fixture_at(PathBuf::from("/nonexistent/cagents-actor-fixture"))
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn mailbox_input_fixture() -> Self {
        let mut actor = Self::fixture();
        let remote = Arc::get_mut(&mut actor.0).expect("a new fixture proxy is unshared");
        let mut build = registry::BuildIdentity::current(Kind::Native);
        build
            .capabilities
            .push(crate::agent_execution::mailbox::EVIDENCE_CAPABILITY.into());
        remote.identity.record.build = Some(build);
        actor
    }
    /// A fixture proxy for `source`'s retained actor, held under `scope`, whose
    /// helper socket is `socket`. Its holder record names `source`'s terminal
    /// and boot, so the daemon can register and settle its exact ownership.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scripted_fixture(
        socket: PathBuf,
        source: chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
        notify: Arc<dyn Fn(Update) + Send + Sync>,
    ) -> Self {
        let mut actor = Self::fixture_at(socket);
        let remote = Arc::get_mut(&mut actor.0).expect("a new fixture proxy is unshared");
        remote.notify = notify;
        let proof = source
            .proof
            .clone()
            .expect("a retained source carries its proof");
        remote.identity.record.terminal = source.id;
        remote.identity.record.boot = proof.boot_id.clone();
        remote.proof = proof;
        // An installed helper reports the continuity its source was started
        // with, so the daemon preserves it across an update.
        Arc::make_mut(remote.state.get_mut().unwrap()).native_continuity =
            source.native_continuity.clone();
        // What was found of it, for a script that says nothing itself.
        let mut untold = Resident::clone(remote.state.get_mut().unwrap());
        untold.delegation_restrictions = None;
        remote.untold_restrictions = untold_restrictions(&source, &untold);
        remote.environment = Mutex::new(crate::terminal_ipc::ChatExecutionEnvironment(
            source.launch.recipe.environment.clone(),
        ));
        remote.source = source;
        remote.launch_account_scope = scope;
        actor
    }
    /// Sets the proxy's actor instance to match an existing surviving helper,
    /// as after a daemon restart. Only before the proxy is shared.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn fixture_set_instance(&mut self, instance: uuid::Uuid) {
        let remote = Arc::get_mut(&mut self.0).expect("the fixture proxy is unshared");
        remote.identity.instance = instance;
    }
    /// The helper opens the frames of mail and of what cagents itself sends,
    /// as an installed one does. Only before the proxy is shared.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn fixture_opens_frames(&mut self) {
        let remote = Arc::get_mut(&mut self.0).expect("the fixture proxy is unshared");
        let record = &mut remote.identity.record;
        let build = record
            .build
            .get_or_insert_with(|| registry::BuildIdentity::current(Kind::Native));
        for capability in [
            crate::agent_execution::mailbox::EVIDENCE_CAPABILITY,
            crate::agent_execution::mailbox::CAGENTS_FRAMES_CAPABILITY,
        ] {
            build.capabilities.push(capability.into());
        }
    }
    /// A fixture proxy whose helper socket is `socket`. The in-process peer
    /// authenticates, because the fixture names this process as its holder.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_at(socket: PathBuf) -> Self {
        use crate::model::{BootId, HostIncarnation, HostSessionId, TerminalId};
        let process = Process::read(std::process::id() as i32).unwrap();
        let boot = BootId::new("fixture-boot");
        let resident = Resident {
            provider_process: Some(process.clone()),
            generation: 1,
            session_id: None,
            title: None,
            provider_title_cleared: false,
            opening_title: None,
            ready: true,
            busy: false,
            waiting: false,
            working: false,
            activity: crate::agent::ActivityState::Idle,
            background: None,
            scheduled: false,

            usage: Default::default(),
            native_continuity: Default::default(),
            requests: Vec::new(),
            request_readings: Default::default(),
            request_asked_at: Default::default(),
            binds_requests: true,
            raw_requests: BTreeMap::new(),
            notification_content: Vec::new(),
            prompt_revision: 0,
            completed: false,
            provider_parked: false,
            owns_work: true,
            installed: true,
            close: CloseObservation {
                actor_id: uuid::Uuid::new_v4(),
                turn_generation: 0,
                activity: crate::agent::ActivityState::Idle,
                ready: true,
                exited: false,
                completed: false,
                closing: false,
                owns_work: true,
            },
            attention_turn: None,
            idle: true,
            queued_input: false,
            limit_held_queue: false,
            steers_courier: false,
            takes_courier_steers: false,
            compact: Some(false),
            failure: None,
            finished_at: None,
            confirmed_session: None,
            background_subagents: Vec::new(),
            interrupt_subagents: Vec::new(),
            stop_subagent: true,
            interrupt_stops_background: true,
            background_tasks: Some(0),
            background_commands: Vec::new(),
            worked_at_exit: None,
            latest: Default::default(),
            schedule_pending_until: None,
            schedule: Default::default(),
            stops_schedule: false,
            scheduled_turn: Some(false),
            turn_outcome: None,
            parent_turn: Some(false),
            stops_one_turn: true,
            stops_one_task: true,
            branches_before: true,
            takes_once: true,
            ended_turn: None,
            delegation_restrictions: Some(Vec::new()),
            sandbox_lifted: None,
            record_changes: 0,
            preserves_tool_rules: false,
            work_hold: None,
            account_reports: Vec::new(),
            side_answers: Vec::new(),
            agent_addresses: Vec::new(),
            active_model: None,
            active_model_revision: 0,
            prompt_cache: Default::default(),
            next_input: 1,
            acknowledged_input_count: 0,
            terminal_input_count: Some(0),
            continuity_loss: None,
            retained_runs: Vec::new(),
            outbox_ack: 0,
            outbox_latest: 0,
            // A current helper's journal reports its waiting disposition from
            // the start; `None` is only what a helper predating it reports.
            waiting_attention: Some(super::journal::WaitingAttention::Unknown),
            legacy_waiting_settled: false,
            helper_lost: false,
            attachment_lost: false,
            changed: 1,
        };
        Self(Arc::new(Remote {
            close_only: false,
            untold_restrictions: Vec::new(),
            source: fixture_source(),
            identity: ActorIdentity {
                instance: uuid::Uuid::new_v4(),
                record: Record {
                    version: 4,
                    build: Some(registry::BuildIdentity::current(Kind::Native)),
                    kind: Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot: boot.clone(),
                    terminal: TerminalId::new(),
                    holder: process.clone(),
                    root: process,
                },
            },
            epoch: uuid::Uuid::new_v4(),
            proof: HostSessionProof {
                boot_id: boot,
                host_session_id: HostSessionId::new("fixture"),
                host_incarnation: HostIncarnation::new("fixture"),
            },
            socket,
            state: Mutex::new(Arc::new(resident)),
            publication: Mutex::new(()),
            final_snapshot: Mutex::new(None),
            final_newest: Mutex::new(None),
            final_left: Mutex::new(None),
            saved: Default::default(),
            environment: Mutex::new(crate::terminal_ipc::ChatExecutionEnvironment(
                Default::default(),
            )),
            launch_account_scope: Err("fixture has no account scope".into()),
            recovery_environment: Default::default(),
            desired_visible: Mutex::new(None),
            binary_codec: std::sync::OnceLock::new(),
            own_window_codec: std::sync::OnceLock::new(),
            frames: std::sync::OnceLock::new(),
            wake: Arc::new(push::Wake::new().unwrap()),
            desired_observe: AtomicBool::new(false),
            notified_prompt_revision: std::sync::atomic::AtomicU64::new(0),
            input_sequence: Mutex::new(1),
            uncertain_input: Mutex::new(None),
            input_settled: std::sync::Condvar::new(),
            pending: Mutex::new(Vec::new()),
            retiring_inputs: Mutex::new(Vec::new()),
            recovering_inputs: AtomicBool::new(false),
            retirement_unconfirmed: AtomicBool::new(false),
            pending_initial_reports: AtomicBool::new(false),
            notify: Arc::new(|_| {}),
            stop: AtomicBool::new(false),
            parting: AtomicBool::new(false),
            installed: AtomicBool::new(true),
            preserved: AtomicBool::new(false),
            spare_detached: AtomicBool::new(false),
            close_cause: Mutex::new(None),

            worker: Mutex::new(None),
            startup: Mutex::new(None),
            reread_at: Mutex::new(None),
            receipt_presentation: Mutex::default(),
            receipt_own_window: Mutex::default(),
            presented_generation: Default::default(),
            record_reads: Mutex::default(),
        }))
    }
    /// Complete the actual proxy's pending envelope without any external
    /// helper. Tests still use production enqueue, receipt and disconnection
    /// handling; only the authenticated peer's observed outcome is supplied.
    #[cfg(any(test, feature = "test-support"))]
    pub fn settle_input_fixture(&self, outcome: super::super::handle::RetainedInputOutcome) -> u64 {
        use super::super::handle::RetainedInputOutcome;
        let deadline = Instant::now() + Duration::from_secs(3);
        let identity = loop {
            if let Some(identity) = self.pending_inputs().into_iter().next() {
                break identity;
            }
            assert!(
                Instant::now() < deadline,
                "proxy did not admit the fixture input"
            );
            thread::sleep(Duration::from_millis(1));
        };
        match outcome {
            RetainedInputOutcome::Acknowledged(result) => self.apply_receipts(&[InputReceipt {
                identity: identity.clone(),
                state: InputState::Acknowledged(result),
            }]),
            RetainedInputOutcome::Unknown(error) => self.apply_receipts(&[InputReceipt {
                identity: identity.clone(),
                state: InputState::Unknown(error),
            }]),
            RetainedInputOutcome::Unavailable => {
                self.publish_unavailable("Retained actor attachment was superseded");
            }
            RetainedInputOutcome::Disconnected => {
                // Closing the completion channel after admission gives no
                // information about whether the provider consumed the input.
                self.0
                    .pending
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|pending| pending.identity == identity)
                    .unwrap()
                    .reply
                    .take();
            }
        }
        identity.sequence
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn take_pending_visibility_fixture(&self) -> Option<bool> {
        self.0.desired_visible.lock().unwrap().take()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn distinct_attachment_fixture(&self) -> Self {
        let mut other = Self::fixture();
        let remote = Arc::get_mut(&mut other.0).unwrap();
        remote.identity = self.identity();
        remote.proof = self.0.proof.clone();
        remote.source = self.0.source.clone();
        other
    }
    /// Model the helper reporting a turn under way, as one that can stop only
    /// that turn or as an older one.
    #[cfg(test)]
    pub(in crate::chat::runtime) fn begin_turn_fixture(&self, turn: u64, stops_one_turn: bool) {
        let mut state = self.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.busy = true;
        state.parent_turn = Some(true);
        state.close.turn_generation = turn;
        state.stops_one_turn = stops_one_turn;
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_session_fixture(&self, session: String) {
        let mut state = self.0.state.lock().unwrap();
        Arc::make_mut(&mut state).session_id = Some(session);
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn confirm_session_fixture(&self, session: String) {
        let mut state = self.0.state.lock().unwrap();
        Arc::make_mut(&mut state).confirmed_session = Some(session);
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn completed_failure_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.completed = true;
            state.failure = Some("Provider cleanup is unconfirmed".into());
            state.owns_work = true;
        }
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn completed_waiting_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.completed = true;
            state.owns_work = false;
            state.activity = crate::agent::ActivityState::Unknown;
            state.outbox_latest = 1;
        }
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn ended_showing_fixture(last: Snapshot, newest: Option<Snapshot>) -> Self {
        let actor = Self::fixture();
        actor.publish_closed_inner(last, newest.map(final_snapshot::Newest::of), None);
        actor
    }

    /// One that ended as `source`, whose provider saved it, tells `notify`.
    #[cfg(test)]
    fn ended_saved_fixture(
        source: chat::Session,
        last: Snapshot,
        newest: Option<Snapshot>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Self {
        let mut actor = Self::fixture();
        let remote = Arc::get_mut(&mut actor.0).unwrap();
        remote.source = source;
        remote.notify = Arc::new(notify);
        actor.publish_closed_inner(last, newest.map(final_snapshot::Newest::of), None);
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_end_fixture(&self) {
        *self.0.final_snapshot.lock().unwrap() = None;
        *self.0.final_newest.lock().unwrap() = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn chat_fixture(&self) -> crate::model::TerminalId {
        self.0.source.id
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open_waiting_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.activity = crate::agent::ActivityState::Waiting;
            state.waiting = true;
            state.idle = false;
            state.outbox_latest = 4;
            state.waiting_attention = Some(super::journal::WaitingAttention::Open(3));
        }
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn asking_fixture(requests: Vec<crate::chat::Request>) -> Self {
        let actor = Self::open_waiting_fixture();
        Arc::make_mut(&mut actor.0.state.lock().unwrap()).requests = requests;
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn asking_at_fixture(
        requests: Vec<crate::chat::Request>,
        request_asked_at: BTreeMap<String, u64>,
    ) -> Self {
        let actor = Self::open_waiting_fixture();
        let mut guard = actor.0.state.lock().unwrap();
        let resident = Arc::make_mut(&mut guard);
        resident.requests = requests;
        resident.request_asked_at = request_asked_at;
        drop(guard);
        actor
    }

    pub fn waiting_resolution(
        &self,
        through: Option<u64>,
    ) -> Option<crate::chat::runtime::RetainedWaiting> {
        use crate::chat::runtime::RetainedWaiting;

        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if through.is_some_and(|sequence| sequence > state.outbox_latest) {
            return None;
        }
        if state.completed {
            return Some(if state.owns_work {
                RetainedWaiting::Current
            } else {
                RetainedWaiting::Resolved
            });
        }
        use super::journal::WaitingAttention;
        // Both this disposition and the outbox clock came from the same
        // journal lock. The earlier activity projection may predate them.
        Some(match state.waiting_attention {
            Some(WaitingAttention::Resolved) => RetainedWaiting::Resolved,
            None if state.legacy_waiting_settled => RetainedWaiting::Resolved,
            Some(WaitingAttention::Open(current))
                if through.is_some_and(|sequence| sequence < current) =>
            {
                RetainedWaiting::Superseded
            }
            _ => RetainedWaiting::Current,
        })
    }
    pub fn close_proved(
        identity: &ActorIdentity,
        proof: &HostSessionProof,
        source: &chat::Session,
    ) -> Result<bool, String> {
        authorize_reader(proof)?;
        validate_evidence_record(&identity.record, proof)?;
        final_snapshot::close_proved(identity, proof, source)
    }
    /// Authenticate the new daemon separately from the saved attachment which
    /// committed retirement. The caller must compare the returned tuple with
    /// its durable roster before recording retirement.
    pub fn inspect_retained_retirement(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<RetirementInspection, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::inspect_retirement(record, proof)
    }
    /// Retire a stale discovery record left beside a valid, cross-checked
    /// `.retired` and `.final` receipt when its exact helper and provider
    /// are provably dead and its socket is no longer listening.
    pub fn retire_dead_discovery(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<bool, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::retire_dead_discovery(record, proof, None, false)
    }
    /// The exact helper and provider in this record ended without retirement
    /// and left no process in the provider's group or the helper's session.
    /// This proves no writer survives; it is never retirement evidence.
    pub fn inspect_abandoned(record: &Record, proof: &HostSessionProof) -> Result<bool, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        super::execution_exit::abandoned(&record.holder, &record.root)
    }
    /// [`Self::inspect_abandoned`] for each of `records`, with one look at the
    /// running processes for all of them.
    pub fn inspect_each_abandoned<'a>(
        records: impl IntoIterator<Item = &'a Record>,
        proof: &HostSessionProof,
    ) -> Vec<Result<bool, String>> {
        let authorized = authorize_reader(proof);
        super::execution_exit::each_abandoned(records.into_iter().map(|record| {
            authorized.clone()?;
            validate_evidence_record(record, proof)?;
            Ok((&record.holder, &record.root))
        }))
    }
    /// Release the transcript a verified retirement's final receipt no longer
    /// needs. Returns the bytes released; anything not yet retired is kept.
    pub fn compact_retired_receipt(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<u64, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::compact_retired(record, proof)
    }
    /// Delete a retired actor's receipts once its census row is collected.
    pub fn remove_retired_receipts(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<u64, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::remove_retired(record, proof)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn retired_actor_receipt(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<Option<RetirementReceipt>, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::retired_actor_receipt(record, proof)
    }
    pub fn is_close_only(&self) -> bool {
        self.0.close_only
    }
    #[cfg(test)]
    pub(crate) fn opens_frames_for_helper(&self) -> bool {
        self.0.frames.get().is_some()
    }
    /// Whether this is a Muse conversation of a helper from before allowing
    /// everything turned Muse's sandbox off. Its `bypassPermissions` is
    /// [`SANDBOXED_ALLOW_ALL`](crate::agent::muse::SANDBOXED_ALLOW_ALL), unless
    /// its launch turned the sandbox off by itself.
    pub(super) fn predates_full_access(&self) -> bool {
        let launch = &self.0.source.launch;
        launch.provider == crate::agent::Provider::Muse
            && self.state().sandbox_lifted.is_none()
            && !crate::agent::muse::disables_sandbox(&launch.recipe.arguments)
    }
    /// Whether the helper was built before cagents recognized the prompts
    /// it sends, so what it shows still has them as the person's.
    pub(super) fn shows_internal_prompts_as_users(&self) -> bool {
        !has_frame_capability(
            &self.0.identity.record,
            crate::agent_execution::mailbox::INTERNAL_PROMPTS_CAPABILITY,
        )
    }
    pub fn is_record(record: &Record) -> bool {
        record.kind == Kind::Native
            && record.build.as_ref().is_some_and(|build| {
                build
                    .capabilities
                    .iter()
                    .any(|capability| capability == CAPABILITY)
            })
    }
    pub fn wake_outcomes(&self) {
        let state = self.state();
        if state.completed_without_work()
            || state.attention_turn.is_some()
            || state.waiting_attention == Some(super::journal::WaitingAttention::Resolved)
            || state.legacy_activity_is_settled()
            || state.outbox_latest > state.outbox_ack
            || state
                .continuity_loss
                .as_ref()
                .is_some_and(|loss| !loss.acknowledged)
        {
            (self.0.notify)(Update::RetainedOutcomes);
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    pub fn native_holder_record(&self) -> &Record {
        &self.0.identity.record
    }
    #[cfg(test)]
    pub(super) fn proof(&self) -> HostSessionProof {
        self.0.proof.clone()
    }
    pub fn identity(&self) -> ActorIdentity {
        self.0.identity.clone()
    }
    pub fn attached_source(&self) -> &chat::Session {
        &self.0.source
    }
    pub fn live_state(&self) -> super::super::RetainedLiveState {
        let state = self.state();
        super::super::RetainedLiveState {
            installed: state.installed,
            owns_work: state.owns_work,
            completed: state.completed,
            closing: state.close.closing,
            exited: state.close.exited,
        }
    }
    pub fn same_attachment(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Unlike snapshots, resolution always authenticates this live epoch.
    pub fn resolve_source(&self, source: &chat::Session) -> Result<chat::Session, String> {
        self.resolve_source_until(source, Instant::now() + TIMEOUT)
    }
    fn resolve_source_until(
        &self,
        source: &chat::Session,
        deadline: Instant,
    ) -> Result<chat::Session, String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        let resolved: Result<chat::Session, String> = exchange(
            &self.0.socket,
            &self.0.identity.record,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "resolve_source".into(),
                args: json!([source]),
            },
            deadline,
        )?;
        let resolved = resolved?;
        let expected_continuity = retained_continuity(self.0.source.launch.provider);
        if resolved.id != self.0.identity.record.terminal
            || resolved.proof.as_ref() != Some(&self.0.proof)
            || resolved.launch.provider != self.0.source.launch.provider
            || resolved.launch.recipe != self.0.source.launch.recipe
            || resolved.owned_codex_listener.is_some()
            || resolved.native_continuity != expected_continuity
            || !resolved.has_valid_native_continuity()
        {
            return Err(
                "Retained source resolution changed its exact actor or issued account/recipe"
                    .into(),
            );
        }
        Ok(resolved)
    }
    pub fn owns_work(&self) -> bool {
        !self.0.preserved.load(Ordering::Acquire) && self.state().owns_work
    }
    /// An installed live attachment can account for this exact provider.
    /// An unavailable proxy deliberately retains ownership evidence for cleanup.
    pub(in crate::chat::runtime) fn hosts_live_provider(&self, provider: &Process) -> bool {
        let state = self.state();
        state.provider_process.as_ref() == Some(provider)
            && state.installed
            && state.ready
            && state.owns_work
            && !state.completed
            && !state.close.closing
            && !self.0.close_only
            && !self.0.identity.record.holder.exited()
            && !self.0.stop.load(Ordering::Acquire)
            && !self.0.preserved.load(Ordering::Acquire)
    }
    pub fn exited_recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        if !self.state().completed {
            return None;
        }
        // The helper serializes a reference under this attachment's proof.
        // The body may be much larger than a presentation RPC can carry.
        match self.call::<Option<[u8; 32]>>("exit_recovery_queue", Value::Null) {
            Ok(Some(digest)) => {
                final_snapshot::read_recovery_queue(&self.0.identity.record, digest).ok()
            }
            Ok(None) => None,
            Err(_) => final_snapshot::read_exited_recovery_queue(
                &self.0.identity,
                &self.0.proof,
                &self.0.source,
            )
            .ok()
            .flatten()
            .filter(|messages| messages.iter().all(|message| message.editable)),
        }
    }

    /// Strictly reads the retired actor's recovery queue without mutating or
    /// deleting any files. Rejects incomplete, empty, missing, or corrupt
    /// payloads with `Err`.
    pub fn read_exited_recovery_queue_strict(&self) -> Result<Vec<chat::QueuedMessage>, String> {
        if !self.state().completed {
            return Err("The retained provider has not finished closing".into());
        }
        let messages = match self.call::<Option<[u8; 32]>>("exit_recovery_queue", Value::Null) {
            Ok(Some(digest)) => {
                final_snapshot::read_recovery_queue(&self.0.identity.record, digest)?
            }
            Ok(None) => return Err("The retired provider reported no recovery queue".into()),
            Err(_) => final_snapshot::read_exited_recovery_queue_strict(
                &self.0.identity,
                &self.0.proof,
                &self.0.source,
            )?
            .ok_or_else(|| "The retired provider published no recovery queue".to_owned())?,
        };
        if messages.is_empty() {
            return Err("The retired provider published an empty recovery queue".into());
        }
        if !messages.iter().all(|message| message.editable) {
            return Err("The retired provider published only a shortened queue preview".into());
        }
        Ok(messages)
    }

    pub fn clear_retired_recovery_queue(&self) -> Result<(), String> {
        final_snapshot::clear_recovery_queue(&self.0.identity, &self.0.proof, &self.0.source)
    }

    pub fn state(&self) -> Arc<Resident> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn account_reports(&self) -> Vec<Update> {
        self.state().account_reports.clone()
    }

    pub fn side_answers(&self) -> Vec<chat::SideAnswer> {
        self.state().side_answers.clone()
    }

    /// Whether this retained helper remembers inputs by name and deduplicates
    /// replays (`InputPayload::Once`).
    pub fn takes_once(&self) -> bool {
        self.state().takes_once
    }

    pub(in crate::chat::runtime) fn retirement_unconfirmed(&self) -> bool {
        self.0.retirement_unconfirmed.load(Ordering::Acquire)
    }

    fn resolve_retirement_observation(&self) {
        if self.0.retirement_unconfirmed.swap(false, Ordering::AcqRel) && self.state().idle {
            (self.0.notify)(Update::PromptAvailable);
        }
    }

    pub(in crate::chat::runtime) fn try_session_id(&self) -> Option<Option<String>> {
        super::super::session_id_if_available(&self.0.state, |state| &state.session_id)
    }

    pub fn attention_turn(&self, sequence: Option<u64>) -> Result<Option<(u64, u64)>, String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if sequence.is_some_and(|sequence| sequence > state.outbox_latest) {
            return Err("The latest retained outcome is awaiting its actor publication".into());
        }
        Ok(state.attention_turn)
    }
    pub fn refresh_state(&self) -> Result<(), String> {
        self.refresh_state_until(Instant::now() + TIMEOUT)
    }
    pub fn refresh_state_until(&self, deadline: Instant) -> Result<(), String> {
        let resolves_retirement = self.retirement_unconfirmed();
        let closed = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        if self.0.stop.load(Ordering::Acquire) && !closed {
            return Err("This retained actor attachment is unavailable; authenticate a new attachment before refreshing".into());
        }
        let before = self.state();
        // An unchanged revision alone does not take the actor's snapshot
        // lock, which serializes the close decision with this observation.
        let after = if resolves_retirement || self.0.pending_initial_reports.load(Ordering::Acquire)
        {
            0
        } else {
            before.waiting_state_cursor()
        };
        if let Some(mut resident) = self.read_state_until(after, deadline)? {
            if self.0.stop.load(Ordering::Acquire) {
                if !closed || !resident.close.completed {
                    return Err(
                        "Closed actor metadata changed provider ownership unexpectedly".into(),
                    );
                }
                resident.completed = true;
                resident.owns_work = false;
                resident.ready = false;
                resident.idle = false;
                resident.busy = false;
                let (changed, generation, outbox) = (
                    resident.changed,
                    resident.generation,
                    resident.outbox_latest,
                );
                let active_model_clock = (resident.close.actor_id, resident.active_model_revision);
                if !self.publish_resident_inner(resident, true, Some(&before)) {
                    // Another refresh, such as the outcome broker's while a
                    // close drains the outbox, can publish a newer closed
                    // reply first. This older one is then only stale.
                    let current = self.state();
                    if !(current.completed
                        && (current.changed > changed
                            || current.generation > generation
                            || current.outbox_latest > outbox
                            || (current.close.actor_id == active_model_clock.0
                                && current.active_model_revision > active_model_clock.1)))
                    {
                        return Err("Closed actor metadata was superseded during refresh".into());
                    }
                }
            } else if !self.publish_resident_inner(resident, false, Some(&before))
                && self.0.stop.load(Ordering::Acquire)
            {
                return Err("Retained actor attachment closed during refresh".into());
            }
        }
        if resolves_retirement {
            self.resolve_retirement_observation();
        }
        Ok(())
    }
    /// The helper's unacknowledged outcome page, then its resident state.
    /// The helper confirms a conversation before it journals the outcomes
    /// that follow, so the identity refreshed after the page is at least as
    /// new as every outcome in it. The daemon requires that identity to be
    /// durable before it settles a run from the page.
    pub fn uncommitted_outcomes(&self) -> Result<Vec<OutboxEntry>, String> {
        let Reading(page) = self.call("outbox_unacked", Value::Null)?;
        self.refresh_state()?;
        Ok(page)
    }
    /// [`Self::uncommitted_outcomes`], bounded by `deadline`.
    pub fn uncommitted_outcomes_until(
        &self,
        deadline: Instant,
    ) -> Result<Vec<OutboxEntry>, String> {
        let Reading(page) = self.call_until("outbox_unacked", Value::Null, deadline)?;
        self.refresh_state_until(deadline)?;
        Ok(page)
    }
    pub fn outcome_clock_until(&self, deadline: Instant) -> Result<(u64, u64), String> {
        if self.0.stop.load(Ordering::Acquire) {
            return Err("This retained Answer attachment is no longer authoritative".into());
        }
        // Revision zero predates every helper publication. Consume the fresh
        // authenticated response itself: a concurrent observer can supersede
        // the cached UI projection, but cannot replace this causal watermark.
        let state = self
            .read_state_until(0, deadline)?
            .ok_or("The retained helper omitted its Answer semantic watermark")?;
        if state.continuity_loss.is_some() || state.outbox_ack > state.outbox_latest {
            return Err(
                "Retained semantic continuity is unconfirmed; the answer must not be repeated"
                    .into(),
            );
        }
        let clock = (state.outbox_ack, state.outbox_latest);
        self.publish_resident(state);
        if self.0.stop.load(Ordering::Acquire) {
            return Err(
                "The retained Answer attachment changed during semantic synchronization".into(),
            );
        }
        Ok(clock)
    }
    pub fn set_visible(&self, visible: bool) {
        *self
            .0
            .desired_visible
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(visible);
        self.0.wake.notify();
        if !visible {
            self.0.saved.leave();
        }
    }
    pub fn observe_next_update(&self) -> u64 {
        self.0.desired_observe.store(true, Ordering::Release);
        self.0.wake.notify();
        self.state().generation
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn attachment_snapshot(&self) -> Snapshot {
        let state = self.state();
        Snapshot {
            generation: state.generation,
            turn_generation: state.close.turn_generation,
            session_id: state.session_id.clone(),
            title: state.title.clone(),
            ready: state.ready,
            busy: state.busy,
            waiting: state.waiting,
            usage: state.usage.clone(),
            requests: state.requests.clone(),
            request_readings: state.request_readings.clone(),
            request_asked_at: state.request_asked_at.clone(),
            native_continuity: state.native_continuity.clone(),
            error: state.failure.clone(),
            exited: state.completed,
            ..Snapshot::default()
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn conversation_title(
        &self,
    ) -> Result<(Option<String>, Option<String>), super::super::TitleUnavailable> {
        self.conversation_naming()
            .map(|naming| (naming.session, naming.provider))
    }
    pub fn conversation_naming(
        &self,
    ) -> Result<super::super::ConversationNaming, super::super::TitleUnavailable> {
        let state = self.0.state.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => super::super::TitleUnavailable::Busy,
            std::sync::TryLockError::Poisoned(_) => super::super::TitleUnavailable::Poisoned,
        })?;
        Ok(Self::naming_of(&state))
    }
    /// What the conversation is called, from the helper's latest report.
    pub fn title(&self) -> Option<String> {
        let naming = Self::naming_of(&self.state());
        naming.title().map(|(title, _)| title)
    }
    fn naming_of(state: &Resident) -> super::super::ConversationNaming {
        super::super::ConversationNaming {
            session: state.session_id.clone(),
            provider: state.title.clone(),
            provider_cleared: state.provider_title_cleared,
            opening: state.opening_title.clone(),
        }
    }
    pub fn launch_account_scope(&self) -> Result<&crate::account::scope::LaunchAccountScope, &str> {
        self.0.launch_account_scope.as_ref().map_err(String::as_str)
    }
    pub fn execution_environment(&self) -> crate::terminal_ipc::ChatExecutionEnvironment {
        self.0
            .environment
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub fn recovery_environment(&self) -> BTreeMap<String, String> {
        self.0.recovery_environment.clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn resource_lifetime(&self) -> Box<dyn Fn() -> bool> {
        let weak = Arc::downgrade(&self.0);
        Box::new(move || weak.upgrade().is_some())
    }
    pub fn spawn(
        mut spec: ProcessSpec,
        source: chat::Session,
        prepared: chat::protocol::Prepared,
        recovery_environment: BTreeMap<String, String>,
        opening: Vec<chat::Item>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if !supports_retained_json_lines(source.launch.provider)
            || !matches!(spec.transport, TransportSpec::JsonLines)
        {
            return Err("Retained actors require a JsonLines provider transport".into());
        }
        spec.withhold_environment();
        let messages = spec.messages.clone();
        let proof = source
            .proof
            .clone()
            .ok_or("Retained actor launch lacks daemon ownership proof")?;
        let directory = spec
            .execution
            .as_ref()
            .and_then(|context| context.directory_descriptor());
        let directory_fd = directory.as_ref().map(|file| file.as_raw_fd());
        let observed = spec
            .execution
            .as_ref()
            .map(|context| context.provider_directory_observed(&spec.working_directory))
            .transpose()?
            .unwrap_or(false);
        let request = Startup {
            protocol: PROTOCOL,
            prepared_identity: prepared.claude,
            acp: prepared.acp,
            source: source.clone(),
            launch: Some(prepared.launch),
            program: spec.program,
            arguments: spec.arguments,
            environment: spec.environment,
            working_directory: spec.working_directory,
            directory_fd,
            directory_identity: spec
                .execution
                .as_ref()
                .map(|context| context.directory_identity())
                .transpose()?
                .flatten(),
            mailbox_recognition: spec.messages.as_ref().map(|recognizer| {
                StartupRecognition::Scoped {
                    receipt_lookup_v2: recognizer.delegate_to_retained_owner(),
                }
            }),
            mailbox_batches: 0,
            provider_directory_observed: observed,
            recovery_environment,
            opening,
        };
        let (control, remote) = UnixStream::pair().map_err(|error| error.to_string())?;
        let fd = remote.as_raw_fd();
        let (mut command, _helper_image) = match test_helper_executable()? {
            Some(path) => (ChildCommand::new(path), None),
            None => {
                // Startup is private to this executable. Keep its image
                // through spawn so an installation change cannot mix builds.
                let image = crate::process::own_image().map_err(|error| error.to_string())?;
                (ChildCommand::new(image.path()), Some(image))
            }
        };
        command
            .arg0("cagents-native")
            .arg(ARGUMENT)
            .arg(fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Exec resets the process-local saved limit. Restore it before the
        // helper starts, so its provider and tools inherit the caller's limit.
        crate::descriptor_limit::inherit(&mut command);
        unsafe {
            command.pre_exec(move || {
                crate::daemon::seal_inherited_descriptors()?;
                if libc::setsid() == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(directory) = directory_fd
                    && libc::fcntl(directory, libc::F_SETFD, 0) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let owner = Arc::new(StartupOwner {
            terminal: source.id,
            control: Mutex::new(Some(
                control.try_clone().map_err(|error| error.to_string())?,
            )),
            cancelled: AtomicBool::new(false),
            progress: Mutex::new(StartupProgress::default()),
            finished: std::sync::Condvar::new(),
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            observed: startup_observation::matching(&source, spec.execution.as_ref()),
        });
        let mut attempt = StartupAttempt {
            owner: owner.clone(),
            handed_off: false,
        };
        if let Some(context) = &spec.execution {
            context.claim_owner(owner.clone());
        }
        // Allocate the sole child reaper before creating the helper. A startup
        // failure keeps an exact cleanup owner rather than killing an assumed
        // process group or allowing the provider to appear after cancellation.
        let (publish, incoming) = std::sync::mpsc::sync_channel::<std::process::Child>(1);
        let watcher = owner.clone();
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let observed = owner
            .observed
            .as_ref()
            .map(|signals| signals.events.clone());
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let reaped = observed.clone();
        thread::Builder::new()
            .name("cagents-actor-owner".into())
            .spawn(move || {
                if let Ok(mut child) = incoming.recv() {
                    let status = child.wait();
                    if let Ok(status) = &status {
                        let mut progress =
                            watcher.progress.lock().unwrap_or_else(|p| p.into_inner());
                        progress.reaped = true;
                        progress.exit = HelperExit::from_status(*status);
                        if progress.exit.is_some() {
                            progress.outcome = chat::protocol::LaunchOutcome::TeardownProved;
                        }
                        drop(progress);
                        crate::daemon::wake();
                    }
                    // Only now can who waits for it ask how it ended.
                    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
                    if let Some(observed) = reaped {
                        let waited = status.map_err(|error| error.to_string());
                        let _ = observed.try_send(startup_observation::Event::Reaped(waited));
                    }
                    watcher.finished.notify_all();
                }
            })
            .map_err(|error| error.to_string())?;
        {
            {
                let mut progress = owner.progress.lock().unwrap_or_else(|p| p.into_inner());
                if owner.cancelled.load(Ordering::Acquire) {
                    return Err(
                        "Retained actor launch was cancelled before process creation".into(),
                    );
                }
                progress.outcome = chat::protocol::LaunchOutcome::Uncertain;
            }
            let child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    owner
                        .progress
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .outcome = chat::protocol::LaunchOutcome::NoProvider;
                    owner.finished.notify_all();
                    return Err(error.to_string());
                }
            };
            // Its reaper gets it below, so this can't name another process.
            owner
                .progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .helper = Process::read(child.id() as i32).ok();
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            if let Some(observed) = observed {
                let _ = observed.try_send(startup_observation::Event::Spawned(
                    startup_observation::capture(&child),
                ));
            }
            publish
                .send(child)
                .map_err(|_| "Retained actor startup lost its exact child reaper")?;
        }
        drop(remote);
        // Keep this channel through installation. EOF before commit asks the
        // helper to clean its still-private actor and every descendant. One
        // that dies ends the wait by closing it; the time is for reading the
        // longest transcript from a slow disk, within what a window waits.
        let timeout = Duration::from_secs(60);
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let timeout = owner
            .observed
            .as_ref()
            .and_then(|signals| signals.timeout)
            .unwrap_or(timeout);
        let startup_deadline = Instant::now() + timeout;
        deadline_io::send_until(&control, &request, startup_deadline)?;
        let attached: Result<Attached, String> = receive(&control, timeout)?;
        let attached = attached?;
        let startup = StartupConnection {
            control: Some(control),
            owner: owner.clone(),
            committing: false,
        };
        let handle = Self::from_attached(attached, proof, Some(startup), notify)?;
        if let Some(messages) = messages {
            handle.0.saved.recognize_with(messages);
        }
        let record = handle.identity().record;
        crate::daemon::process_scope::warn_if_shared(
            record.holder.pid as u32,
            record.root.pid as u32,
        );
        owner
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(context) = spec.execution {
            context.claim_owner(Arc::new(handle.clone()));
            if context.startup_cancel_requested() {
                return Err("Retained actor startup was cancelled before installation".into());
            }
        }
        attempt.handed_off = true;
        Ok(handle)
    }
    pub fn inspect(record: &Record, proof: HostSessionProof) -> Result<ActorInspection, String> {
        Self::inspect_until(record, proof, Instant::now() + TIMEOUT)
    }
    pub fn inspect_until(
        record: &Record,
        proof: HostSessionProof,
        deadline: Instant,
    ) -> Result<ActorInspection, String> {
        let socket = registry::socket(&registry::directory(Kind::Native)?, record.terminal);
        Self::inspect_at_until(record, proof, &socket, deadline)
    }
    fn inspect_at_until(
        record: &Record,
        proof: HostSessionProof,
        socket: &std::path::Path,
        deadline: Instant,
    ) -> Result<ActorInspection, String> {
        if Instant::now() >= deadline {
            return Err(crate::chat::failure::actor_transport::INSPECT_DEADLINE.into());
        }
        validate_record(record)?;
        let response: Result<ActorInspection, String> = exchange(
            socket,
            record,
            &Invocation {
                proof,
                epoch: None,
                method: "inspect".into(),
                args: Value::Null,
            },
            deadline,
        )?;
        let response = response?;
        if response.identity.record != *record || response.source.id != record.terminal {
            return Err("Retained actor inspection returned another exact holder identity".into());
        }
        Ok(response)
    }
    pub fn adopt(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::adopt_mode(record, source, proof, false, notify)
    }
    pub fn adopt_for_close(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::adopt_mode(record, source, proof, true, notify)
    }
    fn adopt_mode(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        close_only: bool,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let socket = registry::socket(&registry::directory(Kind::Native)?, record.terminal);
        Self::adopt_at_until(
            record,
            source,
            proof,
            close_only,
            &socket,
            Instant::now() + TIMEOUT,
            notify,
        )
    }
    fn adopt_at_until(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        close_only: bool,
        socket: &std::path::Path,
        deadline: Instant,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        validate_record(record)?;
        let attached: Result<Attached, String> = exchange(
            socket,
            record,
            &Invocation {
                proof: proof.clone(),
                epoch: None,
                method: if close_only { "attach_close" } else { "attach" }.into(),
                args: json!([source, record]),
            },
            deadline,
        )?;
        let attached = attached?;
        if &attached.identity.record != record || attached.close_only != close_only {
            return Err("Retained actor changed identity during attachment".into());
        }
        Self::from_attached(attached, proof, None, notify)
    }
    fn from_attached(
        attached: Attached,
        proof: HostSessionProof,
        startup: Option<StartupConnection>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if attached.protocol != PROTOCOL {
            return Err(
                "Retained Claude actor protocol is incompatible; no prompt was replayed".into(),
            );
        }
        validate_record(&attached.identity.record)?;
        let socket = registry::socket(
            &registry::directory(Kind::Native)?,
            attached.identity.record.terminal,
        );
        Self::from_attached_at(attached, proof, startup, socket, notify)
    }
    fn from_attached_at(
        mut attached: Attached,
        proof: HostSessionProof,
        startup: Option<StartupConnection>,
        socket: PathBuf,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        attached.resident.bind_requests(attached.identity.instance);
        let recovering_inputs = attached.resident.has_retirable_inputs();
        // Handshake snapshots never emit callbacks. Keep pre-attach account
        // usage reports and side answers out of the initial diff baseline so
        // the first `"state"` poll notifies them once instead of suppressing
        // them, and force that poll even when `changed` has not advanced.
        let pending_initial_reports = !attached.close_only
            && (!attached.resident.account_reports.is_empty()
                || !attached.resident.side_answers.is_empty());
        attached.resident.account_reports.clear();
        attached.resident.side_answers.clear();
        let remote = Self(Arc::new(Remote {
            untold_restrictions: untold_restrictions(&attached.source, &attached.resident),
            close_only: attached.close_only,
            source: attached.source,
            identity: attached.identity,
            epoch: attached.epoch,
            proof,
            socket,
            desired_visible: Mutex::new(None),
            binary_codec: std::sync::OnceLock::new(),
            own_window_codec: std::sync::OnceLock::new(),
            frames: std::sync::OnceLock::new(),
            wake: Arc::new(push::Wake::new()?),
            desired_observe: AtomicBool::new(false),
            notified_prompt_revision: std::sync::atomic::AtomicU64::new(0),
            input_sequence: Mutex::new(attached.resident.next_input),
            uncertain_input: Mutex::new(None),
            input_settled: std::sync::Condvar::new(),
            state: Mutex::new(Arc::new(attached.resident)),
            publication: Mutex::new(()),
            final_snapshot: Mutex::new(None),
            final_newest: Mutex::new(None),
            final_left: Mutex::new(None),
            saved: Default::default(),
            environment: Mutex::new(attached.execution_environment),
            launch_account_scope: attached.launch_account_scope,
            recovery_environment: attached.recovery_environment,
            pending: Mutex::new(Vec::new()),
            retiring_inputs: Mutex::new(Vec::new()),
            recovering_inputs: AtomicBool::new(recovering_inputs),
            retirement_unconfirmed: AtomicBool::new(false),
            pending_initial_reports: AtomicBool::new(pending_initial_reports),
            notify: Arc::new(notify),
            stop: AtomicBool::new(false),
            parting: AtomicBool::new(false),
            installed: AtomicBool::new(false),
            preserved: AtomicBool::new(false),
            spare_detached: AtomicBool::new(false),
            close_cause: Mutex::new(None),

            worker: Mutex::new(None),
            startup: Mutex::new(startup),
            reread_at: Mutex::new(None),
            receipt_presentation: Mutex::default(),
            receipt_own_window: Mutex::default(),
            presented_generation: Default::default(),
            record_reads: Mutex::default(),
        }));
        let watch = remote.watch()?;
        let wake = remote.0.wake.clone();
        let weak = Arc::downgrade(&remote.0);
        let worker = thread::Builder::new()
            .name("cagents-actor-proxy".into())
            .spawn(move || {
                // Since when the helper has not answered for its state, and
                // whether the reader was asked to read in that time.
                let mut unanswered: Option<(Instant, bool)> = None;
                // `watch()` writes one readiness byte on subscribe so events
                // between `attach` and `watch` cannot be missed. Drain that
                // initial byte right before the first `read_state` so startup
                // performs one state RPC instead of two while still catching
                // any change emitted before or after the drain.
                let mut drain_initial_watch = true;
                loop {
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    if inner.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let actor = Self(inner);
                    let desired = actor
                        .0
                        .desired_visible
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    if let Some(visible) = desired
                        && actor.call::<()>("visible", json!([visible])).is_err()
                    {
                        actor
                            .0
                            .desired_visible
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(visible);
                    }
                    if actor.0.desired_observe.swap(false, Ordering::AcqRel)
                        && actor.call::<()>("observe", Value::Null).is_err()
                    {
                        actor.0.desired_observe.store(true, Ordering::Release);
                    }
                    if std::mem::take(&mut drain_initial_watch)
                        && let Some(watch) = &watch
                    {
                        push::drain(watch);
                    }
                    let resolves_retirement = actor.retirement_unconfirmed();
                    let old = actor.state();
                    let after = if resolves_retirement
                        || actor.0.pending_initial_reports.load(Ordering::Acquire)
                    {
                        0
                    } else {
                        old.waiting_state_cursor()
                    };
                    #[cfg(debug_assertions)]
                    let held = super::fixture_refusal::hold_read(Instant::now() + TIMEOUT);
                    #[cfg(not(debug_assertions))]
                    let held = Ok(());
                    let response = held.and_then(|()| actor.read_state(after));
                    let mut retry_housekeeping = response.is_err();
                    // What the reader shows was published before the helper
                    // went quiet, and may no longer be so: a turn shown
                    // working may have finished. Once the helper has not
                    // answered for `STATE_SILENCE`, the reader is asked to
                    // read, so it learns that the helper is not answering
                    // rather than showing the old state as current; until a
                    // read succeeds it is asked again after each failure.
                    match (&response, &mut unanswered) {
                        (Ok(_), _) => unanswered = None,
                        (Err(_), None) => unanswered = Some((Instant::now(), false)),
                        (Err(_), Some((since, asked))) => {
                            if !*asked && since.elapsed() >= STATE_SILENCE {
                                *asked = true;
                                actor.reread_after(Duration::ZERO);
                            }
                        }
                    }
                    if actor.0.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = &response
                        && actor.endpoint_failed(error)
                    {
                        actor.publish_unavailable(error);
                        break;
                    }
                    let answered = response.is_ok();
                    if let Ok(Some(state)) = response
                        && !actor.publish_resident_inner(state, false, Some(&old))
                        && actor.0.stop.load(Ordering::Acquire)
                    {
                        break;
                    }
                    if resolves_retirement && answered {
                        actor.resolve_retirement_observation();
                    }
                    let recovery_drained = match actor.reconcile_terminal_inputs() {
                        Ok(drained) => drained,
                        Err(_) => {
                            retry_housekeeping = true;
                            false
                        }
                    };
                    let identities: Vec<_> = actor
                        .0
                        .pending
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .iter()
                        .filter(|pending| pending.reply.is_some())
                        .map(|pending| pending.identity.clone())
                        .collect();
                    if !identities.is_empty() {
                        match actor.call::<Vec<InputReceipt>>("input_receipts", json!([identities]))
                        {
                            Ok(receipts) => actor.apply_receipts(&receipts),
                            Err(_) => retry_housekeeping = true,
                        }
                    }
                    actor.resolve_uncertain_input();
                    match actor.flush_input_retirements() {
                        Ok(emptied) => {
                            if recovery_drained
                                && emptied
                                && actor.0.recovering_inputs.swap(false, Ordering::AcqRel)
                            {
                                actor.notify_input_settled();
                            }
                        }
                        Err(_) => retry_housekeeping = true,
                    }
                    actor.ask_for_due_reread();
                    let retry = if watch.is_none() {
                        Some(Duration::from_millis(50))
                    } else {
                        actor.retry_after(retry_housekeeping)
                    };
                    drop(actor);
                    if let Err(error) = wake.wait(watch.as_ref(), retry) {
                        if let Some(inner) = weak.upgrade() {
                            Self(inner).publish_hung_up(&error);
                        }
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        *remote.0.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(remote)
    }
    fn retry_after(&self, failed: bool) -> Option<Duration> {
        let reread = self
            .0
            .reread_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|at| at.saturating_duration_since(Instant::now()));
        match (self.housekeeping_after(failed), reread) {
            (Some(housekeeping), Some(reread)) => Some(housekeeping.min(reread)),
            (housekeeping, reread) => housekeeping.or(reread),
        }
    }
    fn housekeeping_after(&self, failed: bool) -> Option<Duration> {
        // Accepted inputs finish through helper publication. Only work that
        // failed, or has a scheduled retransmission, needs a timer.
        if failed
            || self.0.recovering_inputs.load(Ordering::Acquire)
            || self.state().has_retirable_inputs()
            || self.0.desired_observe.load(Ordering::Acquire)
            || self
                .0
                .desired_visible
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
            || !self
                .0
                .retiring_inputs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        {
            return Some(Duration::from_millis(50));
        }
        self.0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|input| input.retransmit.as_ref())
            .map(|retry| retry.next.saturating_duration_since(Instant::now()))
    }
    fn watch(&self) -> Result<Option<UnixStream>, String> {
        if self.0.identity.record.predates_macos_watch_fix() {
            tracing::info!(
                terminal = %self.0.identity.record.terminal,
                helper_version = ?self
                    .0
                    .identity
                    .record
                    .build
                    .as_ref()
                    .map(|build| &build.version),
                "polling pre-0.2.20 macOS chat helper instead of using its readiness watch socket"
            );
            return Ok(None);
        }
        let deadline = Instant::now() + TIMEOUT;
        let control =
            registry::connect_until(&self.0.socket, deadline).map_err(|e| e.to_string())?;
        verify_peer(&control, &self.0.identity.record)?;
        deadline_io::send_until(
            &control,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "watch".into(),
                args: Value::Null,
            },
            deadline,
        )?;
        let (result, mut fds) =
            crate::descriptor_frame::receive_json_with_fds_until::<Result<(), String>>(
                &control,
                deadline,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )?;
        verify_replied_peer(&control, &self.0.identity.record)?;
        match result {
            Err(error) if error == UNKNOWN_METHOD => Ok(None),
            Err(error) => Err(error),
            Ok(()) => {
                if fds.len() != 1 {
                    return Err("Retained watcher did not transfer exactly one descriptor".into());
                }
                let watch = UnixStream::from(fds.remove(0));
                watch.set_nonblocking(true).map_err(|e| e.to_string())?;
                Ok(Some(watch))
            }
        }
    }
    fn publish_resident(&self, resident: Resident) -> bool {
        self.publish_resident_inner(resident, false, None)
    }
    fn publish_resident_inner(
        &self,
        mut resident: Resident,
        allow_closed: bool,
        before_request: Option<&Resident>,
    ) -> bool {
        resident.bind_requests(self.0.identity.instance);
        // Serialize metadata admission and all notifications together. Notify
        // callbacks enqueue host updates; the resident lock is never held
        // while invoking them, so consumers may read the accepted projection.
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        let updates = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if (self.0.stop.load(Ordering::Acquire)
                && !(allow_closed
                    && state.completed
                    && resident.completed
                    && resident.close.completed))
                || resident.changed < state.changed
                || resident.generation < state.generation
                || resident.outbox_latest < state.outbox_latest
                // A model update can precede its change callback while both
                // general clocks still match an older in-flight sample.
                || (resident.close.actor_id == state.close.actor_id
                    && resident.active_model_revision < state.active_model_revision)
                // Installation is acknowledged independently of observer
                // revisions. A state RPC issued before commit can arrive
                // after its ACK with equal changed/generation values.
                || (state.installed && !resident.installed)
                || (state.native_continuity.is_supported_retained_actor()
                    && resident.native_continuity != state.native_continuity)
            {
                return false;
            }
            use super::journal::WaitingAttention;
            // The helper advances the outbox to open a new wait. Resolving
            // one needs no outbox entry and may get sampled before the change
            // callback advances the revision. Preserve that resolution when
            // an older reply for the same helper and outbox arrives last.
            if state.waiting_attention == Some(WaitingAttention::Resolved)
                && resident.waiting_attention.is_some()
                && resident.close.actor_id == state.close.actor_id
                && resident.outbox_latest == state.outbox_latest
            {
                resident.waiting_attention = state.waiting_attention;
            }
            // The journal can advance before its change callback publishes a
            // new revision. A late response from the same actor must preserve
            // a confirmed turn already accepted at that revision.
            if resident.close.actor_id == state.close.actor_id {
                resident.attention_turn = resident.attention_turn.max(state.attention_turn);
            }
            // Legacy activity was copied before the outbox lock. Confirm
            // settlement with an RPC started after a settled sample of the
            // same outbox arrived. Equal-clock replies already in flight
            // can both carry activity from before that outbox opened a wait.
            resident.legacy_waiting_settled = resident.legacy_activity_is_settled()
                && state.legacy_activity_is_settled()
                && resident.close.actor_id == state.close.actor_id
                && resident.outbox_latest == state.outbox_latest
                && (state.legacy_waiting_settled
                    || before_request.is_some_and(|before| {
                        before.legacy_activity_is_settled()
                            && resident.close.actor_id == before.close.actor_id
                            && resident.outbox_latest == before.outbox_latest
                    }));
            let mut updates = Vec::new();
            let generation = resident.generation;
            let identity_changed = resident.confirmed_session != state.confirmed_session;
            if resident.session_id != state.session_id
                || resident.title != state.title
                || resident.provider_title_cleared != state.provider_title_cleared
                || resident.opening_title != state.opening_title
            {
                updates.push(Update::ConversationNameChanged);
            }
            if resident.changed != state.changed
                || resident.generation != state.generation
                || identity_changed
            {
                updates.push(Update::Observed { generation });
                updates.push(Update::Presentation);
            }
            let status = resident.status();
            if status != state.status() {
                let (activity, background) = status;
                updates.push(Update::Activity {
                    state: activity,
                    generation,
                    background,
                });
            }
            if resident.schedule != state.schedule {
                updates.push(Update::Schedule {
                    generation,
                    schedule: resident.schedule.clone(),
                });
            }
            if resident.record_changes > state.record_changes {
                updates.push(Update::RecordChanged);
            }
            if resident.background_commands != state.background_commands {
                updates.push(Update::BackgroundCommands(
                    resident.background_commands.clone(),
                ));
            }
            if resident.latest != state.latest {
                updates.push(Update::Latest(resident.latest.clone()));
            }
            if resident.failure != state.failure {
                updates.push(Update::FailureChanged);
            }
            if resident.ready && !state.ready {
                updates.push(Update::Ready);
            }
            if (resident.idle || resident.steers_courier)
                && self
                    .0
                    .notified_prompt_revision
                    .fetch_max(resident.prompt_revision, Ordering::AcqRel)
                    < resident.prompt_revision
            {
                updates.push(Update::PromptAvailable);
            }
            // Conversation identity is durable daemon metadata even when no
            // window subscribes and no semantic outcome accompanies it.
            if identity_changed
                || (resident.completed_without_work() && !state.completed_without_work())
                || resident.attention_turn != state.attention_turn
                || (resident.outbox_latest > resident.outbox_ack
                    && resident.outbox_latest != state.outbox_latest)
                || resident.waiting_attention != state.waiting_attention
                || (resident.legacy_activity_is_settled() && !resident.legacy_waiting_settled)
                || resident.legacy_waiting_settled != state.legacy_waiting_settled
                || (resident.continuity_loss != state.continuity_loss
                    && resident
                        .continuity_loss
                        .as_ref()
                        .is_some_and(|loss| !loss.acknowledged))
            {
                updates.push(Update::RetainedOutcomes);
            }
            updates.extend(
                resident
                    .account_reports
                    .iter()
                    .filter(|report| !state.account_reports.contains(report))
                    .cloned(),
            );
            // A helper retained from an older daemon can still supply an
            // answer larger than the window IPC can carry.
            resident.side_answers = resident
                .side_answers
                .into_iter()
                .map(chat::SideAnswer::bounded)
                .collect();
            updates.extend(
                resident
                    .side_answers
                    .iter()
                    .filter(|answer| {
                        !state
                            .side_answers
                            .iter()
                            .any(|previous| previous.id == answer.id)
                    })
                    .cloned()
                    .map(Update::SideAnswer),
            );
            if resident.agent_addresses != state.agent_addresses {
                updates.push(Update::AgentAddresses(resident.agent_addresses.clone()));
            }
            if resident.active_model_revision != state.active_model_revision {
                updates.push(Update::ActiveModel {
                    revision: resident.active_model_revision,
                    model: resident.active_model.clone(),
                });
            }
            *state = Arc::new(resident);
            self.0
                .pending_initial_reports
                .store(false, Ordering::Release);
            updates
        };
        for update in updates {
            (self.0.notify)(update);
        }
        true
    }
    #[cfg(test)]
    fn publish_closed(&self, snapshot: Snapshot) {
        self.publish_closed_inner(snapshot, None, None);
    }
    fn publish_closed_inner(
        &self,
        mut snapshot: Snapshot,
        newest: Option<final_snapshot::Newest>,
        mut resident: Option<Resident>,
    ) {
        let actor = self.0.identity.instance;
        match &mut resident {
            Some(resident) => {
                resident.bind_requests(actor);
                resident.bind_snapshot(actor, &mut snapshot);
            }
            None => self.state().bind_snapshot(actor, &mut snapshot),
        }
        let snapshot_parked = snapshot.provider_parked;
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut shown = self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            // A paused chat is closed once more to be resumed. The helper left
            // the same as the first time, and readers have moved on from it.
            if shown.is_none() {
                let at_end = !snapshot.has_later;
                let snapshot = Arc::new(snapshot);
                *self.0.final_left.lock().unwrap_or_else(|p| p.into_inner()) =
                    newest.is_some().then(|| snapshot.clone());
                *self
                    .0
                    .final_newest
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = newest
                    .or_else(|| {
                        at_end.then(|| final_snapshot::Newest::of(snapshot.as_ref().clone()))
                    })
                    .map(Arc::new);
                *shown = Some(snapshot);
            }
        }
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
        self.notify_input_settled();
        self.abandon_replies();
        let mut updates = Vec::new();
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let settled = state.completed_without_work();
        if let Some(mut resident) = resident {
            // A close response may also have been issued before installation
            // was acknowledged. Keep that actor-scoped fact monotonic while
            // retaining the exact final snapshot/receipt above unchanged.
            if state.installed {
                resident.installed = true;
                resident.native_continuity = state.native_continuity.clone();
            }
            if resident.close.actor_id == state.close.actor_id
                && resident.active_model_revision < state.active_model_revision
            {
                resident.active_model = state.active_model.clone();
                resident.active_model_revision = state.active_model_revision;
            }
            updates.extend(
                resident
                    .account_reports
                    .iter()
                    .filter(|report| !state.account_reports.contains(report))
                    .cloned(),
            );
            resident.side_answers = resident
                .side_answers
                .into_iter()
                .map(chat::SideAnswer::bounded)
                .collect();
            updates.extend(
                resident
                    .side_answers
                    .iter()
                    .filter(|answer| {
                        !state
                            .side_answers
                            .iter()
                            .any(|previous| previous.id == answer.id)
                    })
                    .cloned()
                    .map(Update::SideAnswer),
            );
            self.0
                .pending_initial_reports
                .store(false, Ordering::Release);
            *state = Arc::new(resident);
        }
        let closed = Arc::make_mut(&mut state);
        closed.completed = true;
        closed.owns_work = false;
        closed.idle = false;
        closed.ready = false;
        closed.failure = None;
        closed.close.completed = true;
        closed.close.owns_work = false;
        closed.close.closing = true;
        closed.provider_parked |= snapshot_parked;
        let parked = closed.provider_parked;
        drop(state);
        for update in updates {
            (self.0.notify)(update);
        }
        if !settled {
            (self.0.notify)(Update::RetainedOutcomes);
        }
        if parked {
            (self.0.notify)(Update::Presentation);
        }
    }
    fn endpoint_failed(&self, error: &str) -> bool {
        terminal_endpoint_error(error, self.0.identity.record.holder.is_current())
    }
    fn publish_unavailable(&self, error: &str) {
        self.publish_lost(error, !self.0.identity.record.holder.is_current());
    }
    /// The helper closed its end, which says nothing yet of its process.
    fn publish_hung_up(&self, error: &str) {
        if !self.0.stop.load(Ordering::Acquire) {
            let dead = self.0.identity.record.holder.exits_within(HELPER_EXIT);
            self.publish_lost(error, dead);
        }
    }
    /// The attachment is lost, and its helper's process with it when `dead`.
    pub(in crate::chat::runtime) fn publish_lost(&self, error: &str, dead: bool) {
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        let reason = if dead {
            "The retained Claude actor exited; exact provider cleanup and unfinished input outcomes are unconfirmed".to_owned()
        } else {
            format!("This retained actor attachment is no longer authoritative: {error}")
        };
        let generation;
        {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.0.stop.load(Ordering::Acquire) {
                return;
            }
            let state = Arc::make_mut(&mut state);
            state.failure = Some(reason.clone());
            state.ready = false;
            state.idle = false;
            state.busy = false;
            state.waiting = false;
            state.working = false;
            state.activity = crate::agent::ActivityState::Unknown;
            state.owns_work = true;
            state.helper_lost = dead;
            state.attachment_lost = true;
            generation = state.generation;
        }
        for pending in &mut *self.0.pending.lock().unwrap_or_else(|p| p.into_inner()) {
            if let Some(reply) = pending.reply.take() {
                tracing::warn!(
                    sequence = pending.identity.sequence,
                    %reason,
                    "a retained input's outcome is unknown; it must not be regenerated"
                );
                let _ = reply.send(Err(Rejection::Unacknowledged(STOPPED_INPUT.into())));
            }
        }
        (self.0.notify)(Update::Activity {
            state: crate::agent::ActivityState::Unknown,
            generation,
            background: None,
        });
        (self.0.notify)(Update::Observed { generation });
        (self.0.notify)(Update::Presentation);
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
        self.notify_input_settled();
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::chat::runtime) fn pinned_launch_directory(
        &self,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, Arc<File>), String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        let deadline = Instant::now() + TIMEOUT;
        let (response, mut descriptors) = (|| {
            let control = registry::connect_until(&self.0.socket, deadline)
                .map_err(|error| error.to_string())?;
            verify_peer(&control, &self.0.identity.record)?;
            deadline_io::send_until(
                &control,
                &Invocation {
                    proof: self.0.proof.clone(),
                    epoch: Some(self.0.epoch),
                    method: "pinned_directory".into(),
                    args: Value::Null,
                },
                deadline,
            )?;
            let received = crate::descriptor_frame::receive_json_with_fds_until::<
                Result<crate::agent_execution::DirectoryIdentity, String>,
            >(
                &control,
                deadline,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )?;
            verify_replied_peer(&control, &self.0.identity.record)?;
            Ok::<_, String>(received)
        })()
        .map_err(|error| interrupted_request("pinned_directory", error))?;
        match response {
            Err(error) => Err(error),
            Ok(identity) => {
                if descriptors.len() != 1 {
                    return Err(
                        "Retained provider did not transfer exactly one directory descriptor"
                            .into(),
                    );
                }
                let directory = Arc::new(File::from(descriptors.remove(0)));
                crate::chat::protocol::validate_launch_directory(&directory, identity)?;
                Ok((identity, directory))
            }
        }
    }
}

#[cfg(test)]
mod tests;

// Runs the real helper beneath a private subreaper, which only Linux has.
#[cfg(all(test, target_os = "linux"))]
#[path = "recognition_tests.rs"]
mod recognition_tests;

// Runs the real helper beneath a private subreaper, which only Linux has.
#[cfg(all(test, target_os = "linux"))]
#[path = "acp_tests.rs"]
mod acp_tests;

#[cfg(test)]
#[path = "identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
#[path = "transport_deadline_tests.rs"]
mod deadline_tests;

#[path = "transport_reads.rs"]
mod reads;

#[path = "transport_connections.rs"]
mod connections;

#[cfg(test)]
#[path = "transport_connection_tests.rs"]
mod connection_tests;

#[cfg(test)]
#[path = "transport_push_tests.rs"]
mod push_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "transport_scripted_helper.rs"]
pub mod scripted_helper;

#[path = "transport_push.rs"]
mod push;

#[path = "transport_binary.rs"]
mod binary;

#[cfg(test)]
mod frame_capability_tests;
