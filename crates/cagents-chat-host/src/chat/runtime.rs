//! Daemon-owned, non-PTY provider actor. Detaching never stops its transport.
use super::native_holder::Holder;
#[cfg(target_os = "linux")]
use super::native_holder::NativeExit;
use super::{
    AgentAddress, Command, Event, Item, ItemContent, Phase, Snapshot, Subagent, ToolStatus,
    protocol::{
        Adapter, EmbeddedFrame, HeldPrompt, HeldStop, ProcessSpec, PromptAcknowledgement,
        SetupError, Step, TransportSpec,
    },
};
use crate::account::LiveReport;
use crate::agent::{ActivityState, background::Background};
use crate::agent_execution::mailbox::{ReceiptLookup, Recognizer as MailboxRecognizer};
use crate::daemon::owned_children::DetachedWork;
#[cfg(all(test, target_os = "linux"))]
use std::process::{Child, Stdio};
#[cfg(any(test, feature = "test-support"))]
pub use std::sync::atomic::AtomicUsize;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(test)]
use std::{os::unix::process::CommandExt, process::Command as Process};
mod branching;
mod change_file;
mod child_diagnostics;
mod child_excerpt;
mod child_text_copy;
#[cfg(any(test, feature = "test-support"))]
pub mod courier_tests;
mod delivery;
mod login_probe;
use crate::chat::DeliveryKey;
pub use delivery::{
    Deliveries, Delivery, Unanswered, try_out as try_deliveries,
    try_writing as try_writing_deliveries,
};
mod actor;
mod execution;
mod handle;
mod joins;
pub use joins::LocalWorkers;
mod listed_commands;
mod local_handle;
mod process;
pub(super) use execution::STDERR_KEPT;
use process::{
    ChildGuard, DetachedDecision, FlushedCommand, QueuedPromptWrite, QueuedWrite,
    REMAINING_OUTPUT_WAIT, limit_to_buffered_pipe_bytes, next_newline, nonblocking, spawn_provider,
};
mod projection;
mod request_ids;
#[cfg(test)]
pub(crate) use projection::project_events_for_test;
use projection::{
    MAX_SUBAGENT_HISTORY_BYTES, Retired, apply_projected_event, end_confirmed_turn,
    record_turn_outcome, recover_history_error, recover_login_error, stop_snapshot_steps,
    stop_snapshot_subagents,
};
#[cfg(test)]
use projection::{apply_event, subagent, trim_subagents};
pub use request_ids::names_one_prompt;
#[cfg(target_os = "linux")]
mod provider_exec;
pub use handle::CompactionOwner;
pub use handle::ReadFailure;
#[cfg(any(test, feature = "test-support"))]
pub use handle::RetainedInputOutcome;
pub use handle::{Handle, InteractiveTurn, LocalInputStatus, ProviderState, RetainedLiveState};
/// Process evidence only, without the reader lease: no retirement authority.
pub use retained_actor::execution_exit::abandoned as retained_actor_abandoned;
pub use retained_actor::execution_exit::codex_abandoned as codex_execution_abandoned;
pub(super) use retained_actor::execution_exit::codex_owner_abandoned;
#[cfg(target_os = "linux")]
pub(super) use retained_actor::execution_exit::native_holder_exit;
pub(super) use retained_actor::execution_exit::wait_for_exact_exit;
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::journal::ContinuityLoss;
pub use retained_actor::journal::OutboxEntry;
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::transport::scripted_helper::{Script, ScriptedHelper};
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
pub use retained_actor::transport::startup_observation;
pub use retained_actor::transport::{
    ActorIdentity, ActorInspection, RetirementInspection, RetirementUnconfirmed,
    VerifiedRetirement, requires_uuid_session_id, retained_continuity,
    supports_retained_json_lines,
};
mod retained_actor;
/// Synthetic retained-actor receipts for the daemon's collection tests.
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::receipt_fixture as retained_receipt_fixture;
pub use retained_actor::{
    collect_final_snapshot_storage, export_final_snapshots_for_downgrade,
    start_final_snapshot_storage,
};
mod store;
use super::turn_work::TurnWork;
pub use store::Unread;
mod websocket;
pub use store::Store;
#[cfg(test)]
pub(crate) use store::history_test;

/// The refusal to interrupt a run that has already stopped being the
/// provider's active turn, so a caller can tell a turn that ended first
/// from a provider that would not stop.
pub const RUN_NO_LONGER_ACTIVE: &str = "The requested run is no longer the provider's active turn";

/// The refusal to stop a turn that ended while another began, which goes on.
pub const ANOTHER_TURN: &str = "the turn to stop had ended, and another one began";

/// The refusal of a conditional idle close whose actor was idle at a newer
/// generation. Nothing closed, so the caller may take a new snapshot and
/// retry. A retained helper reports it as this exact text.
pub(crate) const IDLE_CLOSE_CHANGED: &str = "Provider state changed before conditional idle close";
pub(crate) const IDLE_CLOSE_UNREADY: &str = "The conversation's provider still has work in flight, so it was left open. Try again in a moment.";

/// How [`idle_close_refusal`] says that a turn holds the conversation, and how
/// it ends when only subagents do. A retained helper reports both as this
/// exact text.
const IDLE_CLOSE_BUSY: &str =
    "The conversation is busy or waiting for an answer, so it was left open.";
const IDLE_CLOSE_HELD: &str = " to let it close.";

/// Whether a conditional idle close failed because the conversation had work
/// under way. Nothing closed then. Any other failure may have come partway
/// through closing.
pub fn idle_close_left_open(failure: &str) -> bool {
    failure == IDLE_CLOSE_BUSY || failure.ends_with(IDLE_CLOSE_HELD)
}

/// Outcome of an actor's conditional idle-close claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleCloseOutcome {
    /// The actor was idle at the requested generation and is now closing.
    Granted,
    /// The actor was idle, but its generation moved on; nothing closed.
    Changed,
    /// The provider still has transient work in flight (such as a partial
    /// output frame or pending control) rather than an active turn or
    /// permission request; nothing closed, and the caller may retry.
    Unready,
}

fn session_id_if_available<T>(
    state: &Mutex<T>,
    session_id: impl FnOnce(&T) -> &Option<String>,
) -> Option<Option<String>> {
    let state = match state.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    Some(session_id(&state).clone())
}
/// How many prompts may await the provider's own answer at once.
const MAX_PROMPT_REPLIES: usize = 64;
/// How long the asker waits for a conversation made from this one: longer than
/// [`branching`] gives the provider, so that it hears how that went.
const BRANCH_ACKNOWLEDGEMENT: Duration = Duration::from_secs(75);
/// How long a caller waits for the actor to acknowledge a command before its
/// outcome is unknown.
const COMMAND_ACKNOWLEDGEMENT: Duration = Duration::from_secs(10);

/// A command the actor did not acknowledge in time, which it may still run.
fn unacknowledged_command() -> Rejection {
    Rejection::Unacknowledged(crate::chat::failure::COMMAND_UNACKNOWLEDGED.into())
}

fn diagnostic_copy_item<'a>(
    state: &'a Snapshot,
    id: &str,
    source: &super::TextCopySource,
) -> Option<&'a Item> {
    let index = state
        .text_copy_sources
        .children
        .get(id)?
        .iter()
        .position(|current| current.as_ref() == Some(source))?;
    let item = state
        .subagents
        .iter()
        .find(|agent| agent.id == id)?
        .items
        .get(index)?;
    child_diagnostics::marked(item).then_some(item.as_ref())
}

/// The most one frame written to a provider may hold.
const FRAME_LIMIT: usize = 32 * 1024 * 1024;
/// The most one frame read from a provider may hold. A page of a saved
/// conversation is one frame with every screenshot in it, and refusing it
/// ends the chat each time it opens. The buffer grows only as far as a frame
/// needs.
const READ_LIMIT: usize = 128 * 1024 * 1024;
/// A settled provider has no partial frame to preserve. Keep enough space for
/// ordinary protocol lines, but do not make every retained actor keep the
/// largest tool result it has ever received.
const IDLE_FRAME_BUFFER_CAPACITY: usize = 64 * 1024;
const STATE_LIMIT: usize = 1024 * 1024;
const QUEUE_LIMIT: usize = 64 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const OWNERSHIP_ACKNOWLEDGEMENT: Duration = Duration::from_secs(10);
/// How long provider frames can keep extending an unfinished initialization.
/// Hooks, MCP servers and a large resume can legitimately outlast `IO_TIMEOUT`.
const STARTUP_LIMIT: Duration = Duration::from_secs(300);
// Pipe EOF may precede the kernel's child-exit publication. Do not turn that
// short interval into an uncertain provider owner, or wait for a live writer.
pub(super) const PROTOCOL_EXIT_GRACE: Duration = Duration::from_millis(100);
/// How long a provider whose input closed for a restart may take to exit on
/// its own, saving its conversation, before it is stopped.
const RESTART_EXIT_GRACE: Duration = Duration::from_secs(2);
const PRESENT_INTERVAL: Duration = Duration::from_millis(50);
/// How long earlier pages are read on for at a time, for a search or a reader
/// on the way back.
const READ_ON_SLICE: Duration = Duration::from_millis(20);
/// Frames parsed per poll iteration: bounded so a provider flood cannot starve
/// the stdin writer or queued UI commands.
const FRAMES_PER_POLL: usize = 256;
/// Queued stdin bytes above which new commands wait for the provider to read.
const QUEUE_BACKPRESSURE: usize = QUEUE_LIMIT / 2;

