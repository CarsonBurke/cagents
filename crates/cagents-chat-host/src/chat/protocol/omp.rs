use super::{
    Adapter, EmbeddedFrame, ExecutionCapture, MetadataWake, ProcessSpec, PromptAcknowledgement,
    Step,
};
use crate::agent_execution::{CompactionOutcome, MAX_DIAGNOSTIC_BYTES};
use crate::chat::activity::{ActivityStamp, ParentActivity, RunActivity, TurnBoundary};
use crate::chat::{
    self, Answer, ChangeKind, Choice, Command, CommandAction, Event, Field, FileChange, Item,
    ItemContent, Launch, Model, Phase, PromptMode, Request, Role, ToolStatus,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::Read,
    time::{Duration, Instant},
};

mod chunks;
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
const UNCONFIRMED_SLASH_COMMAND: &str = "Oh My Pi went idle without reporting this slash command's result, so its reply and usage weren't recorded. The command may still be running.";
const HISTORY_PROBE_INTERVAL: Duration = Duration::from_secs(1);
const HISTORY_RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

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

#[derive(Default)]
struct Omp {
    /// The approval mode the command line names, which Oh My Pi holds for
    /// the whole session. Without one its settings decide, which the daemon
    /// reads when it needs the mode.
    approval_mode: Option<&'static str>,
    sequence: u64,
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
    failed_prompt: Option<String>,
    confirm_session_settled: bool,
    expected_session: Option<String>,
    session_id: Option<String>,
    state_request: Option<StateRequest>,
    legacy_pause: bool,
    parent_abort: Option<ParentAbort>,
    reader_aborts: VecDeque<String>,
    reader_abort_accepted: bool,
    history_request: Option<HistoryPage>,
    history_retry: Option<HistoryRetry>,
    history_recovery_deadline: Option<Instant>,
    history_messages: MessageOccurrences,
    messages: MessageKeys,
    saved_outcome: Option<saved_outcome::SavedOutcome>,
    /// The failure that ended the latest exchange across history pages. A live
    /// turn invalidates the outer option so a late page cannot restore an older
    /// turn's error.
    history_error: Option<Option<String>>,
    /// The opening found while replaying OMP's oldest-first history. A
    /// missing outer option means a page could not establish coverage.
    history_opening: Option<Option<chat::OpeningTitle>>,
    requests: HashMap<String, Request>,
    chunks: chunks::Reader,
    calls: HashMap<String, Call>,
    call_order: VecDeque<String>,
    usage: chat::Usage,
    direct_prompt: Option<DirectPrompt>,
    interactive_prompts: VecDeque<InteractivePrompt>,
    execution: Option<Execution>,
    supports_prompt_results: bool,
    async_slash_commands: Option<HashMap<String, AsyncSlashCommand>>,
    /// Legacy idle does not prove the handler stopped. An unscoped late turn
    /// from this request could otherwise take ownership of the next run.
    unresolved_legacy_slash: Option<String>,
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
    branch_request: Option<String>,
    compact_request: Option<String>,
    /// Whether the outstanding request should publish an outcome.
    track_compaction: bool,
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
}

struct InteractivePrompt {
    id: String,
    acknowledged: bool,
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
    reported: bool,
    stale: bool,
}
impl TurnError {
    fn report(
        &mut self,
        outcome: crate::notifications::Kind,
        fallback: Option<&str>,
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
            return true;
        }
        false
    }
}

struct Execution {
    run: crate::model::RunId,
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

struct DetachedFailure {
    request: String,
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

    fn confirm_slash_command(&mut self, step: &mut Step) {
        if !std::mem::take(&mut self.slash_receipt_pending) {
            return;
        }
        if let ExecutionPhase::Observing { start, .. } = &mut self.phase {
            *start = ObservedStart::Acknowledged;
        }
        step.execution_capture = Some(ExecutionCapture::Confirm(self.run));
    }

