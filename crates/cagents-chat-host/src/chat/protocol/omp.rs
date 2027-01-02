use super::{
    Adapter, EmbeddedFrame, ExecutionCapture, HeldPrompt, MetadataWake, ProcessSpec,
    PromptAcknowledgement, QueuedInput, Step,
};
use crate::agent_execution::{CompactionOutcome, MAX_DIAGNOSTIC_BYTES};
use crate::chat::activity::{ActivityStamp, ParentActivity, TurnBoundary};
use crate::chat::omp_rpc::{self, chunks, model_id};
use crate::chat::{
    self, Answer, ChangeKind, Choice, Command, CommandAction, Event, Field, FileChange, Item,
    ItemContent, Launch, Phase, PromptMode, Request, Role, ToolStatus,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

mod adapter;
mod deliveries;
mod earlier;
mod parse;
use parse::*;
pub(super) mod saved_history;
pub(super) mod saved_outcome;

/// The largest image OMP is sent inline; a larger one goes by its path.
const MAX_IMAGE: u64 = 16 * 1024 * 1024;
/// The same bound the Codex adapter puts on the items it keeps live, so the two
/// adapters retain a comparable amount of a session's tool history.
const MAX_CALLS: usize = 128;
const MAX_INTERACTIVE_PROMPTS: usize = 128;
const MAX_READER_ABORTS: usize = 128;
const MAX_CHILDREN: usize = 32;
const MAX_ROSTER_FINISHED: usize = 256;
const MAX_DETACHED_FAILURES: usize = 16;
use super::session_core::{
    ActiveRun, BufferedQueue, CompactionGate, QueueHold, QueuedPrompt, RunSlot,
    execution as run_execution,
};
const MAX_STEERS: usize = 64;
const UNCONFIRMED_SLASH_COMMAND: &str = "Oh My Pi went idle without reporting this slash command's result, so its reply and usage weren't recorded. The command may still be running. This agent takes no more work from other agents until the result shows in its chat; start a new Oh My Pi agent to go on meanwhile.";
const HISTORY_PROBE_INTERVAL: Duration = Duration::from_secs(1);
const HISTORY_RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a stopped prompt that never started keeps the conversation.
/// 18.2.9 answers an abort without proving that the prompt is gone, and
/// reports nothing further of one it dropped.
const STOPPED_PROMPT_GRACE: Duration = Duration::from_secs(5);
/// The same for a prompt that OMP prepares first. 18.2.9 describes images for
/// a model that can't see them, and runs a slash command, without noticing an
/// abort; it then starts the loop as though nobody had stopped it.
const STOPPED_PREPARATION_GRACE: Duration = Duration::from_secs(30);

pub fn create(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_reading(launch, true)
}

/// [`create`], without reading the settings for an approval mode the
/// command line doesn't name: for the process's environment alone.
pub fn create_unread(launch: &Launch) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    create_reading(launch, false)
}

fn create_reading(
    launch: &Launch,
    reads_settings: bool,
) -> Result<(ProcessSpec, Box<dyn Adapter>), String> {
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.stdout_noise = Some(embedded_protocol_frame);
    spec.followed = true;
    let mut args = launch.recipe.arguments.iter();
    let mut kept = Vec::new();
    let mut auto_approve = false;
    let mut named_mode = None;
    let mut scope = crate::agent::OmpSettingsScope::default();
    while let Some(arg) = args.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(a, b)| (a, Some(b)));
        if matches!(name, "--resume" | "-r" | "--mode") {
            if inline.is_none() {
                args.next()
                    .ok_or_else(|| format!("Missing value for {name}"))?;
            }
            continue;
        }
        let value_flag = matches!(
            name,
            "--model"
                | "--provider"
                | "--profile"
                | "--session-dir"
                | "--thinking"
                | "--config"
                | "--add-dir"
                | "--approval-mode"
                | "--smol"
                | "--slow"
                | "--plan"
                | "--models"
                | "--service-tier"
                | "--tools"
                | "--skills"
                | "--extension"
                | "-e"
                | "--hook"
                | "--plugin-dir"
                | "--append-system-prompt"
                | "--system-prompt"
        );
        let switch = matches!(
            name,
            "--no-lsp"
                | "--no-tools"
                | "--no-extensions"
                | "--no-skills"
                | "--no-rules"
                | "--no-pty"
                | "--no-title"
                | "--auto-approve"
                | "--yolo"
                | "--hide-thinking"
                | "--advisor"
        );
        if !value_flag && !switch {
            return Err(format!(
                "Cannot safely transfer OMP launch option {name:?}; use an explicit resume launch without an initial prompt."
            ));
        }
        kept.push(arg.clone());
        let value = if value_flag && inline.is_none() {
            let value = args
                .next()
                .ok_or_else(|| format!("Missing value for {name}"))?;
            kept.push(value.clone());
            Some(value.as_str())
        } else {
            inline
        };
        match name {
            "--auto-approve" | "--yolo" => auto_approve = true,
            "--approval-mode" => named_mode = value,
            "--profile" => scope.profile = value,
            "--config" => scope.config.extend(value),
            _ => {}
        }
    }
    let known = |mode: &str| {
        crate::agent::Provider::Omp
            .permission_modes()
            .iter()
            .copied()
            .find(|known| *known == mode)
    };
    // Oh My Pi approves every tool for a session started with
    // `--auto-approve`, or `--yolo`, whatever `--approval-mode` says.
    let approval_mode = if auto_approve {
        Some("yolo")
    } else if let Some(named) = named_mode {
        known(named)
    } else if !reads_settings {
        None
    } else {
        // Otherwise its settings choose. Read now and named on its command
        // line, the mode holds for the session: neither the agent nor
        // anyone else raises it by editing the settings while it runs.
        let mode = crate::agent::omp_read_approval_mode(&launch.recipe, &scope)
            .as_deref()
            .and_then(known);
        if let Some(mode) = mode {
            kept.extend(["--approval-mode".into(), mode.into()]);
        }
        mode
    };
    kept.extend(["--mode".into(), "rpc-ui".into()]);
    if let Some(id) = &launch.session_id {
        if id.len() != 36 || uuid::Uuid::parse_str(id).is_err() {
            return Err("OMP requires an exact session UUID for native resume.".into());
        }
        kept.extend(["--resume".into(), id.clone()]);
    }
    spec.arguments = kept;
    Ok((
        spec,
        Box::new(Omp {
            approval_mode,
            expected_session: launch.session_id.clone(),
            saved_outcome: saved_outcome::SavedOutcome::for_launch(launch),
            data_root: launch.recipe.environment.get("HOME").and_then(|home| {
                let home = launch.recipe.working_directory.join(home);
                crate::agent::omp_data_root(&launch.recipe, &home)
            }),
            ..Omp::default()
        }),
    ))
}

fn embedded_protocol_frame(line: &[u8]) -> EmbeddedFrame {
    super::embedded_frame(line, |frame| match text(frame, "type") {
        "response" => frame["command"].is_string(),
        "rpc_chunk" => frame["chunkId"].is_string(),
        "ready"
        | "queue_update"
        | "message_start"
        | "message_update"
        | "message_end"
        | "tool_execution_start"
        | "tool_execution_update"
        | "tool_execution_end"
        | "command_output"
        | "tool_stream_update"
        | "subagent_lifecycle"
        | "subagent_progress"
        | "subagent_event"
        | "thinking_level_changed"
        | "agent_start"
        | "agent_end"
        | "auto_compaction_start"
        | "auto_compaction_end"
        | "extension_ui_request"
        | "available_commands_update"
        | "prompt_result" => true,
        _ => false,
    })
}

/// Tells this process's requests from those of one before it in the same
/// conversation, which were numbered from the start too. A finish is named by
/// its request, and one named as an earlier one was is not announced.
struct ProcessTag(String);

impl Default for ProcessTag {
    fn default() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }
}

#[derive(Default)]
struct Omp {
    /// The approval mode the command line names, which Oh My Pi holds for
    /// the whole session. Without one its settings decide, which the daemon
    /// reads when it needs the mode.
    approval_mode: Option<&'static str>,
    sequence: u64,
    process_tag: ProcessTag,
    /// Each message the reader steered with, until OMP reads it. A Stop
    /// leaves it queued, and OMP starts again on it by itself.
    steers: VecDeque<Handed>,
    /// Follow-ups OMP itself reported in `get_state` (`queuedMessages.followUp`),
    /// separate from prompts buffered by this adapter.
    external_follow_ups: Vec<String>,
    /// Adapter-buffered `PromptMode::Queue` prompts, dispatched FIFO one per turn,
    /// together with staged transport custody, hold reason, and turn reservation.
    queue: BufferedQueue<QueuedOmpPrompt>,
    /// Whether OMP may still read a message that nothing follows any more: its
    /// state couldn't tell what a Stop did to it, or too many were waiting.
    lost_track: bool,
    /// Whether OMP has a Stop that hands back what it hasn't read.
    restores_queue: bool,
    /// Last local request sequence from before the current conversation.
    previous_session_sequence: u64,
    /// Requests already retired on a session switch can still report a failure.
    detached_failures: VecDeque<DetachedFailure>,
    ready: bool,
    /// Whether the conversation has ever been ready. A conversation that
    /// changed sessions is not ready again until the new one loads, but it
    /// is running and is not ended for a reply that failed meanwhile.
    started: bool,
    activity: ParentActivity,
    loop_end: Option<LoopEnd>,
    stop_requested: bool,
    turn_error: TurnError,
    // An exact prompt failure survives later model loops in this parent turn.
    failed_prompt: Option<FailedPrompt>,
    confirm_session_settled: bool,
    expected_session: Option<String>,
    session_id: Option<String>,
    /// What the current conversation was last called, if it has a name.
    session_title: Option<String>,
    state_request: Option<StateRequest>,
    legacy_pause: bool,
    parent_abort: Option<ParentAbort>,
    reader_aborts: VecDeque<String>,
    reader_abort_accepted: bool,
    history_request: Option<HistoryPage>,
    history_retry: Option<HistoryRetry>,
    history_recovery_deadline: Option<Instant>,
    history_messages: MessageOccurrences,
    /// The steps of the history being loaded whose result hasn't come yet.
    history_steps: BTreeSet<String>,
    messages: MessageKeys,
    saved_outcome: Option<saved_outcome::SavedOutcome>,
    /// The failure that ended the latest exchange across history pages. A live
    /// turn invalidates the outer option so a late page cannot restore an older
    /// turn's error.
    history_error: Option<Option<String>>,
    /// Failed assistant reply tracked across history pages for persistent
    /// `mark_provider_error` items, mirroring `Child::history`.
    history_turn_error: Option<AssistantError>,
    /// The opening found while replaying OMP's oldest-first history. A
    /// missing outer option means a page could not establish coverage.
    history_opening: Option<Option<chat::OpeningTitle>>,
    /// Where the launch has OMP keep its data.
    data_root: Option<std::path::PathBuf>,
    /// Where OMP last said it keeps this conversation.
    session_file: Option<std::path::PathBuf>,
    /// When the compaction was made whose summary the history being loaded
    /// starts from.
    compacted_at: Option<i64>,
    /// What came before that compaction, until all of it is read.
    earlier: Option<earlier::Earlier>,
    requests: HashMap<String, Request>,
    chunks: chunks::Reader,
    calls: HashMap<String, Call>,
    call_order: VecDeque<String>,
    usage: chat::Usage,
    direct_prompt: Option<DirectPrompt>,
    interactive_prompts: VecDeque<InteractivePrompt>,
    execution: RunSlot<Execution>,
    supports_prompt_results: bool,
    async_slash_commands: Option<HashMap<String, AsyncSlashCommand>>,
    /// Legacy idle does not prove the handler stopped. An unscoped late turn
    /// from this request could otherwise take ownership of the next run.
    unresolved_legacy_slash: Option<UnresolvedSlash>,
    children: HashMap<String, Child>,
    child_requests: HashMap<String, String>,
    subscribed: bool,
    subscription_request: Option<String>,
    children_request: Option<ChildRosterRequest>,
    child_loaded: std::collections::HashSet<String>,
    /// Children a description has named. OMP's progress frames may carry
    /// only the agent's type, which must not rename one back to it.
    child_described: std::collections::HashSet<String>,
    child_buffer: HashMap<String, ChildBuffer>,
    child_finished: VecDeque<String>,
    branch_draft: Option<String>,
    /// The texts on offer for the message box, in the order it shows them.
    draft_offers: Vec<DraftOffer>,
    branch_request: Option<String>,
    compaction: CompactionGate<OmpCompaction>,
    /// The to-do list as last published.
    plan: Vec<chat::PlanStep>,
    /// Compactions and rounds of retries shown so far, which name their rows.
    compactions: u64,
    retries: u64,
    configured_reasoning: Option<String>,
    active_model: Option<chat::ActiveModel>,
}

struct StateRequest {
    id: String,
    activity: ActivityStamp,
}

struct HistoryPage {
    id: String,
    cursor: Option<String>,
}

struct HistoryRetry {
    cursor: Option<String>,
    discard_prefix: bool,
    /// When to sample state if the provider has not already sent a turn or
    /// compaction boundary. Once requested, the matching state reply decides.
    probe_at: Option<Instant>,
}

struct DirectPrompt {
    id: String,
    session: Option<String>,
    start: DirectStart,
    abort_request: Option<String>,
    reader_aborts: VecDeque<String>,
    /// OMP works on the prompt before its loop can start.
    prepared: bool,
    /// Set once OMP has answered an abort of this accepted prompt.
    stopped: Option<StoppedPrompt>,
    /// Requests of messages sent after the latest Stop.
    later: Vec<String>,
    /// OMP accepted one of them, so a loop that starts now answers it.
    followed: bool,
}

impl DirectPrompt {
    /// Whether a loop that starts now is one the Stop was for.
    fn stopping(&self) -> bool {
        self.stopped.is_some() && !self.followed
    }
}