/// History readers to hold before their first frame, by working directory.
/// Start returns once the worker is running, before it applies that frame, so
/// a caller can observe a reader with nothing applied yet. Holding one makes
/// that interleaving certain rather than occasional.
#[cfg(any(test, feature = "test-support"))]
pub static HELD_HISTORY_READERS: Mutex<Vec<(std::path::PathBuf, std::sync::mpsc::Receiver<()>)>> =
    Mutex::new(Vec::new());

/// Hold the next history reader started in `directory` before it applies its
/// initial frame, until the returned sender sends or is dropped.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_history_reader(directory: &std::path::Path) -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel();
    HELD_HISTORY_READERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((directory.to_owned(), held));
    release
}

#[cfg(any(test, feature = "test-support"))]
pub fn await_history_release(directory: &std::path::Path) {
    let held = {
        let mut held = HELD_HISTORY_READERS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        held.iter()
            .position(|(held, _)| held == directory)
            .map(|index| held.remove(index).1)
    };
    if let Some(held) = held {
        let _ = held.recv();
    }
}

/// The refusal of a decline-only answer whose action the provider doesn't
/// read as turning the request down, or whose request is no longer pending.
pub const NOT_A_DECLINE: &str = "A settled run may only decline a current pending request";

#[derive(Clone, Copy)]
enum IdleClose {
    Default,
    Capacity(DetachedWork),
    AccountSwitch(DetachedWork),
    Retirement {
        detached: DetachedWork,
        expires_at: Duration,
    },
}

impl IdleClose {
    fn detached_work(self) -> Option<DetachedWork> {
        match self {
            Self::Default => None,
            Self::Capacity(detached)
            | Self::AccountSwitch(detached)
            | Self::Retirement { detached, .. } => Some(detached),
        }
    }
}

/// How [`Actor::guard_answer`] words its refusals for one kind of
/// answer.
#[derive(Clone, Copy)]
struct AnswerGuard {
    late: &'static str,
    lasting: &'static str,
    /// Whether the person gives it, as only they may answer some requests.
    by_person: bool,
}

enum ActorCommand {
    RetainedProvider {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
        by_agent: bool,
        effects: Arc<AtomicU8>,
    },
    /// See [`super::protocol::Adapter::mode_chosen_by_person`].
    ChooseMode(String),
    /// Boxed: rare, and several times the size of every other command.
    UpdateSource(Box<SourceUpdate>),
    /// An answer given in the person's place; see [`crate::chat::ReviewedAnswer`].
    Reviewed(Box<crate::chat::ReviewedAnswer>),
    /// Adds an item the daemon wrote itself, which starts no work.
    Note(Box<super::Item>),
    /// The person's answer from outside the conversation; see
    /// [`crate::chat::PendingAnswer`].
    Pending(Box<crate::chat::PendingAnswer>),
    Provider {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
        /// An agent gave this answer, or someone the daemon can't tell from
        /// one, so it may only answer that request alone, and not one that
        /// only a person may answer.
        by_agent: bool,
    },
    /// Courier input must not pass over a request arriving after its scan,
    /// and arrives only as its entry says.
    CourierPrompt {
        text: String,
        entry: CourierEntry,
        /// Told once a steer is written and its answer is left to the
        /// provider, so the courier need not wait for that answer.
        written: Option<crossbeam_channel::Sender<()>>,
    },
    IdleCompact(Option<uuid::Uuid>),
    /// Dispatches [`Command::SendQueuedNow`] only if the adapter still holds
    /// its queue solely for a usage limit (`limit_held_queue()`), preventing a
    /// race against a concurrent reader Stop upgrading the hold to `ForReader`.
    SendLimitHeldQueueNow,
    /// See [`super::protocol::Adapter::goal_stayed_behind`].
    GoalStayedBehind(String),
    CheckUpdateReadiness(crossbeam_channel::Sender<UpdateReadiness>),
    /// See [`super::protocol::Adapter::mode_wait`].
    ModeWait(crossbeam_channel::Sender<Option<String>>),
    #[cfg(target_os = "macos")]
    VerifyUpdateRelease,
    PinnedLaunchDirectory(
        crossbeam_channel::Sender<
            Result<
                (
                    crate::agent_execution::DirectoryIdentity,
                    Arc<std::fs::File>,
                ),
                String,
            >,
        >,
    ),
    Interrupt {
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        /// Someone asked for it, rather than the daemon for its own ends;
        /// see [`super::protocol::Adapter::interrupt_by_owner`].
        by_owner: bool,
        /// Who asked for it, which the turn's marker says.
        by: Option<crate::chat::StopCause>,
    },
    InterruptTurn {
        generation: u64,
        by: Option<crate::chat::StopCause>,
    },
    /// Stops one task left running, by its `item`; see
    /// [`super::protocol::Adapter::stop_task`].
    StopTask(String),
    /// See [`super::protocol::Adapter::branch_before`]. It is answered once
    /// the new conversation is made, or why it wasn't is known.
    BranchBefore {
        item: String,
        name: String,
    },
}

impl ActorCommand {
    fn chooses_mode(&self) -> bool {
        matches!(
            self,
            Self::ChooseMode(_)
                | Self::Provider {
                    command: Command::SetPermissionMode { .. },
                    ..
                }
                | Self::RetainedProvider {
                    command: Command::SetPermissionMode { .. },
                    ..
                }
        )
    }
}

struct SourceUpdate {
    source: super::Session,
    execution_console: Option<crate::model::LaunchRecipe>,
    paired_holder: Option<crate::terminal::holder::Record>,
}

/// A refusal before a Step is prepared proves no provider effects; after a
/// Step is admitted, an uncertain acknowledgement never authorizes replay.
struct InputEffects(Option<Arc<AtomicU8>>);
impl InputEffects {
    fn possible(&self) {
        if let Some(effects) = &self.0 {
            effects.store(2, Ordering::Release);
        }
    }
}
impl Drop for InputEffects {
    fn drop(&mut self) {
        if let Some(effects) = &self.0 {
            let _ = effects.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

enum CommandRequest {
    Actor(ActorCommand, CommandReply),
    CloseIfIdle(IdleCloseRequest),
}

struct IdleCloseRequest {
    generation: u64,
    mode: IdleClose,
    /// True only when the caller is taking custody of a usage-limit-held queue
    /// to carry onto a successor, so the actor clears `state.queued_messages`
    /// while leaving `exited_recovery_queue` populated for handover.
    carry_limit_queue: bool,
    reply: crossbeam_channel::Sender<Result<IdleCloseOutcome, Rejection>>,
    deadline: Instant,
    /// Serializes the caller's timeout with publication of the decision.
    acknowledgement: Arc<Mutex<()>>,
}

const MAX_LOCAL_NAMES: usize = 4096;

struct LocalNamed {
    sequence: u64,
    taken: bool,
}

#[derive(Default)]
struct LocalNames {
    next_sequence: u64,
    entries: std::collections::HashMap<String, LocalNamed>,
}

impl LocalNames {
    fn reserve(&mut self, names: Vec<String>) -> Result<u64, Rejection> {
        if names.iter().any(|name| self.entries.contains_key(name)) {
            return Err(Rejection::Refused(ALREADY_TAKEN.into()));
        }
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let sequence = self.next_sequence;
        for name in names {
            self.entries.insert(
                name,
                LocalNamed {
                    sequence,
                    taken: false,
                },
            );
        }
        while self.entries.len() > MAX_LOCAL_NAMES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, named)| named.sequence)
                .map(|(name, _)| name.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
        Ok(sequence)
    }

    fn rollback(&mut self, sequence: u64) {
        self.entries.retain(|_, named| named.sequence != sequence);
    }

    fn finish(&mut self, sequence: u64, outcome: &Result<(), Rejection>) {
        if matches!(outcome, Err(Rejection::Refused(_))) {
            self.rollback(sequence);
        } else {
            self.finish_unknown(sequence);
        }
    }

    fn finish_unknown(&mut self, sequence: u64) {
        for named in self.entries.values_mut() {
            named.taken |= named.sequence == sequence;
        }
    }

    fn taken(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter(|name| self.entries.get(*name).is_some_and(|named| named.taken))
            .cloned()
            .collect()
    }

    fn pending(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter(|name| self.entries.get(*name).is_some_and(|named| !named.taken))
            .cloned()
            .collect()
    }
}

/// Where the actor answers a command: taken, or why not.
struct CommandReply {
    sender: crossbeam_channel::Sender<Result<(), Rejection>>,
    names: Option<(Arc<Mutex<LocalNames>>, u64, AtomicBool)>,
}

impl CommandReply {
    fn plain(sender: crossbeam_channel::Sender<Result<(), Rejection>>) -> Self {
        Self {
            sender,
            names: None,
        }
    }

    fn named(
        sender: crossbeam_channel::Sender<Result<(), Rejection>>,
        names: Arc<Mutex<LocalNames>>,
        sequence: u64,
    ) -> Self {
        Self {
            sender,
            names: Some((names, sequence, AtomicBool::new(false))),
        }
    }

    fn cancel(&self) {
        if let Some((names, sequence, settled)) = &self.names
            && !settled.swap(true, Ordering::AcqRel)
        {
            names
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .rollback(*sequence);
        }
    }

    fn send(
        &self,
        outcome: Result<(), Rejection>,
    ) -> Result<(), crossbeam_channel::SendError<Result<(), Rejection>>> {
        if let Some((names, sequence, settled)) = &self.names
            && !settled.swap(true, Ordering::AcqRel)
        {
            names
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .finish(*sequence, &outcome);
        }
        self.sender.send(outcome)
    }
}

impl Drop for CommandReply {
    fn drop(&mut self) {
        if let Some((names, sequence, settled)) = &self.names
            && !settled.swap(true, Ordering::AcqRel)
        {
            names
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .finish_unknown(*sequence);
        }
    }
}

/// How the courier gives a conversation messages from other sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CourierEntry {
    /// The conversation is idle; they start its next turn.
    Prompt,
    /// The conversation's turn runs and its agent takes messages into it;
    /// they are steered into that turn, as the person's own would be.
    Steer,
}

/// Why a provider command may not have taken effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The actor never took the command, or refused it before effects were possible.
    Refused(String),
    /// The actor did not answer in time, or failed after effects became possible;
    /// the provider may still receive it. Never replay automatically.
    Unacknowledged(String),
}