    fn discard_capture(&self, diagnostic: Option<&'static str>, step: &mut Step) {
        step.execution_capture = Some(ExecutionCapture::Discard {
            run: self.run,
            diagnostic,
        });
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
        turn_error: &mut TurnError,
        outcome: Option<crate::notifications::Kind>,
        step: &mut Step,
    ) {
        match &mut self.phase {
            ExecutionPhase::Observing { start, result } => {
                let captured =
                    self.slash_receipt_pending || matches!(start, ObservedStart::Acknowledged);
                // A late ACK can support the legacy outcome without giving
                // the run custody of output from before its acceptance.
                let legacy = ((self.slash_receipt_pending
                    || !matches!(start, ObservedStart::Unacknowledged))
                    && result.is_none())
                .then_some(LegacyOutcome {
                    outcome,
                    awaiting_idle: true,
                });
                if !captured {
                    step.execution_without_usage = Some(self.run);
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
                RunActivity::Settled.publish(self.run, &mut step.events);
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

    fn finish(self, outcome: crate::notifications::Kind, parent: bool, events: &mut Vec<Event>) {
        if !self.settled() {
            RunActivity::Settled.publish(self.run, events);
        }
        RunActivity::Finished { outcome }.publish(self.run, events);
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

    fn release_direct_prompt(&mut self) {
        self.direct_prompt = None;
        self.activity.set_reserved(false);
    }

    fn track_interactive_prompt(&mut self, request: &Value) {
        // Old peers need not send a terminal prompt_result after an ACK.
        if self.interactive_prompts.len() == MAX_INTERACTIVE_PROMPTS {
            self.interactive_prompts.pop_front();
        }
        self.interactive_prompts.push_back(InteractivePrompt {
            id: text(request, "id").into(),
            acknowledged: false,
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
            step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                request: request.into(),
                result: Ok(()),
            });
        }
    }

    fn report_prompt_failure(&mut self, request: &str, reason: &str, step: &mut Step) {
        let direct = self.observe_direct_prompt(DirectEvidence::Resolved(request));
        let interactive = self.take_interactive_prompt(request);
        let execution = self.execution.as_ref().filter(|run| run.request == request);
        if !direct && interactive.is_none() && execution.is_none() {
            return;
        }
        let refused = interactive.is_some_and(|prompt| !prompt.acknowledged);
        if refused {
            let message = crate::chat::failure::OMP_PROMPT_REFUSED;
            let reason = reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].trim();
            step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                request: request.into(),
                result: Err(if reason.is_empty() {
                    message.into()
                } else {
                    format!("{message} {reason}")
                }),
            });
        }

        // Judge the activity after releasing the refused prompt's local reservation.
        let busy = self.activity.is_busy();
        if busy && execution.is_none() {
            step.suppress_current_notification = true;
            step.events
                .push(Event::Item(prompt_failure_notice(reason, refused)));
            return;
        }
        step.events.push(Event::Error {
            message: reason.into(),
            fatal: false,
        });
        if let Some(execution) = execution {
            // A newer local submission can own admission before its first
            // agent_start marks this execution's capture as stale.
            step.suppress_current_notification = self.direct_prompt.is_some();
            if !execution.capturing() && !execution.settled() {
                step.execution_without_usage = Some(execution.run);
                step.suppress_current_notification |= busy;
            }
            if has_diagnostic(reason) {
                RunActivity::Scope.publish(execution.run, &mut step.events);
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
        if direct && !busy && step.suppress_current_notification {
            step.released_reservation = Some("Ready".into());
        } else if !busy {
            step.events.push(self.activity_status());
        }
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
        if let Some(execution) = self.execution.as_ref().filter(|run| run.capturing())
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
        let exact = self.execution.as_ref().and_then(Execution::observed_result);
        let exact_outcome = exact.map(|result| result.outcome);
        let outcome = if failed_prompt.is_some() {
            Some(Kind::Failed)
        } else {
            exact_outcome.or(loop_outcome)
        };
        if let Some(outcome) = outcome.filter(|kind| *kind == Kind::Failed || exact.is_some()) {
            self.turn_error.report(
                outcome,
                exact
                    .and_then(|result| result.reason.as_deref())
                    .or(failed_prompt.as_deref()),
                step,
            );
        }
        if let Some(messages) = messages {
            self.record_run_boundary_usage(messages, step);
        }
        let report_parent = match &mut self.execution {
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
        if let Some(execution) = &mut self.execution {
            execution.observe_end(&mut self.turn_error, outcome, step);
        }
        if let Some(outcome) = exact_outcome
            && let Some(execution) = self.execution.take()
        {
            execution.finish(outcome, true, &mut step.events);
        }
    }

    fn finish_execution(
        &mut self,
        request: &str,
        outcome: crate::notifications::Kind,
        receipt_reason: Option<&str>,
        step: &mut Step,
    ) {
        if let Some(execution) = self
            .execution
            .take_if(|execution| execution.request == request)
        {
            self.finish_known_execution(execution, outcome, receipt_reason, step);
        }
    }

    fn finish_uncaptured_execution(
        &mut self,
        request: &str,
        outcome: crate::notifications::Kind,
        reason: Option<&str>,
        step: &mut Step,
    ) {
        if let Some(execution) = self
            .execution
            .take_if(|execution| execution.request == request)
        {
            execution.discard_capture(None, step);
            if let Some(outcome) = execution.unconfirmed_turn_outcome() {
                TurnBoundary::Finished { key: None, outcome }.publish(&mut step.events);
            } else if outcome == crate::notifications::Kind::Failed
                && (self.activity.turn_started()
                    || matches!(&execution.phase, ExecutionPhase::Settled { error, .. } if error.stale))
            {
                publish_detached_failure(request, prompt_failure_reason(reason, None), step);
            }
            execution.finish(outcome, false, &mut step.events);
        }
    }

    fn finish_legacy_execution(
        &mut self,
        execution: Execution,
        outcome: crate::notifications::Kind,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;
        if outcome == Kind::Interrupted {
            if execution.slash_receipt_pending {
                execution.discard_capture(Some(UNCONFIRMED_SLASH_COMMAND), step);
                if let Some(outcome) = execution.unconfirmed_turn_outcome() {
                    TurnBoundary::Finished { key: None, outcome }.publish(&mut step.events);
                }
                self.unresolved_legacy_slash = Some(execution.request);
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
            RunActivity::Interrupted.publish(execution.run, &mut step.events);
        } else {
            let stale =
                matches!(&execution.phase, ExecutionPhase::Settled { error, .. } if error.stale);
            execution.finish(outcome, !stale, &mut step.events);
        }
    }

    fn finish_known_execution(
        &mut self,
        execution: Execution,
        outcome: crate::notifications::Kind,
        receipt_reason: Option<&str>,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;
        let parent = match &execution.phase {
            ExecutionPhase::Settled {
                error,
                yielded: Some(PromptYield::ActiveParent),
                ..
            } => {
                if outcome == Kind::Failed {
                    let reason = prompt_failure_reason(receipt_reason, error.reply.as_deref());
                    self.failed_prompt =
                        Some(reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].into());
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
        execution.finish(outcome, parent, &mut step.events);
    }

    fn freeze_yielded_execution(&mut self, messages: &Value, step: &mut Step) {
        self.record_run_boundary_usage(messages, step);
        let Some(execution) = &mut self.execution else {
            return;
        };
        if !execution.capturing() {
            return;
        }
        let ExecutionPhase::Observing { result, .. } = &mut execution.phase else {
            return;
        };
        let exact = result.take();
        if let Some(receipt) = &exact {
            self.turn_error
                .report(receipt.outcome, receipt.reason.as_deref(), step);
        }
        execution.phase = ExecutionPhase::Settled {
            captured: true,
            error: std::mem::take(&mut self.turn_error),
            legacy: None,
            yielded: Some(PromptYield::ActiveParent),
        };
        RunActivity::Settled.publish(execution.run, &mut step.events);
        if let Some(receipt) = exact
            && let Some(execution) = self.execution.take()
        {
            self.finish_known_execution(
                execution,
                receipt.outcome,
                receipt.reason.as_deref(),
                step,
            );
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

    fn previous_session_request(&self, id: &str) -> bool {
        id.strip_prefix("cagents-")
            .and_then(|sequence| sequence.parse::<u64>().ok())
            .is_some_and(|sequence| sequence <= self.previous_session_sequence)
    }

    fn settle_switched_run(&mut self, legacy_peer: bool, step: &mut Step) {
        let Some(execution) = self.execution.take() else {
            return;
        };
        if legacy_peer
            && !execution.slash_receipt_pending
            && let ExecutionPhase::Settled {
                legacy:
                    Some(LegacyOutcome {
                        outcome: Some(outcome),
                        ..
                    }),
                ..
            } = &execution.phase
        {
            // The probe's stamp fences new activity. Switching conversations
            // does not change the outcome already observed in the old one.
            let outcome = *outcome;
            execution.finish(outcome, false, &mut step.events);
            return;
        }
        if execution.slash_receipt_pending {
            execution.discard_capture(None, step);
            self.unresolved_legacy_slash = Some(execution.request.clone());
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
            assistant_reason: assistant_reason.map(|reason| {
                if reason.len() <= MAX_DIAGNOSTIC_BYTES {
                    reason
                } else {
                    reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].into()
                }
            }),
        });
        RunActivity::Interrupted.publish(execution.run, &mut step.events);
    }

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
            publish_detached_failure(request, reason, step);
        }
    }

    fn request(&mut self, kind: &str) -> Value {
        self.sequence = self.sequence.wrapping_add(1);
        let id = format!("cagents-{}", self.sequence);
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
            self.compact_request = Some(id.clone());
        }
        json!({"id":id,"type":kind})
    }

    fn activity_status(&self) -> Event {
        let busy = self.activity.is_busy();
        let detail = if self.activity.is_compacting() {
            "Compacting"
        } else if busy {
            "Working"
        } else {
            "Ready"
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
            self.history_opening = Some(None);
            self.history_messages = MessageOccurrences::default();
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

    fn clear_history(&mut self) {
        self.history_request = None;
        self.history_retry = None;
        self.history_recovery_deadline = None;
        self.history_error = None;
        self.history_opening = None;
        self.history_messages = MessageOccurrences::default();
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
                self.clear_children();
                step.events.push(Event::Reset {
                    reason: "Reloading OMP conversation history.".into(),
                });
                step.events
                    .extend(self.requests.values().cloned().map(Event::Request));
                self.request_child_roster(step);
            }
            retry.cursor
        });
        step.writes.push(self.history_page(cursor.as_deref()));
    }
    fn message_items(&mut self, message: &Value, key: &str) -> Vec<Item> {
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
            return vec![Item {
                id: format!("tool:{id}"),
                role: Role::Assistant,
                content,
                started_at: None,
                at: None,
            }];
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
                                "Confirm"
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
            "setStatus" => step.events.push(Event::Status {
                busy: self.activity.is_busy(),
                detail: text(frame, "statusText").into(),
            }),
            "setWidget" => {
                self.sequence += 1;
                step.events.push(Event::Item(Item {
                    id: format!("widget:{}", text(frame, "widgetKey")),
                    role: Role::System,
                    content: ItemContent::Text {
                        text: frame["widgetLines"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n"),
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            "setTitle" => {}
            "set_editor_text" => step.events.push(Event::Composer {
                text: text(frame, "text").into(),
            }),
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

impl Adapter for Omp {
    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Interrupt)?;
        // Keep attribution separate from the provider's abort and its
        // existing admission/idle checks. Every press still sends an abort.
        let pending = if self.activity.turn_started() {
            &mut self.reader_aborts
        } else if !self.activity.is_compacting()
            && let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| {
                matches!(prompt.start, DirectStart::Submitted | DirectStart::Accepted)
            })
        {
            &mut prompt.reader_aborts
        } else {
            return Ok(step);
        };
        if pending.len() == MAX_READER_ABORTS {
            pending.pop_front();
        }
        pending.push_back(text(&step.writes[0], "id").into());
        Ok(step)
    }

    fn maintain_turn_outcome(&mut self, unknown: Option<chat::UnknownTurnOutcome>) {
        if let Some(saved) = &mut self.saved_outcome {
            saved.maintain(self.session_id.as_deref(), unknown, Instant::now());
        }
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        self.track_compaction = true;
        Ok(step)
    }

    fn compaction_pending(&self) -> bool {
        self.compact_request.is_some()
    }

    fn compacting(&self) -> bool {
        self.activity.is_compacting()
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        if self.unresolved_legacy_slash.is_some() {
            return Err("Oh My Pi hasn't reported the previous slash command's result. Wait for the result or start a new Oh My Pi agent before sending another managed prompt.".into());
        }
        if self.activity.is_busy()
            || self.execution.is_some()
            || !matches!(
                &command,
                Command::Prompt {
                    mode: PromptMode::Send,
                    ..
                }
            )
        {
            return Err("A correlated OMP run requires one idle direct prompt".into());
        }
        if !self.supports_prompt_results
            && let Command::Prompt { text, .. } = &command
            && let Some(name) = slash_name(text)
        {
            let catalog = self.async_slash_commands.as_ref().ok_or(
                "Oh My Pi hasn't reported its slash commands yet. Try again once the command list loads.",
            )?;
            if catalog.get(name) == Some(&AsyncSlashCommand::CustomOrMcp) {
                return Err(format!(
                    "Upgrade Oh My Pi to run /{name} as a managed prompt. This version can't confirm which reply belongs to the command."
                ));
            }
        }
        let mut step = self.command(command)?;
        let prompt = step
            .writes
            .iter()
            .find(|frame| frame["type"] == "prompt")
            .ok_or("OMP did not create the prompt request")?;
        let request = text(prompt, "id").to_owned();
        let name = slash_name(text(prompt, "message"));
        let catalogued_extension = name.is_some_and(|name| {
            self.async_slash_commands
                .as_ref()
                .is_some_and(|catalog| catalog.get(name) == Some(&AsyncSlashCommand::Extension))
        });
        // On legacy OMP, a catalog update can arrive after its handler already
        // became available. A cache miss cannot make the next turn attributable.
        let slash_receipt_pending =
            catalogued_extension || (!self.supports_prompt_results && name.is_some());
        let key = format!("omp-request:{request}");
        self.take_interactive_prompt(&request);
        self.turn_error = TurnError::default();
        self.execution = Some(Execution {
            run,
            phase: ExecutionPhase::Submitted,
            usage_before: self.usage.clone(),
            session: self.session_id.clone(),
            request,
            slash_receipt_pending,
            catalogued_extension,
        });
        if slash_receipt_pending {
            step.execution_capture = Some(ExecutionCapture::Provisional);
        }
        step.events
            .insert(0, RunActivity::Started { key }.event(run));
        Ok(step)
    }
    fn execution_without_usage_at_exit(&self) -> Option<crate::model::RunId> {
        self.execution
            .as_ref()
            .filter(|execution| !execution.capturing() && !execution.settled())
            .map(|execution| execution.run)
    }

    fn initialize(&mut self) -> Result<Step, String> {
        let mut step = Step::default();
        if let Some(mode) = self.approval_mode {
            step.events.push(Event::PermissionMode(Some(mode.into())));
        }
        Ok(step)
    }

    fn initialization_pending(&self) -> bool {
        !self.started
    }

    fn metadata_wake(&self) -> Option<MetadataWake<'_>> {
        let history = self.history_recovery_deadline.map(|deadline| {
            self.history_retry
                .as_ref()
                .and_then(|retry| retry.probe_at)
                .map_or(deadline, |probe| probe.min(deadline))
        });
        let outcome = self
            .saved_outcome
            .as_ref()
            .and_then(|saved| saved.retry_at());
        history
            .into_iter()
            .chain(outcome)
            .min()
            .map(MetadataWake::retry)
    }

    fn refresh_metadata(&mut self) -> Option<Step> {
        let now = Instant::now();
        if let Some(saved) = &mut self.saved_outcome {
            saved.retry(self.session_id.as_deref(), now);
        }
        self.history_wake(now)
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        // A background extension can be waiting on an answer in the session
        // whose history is recovering. Its exact request can still be used.
        let answers_pending = (self.history_retry.is_some()
            || self.history_recovery_deadline.is_some())
            && matches!(&command, Command::Answer { request_id, .. }
                if self.requests.contains_key(request_id));
        if !self.ready && !answers_pending {
            if command == Command::Refresh && self.started && self.history_retry.is_some() {
                self.history_recovery_deadline
                    .get_or_insert(Instant::now() + HISTORY_RECOVERY_TIMEOUT);
                return Ok(self.refresh());
            }
            return Err("OMP is still initializing its structured connection.".into());
        }
        let mut step = Step::default();
        match command {
            Command::Prompt{text:message,attachments,mode} => {
                if self.activity.is_busy() && mode == PromptMode::Send {
                    return Err("OMP is busy; steer or queue instead of sending another prompt".into());
                }
                let kind=match mode {PromptMode::Send=>"prompt",PromptMode::Steer=>"steer",PromptMode::Queue=>"follow_up"};
                let mut request=self.request(kind);
                let ordered = super::image_references::ordered(&message, &attachments)?;
                let mut prepared = Vec::with_capacity(ordered.len());
                for attachment in ordered {
                    // ordered() already checked the managed extension schema.
                    // Counting does not resolve/read a managed receipt or blob.
                    let (path, ext) = if let Some(reference) = &attachment.reference {
                        (None, reference.extension.clone())
                    } else {
                        let path=attachment.path.canonicalize().map_err(|e|format!("Cannot attach {}: {e}",attachment.path.display()))?;
                        let ext=path.extension().and_then(|s|s.to_str()).unwrap_or_default().to_ascii_lowercase();
                        (Some(path), ext)
                    };
                    let mime=match ext.as_str(){"png"=>Some("image/png"),"jpg"|"jpeg"=>Some("image/jpeg"),"gif"=>Some("image/gif"),"webp"=>Some("image/webp"),_=>None};
                    prepared.push((attachment, path, mime));
                }
                let mut message=message;
                let mut images=Vec::new();
                let mut listed=Vec::new();
                for (attachment, path, mime) in prepared {
                    let path = match path {
                        Some(path) => path,
                        None => {
                            let owned = crate::chat::attachment_assets::resolve(attachment)?;
                            owned.path.canonicalize().map_err(|e|format!("Cannot attach {}: {e}",owned.path.display()))?
                        }
                    };
                    // An image within OMP's inline limit goes as pixels; any
                    // other file, a larger image, or one past those the image
                    // list captions, goes by its path, unread.
                    let mut inline=None;
                    if mime.is_some() && listed.len() < super::image_references::MAX_IMAGE_LIST {
                        let file=File::open(&path).map_err(|e|e.to_string())?;
                        if file.metadata().map_err(|e|e.to_string())?.len()<=MAX_IMAGE {
                            let mut bytes=Vec::new();
                            file.take(MAX_IMAGE+1).read_to_end(&mut bytes).map_err(|e|e.to_string())?;
                            // Only an image whose header reads goes as pixels.
                            inline=(bytes.len() as u64<=MAX_IMAGE).then(||super::file_references::image_type(&bytes,u32::MAX)).flatten().map(|mime|(mime,bytes));
                        }
                    }
                    match inline {
                        Some((mime,bytes)) => {
                            listed.push((attachment.reference.as_ref(), path));
                            images.push(json!({"type":"image","mimeType":mime,"data":STANDARD.encode(bytes)}));
                        }
                        // A stored image keeps the label the message names
                        // it by, so the agent knows which numbered image the
                        // path is, and a replay restores it.
                        _ => {
                            message.push('\n');
                            message.push_str(&super::file_references::labeled_caption(attachment.reference.as_ref(), &path)?);
                        }
                    }
                }
                if listed.iter().any(|(reference, _)| reference.is_some()) {
                    let listed = listed.iter().map(|(reference, path)| (*reference, path.as_path())).collect::<Vec<_>>();
                    message.push_str(&super::image_references::image_list(&listed)?);
                }
                request["message"]=message.into(); if !images.is_empty(){request["images"]=images.into();}
                for attachment in &attachments { crate::chat::attachment_assets::retain(attachment)?; }
                self.fence_previous_outcome()?;
                if mode == PromptMode::Send {
                    let id = text(&request, "id").to_owned();
                    self.direct_prompt = Some(DirectPrompt {
                        id: id.clone(),
                        session: self.session_id.clone(),
                        start: DirectStart::Submitted,
                        abort_request: None,
                        reader_aborts: VecDeque::new(),
                    });
                    self.activity.set_reserved(true);
                    step.events.push(self.activity_status());
                    self.track_interactive_prompt(&request);
                    step.prompt_acknowledgement = Some(PromptAcknowledgement::Pending(id));
                }
                step.writes.push(request);
            }
            Command::Interrupt => {
                let request = self.request("abort");
                self.stop_requested = self.activity.turn_started();
                if !self.activity.turn_is_busy()
                    && let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| {
                        matches!(prompt.start, DirectStart::Accepted | DirectStart::AwaitingLegacyIdle)
                    })
                {
                    // OMP answers abort after draining agent work. A receiptless
                    // acceptance can hold admission even with no turn to abort.
                    prompt.abort_request = Some(text(&request, "id").into());
                } else if self.stop_requested || self.legacy_pause {
                    self.parent_abort = Some(ParentAbort::Requested(text(&request, "id").into()));
                }
                step.writes.push(request);
            }
            // OMP cancels one background job only through the model's own
            // `hub` tool; its RPC offers no command that stops one subagent.
            Command::StopSubagent { .. } => return Err("This OMP protocol cannot stop a single subagent".into()),
            Command::SetInterruptMode { mode } => {
                if !matches!(mode.as_str(), "immediate" | "wait") {
                    return Err("Choose immediate or wait for OMP steering".into());
                }
                let mut request = self.request("set_interrupt_mode");
                request["mode"] = mode.into();
                step.writes.push(request);
            }
            Command::RemoveQueued { .. } | Command::StartQueued { .. } | Command::SendQueuedNow => return Err("This OMP protocol does not support queue mutation".into()),
            Command::ListBranches => step.writes.push(self.request("get_branch_messages")),
            Command::Branch { id } => {
                if self.activity.is_busy() { return Err("Branch requires an idle OMP conversation".into()); }
                let mut request = self.request("branch");
                request["entryId"] = id.ok_or("Choose the prompt to branch before")?.into();
                step.writes.push(request);
            }
            Command::Answer{request_id,action,answers} => {
                let request=self.requests.get(&request_id).ok_or("This OMP request is no longer pending.")?;
                let response=if action=="cancel" {json!({"type":"extension_ui_response","id":request_id,"cancelled":true})}
                else if action!="submit" {return Err("Unknown OMP interaction response.".into());}
                else if request.fields.is_empty() {json!({"type":"extension_ui_response","id":request_id,"confirmed":true})}
                else {json!({"type":"extension_ui_response","id":request_id,"value":answer_value(&answers)})};
                self.fence_previous_outcome()?;
                self.requests.remove(&request_id); step.writes.push(response); step.events.push(Event::RequestResolved{id:request_id});
            }
            Command::SetModel{model,reasoning} => {
                let (provider,id)=model.split_once('/').ok_or("Select a provider-qualified OMP model.")?;
                let mut request=self.request("set_model"); request["provider"]=provider.into(); request["modelId"]=id.into(); step.writes.push(request);
                if let Some(level)=reasoning {let mut request=self.request("set_thinking_level"); request["level"]=level.into();step.writes.push(request);}
            }
            Command::SetFastMode { .. } => return Err("Fast mode is not advertised by this OMP connection".into()),
            Command::SetPermissionMode{..} => return Err("Oh My Pi keeps the approval mode it started with for the whole session. Start a new session to use another.".into()),
            Command::Compact if self.compaction_pending() => {
                return Err("OMP is waiting for a compaction reply".into());
            }
            Command::Compact => step.writes.push(self.request("compact")),
            Command::ResumeAfterLogin { .. } => return Err("Live login verification is available for Codex chats".into()),
            Command::Refresh => return Ok(self.refresh()),
            Command::ReadTextCopy { .. } =>
                return Err("Text copies are served by the transcript cache".into()),
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } =>
                return Err("File changes are served by the transcript cache".into()),
            Command::LoadLater => return Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => return Err("History positions are served by the transcript cache".into()),
            Command::LoadEarlier => return Err("OMP history is loaded completely during connection.".into()),
            Command::SideQuestion(_) => return Err(crate::chat::SideQuestion::unavailable(crate::agent::Provider::Omp)),
            Command::StopScheduled(_)
            | Command::RunMissed(_)
            | Command::ShowSchedule(_)
            | Command::RunScheduled { .. } => return Err(crate::chat::SCHEDULE_UNOWNED.into()),
            Command::DismissPermissionDenial { tool_use_id } => step.events.push(Event::PermissionDenialDismissed { tool_use_id }),
            Command::RefreshPermissions | Command::UpdatePermissionSettings { .. } => return Err("Permission rule settings are available for Claude sessions".into()),
            Command::Slash{command} => {
                self.fence_previous_outcome()?;
                let mut request = self.request("prompt");
                request["message"] = command.into();
                self.track_interactive_prompt(&request);
                step.writes.push(request);
            }
        }
        Ok(step)
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let pending_children = &self.child_requests;
        let mut frame = match self.chunks.read(frame, |prefix| {
            optional_child_history(prefix, pending_children)
        })? {
            chunks::Read::Pending => return Ok(Step::default()),
            chunks::Read::Frame(frame) => frame,
            chunks::Read::SkippedChild(request) => {
                return self.finish_oversized_child_history(&request);
            }
        };
        let mut step = Step::default();
        let mut execution_scope = self
            .execution
            .as_ref()
            .filter(|execution| execution.capturing())
            .map(|execution| execution.run);
        match text(&frame, "type") {
            "ready" => {
                let mut request = self.request("negotiate_protocol");
                request["protocolVersion"] = 2.into();
                step.writes.push(request);
            }
            "response" => {
                if text(&frame, "command") == "get_subagent_messages" {
                    let Some(id) = self.child_requests.remove(text(&frame, "id")) else {
                        return Ok(step);
                    };
                    let messages = if frame["success"] == true {
                        self.child_loaded.insert(id.clone());
                        match frame
                            .get_mut("data")
                            .and_then(|data| data.get_mut("messages"))
                            .map(Value::take)
                        {
                            Some(Value::Array(messages)) => messages,
                            _ => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    self.finish_child_history(&id, messages, None, &mut step)?;
                    return Ok(step);
                }
                // Replies may arrive after a local extension has switched sessions.
                // Only the current state request and current page may mutate the view.
                let command = text(&frame, "command");
                if command == "prompt" {
                    let id = text(&frame, "id");
                    if self.unresolved_legacy_slash.as_deref() == Some(id) {
                        if frame["success"] == false {
                            self.unresolved_legacy_slash = None;
                            self.detached_failures
                                .retain(|failure| failure.request != id);
                            let reason = prompt_failure_reason(frame["error"].as_str(), None);
                            publish_detached_failure(id, reason, &mut step);
                            return Ok(step);
                        }
                        if frame["success"] == true && frame["data"]["agentInvoked"] == false {
                            self.unresolved_legacy_slash = None;
                        }
                    }
                    let exact_result = self.execution.as_ref().is_some_and(|execution| {
                        execution.request == id && execution.observed_result().is_some()
                    });
                    if self.previous_session_request(id) || exact_result {
                        // A reordered response cannot replace exact terminal
                        // proof or report failure in a different conversation.
                        return Ok(step);
                    }
                }
                let state_request = if command == "get_state" {
                    let Some(request) = self
                        .state_request
                        .take_if(|request| frame["id"].as_str() == Some(request.id.as_str()))
                    else {
                        return Ok(step);
                    };
                    Some(request)
                } else {
                    None
                };
                let roster_finished = if command == "get_subagents" {
                    let Some(request) = self
                        .children_request
                        .take_if(|request| frame["id"].as_str() == Some(request.id.as_str()))
                    else {
                        return Ok(step);
                    };
                    request.finished
                } else {
                    None
                };
                let history_page = if command == "get_messages_page" {
                    if !self
                        .history_request
                        .as_ref()
                        .is_some_and(|page| frame["id"].as_str() == Some(page.id.as_str()))
                    {
                        return Ok(step);
                    }
                    let now = Instant::now();
                    if self.history_recovery_deadline.is_some_and(|at| at <= now) {
                        return Ok(self.history_wake(now).unwrap_or_default());
                    }
                    self.history_request.take()
                } else {
                    None
                };
                let pending = match command {
                    "set_subagent_subscription" => Some(&mut self.subscription_request),
                    "get_branch_messages" => Some(&mut self.branch_request),
                    "compact" => Some(&mut self.compact_request),
                    _ => None,
                };
                if let Some(pending) = pending {
                    if pending.as_deref() != frame["id"].as_str() || pending.is_none() {
                        return Ok(step);
                    }
                    *pending = None;
                }
                let tracked_compaction =
                    command == "compact" && std::mem::take(&mut self.track_compaction);
                let parent_abort = command == "abort"
                    && self
                        .parent_abort
                        .take_if(|abort| {
                            matches!(abort, ParentAbort::Requested(id)
                            if frame["id"].as_str() == Some(id.as_str()))
                        })
                        .is_some();
                let direct_abort = command == "abort"
                    && self.direct_prompt.as_mut().is_some_and(|prompt| {
                        prompt
                            .abort_request
                            .take_if(|request| frame["id"].as_str() == Some(request.as_str()))
                            .is_some()
                    });
                let success = frame["success"].as_bool();
                if command == "abort" {
                    self.observe_abort_reply(
                        text(&frame, "id"),
                        success == Some(true),
                        parent_abort,
                        &mut step,
                    );
                }
                if command == "prompt" {
                    let request = text(&frame, "id");
                    match success {
                        Some(true) => {
                            self.acknowledge_interactive_prompt(request, &mut step);
                            if frame["data"]["agentInvoked"] == false {
                                self.take_interactive_prompt(request);
                            }
                        }
                        Some(false) => {
                            self.report_prompt_failure(request, text(&frame, "error"), &mut step);
                            return Ok(step);
                        }
                        None => return Ok(step),
                    }
                }
                if success != Some(true) {
                    let error = text(&frame, "error");
                    if let Some(page) = history_page {
                        match (success, text(&frame, "code")) {
                            (Some(false), "session_busy") => {
                                return Ok(self.retry_history(page, false, Instant::now()));
                            }
                            (Some(false), "stale_cursor") => {
                                return Ok(self.retry_history(page, true, Instant::now()));
                            }
                            _ => return Ok(self.fail_history(page.cursor, error.into())),
                        }
                    }
                    if command == "get_state" && self.history_recovery_deadline.is_some() {
                        return Ok(self.fail_history(None, error.into()));
                    }
                    if tracked_compaction {
                        step.compaction = Some(if success == Some(false) {
                            CompactionOutcome::Failed(if error.is_empty() {
                                "OMP compaction failed".into()
                            } else {
                                error.into()
                            })
                        } else {
                            CompactionOutcome::Unconfirmed(
                                "OMP did not report whether compaction succeeded".into(),
                            )
                        });
                    }
                    // The conversation takes commands only once these have
                    // answered, so one that fails leaves it never ready; it
                    // ends with the reason rather than waiting on nothing.
                    let fatal =
                        !self.started && matches!(command, "negotiate_protocol" | "get_state");
                    step.events.push(Event::Error {
                        message: error.into(),
                        fatal,
                    });
                    return Ok(step);
                }
                let data = &frame["data"];
                if command == "prompt" && data["agentInvoked"].as_bool() != Some(false) {
                    self.accept_direct_prompt(text(&frame, "id"), &mut step);
                }
                if command == "prompt"
                    && let Some(execution) = self.execution.as_mut().filter(|execution| {
                        frame["id"].as_str() == Some(execution.request.as_str())
                    })
                {
                    execution.accept();
                    if data["agentInvoked"] == true
                        && execution.slash_receipt_pending
                        && (execution.catalogued_extension
                            || matches!(execution.phase, ExecutionPhase::Accepted))
                    {
                        let probe = execution.settled();
                        execution.confirm_slash_command(&mut step);
                        if probe && !step.writes.iter().any(|frame| frame["type"] == "get_state") {
                            step.writes.push(self.request("get_state"));
                        }
                    }
                }
                match command {
                    "negotiate_protocol" => step = self.refresh(),
                    "abort" if direct_abort => {
                        let request = self
                            .direct_prompt
                            .as_ref()
                            .expect("matched abort")
                            .id
                            .as_str();
                        if let Some(execution) = self
                            .execution
                            .take_if(|execution| execution.request == request)
                        {
                            step.execution_without_usage = Some(execution.run);
                            if execution.slash_receipt_pending {
                                // Stop doesn't prove the slash command's handler
                                // ended. Keep an unrelated loop's reply out of
                                // this run and hold managed sends for its receipt.
                                execution.discard_capture(None, &mut step);
                                self.unresolved_legacy_slash = Some(execution.request.clone());
                            }
                            execution.finish(
                                crate::notifications::Kind::Cancelled,
                                false,
                                &mut step.events,
                            );
                        }
                        self.release_direct_prompt();
                        step.events.push(self.activity_status());
                    }
                    "abort" if parent_abort && self.legacy_pause => {
                        let run = match &self.execution {
                            None => None,
                            // The exact prompt ACK can arrive after the loop
                            // starts. It allows Stop to release that prompt
                            // without giving it custody of the loop's output.
                            Some(execution)
                                if execution.session.is_some()
                                    && execution.session == self.session_id
                                    && matches!(
                                        execution.phase,
                                        ExecutionPhase::Observing {
                                            start: ObservedStart::Acknowledged
                                                | ObservedStart::AcceptedDuringLoop,
                                            ..
                                        }
                                    ) =>
                            {
                                Some(execution.run)
                            }
                            Some(_) => return Ok(step),
                        };
                        self.parent_abort = Some(ParentAbort::AwaitingIdle { run });
                        step.writes.push(self.request("get_state"));
                    }
                    "follow_up" => {
                        step.writes.push(self.request("get_state"));
                    }
                    "get_state" => {
                        let Some(request) = state_request else {
                            return Ok(step);
                        };
                        let mut requested_at = Some(request.activity);
                        let id = text(data, "sessionId");
                        if id.is_empty() {
                            return Err("OMP did not identify its conversation.".into());
                        }
                        if self
                            .expected_session
                            .as_deref()
                            .is_some_and(|expected| expected != id)
                        {
                            return Err(
                                "OMP resumed a different conversation; refusing native control."
                                    .into(),
                            );
                        }
                        self.expected_session = None;
                        // OMP added isSettled alongside correlated model results.
                        self.supports_prompt_results |= data["isSettled"].is_boolean();
                        if self
                            .session_id
                            .as_deref()
                            .is_some_and(|previous| previous != id)
                        {
                            self.settle_switched_run(data.get("isSettled").is_none(), &mut step);
                            self.previous_session_sequence = self.sequence;
                            requested_at = self.activity.switch_conversation(request.activity);
                            self.direct_prompt = None;
                            self.interactive_prompts.clear();
                            self.parent_abort = None;
                            self.reader_aborts.clear();
                            self.reader_abort_accepted = false;
                            self.legacy_pause = false;
                            self.ready = false;
                            self.clear_history();
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.switch_session();
                            }
                            self.messages = MessageKeys::default();
                            self.loop_end = None;
                            self.stop_requested = false;
                            self.turn_error = TurnError::default();
                            self.failed_prompt = None;
                            self.confirm_session_settled = false;
                            self.requests.clear();
                            self.calls.clear();
                            self.call_order.clear();
                            self.clear_children();
                            self.branch_request = None;
                            self.configured_reasoning = None;
                            self.usage = chat::Usage::default();
                            step.events.push(Event::Reset {
                                reason: "OMP changed the current conversation.".into(),
                            });
                            step.events.push(Event::Ready(false));
                        }
                        self.session_id = Some(id.into());
                        let streaming = data["isStreaming"].as_bool();
                        let compacting = data["isCompacting"].as_bool();
                        let idle = streaming == Some(false) && compacting == Some(false);
                        let legacy_idle = idle
                            && !self.supports_prompt_results
                            && data.get("isSettled").is_none()
                            && data["queuedMessageCount"].as_u64().unwrap_or(0) == 0;
                        let current = requested_at == Some(self.activity.stamp());
                        if let Some(requested_at) = requested_at {
                            let settled = current
                                && self.confirm_session_settled
                                && data["isSettled"] == true;
                            let stop = self.parent_abort.take_if(|abort| {
                                idle && current && matches!(abort, ParentAbort::AwaitingIdle { .. })
                            });
                            self.activity
                                .observe_snapshot(requested_at, streaming, compacting);
                            if settled {
                                self.end_parent_turn(None, &mut step);
                            } else if let Some(ParentAbort::AwaitingIdle { run }) = stop
                                && (run.is_none() || !self.supports_prompt_results)
                            {
                                self.legacy_pause = false;
                                self.stop_requested = false;
                                self.failed_prompt = None;
                                self.confirm_session_settled = false;
                                if let Some(Execution {
                                    phase: ExecutionPhase::Settled { yielded, .. },
                                    ..
                                }) = &mut self.execution
                                {
                                    *yielded = None;
                                }
                                let retired = self.retire_parent_turn();
                                if retired {
                                    TurnBoundary::Settled.publish(&mut step.events);
                                }
                                // 18.2.9 can rewrite a terminal end as this
                                // pause. Stop ends the parent turn and leaves
                                // the prompt's outcome unknown.
                                if let Some(run) = run
                                    && let Some(execution) = self.execution.take_if(|execution| {
                                        execution.run == run
                                            && execution.session.as_deref() == Some(id)
                                    })
                                {
                                    step.execution_without_usage = Some(execution.run);
                                    self.finish_legacy_execution(
                                        execution,
                                        crate::notifications::Kind::Interrupted,
                                        &mut step,
                                    );
                                } else if retired {
                                    // A turn of the reader's own, with no run
                                    // to answer for it, still says so.
                                    TurnBoundary::Finished {
                                        key: None,
                                        outcome: crate::notifications::Kind::Interrupted,
                                    }
                                    .publish(&mut step.events);
                                }
                            }
                        }
                        if current
                            && legacy_idle
                            && !self.activity.turn_is_busy()
                            && let Some(prompt) = self.direct_prompt.as_ref().filter(|prompt| {
                                prompt.session.as_deref() == Some(id)
                                    && matches!(prompt.start, DirectStart::AwaitingLegacyIdle)
                                    && prompt.abort_request.is_none()
                            })
                        {
                            // The exact prompt has an ACK and no remaining
                            // activity. A legacy peer supplies no outcome for
                            // the uncorrelated terminal frame.
                            if let Some(execution) = self.execution.take_if(|run| {
                                run.request == prompt.id && run.legacy_outcome(id).is_none()
                            }) {
                                step.execution_without_usage = Some(execution.run);
                                self.finish_legacy_execution(
                                    execution,
                                    crate::notifications::Kind::Interrupted,
                                    &mut step,
                                );
                            }
                            self.release_direct_prompt();
                        }
                        if self.activity.awaits_snapshot() {
                            step.writes.push(self.request("get_state"));
                        } else {
                            self.load_history_when_idle(&mut step);
                        }
                        if let Some(text) = self.branch_draft.take() {
                            step.events.push(Event::Composer { text });
                        }
                        if let Some(mode) = data["interruptMode"].as_str() {
                            step.events.push(Event::InterruptMode(mode.into()));
                        }
                        if let Some(messages) = data["queuedMessages"]["followUp"].as_array() {
                            step.events.push(Event::QueueChanged(
                                messages
                                    .iter()
                                    .take(chat::QueuedMessage::LIMIT)
                                    .enumerate()
                                    .filter_map(|(index, message)| {
                                        Some(chat::QueuedMessage::new(
                                            format!("omp-followup-{index}"),
                                            message.as_str()?.to_owned(),
                                        ))
                                    })
                                    .collect(),
                            ));
                        }
                        step.events.push(Event::Session {
                            id: id.into(),
                            title: session_title(&data["sessionName"]),
                        });
                        step.events.push(if self.ready {
                            self.activity_status()
                        } else {
                            Event::Status {
                                busy: self.activity.is_busy(),
                                detail: "Loading conversation".into(),
                            }
                        });
                        step.events.push(Event::Capabilities(chat::Capabilities {
                            steer: true,
                            queue: data["queuedMessages"]["followUp"].is_array(),
                            attachments: true,
                            compact: true,
                            model_selection: true,
                            reasoning_selection: true,
                            permission_modes: Vec::new(),
                            skill_reach: chat::SkillReach::First,
                            interrupt_modes: vec!["immediate".into(), "wait".into()],
                            branch: true,
                            ..chat::Capabilities::default()
                        }));
                        self.active_model = model_id(&data["model"]).map(|id| chat::ActiveModel {
                            label: data["model"]["name"].as_str().unwrap_or(&id).to_owned(),
                            id,
                            reasoning: self
                                .configured_reasoning
                                .clone()
                                .or_else(|| data["thinkingLevel"].as_str().map(str::to_owned)),
                            default_reasoning: None,
                            aliases: Vec::new(),
                        });
                        step.events
                            .push(Event::ActiveModel(self.active_model.clone()));
                        step.events.push(Event::Models {
                            acp_reasoning_observed: None,
                            models: Vec::new(),
                            selected: model_id(&data["model"]),
                            reasoning: self
                                .configured_reasoning
                                .clone()
                                .or_else(|| data["thinkingLevel"].as_str().map(str::to_owned)),
                        });
                        let usage = &data["contextUsage"];
                        self.usage.context_tokens = usage["tokens"].as_u64().unwrap_or(0);
                        self.usage.context_limit = usage["contextWindow"].as_u64().unwrap_or(0);
                        step.events.push(Event::Usage(self.usage.clone()));
                        // OMP added isSettled and prompt_result together. A modern
                        // idle snapshot can precede the exact prompt outcome.
                        if current
                            && legacy_idle
                            && !self.activity.is_busy()
                            && let Some(outcome) = self
                                .execution
                                .as_ref()
                                .and_then(|execution| execution.legacy_outcome(id))
                            && let Some(execution) = self.execution.take()
                        {
                            self.finish_legacy_execution(execution, outcome, &mut step);
                        }
                    }
                    "get_available_models" => {
                        let models = data["models"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|model| {
                                Some(Model {
                                    id: model_id(model)?,
                                    label: model["name"]
                                        .as_str()
                                        .unwrap_or_else(|| text(model, "id"))
                                        .into(),
                                    reasoning: if model["reasoning"].as_bool() == Some(true) {
                                        ["off", "auto"]
                                            .into_iter()
                                            .map(str::to_owned)
                                            .chain(
                                                model["thinking"]["efforts"]
                                                    .as_array()
                                                    .into_iter()
                                                    .flatten()
                                                    .filter_map(Value::as_str)
                                                    .map(str::to_owned),
                                            )
                                            .collect()
                                    } else {
                                        Vec::new()
                                    },
                                })
                            })
                            .collect();
                        step.events.push(Event::Models {
                            acp_reasoning_observed: None,
                            models,
                            selected: None,
                            reasoning: None,
                        });
                    }
                    "get_subagents" => {
                        let Some(finished) = roster_finished else {
                            self.request_child_roster(&mut step);
                            return Ok(step);
                        };
                        for agent in data["subagents"]
                            .as_array()
                            .or_else(|| data.as_array())
                            .into_iter()
                            .flatten()
                            .filter(|agent| !finished.contains(text(child_progress(agent), "id")))
                            .take(MAX_CHILDREN)
                        {
                            self.child_metadata(agent, false, &mut step)?;
                        }
                    }
                    "set_subagent_subscription" => {
                        self.subscribed = text(data, "level") == "events"
                    }
                    "set_interrupt_mode" => step.writes.push(self.request("get_state")),
                    "get_branch_messages" => {
                        let points = data["messages"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .rev()
                            .take(128)
                            .filter_map(|point| {
                                Some(chat::BranchPoint {
                                    id: point["entryId"].as_str()?.into(),
                                    label: crate::account::clean_label(point["text"].as_str()?)?,
                                })
                            })
                            .collect();
                        step.events.push(Event::BranchPoints(points));
                    }
                    "branch" => {
                        if data["cancelled"] != true {
                            self.ready = false;
                            step.events.push(Event::Ready(false));
                            self.clear_history();
                            self.branch_request = None;
                            self.clear_children();
                            step.writes.push(self.request("get_state"));
                            self.branch_draft = data["text"].as_str().map(str::to_owned);
                        }
                    }
                    "get_available_commands" => step.events.extend(self.command_catalog(data)),
                    "get_messages_page" => {
                        let messages = data["messages"].as_array();
                        let cursor = &data["nextCursor"];
                        if messages.is_none() || !(cursor.is_string() || cursor.is_null()) {
                            self.history_opening = None;
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.clear_history();
                            }
                        }
                        for message in messages.into_iter().flatten() {
                            // A later prompt starts a new exchange, so an
                            // earlier failure no longer explains the last one.
                            if is_exchange_message(message)
                                && let Some(error) = &mut self.history_error
                            {
                                *error = assistant_error_reason(message).map(str::to_owned);
                            }
                            let key = self.messages.saved(message, &mut self.history_messages);
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.history_item(message, &key);
                            }
                            let items = self.message_items(message, &key);
                            if let Some(opening) = &mut self.history_opening {
                                for item in &items {
                                    chat::OpeningTitle::observe(opening, item);
                                }
                            }
                            step.events.extend(items.into_iter().map(Event::Item));
                        }
                        if let Some(cursor) = cursor.as_str() {
                            step.writes.push(self.history_page(Some(cursor)));
                        } else {
                            self.history_messages = MessageOccurrences::default();
                            if self.history_recovery_deadline.take().is_some() {
                                step.events.push(Event::HistoryRecovered);
                            }
                            if let Some(opening) = self.history_opening.take() {
                                if let Some(title) = opening {
                                    step.events.push(Event::OpeningTitle(title));
                                }
                                step.events.push(Event::OpeningHistoryComplete);
                            }
                            let error = self.history_error.take().flatten();
                            if let (Some(saved), Some(session)) =
                                (&mut self.saved_outcome, &self.session_id)
                                && let Some(outcome) =
                                    saved.finish_history(session, !self.activity.is_busy())
                            {
                                step.events.push(Event::UnknownTurnRestored(outcome));
                            }
                            if !self.activity.is_busy()
                                && let Some(message) = error
                            {
                                step.events.push(Event::Error {
                                    message,
                                    fatal: false,
                                });
                            }
                            self.ready = true;
                            self.started = true;
                            step.events.push(Event::Ready(true));
                            step.events.push(self.activity_status());
                        }
                    }
                    "get_session_stats" => {
                        let tokens = &data["tokens"];
                        self.usage.input_tokens = tokens["input"].as_u64().unwrap_or(0);
                        self.usage.output_tokens = tokens["output"].as_u64().unwrap_or(0);
                        self.usage.cost_microusd = data["cost"]
                            .as_f64()
                            .filter(|n| n.is_finite() && *n >= 0.0)
                            .map(|n| (n * 1_000_000.0) as u64);
                        step.events.push(Event::Usage(self.usage.clone()));
                    }
                    "set_model" | "set_thinking_level" | "compact" => {
                        step = self.refresh();
                        if tracked_compaction {
                            // OMP replies after its manual compaction completes.
                            step.compaction = Some(CompactionOutcome::Completed);
                        }
                    }
                    "prompt" if data["agentInvoked"].as_bool() == Some(false) => {
                        let id = text(&frame, "id");
                        let resolved = self.observe_direct_prompt(DirectEvidence::Resolved(id));
                        let refresh = self.refresh();
                        step.writes.extend(refresh.writes);
                        step.events.extend(refresh.events);
                        if resolved {
                            step.events.push(self.activity_status());
                        }
                        self.finish_uncaptured_execution(
                            id,
                            crate::notifications::Kind::Succeeded,
                            None,
                            &mut step,
                        );
                    }
                    _ => {}
                }
            }
            "queue_update" => {
                step.writes.push(self.request("get_state"));
            }
            kind @ ("message_start" | "message_end") => {
                if kind == "message_start" && text(&frame["message"], "role") == "user" {
                    step.writes.push(self.request("get_state"));
                }
                // Only an assistant stop reason describes the turn outcome;
                // a failed tool can be recovered from in the same turn.
                if kind == "message_end" && text(&frame["message"], "role") == "assistant" {
                    self.loop_end = LoopEnd::from_message(&frame["message"]);
                    self.turn_error.reply =
                        assistant_error_reason(&frame["message"]).map(str::to_owned);
                }
                let message = &frame["message"];
                let key = self.messages.live(kind, message);
                if (kind == "message_end" || text(message, "role") == "user")
                    && let Some(saved) = &mut self.saved_outcome
                {
                    saved.live_item(message, &key);
                }
                step.events.extend(
                    self.message_items(message, &key)
                        .into_iter()
                        .map(Event::Item),
                );
            }
            "message_update" => {
                let event = &frame["assistantMessageEvent"];
                let kind = text(event, "type");
                let message = stream_message(&frame);
                if matches!(kind, "text_delta" | "thinking_delta") {
                    let key = self.messages.live("message_update", message);
                    step.events.push(Event::TextDelta {
                        id: format!("{key}:{}", event["contentIndex"].as_u64().unwrap_or(0)),
                        role: Role::Assistant,
                        thinking: kind == "thinking_delta",
                        delta: text(event, "delta").into(),
                    });
                }
            }
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                let id = text(&frame, "toolCallId").to_owned();
                let name = text(&frame, "toolName");
                let content = if text(&frame, "type") == "tool_execution_end" {
                    let status = if frame["isError"].as_bool() == Some(true) {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Succeeded
                    };
                    self.result(
                        &id,
                        name,
                        content_text(&frame["result"]["content"]),
                        &frame["result"]["details"],
                        status,
                    )
                } else {
                    self.running(
                        &id,
                        name,
                        &frame["args"],
                        content_text(&frame["partialResult"]["content"]),
                    )
                };
                step.events.push(Event::Item(Item {
                    id: format!("tool:{id}"),
                    role: Role::Assistant,
                    content,
                    started_at: None,
                    at: None,
                }));
            }
            "command_output" => {
                self.sequence += 1;
                step.events.push(Event::Item(Item {
                    id: format!("command:{}", self.sequence),
                    role: Role::System,
                    content: ItemContent::Text {
                        text: text(&frame, "text").into(),
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            "tool_stream_update" => {
                step.events.push(Event::Item(Item {
                    id: format!("tool:{}", text(&frame, "toolCallId")),
                    role: Role::Assistant,
                    content: ItemContent::Tool {
                        name: text(&frame, "toolName").into(),
                        input: String::new(),
                        output: frame["update"].to_string(),
                        status: ToolStatus::Running,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            "subagent_lifecycle" | "subagent_progress" => {
                let payload = &frame["payload"];
                let started =
                    frame["type"] == "subagent_lifecycle" && payload["status"] == "started";
                self.child_metadata(payload, started, &mut step)?;
            }
            "subagent_event" => {
                self.child_frame(
                    text(&frame["payload"], "id"),
                    ChildFrame::Content(frame["payload"]["event"].clone()),
                    &mut step,
                )?;
            }
            "thinking_level_changed" => {
                self.configured_reasoning = frame["configured"]
                    .as_str()
                    .or_else(|| frame["thinkingLevel"].as_str())
                    .map(str::to_owned);
                step.events.push(Event::Models {
                    acp_reasoning_observed: None,
                    models: Vec::new(),
                    selected: None,
                    reasoning: self.configured_reasoning.clone(),
                });
                if let Some(model) = self.active_model.as_mut() {
                    model.reasoning = self.configured_reasoning.clone();
                    step.events
                        .push(Event::ActiveModel(self.active_model.clone()));
                }
            }
            "agent_start" => {
                self.parent_abort = None;
                self.legacy_pause = false;
                let resumed = self.activity.paused();
                let started = self.activity.start_turn();
                if started || resumed {
                    self.confirm_session_settled = false;
                    self.loop_end = None;
                    self.stop_requested = false;
                    self.reader_abort_accepted = false;
                    self.turn_error = TurnError::default();
                    self.history_error = None;
                }
                if started {
                    if let Some(saved) = &mut self.saved_outcome {
                        saved.start(self.session_id.as_deref());
                    }
                    self.reader_aborts = self
                        .direct_prompt
                        .as_mut()
                        .map(|prompt| std::mem::take(&mut prompt.reader_aborts))
                        .unwrap_or_default();
                    self.observe_direct_prompt(DirectEvidence::Started);
                    TurnBoundary::Started.publish(&mut step.events);
                    TurnBoundary::StartConfirmed.publish(&mut step.events);
                    if let Some(execution) = &mut self.execution {
                        execution.observe_start();
                    }
                } else if resumed && let Some(execution) = &mut self.execution {
                    execution.observe_resume();
                }
                step.events.push(self.activity_status());
            }
            "auto_compaction_start" => {
                if !self.activity.turn_started() {
                    self.reader_aborts.clear();
                    if let Some(prompt) = &mut self.direct_prompt {
                        prompt.reader_aborts.clear();
                    }
                }
                self.activity.set_compacting(true);
                step.events.push(self.activity_status());
            }
            "auto_compaction_end" => {
                self.activity.set_compacting(false);
                step = self.refresh();
                step.events.push(self.activity_status());
            }
            "agent_end" if agent_continues(&frame) => {
                // A model yield fixes the prompt's output even while the
                // conversation can resume. Maintenance pauses keep capturing.
                self.activity.continue_turn();
                if frame["yielded"] == true {
                    self.freeze_yielded_execution(&frame["messages"], &mut step);
                } else if self
                    .execution
                    .as_ref()
                    .and_then(Execution::observed_result)
                    .is_some_and(|result| result.session_settled)
                {
                    self.check_session_settlement(&mut step);
                }
                self.legacy_pause = frame.get("yielded").is_none();
                self.parent_abort
                    .take_if(|abort| matches!(abort, ParentAbort::AwaitingIdle { .. }));
                step.events.push(self.activity_status());
            }
            "agent_end" => {
                self.end_parent_turn(Some(&frame["messages"]), &mut step);
                step.writes = self.refresh().writes;
                step.events.push(self.activity_status());
            }
            "extension_ui_request" => return self.extension(&frame),
            "available_commands_update" => step.events.extend(self.command_catalog(&frame)),
            "session_settled"
                if self.activity.turn_started()
                    && (self.activity.paused()
                        || self.execution.as_ref().is_none_or(Execution::settled)) =>
            {
                self.check_session_settlement(&mut step);
            }
            "prompt_result" => {
                let request = text(&frame, "id");
                let invoked = frame["agentInvoked"].as_bool() != Some(false);
                let valid_result = matches!(
                    frame["status"].as_str(),
                    Some("completed" | "aborted" | "error")
                ) || (!invoked && frame["status"].is_null());
                if valid_result && self.unresolved_legacy_slash.as_deref() == Some(request) {
                    self.unresolved_legacy_slash = None;
                }
                if self.previous_session_request(request) {
                    self.observe_detached_receipt(request, &frame, &mut step);
                    return Ok(step);
                }
                if !self
                    .execution
                    .as_ref()
                    .is_some_and(|run| run.request == request)
                {
                    execution_scope = None;
                }
                if valid_result {
                    if !invoked
                        && frame["status"] == "error"
                        && self
                            .interactive_prompts
                            .iter()
                            .any(|prompt| prompt.id == request)
                    {
                        self.report_prompt_failure(
                            request,
                            text(&frame["error"], "message"),
                            &mut step,
                        );
                    } else {
                        self.acknowledge_interactive_prompt(request, &mut step);
                        self.take_interactive_prompt(request);
                        if self.observe_direct_prompt(DirectEvidence::Resolved(request)) {
                            step.events.push(self.activity_status());
                        }
                    }
                }
                if let Some(execution) = self.execution.as_mut().filter(|execution| {
                    frame["id"].as_str() == Some(execution.request.as_str())
                        && execution.observed_result().is_none()
                }) {
                    use crate::notifications::Kind;
                    let outcome = match frame["status"].as_str() {
                        Some("completed") => Kind::Succeeded,
                        Some("aborted") => Kind::Cancelled,
                        Some("error") => Kind::Failed,
                        None if frame["agentInvoked"].as_bool() == Some(false) => Kind::Succeeded,
                        _ => {
                            return Err(
                                "OMP completed an accepted prompt with an unknown outcome".into()
                            );
                        }
                    };
                    let reason = frame["error"]["message"].as_str();
                    let session_settled = frame["sessionSettled"] == true;
                    let discard = !invoked
                        || (execution.slash_receipt_pending
                            && (frame["agentInvoked"] != true
                                || !(execution.observing() || execution.settled())));
                    if !discard {
                        execution.confirm_slash_command(&mut step);
                    }
                    if discard {
                        execution_scope = None;
                        if let Some(message) = reason
                            .filter(|message| outcome == Kind::Failed && has_diagnostic(message))
                        {
                            execution_scope = Some(execution.run);
                            step.events.push(Event::Error {
                                message: message.into(),
                                fatal: false,
                            });
                        }
                        self.finish_uncaptured_execution(request, outcome, reason, &mut step);
                    } else if invoked && execution.defer_result(outcome, reason, session_settled) {
                        if session_settled && self.activity.paused() {
                            self.check_session_settlement(&mut step);
                        }
                    } else {
                        let mut check_settlement = false;
                        if let ExecutionPhase::Settled { error, yielded, .. } = &mut execution.phase
                        {
                            step.suppress_current_notification = error.stale
                                && !matches!(
                                    yielded,
                                    Some(PromptYield::EndedParent {
                                        failure_reported: false,
                                    })
                                );
                            if error.report(outcome, reason, &mut step) && outcome == Kind::Failed {
                                // This exact result owns its fallback diagnostic
                                // and the assistant reason saved with the capture.
                                RunActivity::Scope.publish(execution.run, &mut step.events);
                            }
                            check_settlement = session_settled
                                && matches!(yielded, Some(PromptYield::ActiveParent));
                        } else if outcome == Kind::Failed && !execution.capturing() {
                            // Before an acknowledged start, the exact receipt supplies
                            // the reason for this run rather than the live turn error.
                            if let Some(message) = reason {
                                execution_scope = has_diagnostic(message).then_some(execution.run);
                                step.events.push(Event::Error {
                                    message: message.into(),
                                    fatal: false,
                                });
                            }
                        } else {
                            self.turn_error.report(outcome, reason, &mut step);
                        }
                        self.finish_execution(request, outcome, reason, &mut step);
                        if check_settlement {
                            self.check_session_settlement(&mut step);
                        }
                    }
                }
                if frame["agentInvoked"].as_bool() == Some(false) {
                    let refresh = self.refresh();
                    step.writes.extend(refresh.writes);
                    step.events.extend(refresh.events);
                }
            }
            _ => {}
        }
        if let Some(run) = execution_scope
            && matches!(
                text(&frame, "type"),
                "message_start" | "message_update" | "message_end" | "agent_end" | "prompt_result"
            )
        {
            RunActivity::Scope.publish(run, &mut step.events);
        }
        if step.events.contains(&Event::TurnSettled)
            && let Some(saved) = &mut self.saved_outcome
        {
            saved.settle();
        }
        Ok(step)
    }
}

fn slash_name(prompt: &str) -> Option<&str> {
    // OMP splits command arguments at the first literal space.
    let command = prompt.strip_prefix('/')?;
    let name = command.split_once(' ').map_or(command, |(name, _)| name);
    // OMP matches that whole word against command names, so a prompt that
    // starts with a path such as `/tmp/log.txt` reaches the model as written.
    // MCP prompt commands are named `server:prompt` and may contain a slash.
    (!name.contains('/') || name.contains(':')).then_some(name)
}

fn has_diagnostic(reason: &str) -> bool {
    !reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)]
        .trim()
        .is_empty()
}

fn prompt_failure_notice(reason: &str, refused: bool) -> Item {
    const REASON_PREVIEW_BYTES: usize = 160;
    let heading = if refused {
        "Your prompt was not sent."
    } else {
        "Oh My Pi reported a prompt failure."
    };
    let reason = reason.trim();
    let (first, rest) = reason
        .split_once(['\r', '\n'])
        .map_or((reason, ""), |(first, rest)| (first, rest.trim_start()));
    let (summary, body) = if first.len() > REASON_PREVIEW_BYTES {
        let preview = &first[..first.floor_char_boundary(REASON_PREVIEW_BYTES)];
        (format!("{heading} {preview}…"), reason)
    } else if first.is_empty() {
        (heading.into(), rest)
    } else {
        (format!("{heading} {first}"), rest)
    };
    Item {
        id: format!("omp-prompt-refusal:{}", uuid::Uuid::new_v4()),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary,
            body: body.into(),
        },
        started_at: None,
        at: None,
    }
}

fn prompt_failure_reason<'a>(
    receipt_reason: Option<&'a str>,
    assistant_reason: Option<&'a str>,
) -> &'a str {
    receipt_reason
        .filter(|reason| has_diagnostic(reason))
        .or(assistant_reason)
        .unwrap_or("Oh My Pi did not report why the prompt failed.")
}

fn publish_detached_failure(request: &str, reason: &str, step: &mut Step) {
    step.suppress_current_notification = true;
    step.detached_turn_content = Some(crate::notifications::Content {
        preview: crate::notifications::presentation::preview(reason),
        ..Default::default()
    });
    TurnBoundary::Finished {
        key: Some(format!("omp-request:{request}")),
        outcome: crate::notifications::Kind::Failed,
    }
    .publish(&mut step.events);
}

fn run_boundary_usage(before: &chat::Usage, messages: &Value) -> Option<chat::Usage> {
    let mut usage = before.clone();
    let mut observed = false;
    for message in messages
        .as_array()?
        .iter()
        .filter(|message| message["role"] == "assistant")
    {
        let input = message["usage"]["input"].as_u64()?;
        let output = message["usage"]["output"].as_u64()?;
        observed = true;
        usage.input_tokens = usage.input_tokens.saturating_add(input);
        usage.output_tokens = usage.output_tokens.saturating_add(output);
        usage.cost_microusd = usage.cost_microusd.and_then(|before| {
            let cost = message["usage"]["cost"]["total"].as_f64()?;
            (cost.is_finite() && cost >= 0.0)
                .then(|| before.saturating_add((cost * 1_000_000.0) as u64))
        });
    }
    observed.then_some(usage)
}

fn valid_child_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256
}

fn child_progress(payload: &Value) -> &Value {
    payload
        .get("progress")
        .filter(|progress| progress.is_object())
        .unwrap_or(payload)
}

fn optional_child_history(prefix: &[u8], pending: &HashMap<String, String>) -> Option<String> {
    // OMP writes the response header before its data. Only that exact
    // envelope can authorize omitting a body from the child transcript.
    let key = b"\"data\":";
    let end = prefix.windows(key.len()).position(|bytes| bytes == key)? + key.len();
    let mut envelope = prefix[..end].to_vec();
    envelope.extend_from_slice(b"null}");
    let envelope: Value = serde_json::from_slice(&envelope).ok()?;
    let id = envelope["id"].as_str()?;
    (envelope["type"] == "response"
        && envelope["command"] == "get_subagent_messages"
        && envelope["success"] == true
        && pending.contains_key(id))
    .then(|| id.to_owned())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
/// The conversation's own name, or `None` when OMP labelled the session with
/// something else.
///
/// The surface draws this as the chat's heading, and `sessionName` carries
/// whatever last labelled the session. A harness that routes a stream of
/// events through a session labels it with the kind of the event - `irc`,
/// `system_notice` - and the reader then reads an internal event kind as the
/// name of their own conversation. A heading is the conversation's title or
/// nothing, so the label is refused here, where it enters the model, rather
/// than being dressed up in the view.
///
/// The refusal is by shape rather than by a list of known kinds, because a
/// harness is free to invent one: a title is written for a person and reads
/// as prose, while an event kind, a channel and a notice category are single
/// lower-case slugs.
fn session_title(value: &Value) -> Option<String> {
    let name = value.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let slug = name.chars().all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '_' | '-' | '.' | '/' | ':' | '#')
    });
    (!slug).then(|| name.to_owned())
}
fn model_id(value: &Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        value["provider"].as_str()?,
        value["id"].as_str()?
    ))
}
fn agent_continues(frame: &Value) -> bool {
    frame["isTerminal"].as_bool() == Some(false) || frame["willContinue"].as_bool() == Some(true)
}

fn is_exchange_message(message: &Value) -> bool {
    matches!(text(message, "role"), "assistant" | "user")
}

#[derive(Default)]
struct ChildBuffer {
    frames: Vec<ChildFrame>,
    content_frames: usize,
    bytes: usize,
}

impl ChildBuffer {
    fn push(&mut self, frame: ChildFrame) -> Result<(), ChildFrame> {
        const FRAME_LIMIT: usize = 128;
        match &frame {
            ChildFrame::Content(event) => {
                let bytes = event.to_string().len();
                if self.content_frames == FRAME_LIMIT || self.bytes + bytes > 512 * 1024 {
                    return Err(frame);
                }
                self.content_frames += 1;
                self.bytes += bytes;
            }
            ChildFrame::Status(status) => {
                // Progress and lifecycle can repeat the same settlement.
                if matches!(self.frames.last(), Some(ChildFrame::Status(last)) if last == status) {
                    return Ok(());
                }
                // Status changes stay in stream order, with their own bound.
                if self.frames.len() - self.content_frames == FRAME_LIMIT {
                    return Err(frame);
                }
            }
        }
        self.frames.push(frame);
        Ok(())
    }
}

enum ChildFrame {
    Content(Value),
    Status(ToolStatus),
}

// A child can finish messages while its disk snapshot is in flight. Match
// buffered message lifecycles backwards to the saved occurrences so their
// partials cannot add rows or replace the completed snapshot.
fn child_history_overlaps(messages: &[Value], frames: &[ChildFrame]) -> Vec<Option<usize>> {
    let mut matches = vec![None; frames.len()];
    if messages.is_empty() {
        return matches;
    }
    let mut active = HashMap::new();
    let mut before = messages.len();
    for (index, (frame, found)) in frames.iter().zip(&mut matches).enumerate().rev() {
        let ChildFrame::Content(frame) = frame else {
            continue;
        };
        let kind = text(frame, "type");
        if kind == "agent_end" {
            if let Some(message) = child_exchange(frame) {
                // The summary can repeat a completion earlier in the buffer.
                // Match it without consuming another saved occurrence.
                *found = messages[..before]
                    .iter()
                    .rposition(|saved| child_history_message_matches(saved, message));
            }
            continue;
        }
        if !matches!(kind, "message_start" | "message_update" | "message_end") {
            continue;
        }
        let message = stream_message(frame);
        let role = text(message, "role");
        if role.is_empty() || role == "toolResult" {
            continue;
        }
        if kind == "message_end" {
            active.remove(role);
        }
        let matched = active.entry(role).or_insert_with(|| {
            if kind == "message_end" {
                return messages[..before]
                    .iter()
                    .rposition(|saved| child_history_message_matches(saved, message));
            }
            if kind == "message_update" && !buffered_message_started(&frames[..index], role) {
                return messages[..before]
                    .iter()
                    .rposition(|saved| child_history_content_matches(saved, message));
            }
            None
        });
        *found = *matched;
        if matches!(kind, "message_start" | "message_end")
            && let Some(index) = *matched
        {
            before = before.min(index);
        }
        if kind == "message_start" {
            active.remove(role);
        }
    }
    matches
}

fn child_history_message_matches(saved: &Value, live: &Value) -> bool {
    child_history_content_matches(saved, live)
        && saved["stopReason"] == live["stopReason"]
        && saved["errorMessage"] == live["errorMessage"]
        && compatible_response_ids(text(saved, "responseId"), text(live, "responseId"))
        && !matches!((saved["completedAt"].as_u64(), live["completedAt"].as_u64()),
            (Some(saved), Some(live)) if saved != live)
}

fn child_history_content_matches(saved: &Value, live: &Value) -> bool {
    text(saved, "role") == text(live, "role")
        && saved["timestamp"] == live["timestamp"]
        && live.get("content").is_some()
        && saved["content"] == live["content"]
}

fn compatible_response_ids(first: &str, second: &str) -> bool {
    first.is_empty() || second.is_empty() || first == second
}

fn buffered_message_started(frames: &[ChildFrame], role: &str) -> bool {
    frames
        .iter()
        .rev()
        .filter_map(|frame| match frame {
            ChildFrame::Content(frame) => Some(frame),
            ChildFrame::Status(_) => None,
        })
        .map(|frame| (text(frame, "type"), text(&frame["message"], "role")))
        .find(|(kind, frame_role)| {
            matches!(*kind, "message_start" | "message_end") && *frame_role == role
        })
        .is_some_and(|(kind, _)| kind == "message_start")
}

// An OMP worker can write its reply before the RPC thread receives the end
// event. Completed frames have first claim on saved occurrences. A trailing
// stream can tentatively reuse a later saved row until we see its actual end.
fn trailing_child_overlaps(
    messages: &[Value],
    frames: &[ChildFrame],
    overlaps: &mut [Option<usize>],
) -> Vec<usize> {
    let mut start = frames.len();
    let mut partial = None;
    for (index, frame) in frames.iter().enumerate().rev() {
        let ChildFrame::Content(frame) = frame else {
            continue;
        };
        let kind = text(frame, "type");
        if matches!(kind, "agent_start" | "agent_end") {
            break;
        }
        let message = stream_message(frame);
        if text(message, "role") != "assistant" {
            continue;
        }
        match kind {
            "message_start" | "message_update" => {
                start = index;
                if message.get("content").is_some() {
                    partial.get_or_insert(message);
                }
                if kind == "message_start" {
                    break;
                }
            }
            "message_end" => break,
            _ => {}
        }
    }
    let Some(partial) = partial.filter(|message| match &message["content"] {
        Value::String(text) => !text.is_empty(),
        Value::Array(blocks) => !blocks.is_empty(),
        _ => false,
    }) else {
        return Vec::new();
    };
    let after = overlaps[..start]
        .iter()
        .flatten()
        .max()
        .map_or(0, |index| index + 1);
    let candidates: Vec<_> = messages
        .iter()
        .enumerate()
        .skip(after)
        .filter_map(|(index, saved)| child_history_prefix_matches(saved, partial).then_some(index))
        .collect();
    if let Some(&saved) = candidates.first() {
        // These frames only need to know a saved row already owns their prefix.
        // Leave the exact choice to the later completion.
        for (frame, overlap) in frames[start..].iter().zip(&mut overlaps[start..]) {
            if matches!(frame, ChildFrame::Content(frame) if
                matches!(text(frame, "type"), "message_start" | "message_update")
                && text(stream_message(frame), "role") == "assistant")
            {
                *overlap = Some(saved);
            }
        }
    }
    candidates
}

fn child_history_prefix_matches(saved: &Value, partial: &Value) -> bool {
    if text(saved, "role") != text(partial, "role")
        || saved["timestamp"].as_u64().is_none()
        || saved["timestamp"] != partial["timestamp"]
        || !compatible_response_ids(text(saved, "responseId"), text(partial, "responseId"))
    {
        return false;
    }
    if let (Some(saved), Some(partial)) = (saved["content"].as_str(), partial["content"].as_str()) {
        return saved.starts_with(partial);
    }
    let (Some(saved), Some(partial)) = (saved["content"].as_array(), partial["content"].as_array())
    else {
        return false;
    };
    saved.len() >= partial.len()
        && saved
            .iter()
            .zip(partial)
            .enumerate()
            .all(|(index, (saved, partial_block))| {
                let kind = text(partial_block, "type");
                match kind {
                    "text" | "thinking" if text(saved, "type") == kind => {
                        match (saved[kind].as_str(), partial_block[kind].as_str()) {
                            (Some(saved), Some(prefix)) if index + 1 == partial.len() => {
                                saved.starts_with(prefix)
                            }
                            (saved, partial) => saved == partial,
                        }
                    }
                    _ => saved == partial_block,
                }
            })
}

struct PendingChildOverlap {
    key: String,
    message: Value,
    older_than_history: bool,
}

#[derive(Default)]
struct Child {
    adapter: Omp,
    pending_overlaps: Vec<PendingChildOverlap>,
    // A terminal summary can follow a late end for a run that the journal
    // already shows was superseded.
    superseded_end: Option<ExchangeIdentity>,
    pending_error: Option<AssistantError>,
    // A terminal summary can repeat the last message after we reported its
    // error. Keep its identity without keeping the diagnostic body around.
    last_exchange: Option<ExchangeIdentity>,
}

struct ExchangeIdentity {
    role: Role,
    timestamp: Option<u64>,
    completed_at: Option<u64>,
    failed: bool,
    response_id: String,
}

impl ExchangeIdentity {
    fn new(message: &Value) -> Self {
        Self {
            role: if text(message, "role") == "user" {
                Role::User
            } else {
                Role::Assistant
            },
            timestamp: message["timestamp"].as_u64(),
            completed_at: message["completedAt"].as_u64(),
            failed: assistant_error_reason(message).is_some(),
            response_id: text(message, "responseId").into(),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.role == other.role
            && self.timestamp == other.timestamp
            && !matches!((self.completed_at, other.completed_at), (Some(a), Some(b)) if a != b)
            && self.failed == other.failed
            && compatible_response_ids(&self.response_id, &other.response_id)
    }
}

impl Child {
    fn receive(
        &mut self,
        id: &str,
        frame: Value,
        saved_key: Option<&str>,
        older_than_history: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let partial = &frame["assistantMessageEvent"]["partial"];
        let kind = text(&frame, "type");
        // A candidate belongs to the open assistant message alone. If its
        // stream diverges, let the next authoritative partial render normally.
        let mut completed_overlap = None;
        if matches!(kind, "agent_start" | "agent_end") {
            self.pending_overlaps.clear();
        } else if !self.pending_overlaps.is_empty()
            && saved_key.is_none()
            && text(stream_message(&frame), "role") == "assistant"
        {
            match kind {
                "message_update" => {
                    self.pending_overlaps.retain(|overlap| {
                        child_history_prefix_matches(&overlap.message, stream_message(&frame))
                    });
                    if !self.pending_overlaps.is_empty() {
                        return Ok(());
                    }
                }
                "message_start" => self.pending_overlaps.clear(),
                "message_end" => {
                    completed_overlap = self.pending_overlaps.drain(..).find(|overlap| {
                        child_history_message_matches(&overlap.message, &frame["message"])
                    });
                }
                _ => {}
            }
        }
        let saved_key = saved_key.or(completed_overlap
            .as_ref()
            .map(|overlap| overlap.key.as_str()));
        let late_superseded = completed_overlap
            .as_ref()
            .is_some_and(|overlap| overlap.older_than_history);
        let older_than_history = older_than_history || late_superseded;
        let message = match kind {
            "message_end" => &frame["message"],
            // Replace the item with the authoritative partial. The snapshot
            // may already include the delta this frame describes.
            "message_update" if partial.is_object() => partial,
            // The child transcript uses these boundaries to settle errors.
            // Parent turn status and refresh requests have no child equivalent.
            "agent_end" => {
                let superseded = self
                    .superseded_end
                    .take()
                    .zip(child_exchange(&frame))
                    .is_some_and(|(end, summary)| end.matches(&ExchangeIdentity::new(summary)));
                if !older_than_history && !superseded && !agent_continues(&frame) {
                    if let Some(message) = child_exchange(&frame) {
                        let exchange = ExchangeIdentity::new(message);
                        let active = self.adapter.messages.close(message, saved_key);
                        if active.is_some()
                            || !self
                                .last_exchange
                                .as_ref()
                                .is_some_and(|last| last.matches(&exchange))
                        {
                            // A summary only publishes a row when it supplies
                            // a failure notice. Reuse a saved or active key.
                            self.pending_error =
                                assistant_error_reason(message).map(|reason| AssistantError {
                                    key: saved_key.map(str::to_owned).or(active).unwrap_or_else(
                                        || self.adapter.messages.live("message_end", message),
                                    ),
                                    reason: reason.into(),
                                });
                            self.last_exchange = Some(exchange);
                        }
                    }
                    self.report_error(id, step);
                }
                return Ok(());
            }
            "agent_start" => {
                self.superseded_end = None;
                return Ok(());
            }
            _ if saved_key.is_some() => return Ok(()),
            _ => {
                let content = self.adapter.receive(frame)?;
                step.events.extend(chat::child_events(id, content.events));
                return Ok(());
            }
        };
        let key = match saved_key {
            Some(key) => {
                if kind == "message_end" {
                    let _ = self.adapter.messages.close(message, Some(key));
                }
                key.to_owned()
            }
            None => self.adapter.messages.live(kind, message),
        };
        if kind == "message_end" && is_exchange_message(message) {
            self.superseded_end = late_superseded.then(|| ExchangeIdentity::new(message));
            if !older_than_history {
                self.pending_error = AssistantError::new(message, &key);
                self.last_exchange = Some(ExchangeIdentity::new(message));
            }
        }
        if saved_key.is_none() {
            self.append_message(id, message, &key, step);
        }
        Ok(())
    }

    fn history(
        &mut self,
        id: &str,
        messages: &[Value],
        step: &mut Step,
    ) -> (Option<usize>, Vec<String>) {
        let mut last_exchange = None;
        let mut last_error = None;
        let mut history = MessageOccurrences::default();
        let mut keys = Vec::with_capacity(messages.len());
        for (index, message) in messages.iter().enumerate() {
            if text(message, "role") == "user"
                && let Some(error) = last_error.take()
            {
                step.events.push(Event::SubagentItem {
                    id: id.into(),
                    item: AssistantError::into_item(error),
                });
            }
            let key = self.adapter.messages.saved(message, &mut history);
            if is_exchange_message(message) {
                last_exchange = Some(index);
                last_error = AssistantError::new(message, &key);
            }
            self.append_message(id, message, &key, step);
            keys.push(key);
        }
        if let Some(index) = last_exchange {
            self.pending_error = last_error;
            self.last_exchange = Some(ExchangeIdentity::new(&messages[index]));
        }
        (last_exchange, keys)
    }

    fn append_message(&mut self, id: &str, message: &Value, key: &str, step: &mut Step) {
        step.events.extend(
            self.adapter
                .message_items(message, key)
                .into_iter()
                .map(|item| Event::SubagentItem {
                    id: id.into(),
                    item,
                }),
        );
    }

    fn settle(&mut self, id: &str, status: ToolStatus, saved_error: Option<&str>, step: &mut Step) {
        if status == ToolStatus::Running {
            return;
        }
        self.pending_overlaps.clear();
        // Finished histories already rendered provider failures, including
        // replies saved before a child was stopped.
        if status == ToolStatus::Failed
            || self
                .pending_error
                .as_ref()
                .is_some_and(|error| saved_error == Some(error.key.as_str()))
        {
            self.report_error(id, step);
        } else {
            self.pending_error = None;
        }
    }

    fn report_error(&mut self, id: &str, step: &mut Step) {
        if let Some(error) = self.pending_error.take() {
            step.events.push(Event::SubagentItem {
                id: id.into(),
                item: error.into_item(),
            });
        }
    }
}

fn child_exchange(frame: &Value) -> Option<&Value> {
    match text(frame, "type") {
        "message_end" => Some(&frame["message"]).filter(|message| is_exchange_message(message)),
        "agent_end" if !agent_continues(frame) => frame["messages"]
            .as_array()?
            .iter()
            .rev()
            .find(|message| is_exchange_message(message)),
        _ => None,
    }
}

struct AssistantError {
    key: String,
    reason: String,
}

impl AssistantError {
    fn new(message: &Value, key: &str) -> Option<Self> {
        assistant_error_reason(message).map(|reason| Self {
            key: key.into(),
            reason: reason.into(),
        })
    }

    fn into_item(self) -> Item {
        let mut item = Item {
            // Buffered live frames can repeat an assistant reply from history.
            id: format!("{}:provider-error", self.key),
            role: Role::System,
            content: ItemContent::Text {
                text: self.reason,
                thinking: false,
                phase: Phase::Commentary,
            },
            started_at: None,
            at: None,
        };
        chat::failure::mark_provider_error(crate::agent::Provider::Omp, &mut item);
        item
    }
}

fn assistant_error_reason(message: &Value) -> Option<&str> {
    if text(message, "role") != "assistant" || text(message, "stopReason") != "error" {
        return None;
    }
    message["errorMessage"]
        .as_str()
        .filter(|message| !message.trim().is_empty())
}

fn stream_message(frame: &Value) -> &Value {
    let partial = &frame["assistantMessageEvent"]["partial"];
    if partial.is_object() {
        return partial;
    }
    &frame["message"]
}

#[derive(Default)]
struct MessageOccurrences(HashMap<String, HashMap<Option<u64>, usize>>);

impl MessageOccurrences {
    fn count(&mut self, role: &str, timestamp: Option<u64>) -> &mut usize {
        self.0
            .entry(role.into())
            .or_default()
            .entry(timestamp)
            .or_default()
    }

    fn advance(&mut self, role: &str, timestamp: Option<u64>) -> usize {
        let occurrence = self.count(role, timestamp);
        *occurrence += 1;
        *occurrence
    }

    fn key(role: &str, timestamp: Option<u64>, occurrence: usize) -> String {
        let timestamp = timestamp.map_or_else(|| "missing".into(), |value| value.to_string());
        if occurrence == 1 {
            format!("{role}:{timestamp}")
        } else {
            format!("{role}:{timestamp}:occurrence:{occurrence}")
        }
    }
}

#[derive(Default)]
struct MessageKeys {
    occurrences: MessageOccurrences,
    active: HashMap<String, ActiveMessage>,
}

struct ActiveMessage {
    key: String,
    timestamp: Option<u64>,
}

impl ActiveMessage {
    fn matches_timestamp(&self, timestamp: Option<u64>) -> bool {
        !matches!((self.timestamp, timestamp), (Some(a), Some(b)) if a != b)
    }
}

impl MessageKeys {
    fn saved(&mut self, message: &Value, history: &mut MessageOccurrences) -> String {
        let role = text(message, "role");
        if role == "toolResult" {
            return String::new();
        }
        let timestamp = message["timestamp"].as_u64();
        let count = history.advance(role, timestamp);
        // Count from the beginning of the snapshot on every replay, and
        // reserve its occurrences before live messages can follow this page.
        let live = self.occurrences.count(role, timestamp);
        *live = (*live).max(count);
        MessageOccurrences::key(role, timestamp, count)
    }

    fn close(&mut self, message: &Value, expected_key: Option<&str>) -> Option<String> {
        let role = text(message, "role");
        let timestamp = message["timestamp"].as_u64();
        if self.active.get(role).is_some_and(|active| {
            active.matches_timestamp(timestamp) && expected_key.is_none_or(|key| active.key == key)
        }) {
            return self.active.remove(role).map(|active| active.key);
        }
        None
    }

    fn live(&mut self, kind: &str, message: &Value) -> String {
        let role = text(message, "role");
        if role == "toolResult" {
            return String::new();
        }
        let timestamp = message["timestamp"].as_u64();
        if kind == "message_end"
            && let Some(key) = self.close(message, None)
        {
            return key;
        }
        if kind == "message_update"
            && let Some(active) = self.active.get_mut(role)
            && active.matches_timestamp(timestamp)
        {
            active.timestamp = timestamp.or(active.timestamp);
            return active.key.clone();
        }
        let occurrence = self.occurrences.advance(role, timestamp);
        // RPC message IDs are only on live envelopes. Use the same identity
        // for live frames and saved messages even when responseId arrives late.
        let key = MessageOccurrences::key(role, timestamp, occurrence);
        if kind != "message_end" {
            let replaced = self.active.insert(
                role.into(),
                ActiveMessage {
                    key: key.clone(),
                    timestamp,
                },
            );
            if kind == "message_start" && replaced.is_some() {
                // Raw child events carry no ID to pair interleaved starts and
                // ends. A provider may also omit the end on an interrupted run.
                tracing::warn!(%role, ?timestamp, "Oh My Pi started a message before ending the previous one");
            }
        }
        key
    }
}
fn content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.into();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
/// What OMP says a tool call was for.
///
/// A tool's registered name is the provider's own classification, so `bash` is
/// a shell command and `read` is a file read without anything here having to
/// interpret arguments. A name outside this set is left to the `Tool` fallback
/// rather than guessed at.
fn call(name: &str, args: &Value) -> Option<Call> {
    let target = |key: &str, action: CommandAction| Call {
        command: text(args, key).into(),
        working_directory: String::new(),
        action,
    };
    match name {
        "bash" => Some(Call {
            command: text(args, "command").into(),
            working_directory: text(args, "cwd").into(),
            action: CommandAction::Run,
        }),
        "read" => Some(target("path", CommandAction::Read)),
        "grep" | "search" => Some(target("pattern", CommandAction::Search)),
        "glob" | "find" => Some(target("path", CommandAction::List)),
        _ => None,
    }
}
/// A tool call's arguments as the `Tool` fallback shows them.
fn arguments(args: &Value) -> String {
    if args.is_null() {
        String::new()
    } else {
        args.to_string()
    }
}
/// The files an edit reports changing, one entry per path.
///
/// OMP's edit tool returns the unified diff it applied, split per path when it
/// touched several, which is what lets the view render the change itself rather
/// than a sentence about it. A result carrying no diff is not an edit and stays
/// with the `Tool` fallback.
fn changes(details: &Value) -> Vec<FileChange> {
    match details["perFileResults"].as_array() {
        Some(results) => results.iter().filter_map(change).collect(),
        None => change(details).into_iter().collect(),
    }
}
fn change(result: &Value) -> Option<FileChange> {
    if result["isError"].as_bool() == Some(true) {
        return None;
    }
    let diff = result["diff"].as_str().filter(|diff| !diff.is_empty())?;
    let path = result["path"].as_str().filter(|path| !path.is_empty())?;
    Some(FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        // A moved file reports the path it moved to, so the path it came from is
        // the one the result keeps aside.
        kind: match (result["sourcePath"].as_str(), text(result, "op")) {
            (Some(from), _) => ChangeKind::Renamed { from: from.into() },
            (None, "create") => ChangeKind::Added,
            (None, "delete") => ChangeKind::Deleted,
            (None, _) => ChangeKind::Updated,
        },
        diff: diff.into(),
    })
}
/// OMP times a command against a monotonic clock, so its wall time arrives as a
/// fractional count of milliseconds.
fn duration(details: &Value) -> Option<u64> {
    details["wallTimeMs"]
        .as_f64()
        .filter(|millis| millis.is_finite() && *millis >= 0.0)
        .map(|millis| millis.round() as u64)
}
/// The phase OMP recorded for a block of assistant text.
///
/// A text block carries the provider item it came from in `textSignature`, and
/// for the models that separate a turn's narration from its answer that
/// signature is a versioned JSON object holding the provider's own phase.
/// Models that sign text with an opaque blob, and models that do not sign text
/// at all, say nothing about the phase, and an unstated phase is the answer.
fn phase(block: &Value) -> Phase {
    let signature = text(block, "textSignature");
    if !signature.starts_with('{') {
        return Phase::Final;
    }
    let Ok(signature) = serde_json::from_str::<Value>(signature) else {
        return Phase::Final;
    };
    if signature["v"].as_u64() != Some(1) || text(&signature, "phase") != "commentary" {
        return Phase::Final;
    }
    Phase::Commentary
}
/// The commands oh-my-pi lists, and the skills it lists among them.
///
/// A skill is listed as the command `skill:name` from the source `skill`.
/// It is one, in that oh-my-pi runs it from anywhere in a message rather than
/// only as the whole of one, so it is offered as a skill wherever the reader
/// is writing.
fn commands(value: &Value) -> [Event; 2] {
    let mut commands = Vec::new();
    let mut skills = Vec::new();
    for command in value["commands"].as_array().into_iter().flatten() {
        let name = text(command, "name");
        let description = text(command, "description").into();
        match name.strip_prefix("skill:") {
            Some(skill) if command["source"] == "skill" && !skill.is_empty() => {
                skills.push(chat::Skill {
                    name: skill.into(),
                    description,
                    invocation: format!("/{name}"),
                });
            }
            _ => commands.push(chat::SlashCommand {
                name: name.into(),
                description,
            }),
        }
    }
    [Event::Commands(commands), Event::Skills(skills)]
}
fn answer_value(answers: &[Answer]) -> String {
    answers
        .iter()
        .find(|answer| answer.field == "value")
        .and_then(|answer| answer.values.first())
        .cloned()
        .unwrap_or_default()
}

/// A reader's message names each file it went by path with on lines of its
/// own at its end (see `file_references`); the transcript shows those as the
/// files, after what the reader wrote.
fn attached_files(items: &mut Vec<Item>) {
    let Some(position) = items.iter().position(|item| {
        matches!(
            item.content,
            ItemContent::Text {
                thinking: false,
                ..
            }
        )
    }) else {
        return;
    };
    let ItemContent::Text { text, .. } = &mut items[position].content else {
        return;
    };
    let (rest, files) = super::file_references::split_trailing(text);
    if files.is_empty() {
        return;
    }
    let kept = rest.len();
    text.truncate(kept);
    let id = items[position].id.clone();
    let files = files.into_iter().enumerate().map(|(number, file)| {
        let id = format!("{id}:file:{number}");
        // A stored image sent by its path is that numbered image again,
        // once this device's receipt and its file agree.
        let Some(label) = file
            .label
            .filter(|label| super::image_references::claims(label, &file.path))
        else {
            return super::file_references::item(id, file.path, None);
        };
        match super::image_references::restore(&label, &file.path) {
            Some(reference) => super::file_references::item(id, file.path, Some(reference)),
            None => {
                let mut item = super::file_references::item(id, String::new(), None);
                if let ItemContent::Image { description, .. } = &mut item.content {
                    *description = super::image_references::unverified(&label, &file.path);
                }
                item
            }
        }
    });
    if kept == 0 {
        items.splice(position..=position, files);
    } else {
        items.splice(position + 1..position + 1, files);
    }
}

#[cfg(test)]
mod tests;