/// A stopped prompt whose loop can still start. It keeps the conversation
/// until OMP reports its end, or nothing has started by the deadline. A loop
/// that does start is stopped as well, unless a later message was accepted.
struct StoppedPrompt {
    deadline: Instant,
    /// The person pressed Stop in the conversation.
    reader: bool,
}

struct InteractivePrompt {
    id: String,
    acknowledged: bool,
    /// What the reader sent; empty when another agent did.
    said: String,
}

/// A text for the message box, on offer until the reader sends it.
struct DraftOffer {
    text: String,
    from: OfferedFrom,
}

/// Where a text on offer comes from, in the order the message box shows them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OfferedFrom {
    /// The reader's own words, which OMP dropped. Nothing else has them, so a
    /// later suggestion joins them instead of replacing them.
    Reader,
    /// A message OMP may have read, or that another agent or cagents worded.
    /// It is kept as the reader's own is, but isn't said to be theirs to send.
    Unclear,
    /// OMP suggests it.
    Suggestion,
}

/// A `PromptMode::Queue` prompt buffered on the adapter side until OMP is ready
/// to take it as the next turn's `"prompt"`.
struct QueuedOmpPrompt {
    input: QueuedInput,
    sequence: u64,
    wire_message: String,
    images: Vec<Value>,
    bytes: usize,
}

impl QueuedPrompt for QueuedOmpPrompt {
    const PREFIX: &'static str = "omp-queued";

    fn input(&self) -> &QueuedInput {
        &self.input
    }

    fn into_input(self) -> QueuedInput {
        self.input
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

/// A message returned to the reader when OMP changes conversations before
/// reading it.
struct ReturnedDraft {
    sequence: u64,
    typed: String,
    has_attachments: bool,
    unsure: bool,
}

/// A message sent for the turn under way, which OMP holds until it reads it.
struct Handed {
    request: String,
    /// Where the request came among all of them, to tell whether it went
    /// before a Stop or a state request.
    sequence: u64,
    /// What it said, as sent.
    said: String,
    /// What was written of it, without what names its attachments.
    typed: String,
    attachments: Vec<chat::Attachment>,
    images: bool,
    /// The last request sent by the time OMP answered that it took it.
    answered: Option<u64>,
    /// The Stop that went before that answer. OMP may drop the message or
    /// still take it in, and answers alike, so its sender hears of it only
    /// once a state asked for after both answers has settled which.
    stop: Option<OvertakingStop>,
    /// Whether OMP read a message since that may have been this one.
    unclear: bool,
    /// Whether OMP may have read it since a state last listed what waits.
    doubted: bool,
    /// Whether a Stop has told the reader that OMP will still read it.
    told: bool,
}

struct OvertakingStop {
    sequence: u64,
    /// The last request sent by the time OMP answered the Stop.
    answered: Option<u64>,
}

/// What became of a message a Stop overtook.
enum Fate {
    Queued,
    Dropped,
    Unclear,
}

/// What the reader wrote in `messages`, one after the other.
fn typed_words<'a>(messages: impl Iterator<Item = &'a ReturnedDraft>) -> String {
    messages
        .map(|message| message.typed.trim_end())
        .filter(|words| !words.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Handed {
    /// As it is listed among what waits to be read.
    fn listed(&self) -> chat::QueuedMessage {
        let mut message = chat::QueuedMessage::new(self.request.clone(), self.typed.clone());
        message.attachments.clone_from(&self.attachments);
        message
    }

    fn says(&self, words: &str) -> bool {
        self.said.trim() == words.trim()
    }

    /// Whether OMP may report it in words of its own: it expands templates
    /// and the models a message mentions.
    fn may_be_rewritten(&self) -> bool {
        self.said.starts_with('/') || self.said.contains('^')
    }

    /// Whether OMP certainly held it before the request `sequence` went.
    fn held_before(&self, sequence: u64) -> bool {
        self.stop.is_none() && self.answered.is_some_and(|answered| answered < sequence)
    }

    /// Whether a Stop sent now may make OMP drop it unread and unsaid.
    fn unsettled(&self) -> bool {
        self.answered.is_none() || self.stop.is_some()
    }

    /// Whether a state asked for with the request `sequence` settles what the
    /// Stop did to it.
    fn settled_by(&self, sequence: u64) -> bool {
        self.stop.as_ref().is_some_and(|stop| {
            [self.answered, stop.answered]
                .iter()
                .all(|answered| answered.is_some_and(|answered| answered < sequence))
        })
    }

    /// What `state` says of it, being `at` in `handed`.
    /// `tracked` steers went before the state was asked for.
    fn fate(
        &self,
        at: usize,
        handed: &VecDeque<Self>,
        tracked: usize,
        requested: u64,
        state: &Value,
    ) -> Fate {
        // Otherwise it may be on its way into the model, and in no queue.
        let whole =
            state["queuedMessages"]["liveSteered"].is_u64() || state["isStreaming"] == false;
        let Some(listed) = state["queuedMessages"]["steering"].as_array() else {
            return match state["queuedMessageCount"].as_u64() {
                Some(0) if whole && !self.unclear => Fate::Dropped,
                Some(count) if count > 0 && count >= tracked as u64 => Fate::Queued,
                _ => Fate::Unclear,
            };
        };
        let listed = listed.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        let copies = listed.iter().filter(|words| self.says(words)).count();
        // Messages in the same words that are listed for certain, or may be.
        let (mut held, mut perhaps) = (0, 0);
        for (index, other) in handed.iter().enumerate() {
            if index == at || other.sequence > requested || !other.says(&self.said) {
                continue;
            }
            if other.settled_by(requested) {
                held += usize::from(index < at);
            } else if other.held_before(requested) {
                held += 1;
            } else {
                perhaps += 1;
            }
        }
        let reworded = listed
            .iter()
            .any(|words| !handed.iter().any(|message| message.says(words)));
        if copies > held + perhaps {
            Fate::Queued
        } else if copies <= held && whole && !reworded && !self.unclear {
            Fate::Dropped
        } else {
            Fate::Unclear
        }
    }
}

enum DirectStart {
    Submitted,
    Accepted,
    Observed,
    EndedBeforeAcceptance,
    AwaitingLegacyIdle,
}

enum DirectEvidence<'a> {
    Started,
    Resolved(&'a str),
}

enum LoopEnd {
    Finished(crate::notifications::Kind),
    ToolUse,
}

impl LoopEnd {
    fn from_message(message: &Value) -> Option<Self> {
        use crate::notifications::Kind;
        Some(match text(message, "stopReason") {
            "error" => Self::Finished(Kind::Failed),
            "aborted" => Self::Finished(Kind::Cancelled),
            "stop" | "length" => Self::Finished(Kind::Succeeded),
            "toolUse" => Self::ToolUse,
            _ => return None,
        })
    }

    fn outcome(self, stop_requested: bool) -> Option<crate::notifications::Kind> {
        match self {
            Self::Finished(outcome) => Some(outcome),
            Self::ToolUse => stop_requested.then_some(crate::notifications::Kind::Cancelled),
        }
    }
}

struct ChildRosterRequest {
    id: String,
    /// Finished IDs can outlive their cache entries while the roster is in flight.
    /// `None` means too many children finished to reconcile the reply safely.
    finished: Option<HashSet<String>>,
}

enum ParentAbort {
    /// OMP can enter a legacy pause while the abort is draining a loop.
    Requested(String),
    /// Old OMP can stop at that pause without emitting a terminal agent_end.
    AwaitingIdle { run: Option<crate::model::RunId> },
}

#[derive(Default)]
struct TurnError {
    reply: Option<String>,
    key: Option<String>,
    reported: bool,
    stale: bool,
}
impl TurnError {
    fn report(
        &mut self,
        outcome: crate::notifications::Kind,
        fallback: Option<&str>,
        fallback_request: Option<&str>,
        step: &mut Step,
    ) -> bool {
        if self.reported {
            return false;
        }
        let message = (outcome == crate::notifications::Kind::Failed)
            .then_some(self.reply.as_ref())
            .flatten()
            .map(String::as_str)
            .or(fallback);
        if let Some(message) = message {
            self.reported = true;
            step.events.push(Event::Error {
                message: message.into(),
                fatal: false,
            });
            if outcome == crate::notifications::Kind::Failed && has_diagnostic(message) {
                let key = self.key.clone().unwrap_or_else(|| match fallback_request {
                    Some(request) => format!("omp-error:{request}"),
                    None => format!("omp-error:{}", uuid::Uuid::new_v4()),
                });
                step.events.push(Event::Item(
                    AssistantError::with_key(key, message.into()).into_item(),
                ));
            }
            return true;
        }
        false
    }
}

struct OmpCompaction {
    request: String,
    tracked: bool,
}

struct Execution {
    request: String,
    usage_before: chat::Usage,
    session: Option<String>,
    phase: ExecutionPhase,
    slash_receipt_pending: bool,
    catalogued_extension: bool,
}

#[derive(PartialEq, Eq)]
enum AsyncSlashCommand {
    Extension,
    CustomOrMcp,
}

/// A prompt known to have failed while its parent turn still ran.
struct FailedPrompt {
    request: String,
    reason: String,
    key: Option<String>,
}

struct UnresolvedSlash {
    request: String,
    /// What the conversation it was sent in was called.
    chat: Option<String>,
}

struct DetachedFailure {
    request: String,
    /// What the conversation it was sent in was called.
    chat: Option<String>,
    assistant_reason: Option<String>,
}

enum ExecutionPhase {
    Submitted,
    Accepted,
    Observing {
        start: ObservedStart,
        result: Option<ObservedResult>,
    },
    Settled {
        captured: bool,
        error: TurnError,
        legacy: Option<LegacyOutcome>,
        yielded: Option<PromptYield>,
    },
}

enum ObservedStart {
    Unacknowledged,
    AcceptedDuringLoop,
    Acknowledged,
}

struct ObservedResult {
    outcome: crate::notifications::Kind,
    reason: Option<String>,
    session_settled: bool,
}

/// Older OMP builds can end agent work without a correlated result. A
/// current idle sample in the same conversation releases an accepted
/// request after its observed loop ends, even if the outcome is unknown.
struct LegacyOutcome {
    outcome: Option<crate::notifications::Kind>,
    awaiting_idle: bool,
}

impl Execution {
    fn accept(&mut self) {
        match &mut self.phase {
            ExecutionPhase::Submitted => self.phase = ExecutionPhase::Accepted,
            ExecutionPhase::Observing {
                start: start @ ObservedStart::Unacknowledged,
                ..
            } => *start = ObservedStart::AcceptedDuringLoop,
            _ => {}
        }
    }

    fn confirm_slash_command(&mut self, run: crate::model::RunId, step: &mut Step) {
        if !std::mem::take(&mut self.slash_receipt_pending) {
            return;
        }
        if let ExecutionPhase::Observing { start, .. } = &mut self.phase {
            *start = ObservedStart::Acknowledged;
        }
        step.execution_capture = Some(ExecutionCapture::Confirm(run));
    }

    fn discard_capture(
        &self,
        run: crate::model::RunId,
        diagnostic: Option<&'static str>,
        step: &mut Step,
    ) {
        step.execution_capture = Some(ExecutionCapture::Discard { run, diagnostic });
    }

    fn observe_start(&mut self) {
        match &self.phase {
            ExecutionPhase::Submitted | ExecutionPhase::Accepted => {
                self.phase = ExecutionPhase::Observing {
                    start: if matches!(self.phase, ExecutionPhase::Accepted) {
                        ObservedStart::Acknowledged
                    } else {
                        ObservedStart::Unacknowledged
                    },
                    result: None,
                };
            }
            // Another unscoped start cannot retroactively associate the same
            // turn with a prompt whose acceptance arrived after it began.
            ExecutionPhase::Observing { .. } => {}
            ExecutionPhase::Settled { .. } => self.leave_turn(),
        }
    }

    fn observe_resume(&mut self) {
        match &mut self.phase {
            ExecutionPhase::Observing {
                start: start @ ObservedStart::AcceptedDuringLoop,
                ..
            } => *start = ObservedStart::Acknowledged,
            ExecutionPhase::Settled {
                error,
                yielded: Some(PromptYield::ActiveParent),
                ..
            } => error.stale = true,
            _ => {}
        }
    }

    fn leave_turn(&mut self) {
        if let ExecutionPhase::Settled {
            error,
            legacy,
            yielded,
            ..
        } = &mut self.phase
        {
            error.stale = true;
            if let Some(legacy) = legacy {
                legacy.awaiting_idle = false;
            }
            *yielded = None;
        }
    }

    fn observing(&self) -> bool {
        matches!(self.phase, ExecutionPhase::Observing { .. })
    }

    fn settled(&self) -> bool {
        matches!(self.phase, ExecutionPhase::Settled { .. })
    }

    fn capturing(&self) -> bool {
        (self.slash_receipt_pending && self.observing())
            || matches!(
                self.phase,
                ExecutionPhase::Observing {
                    start: ObservedStart::Acknowledged,
                    ..
                }
            )
    }

    fn observed_result(&self) -> Option<&ObservedResult> {
        match &self.phase {
            ExecutionPhase::Observing { result, .. } => result.as_ref(),
            _ => None,
        }
    }

    fn defer_result(
        &mut self,
        outcome: crate::notifications::Kind,
        reason: Option<&str>,
        session_settled: bool,
    ) -> bool {
        if let ExecutionPhase::Observing {
            start: ObservedStart::Acknowledged,
            result,
        } = &mut self.phase
        {
            // The result proves the outcome. The terminal frame may still
            // supply usage and a more specific assistant diagnostic.
            *result = Some(ObservedResult {
                outcome,
                reason: reason.map(|reason| {
                    reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].to_owned()
                }),
                session_settled,
            });
            true
        } else {
            false
        }
    }

    fn observe_end(
        &mut self,
        run: crate::model::RunId,
        turn_error: &mut TurnError,
        outcome: Option<crate::notifications::Kind>,
        stop_requested: bool,
        step: &mut Step,
    ) {
        match &mut self.phase {
            ExecutionPhase::Observing { start, result } => {
                let captured =
                    self.slash_receipt_pending || matches!(start, ObservedStart::Acknowledged);
                // A loop already running at the ACK can be another's, such as
                // an extension's. Its end lets the run finish, though how it
                // ended says nothing of this prompt, except that a Stop
                // reaches both.
                let outcome = outcome.filter(|outcome| {
                    captured
                        || (stop_requested && *outcome == crate::notifications::Kind::Cancelled)
                });
                let legacy = ((self.slash_receipt_pending
                    || !matches!(start, ObservedStart::Unacknowledged))
                    && result.is_none())
                .then_some(LegacyOutcome {
                    outcome,
                    awaiting_idle: true,
                });
                if !captured {
                    step.execution_without_usage = Some(run);
                }
                self.phase = ExecutionPhase::Settled {
                    captured,
                    error: if captured {
                        std::mem::take(turn_error)
                    } else {
                        TurnError::default()
                    },
                    legacy,
                    yielded: None,
                };
                run_execution::publish_settled(run, &mut step.events);
            }
            ExecutionPhase::Settled {
                legacy: Some(legacy),
                ..
            } => legacy.awaiting_idle = true,
            _ => {}
        }
    }

    fn legacy_outcome(&self, session: &str) -> Option<crate::notifications::Kind> {
        let ExecutionPhase::Settled {
            legacy: Some(legacy),
            ..
        } = &self.phase
        else {
            return None;
        };
        (legacy.awaiting_idle && self.session.as_deref() == Some(session)).then_some(
            if self.slash_receipt_pending {
                crate::notifications::Kind::Interrupted
            } else {
                legacy
                    .outcome
                    .unwrap_or(crate::notifications::Kind::Interrupted)
            },
        )
    }

    fn unconfirmed_turn_outcome(&self) -> Option<crate::notifications::Kind> {
        match &self.phase {
            ExecutionPhase::Settled {
                error,
                legacy: Some(legacy),
                ..
            } if self.slash_receipt_pending && !error.stale => legacy.outcome,
            _ => None,
        }
    }

    fn finish(
        self,
        run: crate::model::RunId,
        outcome: crate::notifications::Kind,
        parent: bool,
        events: &mut Vec<Event>,
    ) {
        if !self.settled() {
            run_execution::publish_settled(run, events);
        }
        run_execution::publish_finished(run, outcome, events);
        if parent {
            TurnBoundary::Finished {
                key: Some(format!("omp-request:{}", self.request)),
                outcome,
            }
            .publish(events);
        }
    }
}

enum PromptYield {
    ActiveParent,
    EndedParent { failure_reported: bool },
}
/// What OMP classified a tool call as, together with the arguments it ran with.
///
/// OMP splits a call across frames: the arguments come with its start and the
/// result with its end, and a history separates the same two halves into an
/// assistant `toolCall` block and the `toolResult` message answering it. A
/// command's text and directory have to be carried across that gap or the
/// finished step would render without the command it ran. A completed call is
/// kept rather than dropped because a live session reports the same result
/// twice, once as `tool_execution_end` and once as the `toolResult` message.
struct Call {
    command: String,
    working_directory: String,
    action: CommandAction,
}
impl Call {
    /// The step this call shows, at whatever stage it has reached.
    fn item(&self, status: ToolStatus, output: String, details: &Value) -> ItemContent {
        ItemContent::Command {
            // A shell step has no target beyond the command line the view
            // already falls back to. Every other action was given the path or
            // pattern it acted on, which is the target worth naming.
            label: match self.action {
                CommandAction::Run => String::new(),
                _ => self.command.clone(),
            },
            command: self.command.clone(),
            working_directory: self.working_directory.clone(),
            action: self.action,
            status,
            // Reported, never classified: the status comes from OMP's own
            // `isError` flag, so a command that exits non-zero to answer the
            // question it was asked - a grep with no matches, a `git diff
            // --quiet` - shows its code without being called a failure.
            exit_code: details["exitCode"]
                .as_i64()
                .and_then(|code| i32::try_from(code).ok()),
            duration_ms: duration(details),
            // Only a shell command writes for a terminal; a file that was
            // read is shown as the bytes it holds.
            output: match self.action {
                CommandAction::Run => super::terminal_output::display(output),
                _ => output,
            },
        }
    }
}
impl Omp {
    /// The row that tells the current round of retries.
    fn retry_row(&self) -> String {
        format!(
            "{}{}:{}",
            chat::OMP_RETRY_PREFIX,
            self.process_tag.0,
            self.retries
        )
    }
    fn observe_abort_reply(
        &mut self,
        id: &str,
        accepted: bool,
        parent_abort: bool,
        step: &mut Step,
    ) {
        if let Some(prompt) = &mut self.direct_prompt {
            // An abort answered before a turn starts can have found no work
            // to stop. Its acknowledgement cannot label a subsequent turn.
            prompt.reader_aborts.retain(|request| request != id);
        }
        let Some(index) = self.reader_aborts.iter().position(|request| request == id) else {
            return;
        };
        self.reader_aborts.remove(index);
        if accepted {
            self.reader_abort_accepted = true;
            step.events.push(Event::ReaderStopAccepted);
        } else if parent_abort {
            // A refused Stop cannot turn a tool-use ending into a cancellation.
            self.stop_requested = self.reader_abort_accepted;
        }
    }

    fn accept_direct_prompt(&mut self, id: &str, step: &mut Step) {
        let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| prompt.id == id) else {
            return;
        };
        match prompt.start {
            DirectStart::Submitted => prompt.start = DirectStart::Accepted,
            DirectStart::Observed => self.release_direct_prompt(),
            DirectStart::EndedBeforeAcceptance => {
                // The ended turn itself lacks request identity. The exact ACK
                // can now ask whether this legacy conversation is idle.
                prompt.start = DirectStart::AwaitingLegacyIdle;
                step.writes.push(self.request("get_state"));
            }
            DirectStart::Accepted | DirectStart::AwaitingLegacyIdle => {}
        }
    }

    fn observe_direct_prompt(&mut self, evidence: DirectEvidence<'_>) -> bool {
        let Some(prompt) = &mut self.direct_prompt else {
            return false;
        };
        let resolved = match evidence {
            DirectEvidence::Started => {
                let accepted = matches!(
                    prompt.start,
                    DirectStart::Accepted | DirectStart::AwaitingLegacyIdle
                );
                prompt.start = DirectStart::Observed;
                accepted
            }
            DirectEvidence::Resolved(id) => id == prompt.id,
        };
        if resolved {
            self.release_direct_prompt();
        }
        resolved
    }

    /// OMP answered an abort of the direct prompt. Where that prompt was
    /// accepted and its loop hasn't started, it can still start.
    fn stop_direct_prompt(&mut self, reader: bool, step: &mut Step) {
        let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| {
            matches!(
                prompt.start,
                DirectStart::Accepted | DirectStart::AwaitingLegacyIdle
            )
        }) else {
            return;
        };
        let grace = if prompt.prepared {
            STOPPED_PREPARATION_GRACE
        } else {
            STOPPED_PROMPT_GRACE
        };
        // Another press doesn't prolong the wait.
        prompt
            .stopped
            .get_or_insert_with(|| StoppedPrompt {
                deadline: Instant::now() + grace,
                reader: false,
            })
            .reader |= reader;
        if prompt.followed {
            self.cancel_stopped_execution(step);
        }
    }