/// Retained actors carry admission refusals as strings in their input receipts.
const RUN_BUSY: &str = "The provider is no longer idle for the accepted run";
const COURIER_BUSY: &str = "The conversation is no longer idle for courier delivery, or the person's queued message goes first";
const COURIER_NOT_STEERABLE: &str = "The conversation's turn no longer takes a message from another session, or what the person queued or must answer goes first";
/// A helper has something of the input already: a daemon that stopped before
/// it noted so gave it. [`Handle::already_taken`] says what.
pub const ALREADY_TAKEN: &str = "The conversation already has part of this input";
const COMPACT_UNSUPPORTED: &str = "This conversation does not support compaction";
const LIMIT_HELD_QUEUE_GONE: &str =
    "The conversation no longer has a usage-limit-held queue to send";
const COMPACTION_PENDING: &str = "A compaction request is still waiting for the provider";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleCompaction {
    Submitted,
    Busy,
    /// The command was refused before any effect and admission may recover
    /// without emitting an idle edge.
    Retry,
    Unsupported,
}

impl Rejection {
    /// The actor declined an exact run at its prompt admission check, before
    /// any provider write or possible effect.
    pub fn run_busy(&self) -> bool {
        matches!(self, Self::Refused(reason) if reason == RUN_BUSY)
    }
}

/// A conversation's answer to the courier's prompt. A steer's provider can
/// give it after the courier has stopped waiting, so the courier may take it
/// later instead.
#[derive(Debug)]
pub struct CourierAnswer {
    reply: delivery::Reply,
    admitted: bool,
}

impl CourierAnswer {
    fn answered(outcome: Result<(), Rejection>) -> Self {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let _ = reply.send(outcome);
        Self {
            reply: answer,
            admitted: true,
        }
    }

    /// An answer still to come, from a conversation that has `admitted` the
    /// prompt or has yet to reach it.
    pub(crate) fn pending(reply: delivery::Reply, admitted: bool) -> Self {
        Self { reply, admitted }
    }

    /// Whether the conversation took the prompt in for its provider, whose
    /// answer is to come, rather than having yet to reach it: a local actor
    /// wrote it to the provider, or a retained conversation's helper
    /// admitted it.
    pub fn admitted(&self) -> bool {
        self.admitted
    }

    /// The answer, if it comes within `wait`.
    pub fn within(&self, wait: Duration) -> Option<Result<(), Rejection>> {
        match self.reply.recv_timeout(wait) {
            Ok(outcome) => Some(outcome),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Some(Err(unanswered())),
        }
    }

    /// The answer, however long it takes. A conversation that goes without
    /// giving one may still have taken the prompt.
    pub fn wait(self) -> Result<(), Rejection> {
        self.reply.recv().unwrap_or_else(|_| Err(unanswered()))
    }
}

fn unanswered() -> Rejection {
    Rejection::Unacknowledged(
        "The conversation went before it said whether it took the courier's prompt".into(),
    )
}

/// A holder's pending answer to whether preparing could release its
/// app-server; see [`LocalHandle::ask_update_release`].
#[cfg(target_os = "macos")]
pub enum UpdateRelease {
    Pending(crossbeam_channel::Receiver<Result<(), Rejection>>),
    Answered(Result<(), Rejection>),
}

#[cfg(target_os = "macos")]
impl UpdateRelease {
    /// The holder's own refusal, if it answers one by `deadline`. Anything
    /// short of a definite answer is `None`: preparing asks again.
    pub fn refusal(self, deadline: Instant) -> Option<String> {
        let answer = match self {
            Self::Pending(response) => response.recv_deadline(deadline).ok()?,
            Self::Answered(answer) => answer,
        };
        match answer {
            Err(Rejection::Refused(reason)) => Some(reason),
            _ => None,
        }
    }
}

impl From<Rejection> for String {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Refused(error) | Rejection::Unacknowledged(error) => error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UpdateReadiness {
    Idle,
    Busy,
    Unready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedWaiting {
    Current,
    Superseded,
    Resolved,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Update {
    /// Helper outbox has uncommitted semantic evidence; wake the host broker.
    RetainedOutcomes,
    Execution {
        run: crate::model::RunId,
        update: crate::agent_execution::Update,
    },
    Attention(crate::notifications::Evidence),
    /// Immutable same-frame context; optional only when the frame context
    /// budget is exhausted. Never resample a later Snapshot for this outcome.
    AttentionContext {
        evidence: crate::notifications::Evidence,
        content: Option<crate::notifications::Content>,
    },
    Presentation,
    Observed {
        generation: u64,
    },
    Activity {
        state: ActivityState,
        generation: u64,
        /// What goes on for an agent that does nothing itself; see
        /// [`super::Snapshot::background`]. A retained helper's is read from
        /// its resident metadata, so this never crosses its wire.
        #[serde(skip)]
        background: Option<Background>,
    },
    /// The provider began taking prompts, which leaves activity unchanged.
    Ready,
    /// The parent can accept a new prompt, independently of running children,
    /// or one it already accepted is no longer held behind what the person
    /// queued with the provider, so the courier may start a turn.
    PromptAvailable,
    /// The provider reported on the account the conversation runs on. It
    /// concerns every surface showing the account, whatever this
    /// conversation's visibility, and changes nothing in the snapshot.
    AccountUsage {
        report: LiveReport,
        /// Unix milliseconds at which the runtime read the report.
        observed_at: u64,
    },
    /// The provider said how it addresses another of the conversation's
    /// subagents. Every address known so far, which only accumulate; the
    /// snapshot, whose layout older peers share, holds none.
    AgentAddresses(Vec<AgentAddress>),
    ActiveModel {
        revision: u64,
        model: Option<super::ActiveModel>,
    },
    ConversationNameChanged,
    /// The conversation's record changed for its Work reader. A retained
    /// helper's is read from its resident metadata, so this never crosses its
    /// wire.
    #[serde(skip)]
    RecordChanged,
    /// Local edge for directory readers. Retained helpers carry the failure
    /// in resident metadata, from which the host emits its own edge.
    #[serde(skip)]
    FailureChanged,
    /// The provider ended holding messages it never took, which the handle's
    /// `exited_recovery_queue` now gives. Sent before the exit shows
    /// anywhere, for the daemon to save them first. A retained helper saves
    /// its own.
    #[serde(skip)]
    QueueEnded,
    /// The provider has begun a real turn, even if the public activity state
    /// was already Working or the frame also recorded its completion.
    #[serde(skip)]
    TurnStarted {
        generation: u64,
    },
    /// The answer to a side question, for the surfaces showing the
    /// conversation. It changes nothing in the snapshot or the store.
    SideAnswer(super::SideAnswer),
    /// What the provider will run by itself changed, as its outline (see
    /// [`super::Schedule::outline`]), sampled at the snapshot `generation`.
    /// Every subscriber is told, shown or not. A retained helper's is read
    /// from its resident metadata, so this never crosses its wire.
    #[serde(skip)]
    Schedule {
        generation: u64,
        schedule: super::Schedule,
    },
    /// The commands the provider runs in the background changed; see
    /// [`super::Snapshot::background_commands`]. For the daemon alone, which
    /// reads a retained helper's from its resident metadata.
    #[serde(skip)]
    BackgroundCommands(Vec<String>),
    /// The chat was asked something, or came to rest; see
    /// [`super::Snapshot::latest`]. For the daemon alone, as the commands are.
    #[serde(skip)]
    Latest(Arc<super::latest::Latest>),
    /// What the conversation's next process has to finish changed; see
    /// [`super::Snapshot::left_to_do`]. For the daemon alone, which saves it
    /// at once. No provider that says any has a retained helper.
    #[serde(skip)]
    LeftToDo,
    /// A fork was made, or it is known what that lacks; see
    /// [`super::Snapshot::fork_made`]. For the daemon alone, which saves it
    /// before the fork opens.
    #[serde(skip)]
    ForkMade(super::ForkMade),
    #[cfg(test)]
    #[serde(skip)]
    LoginVerificationFinished {
        recovered: bool,
    },
}

/// The conversation's current turn generation, whether cagents started it on
/// schedule, whether it is still running and how it ended, sampled atomically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnState {
    pub generation: u64,
    /// Whether this turn was started by [`Command::RunScheduled`], or `None`
    /// from a retained helper that predates reporting it.
    pub scheduled: Option<bool>,
    /// Whether a turn is currently running (not idle and not completed).
    pub running: bool,
    /// How its provider said the turn ended, or `None` until it does and from
    /// a retained helper that predates reporting it. The error of one that
    /// failed can still follow; see [`Handle::failure`].
    pub outcome: Option<crate::notifications::Kind>,
}

pub struct ConversationNaming {
    pub session: Option<String>,
    pub provider: Option<String>,
    pub provider_cleared: bool,
    pub opening: Option<super::OpeningTitle>,
}

impl ConversationNaming {
    fn of(state: &super::Snapshot) -> Self {
        Self {
            session: state.session_id.clone(),
            provider: state.title.clone(),
            provider_cleared: state.provider_title_cleared,
            opening: state.opening_title.clone(),
        }
    }

    pub fn title(&self) -> Option<(String, crate::model::ChannelTitleSource)> {
        use crate::model::ChannelTitleSource::{Prompt, Provider};
        self.provider
            .as_deref()
            .and_then(crate::workspace_model::channel_title)
            .map(|title| (title, Provider))
            .or_else(|| {
                self.opening
                    .as_ref()
                    // Nothing it opened with says what it is about.
                    .filter(|title| !matches!(title, super::OpeningTitle::Conversation))
                    .map(|title| (title.text().to_owned(), Prompt))
            })
    }
}

/// The conversation's prompt cache activity, which the actor records and
/// its handle reads. Like the agent addresses, it stays out of the snapshot,
/// whose layout older peers share.
#[derive(Clone, Default)]
struct PromptCache(Arc<Mutex<crate::chat::prompt_cache::Tracker>>);

impl PromptCache {
    fn observe(&self, evidence: crate::chat::prompt_cache::Evidence) -> bool {
        // Without a clock nothing says when the request started.
        let Some(now) = observed_at() else {
            return false;
        };
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe(evidence, now)
    }

    fn activity(&self) -> crate::chat::prompt_cache::Activity {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).activity()
    }

    fn model(&self, model: Option<&str>) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .model(model);
    }
}

#[derive(Clone)]
struct LocalHandle(Arc<Inner>);

struct OwnedSocket(std::path::PathBuf);
impl Drop for OwnedSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(directory) = self.0.parent() {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

impl LocalHandle {
    pub(crate) fn same_actor(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum TitleUnavailable {
    Busy,
    Poisoned,
}

/// How the provider addresses a conversation's subagents, shared between its
/// actor, which learns them, and its handle, which reports them.
#[derive(Clone, Default)]
struct AgentAddresses(Arc<Mutex<BTreeMap<String, String>>>);

impl AgentAddresses {
    /// Records a step's addresses and says whether any were new. An address
    /// keeps the agent it first named.
    fn learn(&self, addresses: Vec<AgentAddress>) -> bool {
        use std::collections::btree_map::Entry;
        let mut known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        for AgentAddress { address, subagent } in addresses {
            if let Entry::Vacant(entry) = known.entry(address) {
                entry.insert(subagent);
                changed = true;
            }
        }
        changed
    }

    fn list(&self) -> Vec<AgentAddress> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(address, subagent)| AgentAddress {
                address: address.clone(),
                subagent: subagent.clone(),
            })
            .collect()
    }
}

/// Retained helpers publish resident metadata even without a reader. Optional
/// provider work also needs a live attachment to the daemon showing the chat.
struct RetainedObserver {
    changed: Box<dyn Fn() + Send + Sync>,
    connected: Box<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Default)]
struct CompactionReceipts {
    outcomes: VecDeque<(uuid::Uuid, crate::agent_execution::CompactionOutcome)>,
}

/// This is what weak handles name. Its contents move to the join service
/// when the last handle disappears, without keeping the handle usable.
struct Inner {
    actor: Option<Box<LocalActor>>,
    ready: Option<Arc<joins::Ready>>,
}

impl std::ops::Deref for Inner {
    type Target = LocalActor;
    fn deref(&self) -> &LocalActor {
        self.actor.as_deref().expect("only taken on final drop")
    }
}

#[derive(Default)]
struct LocalWorker {
    thread: Option<JoinHandle<()>>,
    // Retrying a holder RPC must not erase a failed join.
    panicked: bool,
}

struct LocalActor {
    commands: crossbeam_channel::Sender<CommandRequest>,
    wake: Mutex<UnixStream>,
    state: Arc<Mutex<Snapshot>>,
    confirmed_session: Arc<Mutex<Option<String>>>,
    antigravity_transcript_home: Option<super::protocol::AntigravityTranscriptHome>,
    agent_addresses: AgentAddresses,
    prompt_cache: PromptCache,
    /// Also set while a stop is unconfirmed: either way no turn may start yet.
    compaction_pending: Arc<AtomicBool>,
    limit_held_queue: Arc<AtomicBool>,
    courier_steering: Arc<CourierSteering>,
    courier_names: Arc<Mutex<LocalNames>>,
    compaction_receipts: Arc<Mutex<CompactionReceipts>>,
    visible: Arc<AtomicBool>,
    observe_next: Arc<AtomicBool>,
    record_observer: Option<Arc<RecordObserver>>,
    stop: Arc<AtomicBool>,
    provider_parked: Arc<AtomicBool>,
    provider_stopped: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
    exited_recovery_queue: Arc<Mutex<Option<Arc<[super::QueuedMessage]>>>>,
    stopped_continuity: Arc<Mutex<super::protocol::StoppedContinuity>>,
    /// [`super::protocol::Adapter::permission_mode_settled`] as the provider
    /// stopped.
    stopped_mode_settled: Arc<AtomicBool>,
    /// Whether a permission mode was refused because the chat was ending or had
    /// ended, so the one the provider had isn't the person's last choice.
    mode_refused: Arc<AtomicBool>,
    /// [`super::protocol::Adapter::mode_tells_all`], as of the last thing the
    /// provider said.
    mode_tells_all: Arc<AtomicBool>,
    /// [`super::protocol::Adapter::unanswered_permission_mode`] as the provider
    /// stopped.
    unanswered_mode: Arc<Mutex<Option<String>>>,
    /// [`super::protocol::Adapter::may_begin_by_itself`] as the provider
    /// stopped, or as far as it is known since.
    may_begin: Arc<AtomicBool>,
    /// Whether nothing is left of a server that ended by itself, or that lost
    /// its connection: neither it nor its holder.
    server_gone: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
    worker: Mutex<LocalWorker>,
    store: Arc<Mutex<Store>>,
    cache: store::SharedCache,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    recovery_environment: BTreeMap<String, String>,
    preserve_native: Arc<AtomicBool>,
    release_native: Arc<AtomicBool>,
    retain_cleanup_receipt: Arc<AtomicBool>,
    /// What closing does with the work the provider already detached, once
    /// its owner decides. See [`DetachedDecision`].
    detached_work: Arc<DetachedDecision>,
    /// Who closes the conversation, where someone does; see
    /// [`Handle::decide_close_cause`].
    close_cause: Arc<Mutex<Option<crate::chat::StopCause>>>,
    #[cfg(target_os = "macos")]
    completed_descendants: Arc<Mutex<Option<crate::daemon::descendants::Tracker>>>,
    /// The answer to an update review's release question, until read.
    #[cfg(target_os = "macos")]
    update_release: Mutex<Option<crossbeam_channel::Receiver<Result<(), Rejection>>>>,
    detached_native: Arc<Mutex<Option<super::native_holder::Detached>>>,
    retained_native: Arc<Mutex<Option<super::native_holder::Holder>>>,
    native_installed: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    native_exit_pending: Arc<AtomicBool>,
    /// How often the holder a lost server left was asked to end.
    #[cfg(target_os = "linux")]
    holder_releases: std::sync::atomic::AtomicU8,
    history_only: bool,
    provider_process: Arc<Mutex<Option<crate::daemon::holder_registry::Process>>>,
    /// The running process's launch policy. A restart in a new permission
    /// mode replaces it; see [`Adapter::take_restart`].
    provider_policy: Arc<Mutex<ProviderPolicy>>,
    /// Milliseconds a launched server spent blocked behind another process's
    /// file lock before accepting. See [`Handle::startup_lock_wait`].
    startup_lock_wait: Arc<AtomicU64>,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(test), allow(dead_code))]
    idle_frame_buffer_capacity: Arc<AtomicUsize>,
}

/// Tells whoever follows a conversation's record that it changed, once after
/// each time they read it.
#[derive(Default)]
struct RecordObserver {
    armed: AtomicBool,
    changes: AtomicU64,
}

impl RecordObserver {
    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Whether the follower is to be told of a change now.
    fn tell(&self) -> bool {
        let tell = self.armed.swap(false, Ordering::AcqRel);
        if tell {
            self.changes.fetch_add(1, Ordering::AcqRel);
        }
        tell
    }

    /// How often it was told, for a follower in another process.
    fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }
}

/// What a running provider process was launched to allow.
#[derive(Clone, Default)]
pub(super) struct ProviderPolicy {
    pub(super) delegation_restrictions: Vec<crate::agent_execution::permission::Restriction>,
    pub(super) antigravity_startup:
        Option<super::protocol::acp::antigravity::StartupPermissionPolicy>,
    codex_idle: Option<super::protocol::codex::IdleResumePolicy>,
}