    /// Notes a message sent while a Stop of the direct prompt is settling.
    fn send_after_stop(&mut self, request: &Value) {
        if let Some(prompt) = &mut self.direct_prompt
            && (prompt.abort_request.is_some() || prompt.stopped.is_some())
        {
            prompt.later.push(text(request, "id").into());
        }
    }

    /// OMP accepted a message. One sent after the Stop is work the person
    /// wants, so the stopped run ends here and the next loop goes on.
    fn follow_stopped_prompt(&mut self, id: &str, step: &mut Step) {
        let Some(prompt) = self
            .direct_prompt
            .as_mut()
            .filter(|prompt| prompt.later.iter().any(|later| later == id))
        else {
            return;
        };
        prompt.followed = true;
        if prompt.stopped.is_some() {
            self.cancel_stopped_execution(step);
            step.events.push(self.activity_status());
        }
    }

    /// Ends a stopped prompt that never started, and frees the conversation.
    fn end_stopped_prompt(&mut self) -> Step {
        let mut step = Step::default();
        self.cancel_stopped_execution(&mut step);
        self.release_direct_prompt();
        if !self.queue.is_empty() {
            self.queue.hold(QueueHold::Other);
        }
        step.events.push(self.activity_status());
        step
    }

    /// Stops the loop that a stopped prompt started all the same.
    fn stop_late_loop(&mut self, stopped: &StoppedPrompt, step: &mut Step) {
        // It leaves what was sent since the Stop in OMP's queue, to be read.
        let abort = self.request("abort");
        self.overtake_unsettled();
        let id = text(&abort, "id").to_owned();
        self.stop_requested = true;
        if stopped.reader {
            self.reader_aborts.push_back(id.clone());
        }
        self.parent_abort = Some(ParentAbort::Requested(id));
        step.writes.push(abort);
    }

    /// Ends the run of a stopped prompt that never started.
    fn cancel_stopped_execution(&mut self, step: &mut Step) {
        let Some(prompt) = self
            .direct_prompt
            .as_ref()
            .filter(|prompt| prompt.stopped.is_some())
        else {
            return;
        };
        if let Some(ActiveRun {
            run,
            meta: execution,
        }) = self
            .execution
            .take_if(|active| active.meta.request == prompt.id)
        {
            step.execution_without_usage = Some(run);
            if execution.slash_receipt_pending {
                // Stop doesn't prove the slash command's handler ended. Keep
                // an unrelated loop's reply out of this run and hold managed
                // sends for its receipt.
                execution.discard_capture(run, None, step);
                self.unresolved_legacy_slash = Some(UnresolvedSlash {
                    request: execution.request.clone(),
                    chat: self.session_title.clone(),
                });
            }
            execution.finish(
                run,
                crate::notifications::Kind::Cancelled,
                false,
                &mut step.events,
            );
        }
    }

    fn release_direct_prompt(&mut self) {
        self.direct_prompt = None;
        self.activity.set_reserved(false);
    }

    fn direct_prompt_stopped(&self, request: &str) -> bool {
        self.direct_prompt.as_ref().is_some_and(|prompt| {
            prompt.id == request && (prompt.stopped.is_some() || prompt.abort_request.is_some())
        })
    }

    fn has_pending_legacy_execution(&self) -> bool {
        !self.supports_prompt_results
            && self
                .session_id
                .as_deref()
                .zip(self.execution.meta())
                .is_some_and(|(session, execution)| execution.legacy_outcome(session).is_some())
    }

    fn prepare_prompt_payload(
        message: &str,
        attachments: &[chat::Attachment],
    ) -> Result<(String, Vec<Value>, usize), String> {
        let ordered = super::image_references::ordered(message, attachments)?;
        let mut prepared = Vec::with_capacity(ordered.len());
        for attachment in ordered {
            // ordered() already checked the managed extension schema.
            // Counting does not resolve/read a managed receipt or blob.
            let (path, ext) = if let Some(reference) = &attachment.reference {
                (None, reference.extension.clone())
            } else {
                let path = attachment
                    .path
                    .canonicalize()
                    .map_err(|e| format!("Cannot attach {}: {e}", attachment.path.display()))?;
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_owned();
                (Some(path), ext)
            };
            let mime = super::file_references::image_extension_mime(&ext);
            prepared.push((attachment, path, mime));
        }
        let mut wire_message = message.to_owned();
        let mut images = Vec::new();
        let mut room = super::file_references::MAX_INLINE_IMAGES;
        let mut listed = Vec::new();
        for (attachment, path, mime) in prepared {
            let path = match path {
                Some(path) => path,
                None => {
                    let owned = crate::chat::attachment_assets::resolve(attachment)?;
                    owned
                        .path
                        .canonicalize()
                        .map_err(|e| format!("Cannot attach {}: {e}", owned.path.display()))?
                }
            };
            // An image within OMP's inline limit goes as pixels; any
            // other file, a larger image, or one past those the image
            // list captions or the frame has room for, goes by its
            // path, unread.
            let inline = if mime.is_some() && listed.len() < super::image_references::MAX_IMAGE_LIST
            {
                super::file_references::read_inline_image(
                    &path,
                    MAX_IMAGE.min(super::file_references::encodes_within(room)),
                    u32::MAX,
                )
                .map_err(|e| e.to_string())?
            } else {
                None
            };
            match inline {
                Some((mime, bytes)) => {
                    listed.push((attachment.reference.as_ref(), path));
                    let data = STANDARD.encode(bytes);
                    room -= data.len();
                    images.push(json!({"type":"image","mimeType":mime,"data":data}));
                }
                // A stored image keeps the label the message names
                // it by, so the agent knows which numbered image the
                // path is, and a replay restores it.
                _ => {
                    wire_message.push('\n');
                    wire_message.push_str(&super::file_references::labeled_caption(
                        attachment.reference.as_ref(),
                        &path,
                    )?);
                }
            }
        }
        if listed.iter().any(|(reference, _)| reference.is_some()) {
            let listed = listed
                .iter()
                .map(|(reference, path)| (*reference, path.as_path()))
                .collect::<Vec<_>>();
            wire_message.push_str(&super::image_references::image_list(&listed)?);
        }
        let bytes = wire_message.len()
            + images
                .iter()
                .map(|img| {
                    img["data"].as_str().map_or(0, str::len)
                        + img["mimeType"].as_str().map_or(0, str::len)
                })
                .sum::<usize>();
        Ok((wire_message, images, bytes))
    }