impl ProviderPolicy {
    /// Of the process `spec` is about to start.
    fn of(adapter: &dyn Adapter, spec: &ProcessSpec) -> Self {
        let metadata = adapter.provider_metadata();
        Self {
            delegation_restrictions: adapter.delegation_restrictions(spec),
            antigravity_startup: metadata.antigravity_startup_policy(),
            codex_idle: metadata.codex_idle_policy(),
        }
    }
}

enum NativeOwnership {
    New(
        Box<super::Session>,
        BTreeMap<String, String>,
        Option<UpgradeRestoreQueueBudget>,
    ),
    Adopted(
        Box<super::native_holder::Holder>,
        crate::daemon::holder_registry::Process,
    ),
}

/// File-lock wait shared by the daemon's entire upgrade restore. An actor
/// charges each sample as it waits, even before it can publish a chat.
#[derive(Clone)]
pub struct UpgradeRestoreQueueBudget(Arc<AtomicU64>);

impl Default for UpgradeRestoreQueueBudget {
    fn default() -> Self {
        const LIMIT: Duration = Duration::from_secs(60);
        Self(Arc::new(AtomicU64::new(LIMIT.as_nanos() as u64)))
    }
}

impl UpgradeRestoreQueueBudget {
    fn exhausted_after(&self, waited: Duration) -> bool {
        let nanos = u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX);
        let before = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                Some(remaining.saturating_sub(nanos))
            })
            .expect("the lock queue budget debit always updates the counter");
        nanos >= before
    }
}

/// Why the provider actor did not queue a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueRefusal {
    /// The actor has finished or is shutting down.
    Closed,
    /// Its command queue is full for now.
    Full,
}
impl QueueRefusal {
    const fn message(self) -> &'static str {
        match self {
            Self::Closed => "Provider actor is no longer accepting commands",
            Self::Full => "Chat command queue is full",
        }
    }
}

impl From<QueueRefusal> for String {
    fn from(refusal: QueueRefusal) -> Self {
        refusal.message().into()
    }
}

/// Validate local launch and adapter initialization before stopping an existing CLI.
pub fn preflight(spec: &ProcessSpec, initial: &mut Step) -> Result<Store, String> {
    preflight_for_start(spec, initial).map_err(|error| error.to_string())
}

pub fn preflight_for_start(spec: &ProcessSpec, initial: &mut Step) -> Result<Store, SetupError> {
    preflight_inner(spec, initial, false)
}

/// Only an authenticated retained server can restore its read-only connection
/// after the original directory was removed. Authorizing commands still check
/// the retained execution policy in the actor before any provider write.
pub fn preflight_retained_for_start(
    spec: &ProcessSpec,
    initial: &mut Step,
) -> Result<Store, SetupError> {
    if !matches!(spec.transport, TransportSpec::UnixWebSocket { .. }) {
        return Err("Retained preflight cannot launch a provider".into());
    }
    preflight_inner(spec, initial, true)
}