    fn build_queued_prompt(
        &mut self,
        typed: String,
        attachments: Vec<chat::Attachment>,
    ) -> Result<QueuedOmpPrompt, String> {
        let (wire_message, images, bytes) = Self::prepare_prompt_payload(&typed, &attachments)?;
        self.queue.check_capacity(bytes, 0, 0, "Oh My Pi")?;
        for attachment in &attachments {
            crate::chat::attachment_assets::retain(attachment)?;
        }
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.queue.allocate_id();
        let input = QueuedInput::new(id, typed, attachments, chat::QueueDelivery::NextTurn);
        Ok(QueuedOmpPrompt {
            input,
            sequence: self.sequence,
            wire_message,
            images,
            bytes,
        })
    }

    fn queue_listing(&self) -> Event {
        let external = self
            .external_follow_ups
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let mut message =
                    chat::QueuedMessage::new(format!("omp-followup-{index}"), text.clone());
                message.editable = false;
                message.delivery = chat::QueueDelivery::WithAgent;
                message
            });
        self.queue.listing(external)
    }

    fn queue_changed(&self, step: &mut Step) {
        step.events.push(self.queue_listing());
    }

    fn capabilities(&self) -> chat::Capabilities {
        chat::Capabilities {
            steer: true,
            queue: true,
            queue_remove: true,
            queue_start: true,
            queue_holds: true,
            attachments: true,
            compact: true,
            model_selection: true,
            reasoning_selection: true,
            permission_modes: Vec::new(),
            skill_reach: chat::SkillReach::First,
            interrupt_modes: vec!["immediate".into(), "wait".into()],
            branch: true,
            ..chat::Capabilities::default()
        }
    }

    fn reserve_queued_turn(&mut self) {
        self.queue.reserve_next();
        self.activity.set_reserved(true);
    }

    fn track_acknowledged_prompt(&mut self, request: &Value) {
        if self.interactive_prompts.len() == MAX_INTERACTIVE_PROMPTS {
            self.interactive_prompts.pop_front();
        }
        self.interactive_prompts.push_back(InteractivePrompt {
            id: text(request, "id").into(),
            acknowledged: true,
            said: String::new(),
        });
    }

    fn begin_held_queued_turn(&mut self, queued: QueuedOmpPrompt, step: &mut Step) {
        let mut request = self.request("prompt");
        let sequence = self.sequence;
        request["message"] = queued.wire_message.clone().into();
        if !queued.images.is_empty() {
            request["images"] = queued.images.clone().into();
        }
        let id = text(&request, "id").to_owned();
        self.direct_prompt = Some(DirectPrompt {
            id,
            session: self.session_id.clone(),
            start: DirectStart::Submitted,
            abort_request: None,
            reader_aborts: VecDeque::new(),
            prepared: request["images"].is_array()
                || slash_name(text(&request, "message")).is_some(),
            stopped: None,
            later: Vec::new(),
            followed: false,
        });
        self.activity.set_reserved(true);
        self.track_acknowledged_prompt(&request);
        // QueueChanged must come first for store.apply_queued_turn.
        self.queue_changed(step);
        step.events.push(self.activity_status());
        self.queue.stage_one(sequence, queued);
        step.held_prompt = Some(HeldPrompt::Turn(sequence));
        step.writes.push(request);
    }

    fn track_interactive_prompt(&mut self, request: &Value) {
        // Old peers need not send a terminal prompt_result after an ACK.
        if self.interactive_prompts.len() == MAX_INTERACTIVE_PROMPTS {
            self.interactive_prompts.pop_front();
        }
        self.interactive_prompts.push_back(InteractivePrompt {
            id: text(request, "id").into(),
            acknowledged: false,
            said: text(request, "message").into(),
        });
    }

    fn suggest_draft(&mut self, text: String, step: &mut Step) {
        self.draft_offers
            .retain(|offer| offer.from != OfferedFrom::Suggestion);
        if !text.trim().is_empty() {
            self.draft_offers.push(DraftOffer {
                text,
                from: OfferedFrom::Suggestion,
            });
        }
        self.publish_draft_offers(step);
    }

    /// Each message is an offer of its own, as the reader may send one at a
    /// time. With each comes whether OMP may have read it.
    fn return_drafts(&mut self, messages: &[ReturnedDraft], step: &mut Step) {
        let offered = self.draft_offers.len();
        let returned = messages
            .iter()
            .map(|message| (message.typed.trim_end(), message.unsure))
            .filter(|(words, _)| !words.is_empty())
            .map(|(words, unsure)| DraftOffer {
                text: words.into(),
                from: if !unsure && chat::asked::unnamed(words) {
                    OfferedFrom::Reader
                } else {
                    OfferedFrom::Unclear
                },
            });
        self.draft_offers.extend(returned);
        if self.draft_offers.len() != offered {
            self.draft_offers.sort_by_key(|offer| offer.from);
            self.publish_draft_offers(step);
        }
    }

    /// OMP took the reader's message `said`, and with it the offers it holds.
    fn use_draft_offers(&mut self, said: &str, step: &mut Step) {
        let offered = self.draft_offers.len();
        self.draft_offers
            .retain(|offer| !said.contains(offer.text.trim()));
        if self.draft_offers.len() != offered {
            self.publish_draft_offers(step);
        }
    }

    fn publish_draft_offers(&self, step: &mut Step) {
        let joined = |offers: &[DraftOffer]| {
            let texts = offers.iter().map(|offer| offer.text.as_str());
            Some(texts.collect::<Vec<_>>().join("\n")).filter(|text| !text.is_empty())
        };
        let readers = self
            .draft_offers
            .partition_point(|offer| offer.from == OfferedFrom::Reader);
        step.events.push(match joined(&self.draft_offers) {
            Some(text) => Event::Composer {
                text,
                returned: joined(&self.draft_offers[..readers]),
            },
            None => Event::ComposerCleared,
        });
    }

    fn take_interactive_prompt(&mut self, request: &str) -> Option<InteractivePrompt> {
        let index = self
            .interactive_prompts
            .iter()
            .position(|prompt| prompt.id == request)?;
        self.interactive_prompts.remove(index)
    }

    fn acknowledge_interactive_prompt(&mut self, request: &str, step: &mut Step) {
        if let Some(prompt) = self
            .interactive_prompts
            .iter_mut()
            .find(|prompt| prompt.id == request && !prompt.acknowledged)
        {
            prompt.acknowledged = true;
            let said = std::mem::take(&mut prompt.said);
            self.use_draft_offers(&said, step);
            step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                request: request.into(),
                result: Ok(()),
            });
        }
    }

    fn report_prompt_failure(&mut self, request: &str, reason: &str, step: &mut Step) {
        let direct_stopped = self.direct_prompt_stopped(request);
        let direct = self.observe_direct_prompt(DirectEvidence::Resolved(request));
        let interactive = self.take_interactive_prompt(request);
        let has_execution = self
            .execution
            .meta()
            .is_some_and(|run| run.request == request);
        if !direct && interactive.is_none() && !has_execution {
            return;
        }
        let refused = interactive.is_some_and(|prompt| !prompt.acknowledged);
        if refused {
            step.prompt_acknowledgement = Some(refused_prompt(request, reason));
        }

        // Judge the activity after releasing the refused prompt's local reservation.
        let busy = self.activity.is_busy();
        if busy && !has_execution {
            step.suppress_current_notification = true;
            step.events
                .push(Event::Item(prompt_failure_notice(reason, refused)));
            return;
        }
        step.events.push(Event::Error {
            message: reason.into(),
            fatal: false,
        });
        if !refused && has_diagnostic(reason) {
            step.events.push(Event::Item(
                AssistantError::with_key(format!("omp-prompt-error:{request}"), reason.into())
                    .into_item(),
            ));
        }
        if let Some(active) = self
            .execution
            .active()
            .filter(|active| active.meta.request == request)
        {
            let run = active.run;
            let execution = &active.meta;
            // A newer local submission can own admission before its first
            // agent_start marks this execution's capture as stale.
            step.suppress_current_notification = self.direct_prompt.is_some();
            if !execution.capturing() && !execution.settled() {
                step.execution_without_usage = Some(run);
                step.suppress_current_notification |= busy;
            }
            if has_diagnostic(reason) {
                run_execution::publish_scope(run, &mut step.events);
            }
            // A slash command's capture stays provisional until its
            // receipt confirms the turn; a refusal confirms nothing.
            if execution.slash_receipt_pending {
                self.finish_uncaptured_execution(
                    request,
                    crate::notifications::Kind::Failed,
                    Some(reason),
                    step,
                );
            } else {
                self.finish_execution(
                    request,
                    crate::notifications::Kind::Failed,
                    Some(reason),
                    step,
                );
            }
        }
        if !busy && !self.queue.is_empty() {
            let hold = if direct_stopped {
                Some(QueueHold::Other)
            } else {
                omp_queue_hold(reason)
            };
            if let Some(reason) = hold {
                self.queue.hold(reason);
            } else if !self.queue.is_held() && !refused && !has_execution {
                self.reserve_queued_turn();
            }
        }
        if direct && !busy && step.suppress_current_notification {
            step.released_reservation = Some("Ready".into());
        } else if !busy {
            step.events.push(self.activity_status());
        }
    }

    /// Settles a message sent before the conversation changed. Its answer is
    /// all that tells whoever wrote it what became of it.
    fn answer_retired_prompt(&mut self, frame: &Value, step: &mut Step) {
        let Some(accepted) = frame["success"].as_bool() else {
            return;
        };
        let request = text(frame, "id");
        if accepted {
            // OMP also says so of a message the change made it cancel.
            let sent = self.interactive_prompts.iter_mut();
            sent.filter(|prompt| prompt.id == request)
                .for_each(|prompt| prompt.said.clear());
            self.acknowledge_interactive_prompt(request, step);
            self.take_interactive_prompt(request);
        } else if self
            .take_interactive_prompt(request)
            .is_some_and(|prompt| !prompt.acknowledged)
        {
            step.prompt_acknowledgement = Some(refused_prompt(request, text(frame, "error")));
        }
    }

    /// OMP answered that it took a steer.
    fn accept_handed(&mut self, request: &str, step: &mut Step) {
        let sequence = self.sequence;
        if let Some(message) = self
            .steers
            .iter_mut()
            .find(|message| message.request == request)
        {
            message.answered = Some(sequence);
            if message.stop.is_some() {
                return;
            }
        }
        self.acknowledge_interactive_prompt(request, step);
        self.take_interactive_prompt(request);
    }

    fn settle_handed(&mut self, request: &str, result: Result<(), String>, step: &mut Step) {
        if let Some(prompt) = self
            .take_interactive_prompt(request)
            .filter(|prompt| !prompt.acknowledged)
        {
            if result.is_ok() {
                self.use_draft_offers(&prompt.said, step);
            }
            step.settle_prompt(request.into(), result);
        }
    }

    /// Lets go of what OMP read under other words, or dealt with unread. It
    /// reads its steering queue in order, and what `state` lists is still to
    /// come.
    fn forget_read(&mut self, requested: u64, state: &Value) {
        let count = state["queuedMessageCount"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok());
        let listed = |queue: &str| state["queuedMessages"][queue].as_array().map(Vec::len);
        // One on its way into the model is in no queue, and still begins an
        // exchange once OMP reports it.
        let whole =
            state["queuedMessages"]["liveSteered"].is_u64() || state["isStreaming"] == false;
        if let Some(waiting) = listed("steering").or(count) {
            let held = self
                .steers
                .iter()
                .filter(|message| message.held_before(requested))
                .count();
            let mut read = held.saturating_sub(waiting);
            self.steers.retain_mut(|message| {
                let held = message.held_before(requested);
                let gone = read > 0 && held;
                read -= usize::from(gone);
                message.doubted &= !held;
                !gone
            });
        }
        let waiting = match (listed("steering"), listed("followUp")) {
            (Some(steers), Some(follow_ups)) => Some(steers + follow_ups),
            _ => count,
        };
        if whole
            && waiting == Some(0)
            && matches!(
                state["queuedMessages"]["liveSteered"].as_u64(),
                None | Some(0)
            )
        {
            self.lost_track = false;
        }
    }

    /// The first `count` steers are in the reply OMP is getting. The model may
    /// have read them, though the conversation doesn't show them yet.
    fn doubt_live_steers(&mut self, count: &Value) {
        let count = count
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0);
        for steer in self.steers.iter_mut().take(count) {
            steer.doubted = true;
        }
    }

    /// Notes the Stop just requested on each message that OMP may drop for it
    /// unread and unsaid.
    fn overtake_unsettled(&mut self) {
        let sequence = self.sequence;
        for message in &mut self.steers {
            if message.unsettled() {
                message.stop = Some(OvertakingStop {
                    sequence,
                    answered: None,
                });
            }
        }
    }

    /// OMP started on the steer that says `words`.
    fn read_steer(&mut self, words: &str, step: &mut Step) {
        let steers = &self.steers;
        let read = steers
            .iter()
            .position(|steer| steer.stop.is_none() && steer.says(words))
            .or_else(|| steers.iter().position(|steer| steer.says(words)))
            .or_else(|| {
                let mut rewritten = steers
                    .iter()
                    .enumerate()
                    .filter(|(_, steer)| steer.may_be_rewritten());
                let (first, steer) = rewritten.next()?;
                // The Stop may have dropped it, and this be the next one.
                (steer.stop.is_none() || rewritten.next().is_none()).then_some(first)
            });
        let Some(read) = read else {
            for steer in &mut self.steers {
                steer.unclear |= steer.stop.is_some();
                steer.doubted = true;
            }
            return;
        };
        let steer = self.steers.remove(read);
        self.forget_ahead(read);
        if let Some(steer) = steer.filter(|steer| steer.stop.is_some()) {
            self.settle_handed(&steer.request, Ok(()), step);
        }
    }

    /// OMP reads steers in order, so none before the one `at` is still to
    /// come. What a Stop overtook has its sender still to answer.
    fn forget_ahead(&mut self, at: usize) {
        let mut index = 0;
        self.steers.retain(|message| {
            index += 1;
            index > at || message.stop.is_some()
        });
    }

    /// OMP starts again on a steer it hadn't read when it stopped. Its abort
    /// names no turn, so another one sent when that turn shows could stop
    /// whatever runs by then instead; the reader is told what to expect.
    fn tell_unread_steers(&mut self, stop: u64, step: &mut Step) {
        let mut unread = 0;
        for steer in &mut self.steers {
            if steer.sequence < stop && !steer.unsettled() && !steer.told {
                steer.told = true;
                unread += 1;
            }
        }
        let summary = match unread {
            0 => return,
            1 => "Oh My Pi will still read the message you sent it before it was stopped.",
            _ => "Oh My Pi will still read the messages you sent it before it was stopped.",
        };
        self.sequence += 1;
        step.events.push(Event::Item(deliveries::notice(
            format!("notice:{}", self.sequence),
            summary,
            "",
        )));
    }

    /// Asks for the state that settles what a Stop overtook, once OMP has
    /// answered for that Stop.
    fn answer_overtaking_stop(&mut self, stop: u64, step: &mut Step) {
        let sequence = self.sequence;
        let mut settles = false;
        for message in &mut self.steers {
            if let Some(overtaking) = &mut message.stop
                && overtaking.sequence == stop
            {
                overtaking.answered = Some(sequence);
                settles |= message.answered.is_some();
            }
        }
        if settles {
            step.writes.push(self.request("get_state"));
        }
    }

    /// How many steers went before the request `sequence` and have yet to be
    /// read.
    fn handed_before(&self, sequence: u64) -> usize {
        self.steers
            .iter()
            .filter(|message| message.sequence < sequence)
            .count()
    }

    /// Answers for the steers a Stop overtook, from a `state` asked for
    /// after OMP answered both, or from none if OMP couldn't give it.
    fn settle_overtaken(&mut self, requested: u64, state: &Value, step: &mut Step) {
        let tracked = self.handed_before(requested);
        let mut settled = Vec::new();
        let mut fates = self
            .steers
            .iter()
            .enumerate()
            .map(|(at, message)| {
                message
                    .settled_by(requested)
                    .then(|| message.fate(at, &self.steers, tracked, requested, state))
            })
            .collect::<VecDeque<_>>();
        self.steers.retain_mut(|message| {
            let Some(fate) = fates.pop_front().flatten() else {
                return true;
            };
            let stop = message.stop.take().map(|stop| stop.sequence);
            let queued = matches!(fate, Fate::Queued);
            settled.push((message.request.clone(), fate, stop));
            queued
        });
        let mut last_stop = None;
        for (request, fate, stop) in settled {
            self.lost_track |= matches!(fate, Fate::Unclear);
            let result = match fate {
                Fate::Queued => {
                    last_stop = last_stop.max(stop);
                    Ok(())
                }
                Fate::Dropped => Err(chat::failure::OMP_PROMPT_STOPPED.into()),
                Fate::Unclear => Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
            };
            self.settle_handed(&request, result, step);
        }
        if let Some(stop) = last_stop {
            self.tell_unread_steers(stop, step);
        }
    }

    /// Gives back what OMP dropped unread and what this adapter buffered when
    /// OMP leaves a conversation, going by the `state` that names the next one.
    /// Returns whether any adapter-buffered prompts were cleared.
    fn leave_handed(&mut self, requested: u64, state: &Value, step: &mut Step) -> bool {
        self.lost_track = false;
        self.external_follow_ups.clear();
        let tracked = self.handed_before(requested);
        let mut lost = Vec::new();
        let mut returned = Vec::new();
        let fates = self
            .steers
            .iter()
            .enumerate()
            .map(|(at, message)| message.fate(at, &self.steers, tracked, requested, state))
            .collect::<Vec<_>>();
        for (message, fate) in std::mem::take(&mut self.steers).into_iter().zip(fates) {
            if message.stop.is_some() {
                // OMP no longer says what became of it there.
                lost.push(message.request);
            } else if message.answered.is_none() {
                // Its sender still has OMP's answer to come.
            } else if message.sequence > requested || matches!(fate, Fate::Queued) {
                // A fork takes its queue along, and still reads it.
                self.steers.push_back(message);
            } else {
                let unsure = message.doubted || matches!(fate, Fate::Unclear);
                returned.push(ReturnedDraft {
                    sequence: message.sequence,
                    typed: message.typed,
                    has_attachments: !message.attachments.is_empty(),
                    unsure,
                });
            }
        }
        let queued_prompts = self.queue.reset_for_session_change();
        let had_queued = !queued_prompts.is_empty();
        for queued in queued_prompts {
            let recovery = queued.input.recovery();
            returned.push(ReturnedDraft {
                sequence: queued.sequence,
                typed: recovery.text,
                has_attachments: !recovery.attachments.is_empty(),
                unsure: false,
            });
        }
        for request in lost {
            self.settle_handed(
                &request,
                Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
                step,
            );
        }
        // As they were written, whichever queue each went to.
        returned.sort_by_key(|message| message.sequence);
        for unsure in [false, true] {
            let messages = returned
                .iter()
                .filter(|message| message.unsure == unsure)
                .collect::<Vec<_>>();
            let summary = match (messages.len(), unsure) {
                (0, _) => continue,
                (1, false) => {
                    "Oh My Pi changed conversations before it read your message. Send it again if you still want it read."
                }
                (_, false) => {
                    "Oh My Pi changed conversations before it read your messages. Send them again if you still want them read."
                }
                (1, true) => {
                    "Oh My Pi changed conversations and may not have read your message. Check the earlier one before you send it again."
                }
                (_, true) => {
                    "Oh My Pi changed conversations and may not have read your messages. Check the earlier one before you send them again."
                }
            };
            // The message box may hold a draft, which the words don't replace.
            let mut body = typed_words(messages.iter().copied());
            if messages.iter().any(|message| message.has_attachments) {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str("The attachments didn't come back. Attach them again.");
            }
            self.sequence += 1;
            step.events.push(Event::Item(deliveries::notice(
                format!("notice:{}", self.sequence),
                summary,
                body,
            )));
        }
        self.return_drafts(&returned, step);
        had_queued
    }

    /// Returns to the reader what the Stop `stop` took back from OMP's queue.
    /// OMP keeps nothing of it, so nothing else would.
    fn give_back_unread(&mut self, stop: u64, data: &Value, step: &mut Step) {
        let entries = |queue: &str| {
            data[queue]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
        };
        let mut images_lost = data["imagesDropped"] == true;
        let mut unsure = false;
        let mut unknown_images = false;
        let mut returned = Vec::new();
        let mut unknown = Vec::new();
        let mut unanswered = Vec::new();
        {
            let entries = entries("steering");
            // Without room for all of it, the reply leaves the newest out.
            let cut = data["truncated"] == true && data["followUp"][0].is_null();
            let held = (0..self.steers.len())
                .filter(|at| self.steers[*at].held_before(stop))
                .collect::<Vec<_>>();
            let matched = match_returned(entries, &self.steers, &held, cut, stop);
            for (entry, at) in entries.iter().zip(&matched) {
                // An extension may have worded it, so it isn't shown as the
                // reader's.
                let Some(message) = at.map(|at| &self.steers[at]) else {
                    let words = text(entry, "text").trim();
                    let images = entry["images"][0].is_object();
                    if images || !words.is_empty() {
                        unknown.push(words);
                    }
                    unknown_images |= images;
                    continue;
                };
                // Whoever sent it still waits to hear, and gets it back so.
                if message.stop.is_some() {
                    unanswered.push(message.request.clone());
                    continue;
                }
                let mut content = vec![json!({"type":"text","text":message.said})];
                content.extend(entry["images"].as_array().into_iter().flatten().cloned());
                returned.push(content);
            }
            let last = held.iter().rev().find(|at| matched.contains(&Some(**at)));
            for at in held
                .iter()
                .filter(|at| cut && last.is_none_or(|last| *at > last))
            {
                // With none of them listed, OMP may have read it before.
                unsure |= last.is_none();
                images_lost |= self.steers[*at].images;
                returned.push(vec![json!({"type":"text","text":self.steers[*at].said})]);
            }
            // One of these may be a message the Stop overtook.
            let reworded = matched.contains(&None);
            let words = held
                .iter()
                .filter(|at| matched.contains(&Some(**at)))
                .map(|at| self.steers[*at].said.clone())
                .collect::<Vec<_>>();
            for message in self
                .steers
                .iter_mut()
                .filter(|message| message.stop.is_some())
            {
                message.unclear |= reworded || words.iter().any(|words| message.says(words));
            }
            // What it held and doesn't list, it had read.
            let mut at = 0..;
            self.steers.retain(|_| {
                let at = at.next();
                !matched.contains(&at) && !at.is_some_and(|at| held.contains(&at))
            });
        }
        for entry in entries("followUp") {
            let words = text(entry, "text").trim();
            let images = entry["images"][0].is_object();
            if images || !words.is_empty() {
                unknown.push(words);
            }
            unknown_images |= images;
        }
        for request in unanswered {
            self.settle_handed(
                &request,
                Err(chat::failure::OMP_PROMPT_STOPPED.into()),
                step,
            );
        }
        unknown_images |= images_lost && returned.is_empty();
        if !returned.is_empty() {
            self.show_unread(returned, unsure, images_lost, step);
        }
        if !unknown.is_empty() {
            let mut body = unknown.join("\n\n").trim().to_owned();
            if unknown_images {
                body.push_str("\n\nIts images aren't shown.");
            }
            self.sequence += 1;
            step.events.push(Event::Item(deliveries::notice(
                format!("notice:{}", self.sequence),
                "Oh My Pi was stopped before it read this. It may not be what you wrote.",
                body.trim_start().to_owned(),
            )));
        }
    }

    /// Shows `returned`, messages of the reader's that a Stop took back.
    fn show_unread(
        &mut self,
        returned: Vec<Vec<Value>>,
        unsure: bool,
        images_lost: bool,
        step: &mut Step,
    ) {
        let summary = match (returned.len(), unsure) {
            (1, false) => {
                "Oh My Pi was stopped before it read this message. Send it again if you still want it read."
            }
            (_, false) => {
                "Oh My Pi was stopped before it read these messages. Send them again if you still want them read."
            }
            (1, true) => {
                "Oh My Pi was stopped and may not have read this message. Check the chat before you send it again."
            }
            (_, true) => {
                "Oh My Pi was stopped and may not have read these messages. Check the chat before you send them again."
            }
        };
        for content in returned {
            let key = format!("returned:{}", uuid::Uuid::new_v4());
            let items = self.message_items(&json!({"role":"user","content":content}), &key);
            step.events.extend(items.into_iter().map(Event::Item));
        }
        self.sequence += 1;
        step.events.push(Event::Item(deliveries::notice(
            format!("notice:{}", self.sequence),
            summary,
            if images_lost {
                "Its images didn't come back. Attach them again."
            } else {
                ""
            },
        )));
    }

    fn retire_parent_turn(&mut self) -> bool {
        let finished = self.activity.end_turn();
        // The abort reply can follow agent_end. Keep its request IDs until
        // another turn starts so it can still explain this pending outcome.
        self.reader_abort_accepted = false;
        if !finished && let Some(prompt) = &mut self.direct_prompt {
            prompt.reader_aborts.clear();
        }
        if finished
            && let Some(DirectPrompt {
                start: start @ DirectStart::Observed,
                ..
            }) = &mut self.direct_prompt
        {
            // An unscoped turn ended before the exact acceptance.
            // That observation cannot authorize an idle admission.
            *start = DirectStart::EndedBeforeAcceptance;
        }
        finished
    }

    fn finish_oversized_child_history(&mut self, request: &str) -> Result<Step, String> {
        let mut step = Step::default();
        let Some(id) = self.child_requests.remove(request) else {
            return Ok(step);
        };
        self.child_loaded.insert(id.clone());
        self.finish_child_history(&id, Vec::new(), None, &mut step)?;
        step.events.push(Event::Subagent {
            model: None,
            waiting: None,
            detail: None,
            id,
            kind: String::new(),
            description:
                "Earlier child history exceeds the display limit; live activity remains available"
                    .into(),
            status: None,
            background: None,
        });
        Ok(step)
    }

    fn record_run_boundary_usage(&mut self, messages: &Value, step: &mut Step) {
        if let Some(execution) = self.execution.meta().filter(|run| run.capturing())
            && let Some(usage) = run_boundary_usage(&execution.usage_before, messages)
        {
            self.usage.input_tokens = usage.input_tokens;
            self.usage.output_tokens = usage.output_tokens;
            self.usage.cost_microusd = usage.cost_microusd;
            step.events.push(Event::Usage(self.usage.clone()));
        }
    }

    fn end_parent_turn(&mut self, messages: Option<&Value>, step: &mut Step) {
        use crate::notifications::Kind;
        self.parent_abort = None;
        self.legacy_pause = false;
        self.confirm_session_settled = false;
        let stop_requested = std::mem::take(&mut self.stop_requested);
        let reader_abort_accepted = self.reader_abort_accepted;
        if !self.retire_parent_turn() {
            return;
        }
        let failed_prompt = self.failed_prompt.take();
        let loop_outcome = self
            .loop_end
            .take()
            .and_then(|end| end.outcome(stop_requested));
        // A failed assistant reply may be retried within a loop. Show the
        // current loop's reason only once its final outcome is known.
        let exact = self.execution.meta().and_then(Execution::observed_result);
        let exact_outcome = exact.map(|result| result.outcome);
        let outcome = if failed_prompt.is_some() {
            Some(Kind::Failed)
        } else {
            exact_outcome.or(loop_outcome)
        };
        let fallback_reason = exact
            .and_then(|result| result.reason.as_deref())
            .or(failed_prompt.as_ref().map(|failed| failed.reason.as_str()));
        let fallback_request = exact
            .and_then(|_| self.execution.meta().map(|run| run.request.as_str()))
            .or(failed_prompt.as_ref().map(|failed| failed.request.as_str()));
        let failure_reason = (outcome == Some(Kind::Failed))
            .then(|| self.turn_error.reply.as_deref().or(fallback_reason))
            .flatten()
            .map(str::to_owned);
        if self.turn_error.key.is_none()
            && let Some(failed) = &failed_prompt
        {
            self.turn_error.key.clone_from(&failed.key);
        }
        if let Some(outcome) = outcome.filter(|kind| *kind == Kind::Failed || exact.is_some()) {
            self.turn_error
                .report(outcome, fallback_reason, fallback_request, step);
        }
        if let Some(messages) = messages {
            self.record_run_boundary_usage(messages, step);
        }
        let report_parent = match self.execution.meta_mut() {
            // The receipt may identify this as the managed turn and correct
            // its apparent outcome. The transcript settles independently.
            Some(execution) if execution.slash_receipt_pending && execution.observing() => false,
            Some(Execution {
                phase:
                    ExecutionPhase::Settled {
                        error,
                        yielded: yielded @ Some(PromptYield::ActiveParent),
                        ..
                    },
                ..
            }) => {
                // A background loop can fail before the original prompt's
                // exact outcome. Announce the failure once at this boundary.
                let failure_reported = loop_outcome == Some(Kind::Failed) && error.stale;
                *yielded = Some(PromptYield::EndedParent { failure_reported });
                failure_reported
            }
            Some(execution) => !execution.observing(),
            None => true,
        };
        TurnBoundary::Settled.publish(&mut step.events);
        if report_parent && let Some(outcome) = outcome {
            TurnBoundary::Finished { key: None, outcome }.publish(&mut step.events);
        }
        if let Some(active) = self.execution.active_mut() {
            active.meta.observe_end(
                active.run,
                &mut self.turn_error,
                outcome,
                stop_requested,
                step,
            );
        }
        if let Some(outcome) = exact_outcome
            && let Some(active) = self.execution.take()
        {
            active
                .meta
                .finish(active.run, outcome, true, &mut step.events);
        }
        let stopped = outcome == Some(Kind::Cancelled) || stop_requested || reader_abort_accepted;
        let failure_hold = (outcome == Some(Kind::Failed))
            .then_some(failure_reason.as_deref())
            .flatten()
            .and_then(omp_queue_hold);
        let next_hold = if stopped {
            Some(QueueHold::Other)
        } else {
            failure_hold
        };
        if !self.queue.is_empty() {
            if let Some(reason) = next_hold {
                self.queue.hold(reason);
            }
            if !self.queue.is_held()
                && !self.activity.is_busy()
                && !self.has_pending_legacy_execution()
            {
                self.reserve_queued_turn();
            }
        } else {
            self.queue.clear_hold();
        }
    }

    fn finish_execution(
        &mut self,
        request: &str,
        outcome: crate::notifications::Kind,
        receipt_reason: Option<&str>,
        step: &mut Step,
    ) {
        if let Some(active) = self
            .execution
            .take_if(|active| active.meta.request == request)
        {
            self.finish_known_execution(active, outcome, receipt_reason, step);
        }
    }

    fn finish_uncaptured_execution(
        &mut self,
        request: &str,
        outcome: crate::notifications::Kind,
        reason: Option<&str>,
        step: &mut Step,
    ) {
        if let Some(ActiveRun {
            run,
            meta: execution,
        }) = self
            .execution
            .take_if(|active| active.meta.request == request)
        {
            execution.discard_capture(run, None, step);
            if let Some(outcome) = execution.unconfirmed_turn_outcome() {
                TurnBoundary::Finished { key: None, outcome }.publish(&mut step.events);
            } else if outcome == crate::notifications::Kind::Failed
                && (self.activity.turn_started()
                    || matches!(&execution.phase, ExecutionPhase::Settled { error, .. } if error.stale))
            {
                publish_detached_failure(request, prompt_failure_reason(reason, None), step);
            }
            execution.finish(run, outcome, false, &mut step.events);
        }
    }

    fn finish_legacy_execution(
        &mut self,
        active: ActiveRun<Execution>,
        outcome: crate::notifications::Kind,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;
        let ActiveRun {
            run,
            meta: execution,
        } = active;
        if outcome == Kind::Interrupted {
            if execution.slash_receipt_pending {
                execution.discard_capture(run, Some(UNCONFIRMED_SLASH_COMMAND), step);
                if let Some(outcome) = execution.unconfirmed_turn_outcome() {
                    TurnBoundary::Finished { key: None, outcome }.publish(&mut step.events);
                }
                self.unresolved_legacy_slash = Some(UnresolvedSlash {
                    request: execution.request,
                    chat: self.session_title.clone(),
                });
            } else if !matches!(
                &execution.phase,
                ExecutionPhase::Settled {
                    yielded: Some(PromptYield::EndedParent {
                        failure_reported: true
                    }),
                    ..
                }
            ) {
                // The turn has ended without a correlated outcome: say so for
                // the conversation, as for the run, so it neither reads as an
                // ordinary finish nor ends without telling its owner. A parent
                // turn whose failure was already announced is not told twice.
                TurnBoundary::Finished {
                    key: Some(format!("omp-request:{}", execution.request)),
                    outcome,
                }
                .publish(&mut step.events);
            }
            run_execution::publish_interrupted(run, &mut step.events);
        } else {
            let stale =
                matches!(&execution.phase, ExecutionPhase::Settled { error, .. } if error.stale);
            execution.finish(run, outcome, !stale, &mut step.events);
        }
    }

    fn finish_known_execution(
        &mut self,
        active: ActiveRun<Execution>,
        outcome: crate::notifications::Kind,
        receipt_reason: Option<&str>,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;
        let ActiveRun {
            run,
            meta: execution,
        } = active;
        let parent = match &execution.phase {
            ExecutionPhase::Settled {
                error,
                yielded: Some(PromptYield::ActiveParent),
                ..
            } => {
                if outcome == Kind::Failed {
                    let reason = prompt_failure_reason(receipt_reason, error.reply.as_deref());
                    self.failed_prompt = Some(FailedPrompt {
                        request: execution.request.clone(),
                        reason: reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].into(),
                        key: error.key.clone(),
                    });
                }
                if !error.stale {
                    self.loop_end = Some(LoopEnd::Finished(outcome));
                }
                false
            }
            ExecutionPhase::Settled {
                yielded:
                    Some(PromptYield::EndedParent {
                        failure_reported: true,
                    }),
                ..
            } => false,
            ExecutionPhase::Settled {
                captured,
                error,
                yielded: None,
                ..
            } if error.stale || self.activity.turn_started() => {
                // Keep an older failure visible without replacing the newer
                // parent's outcome or attributing its output to the old run.
                step.suppress_current_notification = true;
                if *captured && outcome == Kind::Failed {
                    let reason = prompt_failure_reason(receipt_reason, error.reply.as_deref());
                    publish_detached_failure(&execution.request, reason, step);
                }
                false
            }
            ExecutionPhase::Settled { .. } => !self.activity.turn_started(),
            _ => !execution.observing(),
        };
        execution.finish(run, outcome, parent, &mut step.events);
    }

    fn freeze_yielded_execution(&mut self, messages: &Value, step: &mut Step) {
        self.record_run_boundary_usage(messages, step);
        let Some(active) = self.execution.active_mut() else {
            return;
        };
        let run = active.run;
        let execution = &mut active.meta;
        if !execution.capturing() {
            return;
        }
        let ExecutionPhase::Observing { result, .. } = &mut execution.phase else {
            return;
        };
        let exact = result.take();
        if let Some(receipt) = &exact {
            self.turn_error.report(
                receipt.outcome,
                receipt.reason.as_deref(),
                Some(execution.request.as_str()),
                step,
            );
        }
        execution.phase = ExecutionPhase::Settled {
            captured: true,
            error: std::mem::take(&mut self.turn_error),
            legacy: None,
            yielded: Some(PromptYield::ActiveParent),
        };
        run_execution::publish_settled(run, &mut step.events);
        if let Some(receipt) = exact
            && let Some(active) = self.execution.take()
        {
            self.finish_known_execution(active, receipt.outcome, receipt.reason.as_deref(), step);
            if receipt.session_settled {
                self.check_session_settlement(step);
            }
        }
    }

    fn check_session_settlement(&mut self, step: &mut Step) {
        // A transition can close a paused run without another agent_end.
        // Confirm in the current conversation before retiring the parent.
        self.confirm_session_settled = true;
        step.writes.push(self.request("get_state"));
    }

    fn request_sequence(&self, id: &str) -> Option<u64> {
        id.strip_prefix("cagents-")?
            .strip_prefix(self.process_tag.0.as_str())?
            .strip_prefix('-')?
            .parse()
            .ok()
    }

    fn previous_session_request(&self, id: &str) -> bool {
        self.request_sequence(id)
            .is_some_and(|sequence| sequence <= self.previous_session_sequence)
    }

    fn settle_switched_run(&mut self, legacy_peer: bool, step: &mut Step) {
        // The parent turn whose end would have announced this failure belongs
        // to the conversation being left, so it's announced here.
        if let Some(failed) = self.failed_prompt.take() {
            step.events.push(Event::Error {
                message: failed.reason,
                fatal: false,
            });
            TurnBoundary::Finished {
                key: Some(format!("omp-request:{}", failed.request)),
                outcome: crate::notifications::Kind::Failed,
            }
            .publish(&mut step.events);
        }
        let Some(ActiveRun {
            run,
            meta: execution,
        }) = self.execution.take()
        else {
            return;
        };
        if legacy_peer
            && !execution.slash_receipt_pending
            && let ExecutionPhase::Settled {
                legacy:
                    Some(LegacyOutcome {
                        outcome: Some(outcome),
                        awaiting_idle: true,
                    }),
                ..
            } = &execution.phase
        {
            // Switching conversations does not change the outcome already
            // observed in the old one. A loop that has started there since
            // may still be this prompt's, which leaves its outcome unknown.
            let outcome = *outcome;
            execution.finish(run, outcome, false, &mut step.events);
            return;
        }
        if execution.slash_receipt_pending {
            execution.discard_capture(run, None, step);
            self.unresolved_legacy_slash = Some(UnresolvedSlash {
                request: execution.request.clone(),
                chat: self.session_title.clone(),
            });
        }
        let assistant_reason = match execution.phase {
            _ if execution.slash_receipt_pending => None,
            ExecutionPhase::Settled { error, .. } => error.reply,
            ExecutionPhase::Observing {
                start: ObservedStart::Acknowledged,
                ..
            } => self.turn_error.reply.take(),
            _ => None,
        };
        if self.detached_failures.len() == MAX_DETACHED_FAILURES {
            self.detached_failures.pop_front();
        }
        self.detached_failures.push_back(DetachedFailure {
            request: execution.request,
            chat: self.session_title.clone(),
            assistant_reason: assistant_reason.map(|reason| {
                if reason.len() <= MAX_DIAGNOSTIC_BYTES {
                    reason
                } else {
                    reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].into()
                }
            }),
        });
        run_execution::publish_interrupted(run, &mut step.events);
    }

    /// The outcome of a prompt from a conversation the pane has left. Only a
    /// failure is told: work that finished or was stopped there asks nothing of
    /// the reader, who has moved on.
    fn observe_detached_receipt(&mut self, request: &str, frame: &Value, step: &mut Step) {
        let status = frame["status"].as_str();
        if !matches!(status, Some("completed" | "aborted" | "error"))
            && !(status.is_none() && frame["agentInvoked"] == false)
        {
            return;
        }
        let Some(index) = self
            .detached_failures
            .iter()
            .position(|pending| pending.request == request)
        else {
            return;
        };
        let pending = self.detached_failures.remove(index).unwrap();
        if status == Some("error") {
            let reason = prompt_failure_reason(
                frame["error"]["message"].as_str(),
                pending.assistant_reason.as_deref(),
            );
            let failure = earlier_chat_failure(pending.chat.as_deref(), reason);
            publish_detached_failure(request, &failure, step);
        }
    }

    fn request(&mut self, kind: &str) -> Value {
        self.sequence = self.sequence.wrapping_add(1);
        let id = format!("cagents-{}-{}", self.process_tag.0, self.sequence);
        if kind == "get_state" {
            if let Some(retry) = &mut self.history_retry {
                retry.probe_at = None;
            }
            self.state_request = Some(StateRequest {
                id: id.clone(),
                activity: self.activity.stamp(),
            });
        }
        if kind == "get_branch_messages" {
            self.branch_request = Some(id.clone());
        }
        if kind == "compact" {
            self.compaction.request(OmpCompaction {
                request: id.clone(),
                tracked: false,
            });
        }
        json!({"id":id,"type":kind})
    }

    fn activity_status(&self) -> Event {
        let busy = self.activity.is_busy();
        let detail = if self.activity.is_compacting() {
            "Compacting"
        } else if !busy {
            "Ready"
        } else if self.parent_abort.is_some()
            || self
                .direct_prompt
                .as_ref()
                .is_some_and(DirectPrompt::stopping)
        {
            chat::TURN_STOPPING
        } else {
            "Working"
        };
        self.activity.status(detail)
    }

    fn refresh(&mut self) -> Step {
        let mut step = Step::default();
        if !self.subscribed && self.subscription_request.is_none() {
            let mut subscription = self.request("set_subagent_subscription");
            subscription["level"] = "events".into();
            self.subscription_request = Some(text(&subscription, "id").into());
            step.writes.push(subscription);
        }
        for kind in [
            "get_state",
            "get_available_models",
            "get_available_commands",
            "get_session_stats",
        ] {
            step.writes.push(self.request(kind));
        }
        self.request_child_roster(&mut step);
        step
    }

    fn clear_children(&mut self) {
        self.children.clear();
        self.child_requests.clear();
        self.child_loaded.clear();
        self.child_described.clear();
        self.child_buffer.clear();
        self.child_finished.clear();
        self.children_request = None;
    }

    fn command_catalog(&mut self, data: &Value) -> [Event; 2] {
        if let Some(commands) = data["commands"].as_array() {
            self.async_slash_commands = Some(
                commands
                    .iter()
                    .filter_map(|command| {
                        let kind = match text(command, "source") {
                            "extension" => AsyncSlashCommand::Extension,
                            "custom" | "mcp_prompt" => AsyncSlashCommand::CustomOrMcp,
                            _ => return None,
                        };
                        Some((command["name"].as_str()?.to_owned(), kind))
                    })
                    .collect(),
            );
        }
        commands(data)
    }
    fn request_child_roster(&mut self, step: &mut Step) {
        if self.children_request.is_none() {
            let request = self.request("get_subagents");
            self.children_request = Some(ChildRosterRequest {
                id: text(&request, "id").into(),
                finished: Some(self.child_finished.iter().cloned().collect()),
            });
            step.writes.push(request);
        }
    }
    fn child(&mut self, id: &str) -> Option<&mut Child> {
        if !valid_child_id(id) {
            return None;
        }
        if !self.children.contains_key(id)
            && self.children.len() >= MAX_CHILDREN
            && let Some(old) = self.child_finished.pop_front()
        {
            self.children.remove(&old);
            self.child_loaded.remove(&old);
            self.child_described.remove(&old);
            self.child_buffer.remove(&old);
            self.child_requests.retain(|_, id| id != &old);
        }
        if !self.children.contains_key(id) && self.children.len() >= MAX_CHILDREN {
            return None;
        }
        Some(self.children.entry(id.into()).or_default())
    }
    fn read_child(&mut self, id: &str, step: &mut Step) {
        if self.child_loaded.contains(id) || self.child_requests.values().any(|child| child == id) {
            return;
        }
        let mut request = self.request("get_subagent_messages");
        request["subagentId"] = id.into();
        self.child_requests
            .insert(text(&request, "id").into(), id.into());
        self.child_buffer.insert(id.into(), ChildBuffer::default());
        step.writes.push(request);
    }
    fn child_metadata(
        &mut self,
        payload: &Value,
        started: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let progress = child_progress(payload);
        let id = text(progress, "id");
        let status = match text(progress, "status") {
            "completed" => ToolStatus::Succeeded,
            "failed" => ToolStatus::Failed,
            "aborted" => ToolStatus::Stopped,
            _ => ToolStatus::Running,
        };
        if valid_child_id(id)
            && let Some(request) = &mut self.children_request
            && let Some(finished) = &mut request.finished
        {
            if started {
                finished.remove(id);
            } else if status != ToolStatus::Running {
                finished.insert(id.into());
                if finished.len() > MAX_ROSTER_FINISHED {
                    request.finished = None;
                }
            }
        }
        if self.child(id).is_none() {
            return Ok(());
        }
        let was_finished = self.child_finished.iter().any(|finished| finished == id);
        if status == ToolStatus::Running {
            self.child_finished.retain(|finished| finished != id);
        } else if !was_finished {
            self.child_finished.push_back(id.into());
        }
        // What it goes by: its short description, which tells apart agents
        // of one type, else that type. Its task is a whole prompt. An empty
        // kind leaves the name it has in place.
        let described = [text(payload, "description"), text(progress, "description")]
            .into_iter()
            .find_map(|field| field.lines().map(str::trim).find(|line| !line.is_empty()));
        let kind = match described {
            Some(description) => {
                self.child_described.insert(id.into());
                description
            }
            None if self.child_described.contains(id) => "",
            None => text(payload, "agent").trim(),
        };
        step.events.push(Event::Subagent {
            model: None,
            waiting: None,
            detail: None,
            id: id.into(),
            kind: kind.into(),
            description: payload["task"]
                .as_str()
                .or_else(|| payload["description"].as_str())
                .or_else(|| progress["description"].as_str())
                .unwrap_or_default()
                .into(),
            status: Some(status),
            // A subagent run as a background job carries on past the turn,
            // and past `abort`, until its job is cancelled.
            background: payload["detached"].as_bool(),
        });
        self.read_child(id, step);
        if status != ToolStatus::Running || was_finished {
            self.child_frame(id, ChildFrame::Status(status), step)?;
        }
        Ok(())
    }
    fn child_frame(&mut self, id: &str, frame: ChildFrame, step: &mut Step) -> Result<(), String> {
        if let Some(buffer) = self.child_buffer.get_mut(id) {
            let Err(frame) = buffer.push(frame) else {
                return Ok(());
            };
            // Keep live content if a snapshot is too slow. Its reply
            // will be discarded rather than overwrite newer text.
            self.child_requests.retain(|_, child| child != id);
            self.child_loaded.insert(id.into());
            self.finish_child_history(id, Vec::new(), Some(frame), step)?;
        } else if let Some(child) = self.child(id) {
            match frame {
                ChildFrame::Content(event) => child.receive(id, event, None, false, step)?,
                ChildFrame::Status(status) => child.settle(id, status, None, step),
            }
        }
        Ok(())
    }
    fn finish_child_history(
        &mut self,
        id: &str,
        mut messages: Vec<Value>,
        next: Option<ChildFrame>,
        step: &mut Step,
    ) -> Result<(), String> {
        let Some(child) = self.children.get_mut(id) else {
            return Ok(());
        };
        let (history_tail, mut keys) = child.history(id, &messages, step);
        let history_timestamp =
            history_tail.and_then(|index| messages[index]["timestamp"].as_u64());
        let saved_error = history_tail
            .and(child.pending_error.as_ref())
            .map(|error| error.key.clone());
        let mut buffered = self.child_buffer.remove(id).unwrap_or_default().frames;
        buffered.extend(next);
        let mut overlaps = child_history_overlaps(&messages, &buffered);
        let pending = trailing_child_overlaps(&messages, &buffered, &mut overlaps);
        let mut live_timestamp = None;
        let mut older_than_history = false;
        let mut latest_status = ToolStatus::Running;
        for (frame, overlap) in buffered.into_iter().zip(overlaps) {
            match frame {
                ChildFrame::Content(event) => {
                    if let Some(message) = child_exchange(&event) {
                        let timestamp = message["timestamp"].as_u64();
                        // The snapshot may already include a successful retry.
                        // An overlap identifies the exact saved occurrence, even
                        // when both replies share the same timestamp.
                        if let Some((live, history)) = overlap.zip(history_tail) {
                            older_than_history = live < history;
                        } else if text(&event, "type") == "message_end"
                            || timestamp != live_timestamp
                        {
                            older_than_history = timestamp
                                .zip(history_timestamp)
                                .is_some_and(|(live, history)| live < history);
                        }
                        live_timestamp = timestamp;
                    }
                    let saved_key = overlap.map(|index| keys[index].as_str());
                    child.receive(id, event, saved_key, older_than_history, step)?;
                }
                ChildFrame::Status(status) => {
                    latest_status = status;
                    // Settle a buffered run in stream order, so a restarted
                    // child can retain its earlier failure. Defer a snapshot
                    // reply if it could belong to the newer run instead.
                    if !older_than_history
                        && (history_timestamp.is_none() || live_timestamp.is_some())
                    {
                        child.settle(id, status, saved_error.as_deref(), step);
                    }
                }
            }
        }
        child.pending_overlaps = pending
            .into_iter()
            .map(|index| PendingChildOverlap {
                key: std::mem::take(&mut keys[index]),
                message: std::mem::take(&mut messages[index]),
                older_than_history: history_tail.is_some_and(|tail| index < tail),
            })
            .collect();
        child.settle(id, latest_status, saved_error.as_deref(), step);
        Ok(())
    }
    fn history_page(&mut self, cursor: Option<&str>) -> Value {
        if cursor.is_none() {
            self.history_error = Some(None);
            self.history_turn_error = None;
            self.history_opening = Some(None);
            self.history_messages = MessageOccurrences::default();
            self.history_steps.clear();
            self.compacted_at = None;
            self.earlier = None;
            if let Some(saved) = &mut self.saved_outcome {
                saved.begin_history();
            }
        }
        let mut request = self.request("get_messages_page");
        request["limit"] = 100.into();
        if let Some(cursor) = cursor {
            request["cursor"] = cursor.into();
        }
        self.history_request = Some(HistoryPage {
            id: text(&request, "id").into(),
            cursor: cursor.map(str::to_owned),
        });
        request
    }

    fn clear_history(&mut self, step: &mut Step) {
        self.history_request = None;
        self.history_retry = None;
        self.history_recovery_deadline = None;
        self.history_error = None;
        self.history_turn_error = None;
        self.history_opening = None;
        self.history_messages = MessageOccurrences::default();
        self.history_steps.clear();
        self.compacted_at = None;
        if self
            .earlier
            .take()
            .is_some_and(|earlier| earlier.wanted.is_some())
        {
            step.events.push(Event::HistoryLoading(false));
        }
        if let Some(saved) = &mut self.saved_outcome {
            saved.clear_history();
        }
    }

    fn retry_history(&mut self, page: HistoryPage, stale: bool, now: Instant) -> Step {
        self.history_recovery_deadline
            .get_or_insert(now + HISTORY_RECOVERY_TIMEOUT);
        self.history_retry = Some(HistoryRetry {
            discard_prefix: stale && page.cursor.is_some(),
            cursor: if stale { None } else { page.cursor },
            probe_at: (!stale).then_some(now + HISTORY_PROBE_INTERVAL),
        });
        let mut step = Step::default();
        if stale {
            step.writes.push(self.request("get_state"));
        }
        step
    }

    fn fail_history(&mut self, cursor: Option<String>, message: String) -> Step {
        self.history_recovery_deadline = None;
        let pending = self.history_request.take();
        let event = if self.started {
            // Keep the provider and the current branch available for Refresh.
            self.history_retry
                .get_or_insert(HistoryRetry {
                    cursor: pending.and_then(|page| page.cursor).or(cursor),
                    discard_prefix: false,
                    probe_at: None,
                })
                .probe_at = None;
            Event::HistoryError(message)
        } else {
            self.history_retry = None;
            Event::Error {
                message,
                fatal: true,
            }
        };
        Step {
            events: vec![event],
            ..Step::default()
        }
    }

    fn history_wake(&mut self, now: Instant) -> Option<Step> {
        if now >= self.history_recovery_deadline? {
            return Some(
                self.fail_history(None, "OMP timed out loading conversation history.".into()),
            );
        }
        if now < self.history_retry.as_ref()?.probe_at? {
            return None;
        }
        Some(Step {
            writes: vec![self.request("get_state")],
            ..Step::default()
        })
    }

    /// Notes which of `items`, read from the history, still wait for a result.
    fn observe_history_steps(&mut self, items: &[Item]) {
        for item in items {
            match item.content.status() {
                Some(ToolStatus::Running) => {
                    self.history_steps.insert(item.id.clone());
                }
                Some(_) => {
                    self.history_steps.remove(&item.id);
                }
                None => {}
            }
        }
    }

    /// Ends the steps the loaded history has no result for: the process that
    /// ran them ended first. A turn that began meanwhile may own the last.
    fn stop_history_steps(&mut self, step: &mut Step) {
        let steps = std::mem::take(&mut self.history_steps);
        if self.activity.is_busy() {
            return;
        }
        step.events
            .extend(steps.into_iter().map(|id| Event::ToolSettlement {
                parent: None,
                id,
                status: ToolStatus::Stopped,
                exit_code: None,
                detail: None,
            }));
    }

    /// Offers what came before the compaction the loaded history starts from,
    /// when OMP's session file has it.
    fn offer_earlier(&mut self, step: &mut Step) {
        if let Some(compacted) = self.compacted_at.take()
            && let Some(path) = &self.session_file
            && let Some(session) = &self.session_id
            && let Some(earlier) =
                earlier::Earlier::open(path, session, compacted, self.data_root.as_deref())
        {
            self.earlier = Some(earlier);
            step.events.push(Event::History {
                items: Vec::new(),
                has_earlier: true,
                unfetched: None,
            });
        }
    }

    /// The items of a page of the session file. A call it has no result for
    /// is `unanswered`.
    fn page_items(
        &mut self,
        messages: &[earlier::PageMessage],
        unanswered: ToolStatus,
    ) -> Vec<Item> {
        // An old page's calls must not push out those still running.
        let calls = std::mem::take(&mut self.calls);
        let call_order = std::mem::take(&mut self.call_order);
        let mut items: Vec<Item> = Vec::new();
        let mut rows = HashMap::new();
        // A reply that failed says why after all that came of it, unless
        // another followed.
        let mut error = None;
        for saved in messages {
            let (message, key) = (&saved.message, &saved.key);
            if text(message, "role") == "user" {
                items.extend(error.take().map(AssistantError::into_item));
            }
            if saved.ended {
                error = AssistantError::saved(message, key);
            }
            for mut item in self.saved_items(message, key) {
                // A call's result takes the place of the call, and doesn't
                // say what it was called with.
                let row = *rows.entry(item.id.clone()).or_insert(items.len());
                if row == items.len() {
                    items.push(item);
                    continue;
                }
                let called = &mut items[row];
                if let (ItemContent::Tool { input: known, .. }, ItemContent::Tool { input, .. }) =
                    (&mut called.content, &mut item.content)
                    && input.is_empty()
                {
                    *input = std::mem::take(known);
                }
                *called = item;
            }
        }
        items.extend(error.map(AssistantError::into_item));
        self.calls = calls;
        self.call_order = call_order;
        items
            .iter_mut()
            .for_each(|item| earlier::settle(item, unanswered));
        items
    }

    /// Reads on toward the page someone waits for.
    fn earlier_page(&mut self, now: Instant) -> Option<Step> {
        let earlier = self.earlier.as_mut()?;
        earlier.wanted.take_if(|at| *at <= now)?;
        let has_earlier = match earlier.read(&self.messages) {
            Ok(Some(has_earlier)) => has_earlier,
            Ok(None) => {
                earlier.wanted = Some(now);
                return None;
            }
            Err(message) => {
                return Some(Step {
                    events: vec![Event::HistoryLoading(false), Event::HistoryError(message)],
                    ..Step::default()
                });
            }
        };
        let messages = earlier.take_page();
        let items = self.page_items(&messages, ToolStatus::Stopped);
        if !has_earlier {
            self.earlier = None;
        } else if items.is_empty() {
            // Nothing in it is for the reader, who still waits for a page.
            if let Some(earlier) = &mut self.earlier {
                earlier.wanted = Some(now);
            }
            return None;
        }
        Some(Step {
            events: vec![
                Event::History {
                    items,
                    has_earlier,
                    unfetched: None,
                },
                Event::HistoryLoading(false),
            ],
            ..Step::default()
        })
    }

    fn load_history_when_idle(&mut self, step: &mut Step) {
        if self.ready || self.history_request.is_some() {
            return;
        }
        let now = Instant::now();
        if self.history_recovery_deadline.is_some_and(|at| at <= now) {
            step.events
                .extend(self.history_wake(now).unwrap_or_default().events);
            return;
        }
        if let Some(retry) = &mut self.history_retry {
            if self.history_recovery_deadline.is_none() || retry.probe_at.is_some() {
                return;
            }
            if self.activity.is_busy() {
                retry.probe_at = Some(now + HISTORY_PROBE_INTERVAL);
                return;
            }
        } else if self.activity.is_busy() {
            return;
        }
        let cursor = self.history_retry.take().and_then(|retry| {
            if retry.discard_prefix {
                // The provider invalidated the snapshot behind rows already
                // in the Store. Rebuild in order and reapply this session's
                // metadata below, without retaining a copy of the history.
                self.calls.clear();
                self.call_order.clear();
                // Live keys continue from the replacement snapshot, not the
                // discarded one, so later replays reproduce them.
                self.messages = MessageKeys::default();
                self.plan.clear();
                self.clear_children();
                self.reset_conversation("Reloading OMP conversation history.", step);
                step.events
                    .extend(self.requests.values().cloned().map(Event::Request));
                self.request_child_roster(step);
            }
            retry.cursor
        });
        step.writes.push(self.history_page(cursor.as_deref()));
    }

    /// Clears the conversation shown, whether for another one or to read it again.
    /// The approval mode belongs to the process, which goes on in it, while the
    /// reset clears it with the rest; a mode never known stays unknown.
    fn reset_conversation(&self, reason: &str, step: &mut Step) {
        step.events.push(Event::Reset {
            reason: reason.into(),
        });
        self.publish_approval_mode(step);
    }

    fn publish_approval_mode(&self, step: &mut Step) {
        if let Some(mode) = self.approval_mode {
            step.events.push(Event::PermissionMode(Some(mode.into())));
        }
    }

    /// The to-do list the agent now keeps, where it differs from the one shown.
    fn publish_plan(&mut self, phases: &Value, step: &mut Step) {
        if let Some(steps) = deliveries::plan(phases)
            && steps != self.plan
        {
            self.plan = steps.clone();
            step.events.push(Event::Plan { steps });
        }
    }

    /// Where OMP replaced the conversation so far with a summary, which only
    /// its reply or its closing event tells while the conversation is open.
    fn publish_compaction(&mut self, result: &Value, step: &mut Step) {
        let Some(summary) = result["summary"].as_str() else {
            return;
        };
        self.compactions += 1;
        step.events.push(Event::Item(deliveries::compacted(
            format!("compaction:{}:{}", self.process_tag.0, self.compactions),
            summary,
        )));
    }

    /// A finished call's row, and the pictures it came back with.
    fn tool_items(&self, id: &str, content: ItemContent, result: &Value) -> Vec<Item> {
        let id = format!("tool:{id}");
        let images = deliveries::images(result, &id);
        std::iter::once(Item {
            id,
            role: Role::Assistant,
            content,
            started_at: None,
            at: None,
        })
        .chain(images)
        .collect()
    }

    /// The items of a message read from history, with when it came.
    fn saved_items(&mut self, message: &Value, key: &str) -> Vec<Item> {
        let at = message_time(message);
        let mut items = self.message_items(message, key);
        for item in &mut items {
            item.at = at;
        }
        items
    }

    fn message_items(&mut self, message: &Value, key: &str) -> Vec<Item> {
        if let Some(items) = deliveries::items(message, key) {
            return items;
        }
        let role_name = text(message, "role");
        let role = match role_name {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => Role::System,
        };
        if role_name == "toolResult" {
            let id = text(message, "toolCallId").to_owned();
            let status = if message["isError"].as_bool() == Some(true) {
                ToolStatus::Failed
            } else {
                ToolStatus::Succeeded
            };
            let content = self.result(
                &id,
                text(message, "toolName"),
                content_text(&message["content"]),
                &message["details"],
                status,
            );
            return self.tool_items(&id, content, &message["content"]);
        }
        if let Some(content) = message["content"].as_str() {
            let mut items = vec![Item {
                id: format!("{key}:0"),
                role,
                content: ItemContent::Text {
                    text: content.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }];
            if role == Role::User {
                attached_files(&mut items);
            }
            return items;
        }
        let blocks = message["content"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mapping = if role == Role::User
            && blocks
                .first()
                .is_some_and(|block| text(block, "type") == "text")
            && blocks.len() > 1
            && blocks[1..]
                .iter()
                .all(|block| text(block, "type") == "image")
        {
            let sources = blocks[1..]
                .iter()
                .map(|block| {
                    format!(
                        "data:{};base64,{}",
                        text(block, "mimeType"),
                        text(block, "data")
                    )
                })
                .collect::<Vec<_>>();
            super::image_references::restore_list(text(&blocks[0], "text"), &sources)
        } else {
            None
        };
        let mut items = blocks
            .iter()
            .enumerate()
            .filter_map(|(index, block)| {
                let (id, content) = match text(block, "type") {
                    "text" => (
                        format!("{key}:{index}"),
                        ItemContent::Text {
                            text: if index == 0 {
                                mapping
                                    .as_ref()
                                    .map(|(plain, _)| *plain)
                                    .unwrap_or_else(|| text(block, "text"))
                                    .into()
                            } else {
                                text(block, "text").into()
                            },
                            thinking: false,
                            phase: phase(block),
                        },
                    ),
                    "thinking" => (
                        format!("{key}:{index}"),
                        ItemContent::Text {
                            text: text(block, "thinking").into(),
                            thinking: true,
                            phase: Phase::Final,
                        },
                    ),
                    "toolCall" => {
                        let id = text(block, "id");
                        let content = self.running(
                            id,
                            text(block, "name"),
                            &block["arguments"],
                            String::new(),
                        );
                        (format!("tool:{id}"), content)
                    }
                    "image" => {
                        let reference = mapping.as_ref().and_then(|(_, refs)| {
                            index
                                .checked_sub(1)
                                .and_then(|index| refs.get(index))
                                .and_then(Option::as_ref)
                        });
                        (
                            format!("{key}:{index}"),
                            ItemContent::Image {
                                reference: reference.cloned(),
                                path: format!(
                                    "data:{};base64,{}",
                                    text(block, "mimeType"),
                                    text(block, "data")
                                ),
                                description: reference
                                    .map(|reference| reference.label())
                                    .unwrap_or_default(),
                                steered: false,
                            },
                        )
                    }
                    _ => return None,
                };
                Some(Item {
                    id,
                    role,
                    content,
                    started_at: None,
                    at: None,
                })
            })
            .collect::<Vec<_>>();
        if role == Role::User {
            attached_files(&mut items);
        }
        items
    }
    /// The item a tool call produces while it is still running.
    ///
    /// The first classification recorded for a call is the one kept. An update
    /// frame repeats the call without repeating its arguments, so classifying
    /// it again would replace the command the call started with by an empty
    /// one, which is exactly what the recorded call exists to prevent.
    fn running(&mut self, id: &str, name: &str, args: &Value, output: String) -> ItemContent {
        if let Some(call) = self.calls.get(id) {
            // A running command has neither an exit status nor a duration.
            return call.item(ToolStatus::Running, output, &Value::Null);
        }
        match call(name, args) {
            Some(call) => {
                let content = call.item(ToolStatus::Running, output, &Value::Null);
                // A classification that arrived without the arguments it was
                // made from is not worth carrying to the call's result, and
                // leaving it unrecorded lets a later frame that does carry
                // them record the call instead.
                if !call.command.is_empty() {
                    self.record(id, call);
                }
                content
            }
            None => ItemContent::Tool {
                name: name.into(),
                input: arguments(args),
                output,
                status: ToolStatus::Running,
            },
        }
    }
    /// Retain a classified call, evicting the oldest once the bound is reached.
    ///
    /// A finished call cannot be dropped when it finishes, because its result
    /// arrives twice, so a day-long session would otherwise keep every command
    /// it ever ran inside a daemon the user cannot restart.
    fn record(&mut self, id: &str, call: Call) {
        if !self.calls.contains_key(id) {
            self.call_order.push_back(id.to_owned());
        }
        self.calls.insert(id.to_owned(), call);
        while self.call_order.len() > MAX_CALLS {
            if let Some(evicted) = self.call_order.pop_front() {
                self.calls.remove(&evicted);
            }
        }
    }
    /// The item a finished tool call produces.
    ///
    /// The arguments a command needs come from the call this adapter recorded
    /// when the tool started, because a result frame carries only the result.
    fn result(
        &self,
        id: &str,
        name: &str,
        output: String,
        details: &Value,
        status: ToolStatus,
    ) -> ItemContent {
        if let Some(call) = self.calls.get(id) {
            return call.item(status, output, details);
        }
        let changes = changes(details);
        if changes.is_empty() {
            return ItemContent::Tool {
                name: name.into(),
                input: String::new(),
                output,
                status,
            };
        }
        ItemContent::Changes { changes, status }
    }
    fn extension(&mut self, frame: &Value) -> Result<Step, String> {
        let id = text(frame, "id").to_owned();
        let method = text(frame, "method");
        let mut step = Step::default();
        match method {
            "select" | "confirm" | "input" | "editor" => {
                if id.is_empty() {
                    return Err("OMP interaction is missing its request ID.".into());
                }
                let choices = frame["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(index, option)| {
                        Some(Choice {
                            id: option.as_str()?.into(),
                            label: option.as_str()?.into(),
                            description: frame["optionDetails"][index]["description"]
                                .as_str()
                                .unwrap_or_default()
                                .into(),
                        })
                    })
                    .collect();
                let fields = if method == "confirm" {
                    Vec::new()
                } else {
                    vec![Field {
                        id: "value".into(),
                        label: text(frame, "title").into(),
                        description: text(frame, "placeholder").into(),
                        choices,
                        multiple: false,
                        secret: false,
                        initial: text(frame, "prefill").into(),
                        // A select is answered with one of its options.
                        choices_only: method == "select",
                    }]
                };
                let request = Request {
                    kind: crate::chat::RequestKind::Question,
                    id,
                    title: text(frame, "title").into(),
                    description: text(frame, "message").into(),
                    fields,
                    actions: vec![
                        Choice {
                            id: "submit".into(),
                            label: if method == "confirm" {
                                crate::chat::CONFIRM
                            } else {
                                "Submit"
                            }
                            .into(),
                            description: String::new(),
                        },
                        Choice {
                            id: "cancel".into(),
                            label: "Cancel".into(),
                            description: String::new(),
                        },
                    ],
                    subject: None,
                };
                self.requests.insert(request.id.clone(), request.clone());
                step.events.push(Event::Request(request));
            }
            "cancel" => {
                let target = text(frame, "targetId");
                self.requests.remove(target);
                step.events
                    .push(Event::RequestResolved { id: target.into() });
            }
            "notify" => {
                self.sequence += 1;
                step.events.push(Event::Item(Item {
                    id: format!("notice:{}", self.sequence),
                    role: Role::System,
                    content: ItemContent::Text {
                        text: text(frame, "message").into(),
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            // Without a text an extension takes back the one it set.
            "setStatus" => step.events.push(match text(frame, "statusText").trim() {
                "" => self.activity_status(),
                status => self.activity.status(status),
            }),
            "setWidget" => {
                let id = format!("widget:{}", text(frame, "widgetKey"));
                let lines = frame["widgetLines"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                // Without lines an extension takes its widget away.
                if lines.trim().is_empty() {
                    step.events.push(Event::ItemsRemoved { ids: vec![id] });
                    return Ok(step);
                }
                step.events.push(Event::Item(Item {
                    id,
                    role: Role::System,
                    content: ItemContent::Text {
                        text: lines,
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            "setTitle" => {}
            "set_editor_text" => self.suggest_draft(text(frame, "text").into(), &mut step),
            "open_url" => step.events.push(Event::OpenUrl {
                url: frame["launchUrl"]
                    .as_str()
                    .unwrap_or_else(|| text(frame, "url"))
                    .into(),
                instructions: text(frame, "instructions").into(),
            }),
            _ => {
                if !id.is_empty() {
                    step.writes
                        .push(json!({"type":"extension_ui_response","id":id,"cancelled":true}));
                }
                step.events.push(Event::Error {
                    message: format!("OMP requested an unsupported interactive method: {method}"),
                    fatal: false,
                });
            }
        }
        Ok(step)
    }

    fn fence_previous_outcome(&mut self) -> Result<(), String> {
        if let Some(saved) = &mut self.saved_outcome {
            saved
                .prepare_prompt(self.session_id.as_deref())
                .map_err(|error| {
                    tracing::warn!(%error, "Cannot close the preceding Oh My Pi turn before sending");
                    "Could not save the previous Oh My Pi turn state. Try sending again.".to_owned()
                })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