fn preflight_inner(
    spec: &ProcessSpec,
    initial: &mut Step,
    retained: bool,
) -> Result<Store, SetupError> {
    use std::os::unix::ffi::OsStrExt;
    if !retained
        && !matches!(spec.transport, TransportSpec::History)
        && !spec.working_directory.is_dir()
    {
        return Err(SetupError::Unavailable(
            "Provider working directory does not exist".into(),
        ));
    }
    if spec.program.is_empty()
        || spec.program.contains('\0')
        || spec.arguments.iter().any(|arg| arg.contains('\0'))
        || spec
            .environment
            .iter()
            .any(|(key, value)| key.is_empty() || key.contains(['\0', '=']) || value.contains('\0'))
    {
        return Err(
            "Provider launch contains invalid executable, argument, or environment data".into(),
        );
    }
    if matches!(
        spec.transport,
        TransportSpec::JsonLines | TransportSpec::OwnedUnixWebSocket { .. }
    ) {
        let paths = if spec.program.contains('/') {
            vec![spec.working_directory.join(&spec.program)]
        } else {
            let path = spec
                .environment
                .get("PATH")
                .cloned()
                .unwrap_or_else(|| "/usr/bin:/bin".into());
            std::env::split_paths(&path)
                .map(|directory| spec.working_directory.join(directory).join(&spec.program))
                .collect()
        };
        if !paths.iter().any(|path| {
            path.is_file()
                && std::ffi::CString::new(path.as_os_str().as_bytes())
                    .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
        }) {
            return Err(SetupError::Unavailable(
                crate::chat::failure::provider_not_installed(&spec.program),
            ));
        }
    }
    let mut queued = 0usize;
    for frame in &initial.writes {
        let mut count = ByteCounter(0);
        serde_json::to_writer(&mut count, frame)
            .map_err(|error| SetupError::Invalid(error.to_string()))?;
        if count.0 > FRAME_LIMIT {
            return Err("Provider initialization frame exceeds 32 MiB".into());
        }
        queued = queued.saturating_add(count.0 + 1);
    }
    if queued > QUEUE_LIMIT {
        return Err("Provider initialization exceeds stdin queue capacity".into());
    }
    let mut store = Store::new().map_err(SetupError::Unavailable)?;
    if spec.followed {
        store.follow();
    }
    store.file_cwd = Some(spec.working_directory.clone());
    let mut metadata = Vec::new();
    for mut event in initial.events.drain(..) {
        if let Event::Error {
            message,
            fatal: true,
        } = &event
        {
            return Err(SetupError::Invalid(message.clone()));
        }
        let lookup = recognize_event(spec.messages.as_deref(), &mut event);
        store.startup_receipt_retries.extend(lookup.pending);
        metadata.extend(store.apply_for_start(event)?);
    }
    let mut count = ByteCounter(0);
    // Addresses are delivered independently of the presentation and cover
    // the entire history, including pages the reader has not loaded yet.
    serde::Serializer::collect_seq(
        &mut serde_json::Serializer::new(&mut count),
        metadata
            .iter()
            .filter(|event| !matches!(event, Event::AgentAddress(_))),
    )
    .map_err(|error| SetupError::Invalid(error.to_string()))?;
    // Child transcripts are bounded presentation items, not long-lived
    // request/model metadata. The actor checks that metadata alone stays
    // under STATE_LIMIT after applying this initial batch.
    if count.0 > 4 * STATE_LIMIT {
        return Err("Provider initial presentation exceeds IPC capacity".into());
    }
    initial.events = metadata;
    Ok(store)
}
impl Drop for Inner {
    fn drop(&mut self) {
        let mut actor = self.actor.take().unwrap();
        actor.stop.store(true, Ordering::Release);
        let _ = actor
            .wake
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .write(&[1]);
        if let Some(ready) = &self.ready {
            ready.retire(actor);
        } else if let Some(worker) = actor
            .worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .thread
            .take()
            && worker.thread().id() != thread::current().id()
        {
            // A retained helper runs its one actor in a separate process.
            // There is no daemon host lock there and the worker must finish
            // before the helper sweeps its children and exits.
            let _ = worker.join();
        }
    }
}
impl super::protocol::LaunchCleanup for LocalHandle {
    fn cleanup(&self) -> Result<super::protocol::LaunchOutcome, String> {
        #[cfg(target_os = "macos")]
        if self.0.detached_work.get() == Some(DetachedWork::Spare) {
            return Err("Launch cleanup requires an exact detached-work stop".into());
        }
        self.request_stop();
        let deadline = Instant::now() + IO_TIMEOUT + super::TERMINATE_GRACE;
        while !self.is_completed()
            && !self.0.worker.try_lock().is_ok_and(|worker| {
                worker
                    .thread
                    .as_ref()
                    .is_none_or(std::thread::JoinHandle::is_finished)
            })
        {
            if Instant::now() >= deadline {
                return Err(
                    "Provider startup has not become quiescent; its cleanup owner is retained"
                        .into(),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.close()?;
        #[cfg(target_os = "macos")]
        if crate::daemon::adopted_orphans::sweeping() && !self.detached_cleanup_proved() {
            return Err("Retained launch did not prove detached provider cleanup".into());
        }
        Ok(super::protocol::LaunchOutcome::TeardownProved)
    }
}

struct Actor {
    /// See [`LocalActor::mode_refused`].
    mode_refused: Arc<AtomicBool>,
    /// See [`LocalActor::mode_tells_all`].
    mode_tells_all: Arc<AtomicBool>,
    /// A restart the adapter asked for, which ends [`Actor::run`] for the
    /// worker to carry out; see [`Adapter::take_restart`].
    restart: Option<super::protocol::ProviderRestart>,
    launch_account_scope: Option<crate::account::scope::LaunchAccountScope>,
    launch_context: Option<Arc<super::protocol::ExecutionContext>>,
    codex_parked_launch: Option<super::native_holder::CodexParkedLaunch>,
    codex_parked_proof: Option<super::native_holder::CodexParkedProof>,
    working_directory: std::path::PathBuf,
    child: Option<ChildGuard>,
    native_holder: Option<super::native_holder::Holder>,
    startup_lock_wait: Arc<AtomicU64>,
    upgrade_queue_budget: Option<UpgradeRestoreQueueBudget>,
    /// Whether this conversation's lack of durable continuity was logged.
    reconnect_only_reported: bool,
    /// Commands memory exhaustion stopped while this actor ran.
    command_stops: usize,
    expected_native_peer: Option<crate::daemon::holder_registry::Process>,
    native_peer: Option<crate::daemon::holder_registry::Process>,
    preserve_native: Arc<AtomicBool>,
    native_installed: Arc<AtomicBool>,
    adapter: Box<dyn Adapter>,
    provider_policy: Arc<Mutex<ProviderPolicy>>,
    state: Arc<Mutex<Snapshot>>,
    confirmed_session: Arc<Mutex<Option<String>>>,
    agent_addresses: AgentAddresses,
    prompt_cache: PromptCache,
    compaction_pending: Arc<AtomicBool>,
    limit_held_queue: Arc<AtomicBool>,
    /// Set when [`IdleClose::AccountSwitch`] closes a provider whose queue was
    /// held solely for a usage limit, so its snapshot clears `queued_messages`
    /// while `exited_recovery_queue` hands the exact messages to the move.
    carried_limit_queue: bool,
    courier_steering: Arc<CourierSteering>,
    compaction_receipts: Arc<Mutex<CompactionReceipts>>,
    tracked_compaction: Option<uuid::Uuid>,
    /// Set when [`Command::RunScheduled`] is accepted by the adapter, consumed
    /// when its [`Event::TurnStarted`] projects or cleared if the turn aborts.
    pending_scheduled_turn: bool,
    messages: Option<Arc<MailboxRecognizer>>,
    receipt_retries: ReceiptRetries,
    store: Arc<Mutex<Store>>,
    visible: Arc<AtomicBool>,
    /// What the adapter was last told of `visible`.
    adapter_visible: bool,
    observe_next: Arc<AtomicBool>,
    record_observer: Option<Arc<RecordObserver>>,
    stop: Arc<AtomicBool>,
    release_native: Arc<AtomicBool>,
    /// What teardown leaves running; see [`CommandRequest::CloseIfIdle`].
    detached_work: Arc<DetachedDecision>,
    /// Who closes the conversation, as its handle was told.
    close_cause: Arc<Mutex<Option<crate::chat::StopCause>>>,
    /// Stop attribution for pending and remembered stop markers.
    stops: super::protocol::session_core::StopAttribution,
    retain_cleanup_receipt: Arc<AtomicBool>,
    provider_parked: Arc<AtomicBool>,
    incoming: crossbeam_channel::Receiver<CommandRequest>,
    wake: UnixStream,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    retained_observer: Option<RetainedObserver>,
    resident_dirty: bool,
    followed_generation: Option<u64>,
    output: Vec<u8>,
    /// Prefix already checked for a delimiter in the incomplete stdio frame.
    scanned: usize,
    pending: VecDeque<QueuedWrite>,
    /// The provider's first model and effort replies may arrive separately.
    first_model_reply: Option<CommandReply>,
    /// The interactive callers waiting for the provider's exact reply to
    /// their prompt, by its request, oldest first.
    prompt_replies: VecDeque<(String, CommandReply)>,
    /// Those waiting to hear whether one task stopped, by the request, each
    /// until it has waited [`COMMAND_ACKNOWLEDGEMENT`].
    task_stops: Vec<(String, Instant, CommandReply)>,
    /// The courier waiting to hear whether the provider took its steer.
    courier_reply: Option<CommandReply>,
    /// The provider's output ended and every frame of it was read, so it
    /// said all it will.
    output_read: bool,
    /// The provider's stdout, kept past the read loop so that what a
    /// provider cagents closes wrote last can still be read.
    stdout_reserve: Option<std::fs::File>,
    offset: usize,
    queued: usize,
    stderr: VecDeque<u8>,
    indices: BTreeMap<String, usize>,
    retired: Retired,
    retained: usize,
    /// Cached JSON byte lengths of the large, rarely-changing catalog arrays
    /// (`models`, `commands`, `skills`) so `account_projection` does not
    /// re-serialize them on every turn, usage, status, or subagent event.
    catalog_bytes: actor::CatalogBytes,
    /// Only the active error published by the most recent history failure.
    /// Recovery must not erase an unrelated provider/cache error.
    history_error: Option<String>,
    login_recovery: Option<String>,
    /// What was too large for a waiting request to carry.
    change_files: change_file::ChangeFiles,
    /// The ids the provider's requests are shown and answered under. The
    /// adapter knows only the provider's own.
    request_ids: request_ids::RequestIds,
    login_probe: Option<login_probe::Probe>,
    branching: Option<branching::Branching>,
    /// Whoever asked for the conversation now being made from this one.
    branch_asked: Option<CommandReply>,
    dirty: bool,
    activity: ActivityState,
    /// What was last published beside `activity`.
    background: Option<Background>,
    /// Whether the provider was taking prompts when activity was last published.
    ready: bool,
    prompt_available: bool,
    /// Whether the courier could start a turn when activity was last published.
    courier_available: bool,
    /// Whether the courier could steer the running turn when activity was
    /// last published.
    courier_steers: bool,
    attention: TurnAttention,
    /// The parent turn as far as placing a reader's message in it goes.
    turn_work: TurnWork,
    execution: execution::Tracker,
    attention_baselined: bool,
    waiting_fingerprint: Option<String>,
    /// The schedule last published with [`Update::Schedule`], in full, so a
    /// frame that leaves it alone costs one comparison.
    published_schedule: super::Schedule,
    /// The commands last published with [`Update::BackgroundCommands`].
    published_commands: Vec<String>,
    /// What was left to do as [`Update::LeftToDo`] was last published.
    published_left: Option<String>,
    /// The fork last published with [`Update::ForkMade`].
    published_fork: Option<super::ForkMade>,
    published_error: Option<String>,
    listed_commands: listed_commands::ListedCommands,
    last_present: Instant,
    /// Whether [`READ_ON_SLICE`] ended before the pages did, so that the next
    /// pass comes at once.
    reads_on: bool,
    first_frame: bool,
    stdout_noise: Option<fn(&[u8]) -> EmbeddedFrame>,
    started: Instant,
    startup: StartupBudget,
    write_started: Option<Instant>,
    #[cfg(any(test, feature = "test-support"))]
    idle_frame_buffer_capacity: Arc<AtomicUsize>,
}

/// How long an unfinished initialization may take to produce its first valid
/// frame, how long it may then go without another, and how long frames can
/// keep extending it. A provider on a pipe has to start within the first of
/// these; one on a WebSocket is timed from the end of the handshake.
#[derive(Clone, Copy, Debug)]
pub(super) struct StartupBudget {
    pub(super) first_frame: Duration,
    pub(super) renewal: Duration,
    pub(super) limit: Duration,
}

impl StartupBudget {
    pub(super) const PRODUCTION: Self = Self {
        first_frame: IO_TIMEOUT,
        renewal: IO_TIMEOUT,
        limit: STARTUP_LIMIT,
    };

    /// Each valid frame earns a fresh `renewal`, up to `limit` overall.
    fn expired(self, started: Instant, last_frame: Option<Instant>, now: Instant) -> bool {
        let quiet = match last_frame {
            Some(at) => now.duration_since(at) > self.renewal,
            None => now.duration_since(started) > self.first_frame,
        };
        quiet || now.duration_since(started) > self.limit
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn current() -> Self {
        Self::PRODUCTION
    }

    /// The budget a test scoped to its own thread, so real-pipe deadline
    /// tests need not wait out the production deadlines.
    #[cfg(any(test, feature = "test-support"))]
    fn current() -> Self {
        TEST_STARTUP_BUDGET.get()
    }

    /// Apply this budget to protocol actors started on this thread until
    /// the guard drops.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use = "the budget applies only while the guard lives"]
    pub(super) fn scope(self) -> impl Drop {
        struct Restore(StartupBudget);
        impl Drop for Restore {
            fn drop(&mut self) {
                TEST_STARTUP_BUDGET.set(self.0);
            }
        }
        Restore(TEST_STARTUP_BUDGET.replace(self))
    }
}

/// Shorten how long providers launched on the fixture's thread may go quiet
/// after their first frame, while using the production actor and transport.
/// The first frame keeps its production deadline, so a slow start is not
/// mistaken for the stall under test.
#[cfg(any(test, feature = "test-support"))]
#[must_use = "the budget applies only while the guard lives"]
pub fn scope_provider_startup_budget_for_test(renewal: Duration) -> impl Drop {
    StartupBudget {
        renewal,
        ..StartupBudget::PRODUCTION
    }
    .scope()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_STARTUP_BUDGET: std::cell::Cell<StartupBudget> =
        const { std::cell::Cell::new(StartupBudget::PRODUCTION) };
}

/// A provider that exited without being asked to, naming memory exhaustion
/// when the provider's cgroup shows the system ended it for that.
fn exit_report(child: &ChildGuard, status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    let exited = format!("{}{status}", super::failure::PROVIDER_EXITED);
    let Some(scope) = child.scope.as_ref() else {
        return exited;
    };
    let killer = (status.signal() == Some(libc::SIGKILL))
        .then(|| scope.provider_killer())
        .flatten();
    match killer {
        Some(killer) => memory_exit_report(killer, !scope.keeps_commands_apart(), &exited),
        None => exited,
    }
}

/// A server its holder kept that ended without being asked to. `error` is what
/// the connection to it said meanwhile, which only the details need.
pub(super) fn native_exit_report(
    status: Option<std::process::ExitStatus>,
    error: Option<&str>,
) -> String {
    let mut report = match status {
        Some(status) => format!("{}{status}", super::failure::PROVIDER_EXITED),
        None => format!("{}no recorded status", super::failure::PROVIDER_EXITED),
    };
    if let Some(error) = error {
        report.push('\n');
        // The connection was lost because it ended: that is said already.
        let detail = error
            .strip_prefix(super::failure::CONNECTION_LOST)
            .unwrap_or(error);
        report.push_str(detail.trim_start());
    }
    report
}

/// `report` with the end of what the provider printed as errors.
pub(super) fn with_printed_errors(report: String, stderr: &[u8]) -> String {
    match execution::printed_errors(stderr) {
        Some(printed) => format!("{report}{}{printed}", super::failure::PRINTED_ERRORS),
        None => report,
    }
}

fn memory_exit_report(
    killer: crate::daemon::process_scope::Killer,
    shared_scope: bool,
    detail: &str,
) -> String {
    use crate::daemon::process_scope::Killer;
    let reason = match killer {
        Killer::Oomd if shared_scope => "systemd-oomd ended it and the commands it was running.",
        Killer::Oomd => "systemd-oomd ended it.",
        Killer::Kernel => "The kernel's out-of-memory killer ended it.",
    };
    format!(
        "{} {reason} {detail}",
        super::failure::PROVIDER_OUT_OF_MEMORY
    )
}

/// The transcript's notice of `report`. Its identity is new for every
/// report, so a command stopped again gets a notice of its own.
fn command_stop_notice(report: String) -> Item {
    super::failure::command_stop_notice(
        format!("cagents-command-stop:{}", uuid::Uuid::new_v4()),
        report,
        super::now_ms(),
    )
}

/// One notice for the commands memory exhaustion stopped since the last
/// check. `earlier` were stopped before them since the agent started: a retried
/// command stopped again still gets a notice of its own.
fn command_stop_report(
    stops: &[crate::daemon::process_scope::CommandStop],
    earlier: usize,
) -> String {
    use crate::daemon::process_scope::Killer;
    let mut killers = Vec::new();
    for stop in stops {
        let by = match stop.killer {
            Killer::Oomd => "systemd-oomd",
            Killer::Kernel => "the kernel's out-of-memory killer",
        };
        if !killers.contains(&by) {
            killers.push(by);
        }
    }
    // It opens a sentence; systemd-oomd keeps its own lower case.
    let by = killers.join(" and ");
    let by = match by.strip_prefix("the ") {
        Some(rest) => format!("The {rest}"),
        None => by,
    };
    let what = match stops.len() {
        1 => "it".to_owned(),
        count => format!("{count} commands"),
    };
    let processes = match stops.iter().map(|stop| stop.processes).sum::<Option<u64>>() {
        Some(1) => " (1 process)".to_owned(),
        Some(count) => format!(" ({count} processes)"),
        None => String::new(),
    };
    let mut report = format!(
        "{} {by} ended {what}{processes}; the agent carried on.",
        super::failure::COMMAND_OUT_OF_MEMORY
    );
    if earlier > 0 {
        report.push_str(&format!(
            " Commands stopped for memory since the agent started: {}.",
            earlier + stops.len()
        ));
    }
    report
}

/// Append the most recent skipped stdout line, which often names the real cause.
fn with_ignored_output(message: &str, ignored: &Option<String>) -> String {
    match ignored {
        Some(preview) => format!("{message}. Last ignored output: {preview}"),
        None => message.to_owned(),
    }
}

struct TurnAttention {
    key: String,
    settled: bool,
    started: bool,
    adopted: bool,
}

impl Default for TurnAttention {
    fn default() -> Self {
        Self {
            key: uuid::Uuid::new_v4().to_string(),
            settled: false,
            started: false,
            adopted: false,
        }
    }
}

impl TurnAttention {
    fn start(&mut self) {
        *self = Self::default();
        self.started = true;
    }

    fn apply(&mut self, event: &Event) -> Option<crate::notifications::Evidence> {
        match event {
            Event::TurnStarted => self.start(),
            Event::TurnAdopted => {
                *self = Self {
                    adopted: true,
                    ..Self::default()
                };
            }
            Event::Reset { .. } => *self = Self::default(),
            Event::TurnSettled => self.settled = true,
            Event::TurnFinished { key, outcome } => {
                if std::mem::take(&mut self.adopted) {
                    // Scalar idle or thread loss alone cannot finish a turn
                    // whose start this connection did not observe.
                    self.started = true;
                    self.settled = true;
                }
                return Some(crate::notifications::Evidence {
                    key: key.clone().unwrap_or_else(|| self.key.clone()),
                    kind: *outcome,
                });
            }
            _ => {}
        }
        None
    }

    fn finish(&self, state: &mut Snapshot, at: Option<u64>) -> bool {
        if !state.exited && !state.has_finished() {
            // Providers can announce a background task in a later frame than
            // the parent's settlement. Its eventual finish must replace the
            // earlier idle time, rather than merely reveal it again.
            return state.finished_at.take().is_some();
        }
        if self.started && self.settled && state.has_finished() && state.finished_at.is_none() {
            state.finished_at = at;
            return at.is_some();
        }
        false
    }
}
/// Why an interrupt that would also stop background subagents was refused.
fn interrupt_refusal(affected: &super::Held<'_>) -> String {
    format!(
        "Interrupting would also stop {}. {} Use --including-subagents to permit this, or stop {} in the app first.",
        affected.count(),
        affected.detail(),
        affected.where_to_stop()
    )
}

/// Why a close that requires an idle conversation left it open. Subagents
/// that hold a conversation whose turn has ended leave it looking finished,
/// so they are named along with how to let them go.
fn idle_close_refusal(readiness: UpdateReadiness, state: &Snapshot) -> String {
    let hold = state.work_hold();
    match readiness {
        UpdateReadiness::Busy if !hold.turn && !hold.subagents.is_empty() => {
            let held = hold.subagents();
            format!(
                "{} Stop {}{IDLE_CLOSE_HELD}",
                held.detail(),
                held.where_to_stop()
            )
        }
        UpdateReadiness::Busy => IDLE_CLOSE_BUSY.into(),
        UpdateReadiness::Unready | UpdateReadiness::Idle => IDLE_CLOSE_UNREADY.into(),
    }
}

fn active_parent_turn(state: &Snapshot) -> Option<u64> {
    (state.parent_turn_active && state.turn_accepted() && !state.exited)
        .then_some(state.turn_generation)
}

/// Parent admission deliberately excludes aggregate background-child activity.
fn accepts_prompt(state: &Snapshot) -> bool {
    state.ready && !state.busy && !state.waiting && !state.exited && state.requests.is_empty()
}

/// The person's `command` as it goes now. A message written for an idle
/// conversation asks for a turn of its own. When another turn began before it
/// arrived, by itself or for another window, it waits for the next one. A
/// command the conversation has may only mean something between turns, so it
/// is refused. Other words that begin with `/`, such as a path, are a message.
/// While `stopping`, as [`Adapter::stop_unconfirmed`] says, a message for the
/// turn being stopped waits too.
fn meets_turn(state: &Snapshot, stopping: bool, command: Command) -> Command {
    match command {
        Command::Prompt {
            text,
            attachments,
            mode,
        } if state.capabilities.queue
            && match mode {
                super::PromptMode::Send => {
                    (state.busy || stopping)
                        && crate::chat::compose::slash_invocation(&text, state).is_none()
                }
                super::PromptMode::Steer => stopping,
                super::PromptMode::Queue => false,
            } =>
        {
            Command::Prompt {
                text,
                attachments,
                mode: super::PromptMode::Queue,
            }
        }
        command => command,
    }
}

/// What the actor last published of the courier's way into a running turn;
/// see [`Actor::publish_activity`].
#[derive(Default)]
struct CourierSteering {
    /// Whether the courier may steer messages into the running turn now.
    now: AtomicBool,
    /// Whether the provider takes them into its turns at all.
    turns: AtomicBool,
}

/// Whether the courier may start a turn: the conversation takes a prompt,
/// and the provider holds nothing the person queued, which goes first.
fn accepts_courier(state: &Snapshot) -> bool {
    accepts_prompt(state) && state.queued_messages.is_empty()
}

/// Whether the conversation leaves room for the courier to steer messages
/// into the running turn: it waits on nothing the person must answer, with
/// nothing the person queued, which goes first. Whether its agent takes them
/// is the adapter's to say, not [`Capabilities::steer`](super::Capabilities),
/// which is about the person's messages.
fn accepts_courier_steer(state: &Snapshot) -> bool {
    state.ready
        && state.busy
        && !state.waiting
        && !state.exited
        && state.requests.is_empty()
        && state.queued_messages.is_empty()
}

fn recognize_prompts<'a>(
    messages: Option<&MailboxRecognizer>,
    items: impl Iterator<Item = &'a mut super::Item>,
) -> ReceiptLookup {
    let items =
        items.filter_map(|item| (!crate::chat::recognize_internal_prompt(item)).then_some(item));
    if let Some(messages) = messages {
        messages.recognize_history(items)
    } else {
        items.for_each(drop);
        ReceiptLookup::default()
    }
}

fn recognize_event(messages: Option<&MailboxRecognizer>, event: &mut Event) -> ReceiptLookup {
    match event {
        Event::Item(item) => recognize_prompts(messages, std::iter::once(item)),
        Event::History { items, .. } | Event::LatestHistory { items, .. } => {
            recognize_prompts(messages, items.iter_mut())
        }
        _ => ReceiptLookup::default(),
    }
}

#[derive(Clone)]
struct ReceiptRetries {
    pending: HashSet<String>,
    at: Option<Instant>,
    delay: Duration,
}

impl Default for ReceiptRetries {
    fn default() -> Self {
        Self {
            pending: HashSet::new(),
            at: None,
            delay: Self::INTERVAL,
        }
    }
}

impl ReceiptRetries {
    const INTERVAL: Duration = Duration::from_secs(1);
    const MAX_INTERVAL: Duration = Duration::from_secs(32);

    fn defer(&mut self, ids: impl IntoIterator<Item = String>) {
        self.pending.extend(ids);
        if !self.pending.is_empty() {
            self.at
                .get_or_insert_with(|| Instant::now() + Self::INTERVAL);
        }
    }

    fn observe_lookup(&mut self, lookup: ReceiptLookup, now: Instant) {
        self.defer(lookup.pending);
        if lookup.succeeded && !self.pending.is_empty() {
            self.delay = Self::INTERVAL;
            self.at = Some(now);
        }
    }

    fn poll_timeout(&self, timeout: i32, now: Instant) -> i32 {
        Actor::poll_timeout_at(timeout, self.at, now)
    }

    fn reschedule(&mut self, now: Instant, stalled: bool) {
        self.delay = if stalled && !self.pending.is_empty() {
            (self.delay * 2).min(Self::MAX_INTERVAL)
        } else {
            Self::INTERVAL
        };
        self.at = (!self.pending.is_empty()).then(|| now + self.delay);
    }
}

/// Return idle JSON-line framing slack to the allocator. Callers must retain
/// any incomplete frame; a complete frame has already been parsed and moved to
/// its durable transcript/state owners before this boundary.
fn release_idle_frame_buffer(buffer: &mut Vec<u8>) -> bool {
    if !buffer.is_empty() || buffer.capacity() <= IDLE_FRAME_BUFFER_CAPACITY {
        return false;
    }
    buffer.shrink_to(IDLE_FRAME_BUFFER_CAPACITY);
    true
}

fn page_command(store: &Mutex<Store>, command: &Command) -> Result<store::PageResult, String> {
    let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
    match command {
        Command::LoadEarlier => store.earlier(),
        Command::LoadLater => store.later(),
        Command::Seek { index } => store.seek(*index),
        Command::Refresh => {
            store.latest();
            Ok(store::PageResult::AskProvider)
        }
        _ => Ok(store::PageResult::AskProvider),
    }
}
fn reserve_frame(bytes: &mut Vec<u8>, additional: usize) -> Result<(), String> {
    let required = bytes
        .len()
        .checked_add(additional)
        .ok_or("Provider frame length overflow")?;
    if required > READ_LIMIT + 1 {
        return Err("Provider frame exceeds 128 MiB".into());
    }
    if required > bytes.capacity() {
        let capacity = required.next_power_of_two().min(READ_LIMIT + 1);
        bytes
            .try_reserve_exact(capacity - bytes.len())
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
struct BoundedFrame(Vec<u8>);
impl Write for BoundedFrame {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > FRAME_LIMIT.saturating_sub(self.0.len()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Provider request exceeds 32 MiB",
            ));
        }
        reserve_frame(&mut self.0, bytes.len()).map_err(std::io::Error::other)?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
struct ByteCounter(usize);
impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// Unix milliseconds for the moment the daemon observed an item change, read
/// from the same clock the surface measures an elapsed time against.
pub(super) fn observed_at() -> Option<u64> {
    crate::chat::now_ms()
}
/// Exercise a real protocol adapter through the live actor/store callback,
/// sampling content at attention publication rather than after the command.
#[cfg(test)]
pub(crate) fn notification_frame_for_test(
    adapter: Box<dyn Adapter>,
    frame: serde_json::Value,
    fail_store: bool,
) -> (
    crate::notifications::Evidence,
    crate::notifications::Content,
) {
    let mut receipts = notification_frames_for_test(adapter, vec![frame], fail_store);
    assert!(!receipts.is_empty(), "one authoritative outcome expected");
    receipts.remove(0)
}

/// A real provider adapter keeps its pending request map across frames, while
/// the actual actor/store publishes semantic waiting-context revisions.
#[cfg(test)]
pub(crate) fn notification_frames_for_test(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
) -> Vec<(
    crate::notifications::Evidence,
    crate::notifications::Content,
)> {
    notification_frames_with_snapshot_for_test(adapter, frames, fail_store).0
}

#[cfg(test)]
pub(crate) fn notification_frames_with_snapshot_for_test(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
) -> (
    Vec<(
        crate::notifications::Evidence,
        crate::notifications::Content,
    )>,
    Snapshot,
) {
    let (receipts, snapshot, ()) =
        notification_frames_with_probe_for_test(adapter, frames, fail_store, |_, _| ());
    (receipts, snapshot)
}

#[cfg(test)]
pub(crate) fn notification_frames_with_probe_for_test<R>(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
    probe: impl FnOnce(
        &Snapshot,
        &dyn Fn(&super::TextCopySource, u64) -> Result<super::TextCopyPage, String>,
    ) -> R,
) -> (
    Vec<(
        crate::notifications::Evidence,
        crate::notifications::Content,
    )>,
    Snapshot,
    R,
) {
    assert!(!frames.is_empty() && frames.len() <= 32);
    let count = frames.len();
    struct Frame {
        adapter: Box<dyn Adapter>,
        frames: std::collections::VecDeque<serde_json::Value>,
        interrupted: Arc<AtomicBool>,
    }
    impl Adapter for Frame {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true), Event::TurnStarted],
                ..Default::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Refresh => self
                    .adapter
                    .receive(self.frames.pop_front().ok_or("fixture frames consumed")?),
                Command::Interrupt if self.frames.is_empty() => {
                    // The script has no live provider work. A busy captured
                    // snapshot still needs an explicit fixture teardown ACK;
                    // never consume another provider frame or emit an outcome.
                    self.interrupted.store(true, Ordering::Release);
                    Ok(Step {
                        events: vec![Event::Status {
                            busy: false,
                            detail: "Fixture interruption acknowledged".into(),
                        }],
                        ..Step::default()
                    })
                }
                _ => Err("fixture accepts scripted Refresh and final Interrupt only".into()),
            }
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let interrupted = Arc::new(AtomicBool::new(false));
    let mut adapter: Box<dyn Adapter> = Box::new(Frame {
        adapter,
        frames: frames.into(),
        interrupted: interrupted.clone(),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::bounded(64);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::AttentionContext { evidence, content } = update {
            let _ = send.try_send((
                evidence,
                content.expect("fixture fits the bounded frame context budget"),
            ));
        }
    })
    .unwrap();
    handle.check_update_readiness().unwrap();
    if fail_store {
        handle.0.store.lock().unwrap().read_only_for_test().unwrap();
    }
    let commands: Vec<_> = (0..count)
        .map(|_| handle.command(Command::Refresh))
        .collect();
    let first = receive.recv_timeout(Duration::from_secs(2));
    let later: Vec<_> = receive.try_iter().collect();
    // Parent items belong to the transcript Store, so the resident metadata
    // alone is not a client snapshot. Hydrate through the normal read boundary
    // before probing original-copy sources and capturing pre-teardown state.
    let snapshot = handle.snapshot(None).unwrap();
    // Collect observations before teardown; callers assert them only after
    // the existing process cleanup/completion guards below have succeeded.
    let probed = probe(&snapshot, &|source, offset| {
        handle.text_copy(source, offset)
    });
    // Retire the actual process before asserting any result, including the
    // missing-callback/error paths, just as the one-frame fixture did.
    let closed = handle.close();
    for (index, command) in commands.into_iter().enumerate() {
        if fail_store && index + 1 == count {
            let error =
                command.expect_err("readonly SQLite must reject the final write-bearing item");
            assert!(
                error.contains("readonly") || error.contains("read-only"),
                "unexpected injected store failure: {error}"
            );
        } else {
            command.unwrap();
        }
    }
    closed.unwrap();
    if snapshot.busy && !snapshot.exited && snapshot.error.is_none() && !fail_store {
        assert!(
            interrupted.load(Ordering::Acquire),
            "a healthy busy fixture must acknowledge teardown explicitly"
        );
        assert!(
            handle.failure().is_none(),
            "fixture teardown must not wait for an interruption timeout: {:?}",
            handle.failure()
        );
        let teardown_receipts: Vec<_> = receive.try_iter().collect();
        assert!(
            teardown_receipts.is_empty(),
            "fixture teardown cannot invent provider attention: {teardown_receipts:?}"
        );
    }
    assert!(
        handle.is_completed(),
        "real fixture process teardown must still be proved"
    );
    let mut receipts = vec![first.expect("real adapter must publish an outcome through the actor")];
    receipts.extend(later);
    (receipts, snapshot, probed)
}

#[cfg(test)]
mod tests;

/// Explicit retained-helper dispatch after Rust runtime initialization.
pub fn run_retained_helper_if_requested() -> Option<Result<std::process::ExitCode, String>> {
    retained_actor::transport::run_helper_if_requested()
}
