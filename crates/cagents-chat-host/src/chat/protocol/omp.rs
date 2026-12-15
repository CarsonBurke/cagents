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
mod tests {
    use super::*;
    use crate::{
        agent_execution::{ResultSummary, State},
        model::RunId,
    };

    #[test]
    fn an_unlabeled_image_keeps_its_place_in_the_caption_list() {
        crate::chat::attachment_assets::with_test_image(|image| {
            let directory = tempfile::tempdir().unwrap();
            let legacy = directory.path().join("screenshot.png");
            std::fs::copy(
                &crate::chat::attachment_assets::test_image("legacy pixels.png").path,
                &legacy,
            )
            .unwrap();
            let reference = image.reference.clone().unwrap();
            let text = format!("Compare {} with the screenshot", reference.token());
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let sent = adapter
                .command(Command::Prompt {
                    text: text.clone(),
                    attachments: vec![chat::Attachment::file(&legacy), image.clone()],
                    mode: PromptMode::Send,
                })
                .unwrap();
            let request = &sent.writes[0];
            let message = request["message"].as_str().unwrap();
            assert_eq!(
                message,
                format!(
                    "{text}\nImage inputs (in order):\n{}: {}\nUnlabeled image: {}",
                    reference.token(),
                    image.path.canonicalize().unwrap().display(),
                    legacy.canonicalize().unwrap().display()
                )
            );
            let mut content = vec![json!({"type":"text","text":message})];
            content.extend(request["images"].as_array().unwrap().iter().cloned());
            let received = adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"user","timestamp":123,"content":content
                }}))
                .unwrap();
            let items = received
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::Item(item) => Some(&item.content),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(items.len(), 3);
            assert!(
                matches!(items[0], ItemContent::Text { text: restored, .. } if restored == &text)
            );
            assert!(
                matches!(items[1], ItemContent::Image { reference: Some(r), description, .. }
                    if r == &reference && description == &reference.label())
            );
            assert!(matches!(
                items[2],
                ItemContent::Image {
                    reference: None,
                    description,
                    path,
                } if description.is_empty() && path.starts_with("data:image/")
            ));
        });
    }

    #[test]
    fn nonimage_legacy_files_do_not_consume_managed_image_mapping_slots() {
        crate::chat::attachment_assets::with_test_image(|image| {
            let directory = tempfile::tempdir().unwrap();
            let document = directory.path().join("notes.txt");
            std::fs::write(&document, b"ordinary document").unwrap();
            let mut attachments = vec![image.clone()];
            attachments.extend((0..129).map(|_| chat::Attachment::file(document.clone())));
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let sent = adapter
                .command(Command::Prompt {
                    text: image.reference.as_ref().unwrap().token(),
                    attachments,
                    mode: PromptMode::Send,
                })
                .unwrap();
            assert_eq!(sent.writes[0]["images"].as_array().unwrap().len(), 1);
            assert_eq!(
                sent.writes[0]["message"]
                    .as_str()
                    .unwrap()
                    .matches("Attached file (read this exact path)")
                    .count(),
                129
            );
        });
    }

    /// OMP is sent an image within its limit inline; any other file, such
    /// as a spreadsheet, and a larger image go by their paths. The history
    /// reads back as the reader's words, the image and the files.
    #[test]
    fn any_file_or_an_oversized_image_goes_by_its_path_and_replays_as_the_file() {
        crate::chat::attachment_assets::with_test_image(|image| {
            let directory = tempfile::tempdir().unwrap();
            let sheet = directory.path().join("10Gmail121226B (2) (1).xlsx");
            std::fs::write(&sheet, b"PK\x03\x04\x14\x00\x06\x00").unwrap();
            let large = directory.path().join("large.png");
            std::fs::write(&large, b"\x89PNG\r\n\x1a\n").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&large)
                .unwrap()
                .set_len(MAX_IMAGE + 1)
                .unwrap();
            let reference = image.reference.clone().unwrap();
            let text = format!("Total these and look at {}", reference.token());
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let sent = adapter
                .command(Command::Prompt {
                    text: text.clone(),
                    attachments: vec![
                        chat::Attachment::file(sheet.clone()),
                        image.clone(),
                        chat::Attachment::file(large.clone()),
                    ],
                    mode: PromptMode::Send,
                })
                .unwrap();
            let request = &sent.writes[0];
            let images = request["images"].as_array().unwrap();
            assert_eq!(images.len(), 1, "only the small image goes inline");
            let message = request["message"].as_str().unwrap();
            for path in [&sheet, &large] {
                let caption =
                    super::super::file_references::caption(&path.canonicalize().unwrap()).unwrap();
                assert!(message.contains(&caption), "{message}");
            }

            let mut content = vec![json!({"type":"text","text":message})];
            content.extend(images.iter().cloned());
            let history = json!({"role":"user","id":"omp-files","content":content});
            let restored = adapter.message_items(&history, "user");
            assert!(
                matches!(&restored[0].content, ItemContent::Text { text: shown, .. } if shown == &text),
                "{restored:?}"
            );
            let files = restored
                .iter()
                .filter_map(|item| item.content.attached_file())
                .collect::<Vec<_>>();
            let sheet = sheet.canonicalize().unwrap();
            assert_eq!(files, [sheet.to_str().unwrap()]);
            assert!(restored.iter().any(|item| matches!(&item.content,
                ItemContent::Image { path, reference: None, .. } if std::path::Path::new(path) == large.canonicalize().unwrap())));
            assert!(restored.iter().any(|item| matches!(&item.content,
                ItemContent::Image { reference: Some(restored), .. } if restored == &reference)));
        });
    }

    /// A prompt takes any number of stored images. Past those the image
    /// list captions, the rest go by their paths, each after the label the
    /// message names it by, and a replay restores each as that image.
    #[test]
    fn stored_images_past_the_list_go_by_path_and_keep_their_numbers() {
        crate::chat::attachment_assets::with_test_image(|first| {
            let mut attachments = vec![first];
            attachments.extend(
                (1..=super::super::image_references::MAX_IMAGE_LIST).map(|index| {
                    crate::chat::attachment_assets::test_image(&format!("image {index}"))
                }),
            );
            let text = attachments
                .iter()
                .map(|attachment| attachment.reference.as_ref().unwrap().token())
                .collect::<Vec<_>>()
                .join(" ");
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let sent = adapter
                .command(Command::Prompt {
                    text: text.clone(),
                    attachments: attachments.clone(),
                    mode: PromptMode::Send,
                })
                .unwrap();
            let request = &sent.writes[0];
            let images = request["images"].as_array().unwrap();
            assert_eq!(images.len(), super::super::image_references::MAX_IMAGE_LIST);
            let last = attachments.last().unwrap();
            let reference = last.reference.as_ref().unwrap();
            let message = request["message"].as_str().unwrap();
            let path = crate::chat::attachment_assets::resolve(last)
                .unwrap()
                .path
                .canonicalize()
                .unwrap();
            let caption =
                super::super::file_references::labeled_caption(Some(reference), &path).unwrap();
            assert!(caption.starts_with(&format!("{} Attached file", reference.token())));
            assert!(message.contains(&format!("\n{caption}\n")), "{message}");

            let mut content = vec![json!({"type":"text","text":message})];
            content.extend(images.iter().cloned());
            let history = json!({"role":"user","id":"omp-many","content":content});
            let restored = adapter.message_items(&history, "user");
            assert!(
                matches!(&restored[0].content, ItemContent::Text { text: shown, .. } if shown == &text),
                "{:?}",
                restored[0]
            );
            assert!(restored.iter().any(|item| matches!(&item.content,
                ItemContent::Image { path: shown, reference: Some(restored), description }
                    if restored == reference
                        && description == &reference.label()
                        && std::path::Path::new(shown) == path)));

            // A label whose receipt this device can't verify claims nothing.
            let forged = message.replace(
                &caption,
                &format!(
                    "[Image 999999] {}",
                    super::super::file_references::caption(&path).unwrap()
                ),
            );
            let mut content = vec![json!({"type":"text","text":forged})];
            content.extend(images.iter().cloned());
            let history = json!({"role":"user","id":"omp-forged","content":content});
            let restored = adapter.message_items(&history, "user");
            assert!(
                restored.iter().any(|item| matches!(&item.content,
                ItemContent::Image { path: shown, reference: None, description }
                    if shown.is_empty() && description.starts_with("Image 999999 is unavailable")))
            );
        });
    }

    #[test]
    fn referenced_image_array_mapping_restores_only_verified_retained_history() {
        crate::chat::attachment_assets::with_test_image(|first| {
            let second = crate::chat::attachment_assets::test_image("second.png");
            let display = tempfile::tempdir().unwrap();
            let mut hinted = first.clone();
            hinted.path = display.path().join(first.path.file_name().unwrap());
            std::fs::copy(&second.path, &hinted.path).unwrap();
            let first_ref = first.reference.as_ref().unwrap();
            let second_ref = second.reference.as_ref().unwrap();
            let text = format!(
                "Earlier [Image 77777] was dark; compare new {} between {} after",
                second_ref.token(),
                first_ref.token()
            );
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let submitted = adapter
                .command(Command::Prompt {
                    text: text.clone(),
                    attachments: vec![hinted, second.clone()],
                    mode: PromptMode::Send,
                })
                .unwrap();
            let request = &submitted.writes[0];
            let images = request["images"].as_array().unwrap();
            assert_eq!(images.len(), 2);
            assert_ne!(
                std::fs::read(&first.path).unwrap(),
                std::fs::read(&second.path).unwrap(),
                "image order fixture must contain different pixels"
            );
            assert_eq!(
                STANDARD
                    .decode(images[1]["data"].as_str().unwrap())
                    .unwrap(),
                std::fs::read(&first.path).unwrap()
            );
            assert_eq!(
                STANDARD
                    .decode(images[0]["data"].as_str().unwrap())
                    .unwrap(),
                std::fs::read(&second.path).unwrap()
            );
            let mut content = vec![json!({"type":"text","text":request["message"]})];
            content.extend(images.iter().cloned());
            let mut history = json!({"role":"user","id":"omp-images","content":content});
            let restored = adapter.message_items(&history, "user");
            assert!(
                matches!(&restored[0].content, ItemContent::Text { text: restored, .. } if restored == &text)
            );
            let identities = restored
                .iter()
                .filter_map(|item| match &item.content {
                    ItemContent::Image {
                        reference: Some(reference),
                        ..
                    } => Some(reference.id),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(identities, [second_ref.id, first_ref.id]);
            let message = request["message"].as_str().unwrap();
            assert!(
                !message.contains(&first_ref.device.to_string())
                    && !message.contains(&first_ref.sha256)
                    && !message.contains("<cagents"),
                "the model reads labels and paths, not bookkeeping"
            );
            // A transcript written with the old JSON list still restores.
            let mut legacy = history.clone();
            legacy["content"][0]["text"] = json!(format!(
                "{text}{}",
                super::super::image_references::legacy::image_list(&[
                    Some(second_ref.clone()),
                    Some(first_ref.clone())
                ])
                .unwrap()
            ));
            let legacy = adapter.message_items(&legacy, "user");
            assert!(
                matches!(&legacy[0].content, ItemContent::Text { text: restored, .. } if restored == &text)
            );
            assert!(
                matches!(&legacy[2].content, ItemContent::Image { reference: Some(r), .. } if r.id == first_ref.id)
            );
            let mut swapped = history.clone();
            let (a, b) = (
                format!("{}:", second_ref.token()),
                format!("{}:", first_ref.token()),
            );
            swapped["content"][0]["text"] =
                json!(message.replace(&a, "\0").replace(&b, &a).replace('\0', &b));
            assert_ne!(swapped["content"][0]["text"], json!(message));
            assert!(
                adapter
                    .message_items(&swapped, "user")
                    .iter()
                    .all(|item| !matches!(
                        &item.content,
                        ItemContent::Image {
                            reference: Some(_),
                            ..
                        }
                    )),
                "a label must name the pixels at its own position"
            );
            // The user's own text may contain the heading; only the last
            // one starts the list.
            let mut quoting = history.clone();
            let quoted = format!("Quote:\nImage inputs (in order):\n[Image 1]: /x.png\n{text}");
            quoting["content"][0]["text"] = json!(format!("{quoted}{}", &message[text.len()..]));
            let quoting = adapter.message_items(&quoting, "user");
            assert!(
                matches!(&quoting[0].content, ItemContent::Text { text: restored, .. } if restored == &quoted)
            );
            assert_eq!(
                quoting
                    .iter()
                    .filter(|item| matches!(
                        &item.content,
                        ItemContent::Image {
                            reference: Some(_),
                            ..
                        }
                    ))
                    .count(),
                2
            );
            history["content"][1]["data"] = json!(STANDARD.encode(b"different image"));
            let untrusted = adapter.message_items(&history, "user");
            assert!(
                matches!(&untrusted[0].content, ItemContent::Text { text: visible, .. } if visible.ends_with(&message[text.len()..]))
            );
            assert!(untrusted.iter().all(|item| !matches!(
                &item.content,
                ItemContent::Image {
                    reference: Some(_),
                    ..
                }
            )));
            history["content"] = json!(request["message"]);
            let unavailable = adapter.message_items(&history, "user");
            assert_eq!(
                unavailable.len(),
                1,
                "text-only provider history never manufactures image items"
            );
        });
    }

    #[test]
    fn branching_restores_the_selected_prompt_after_the_confirmed_session_reset() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("original".into()),
            ..Default::default()
        };
        assert!(
            adapter
                .command(Command::SetInterruptMode {
                    mode: "unknown".into()
                })
                .is_err()
        );
        let timing = adapter
            .command(Command::SetInterruptMode {
                mode: "wait".into(),
            })
            .unwrap();
        assert_eq!(timing.writes[0]["type"], "set_interrupt_mode");
        assert_eq!(timing.writes[0]["mode"], "wait");
        adapter.activity.start_turn();
        let prompt = |mode| Command::Prompt {
            text: "next".into(),
            attachments: Vec::new(),
            mode,
        };
        assert!(adapter.command(prompt(PromptMode::Send)).is_err());
        assert_eq!(
            adapter.command(prompt(PromptMode::Queue)).unwrap().writes[0]["type"],
            "follow_up"
        );
        assert!(
            adapter
                .command(Command::Branch {
                    id: Some("entry-exact".into())
                })
                .is_err()
        );
        adapter.activity.end_turn();
        let branch = adapter
            .command(Command::Branch {
                id: Some("entry-exact".into()),
            })
            .unwrap();
        assert_eq!(branch.writes[0]["entryId"], "entry-exact");
        let response = adapter.receive(json!({"type":"response","id":branch.writes[0]["id"],"command":"branch","success":true,"data":{"text":"Selected prompt"}})).unwrap();
        assert!(response.events.contains(&Event::Ready(false)));
        assert!(
            !response
                .events
                .iter()
                .any(|event| matches!(event, Event::Composer { .. }))
        );
        let state = adapter.receive(json!({"type":"response","id":response.writes[0]["id"],"command":"get_state","success":true,"data":{"sessionId":"branched","isStreaming":false,"interruptMode":"wait","queuedMessages":{"followUp":[]}}})).unwrap();
        let reset = state
            .events
            .iter()
            .position(|event| matches!(event, Event::Reset { .. }))
            .unwrap();
        let draft = state
            .events
            .iter()
            .position(
                |event| matches!(event, Event::Composer { text } if text == "Selected prompt"),
            )
            .unwrap();
        assert!(reset < draft);
        assert_eq!(adapter.session_id.as_deref(), Some("branched"));
        assert!(state.events.contains(&Event::InterruptMode("wait".into())));
    }

    /// `abort` spares a subagent run as a background job, and OMP's RPC has
    /// no command that stops one, so neither is offered.
    #[test]
    fn a_background_job_is_neither_stopped_by_abort_nor_stoppable_alone() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        adapter.activity.start_turn();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        assert_eq!(interrupt.writes[0]["type"], "abort");
        let started = adapter.receive(json!({"type":"subagent_lifecycle","payload":{"id":"child","status":"started","detached":true,"progress":{"id":"child","status":"running"}}})).unwrap();
        assert!(started.events.iter().any(|event| matches!(event, Event::Subagent { id, background: Some(true), .. } if id == "child")));
        assert!(
            adapter
                .command(Command::StopSubagent { id: "child".into() })
                .is_err()
        );
        let aborted = adapter.receive(json!({"type":"subagent_progress","payload":{"progress":{"id":"child","status":"aborted"}}})).unwrap();
        assert!(aborted.events.iter().any(|event| matches!(event, Event::Subagent { id, status: Some(ToolStatus::Stopped), .. } if id == "child")));
    }

    fn subagent_lifecycle(adapter: &mut Omp, id: &str, status: &str) -> Step {
        adapter
            .receive(json!({"type":"subagent_lifecycle","payload":{
                "id":id,"status":status,"detached":true
            }}))
            .unwrap()
    }

    fn request_subagent_roster(adapter: &mut Omp) -> Value {
        adapter
            .command(Command::Refresh)
            .unwrap()
            .writes
            .into_iter()
            .find(|request| request["type"] == "get_subagents")
            .expect("refresh requests the subagent roster")
    }

    fn subagent_roster(adapter: &mut Omp, request: Value, rows: Value) -> Step {
        adapter
            .receive(
                json!({"type":"response","id":request["id"],"command":"get_subagents",
                    "success":true,"data":{"subagents":rows}
                }),
            )
            .unwrap()
    }

    #[test]
    fn subagent_roster_preserves_live_completion_and_still_discovers_other_children() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let started = subagent_lifecycle(&mut adapter, "child", "started");
        child_history_response(&mut adapter, &started, &[], true);
        let request = request_subagent_roster(&mut adapter);
        let completed = subagent_lifecycle(&mut adapter, "child", "completed");
        assert!(completed.events.iter().any(|event| matches!(event,
            Event::Subagent { id, status: Some(ToolStatus::Succeeded), background: Some(true), .. }
                if id == "child"
        )));

        let roster = subagent_roster(
            &mut adapter,
            request,
            json!([
                {"id":"child","status":"running","description":"Old name","detached":false,
                 "progress":{"id":"child","status":"running"}},
                {"id":"child-other","status":"running","description":"Other child"}
            ]),
        );
        assert!(matches!(roster.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child-other"
        ));
        assert_eq!(roster.writes.len(), 1);
        assert_eq!(roster.writes[0]["subagentId"], "child-other");
        assert_eq!(adapter.child_finished, ["child"]);

        let restarted = subagent_lifecycle(&mut adapter, "child", "started");
        assert!(restarted.events.iter().any(|event| matches!(event,
            Event::Subagent { id, status: Some(ToolStatus::Running), .. } if id == "child"
        )));
        assert!(adapter.child_finished.is_empty());
    }

    #[test]
    fn subagent_roster_classifies_finished_children_before_admitting_rows_at_capacity() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        subagent_lifecycle(&mut adapter, "child", "started");
        let request = request_subagent_roster(&mut adapter);
        subagent_lifecycle(&mut adapter, "child", "completed");
        subagent_lifecycle(&mut adapter, "next-finished", "aborted");
        for index in 0..MAX_CHILDREN - 2 {
            subagent_lifecycle(&mut adapter, &format!("running-{index}"), "started");
        }
        assert_eq!(adapter.children.len(), MAX_CHILDREN);

        let roster = subagent_roster(
            &mut adapter,
            request,
            json!([
                {"id":"new","status":"running"},
                {"id":"child","status":"running"}
            ]),
        );
        assert!(matches!(roster.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
        ));
        assert_eq!(roster.writes.len(), 1);
        assert_eq!(roster.writes[0]["subagentId"], "new");
        assert_eq!(adapter.child_finished, ["next-finished"]);
        assert_eq!(adapter.children.len(), MAX_CHILDREN);
    }

    #[test]
    fn subagent_roster_keeps_completion_after_a_live_start_evicts_the_child() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        subagent_lifecycle(&mut adapter, "child", "started");
        for index in 0..MAX_CHILDREN - 1 {
            subagent_lifecycle(&mut adapter, &format!("running-{index}"), "started");
        }
        let request = request_subagent_roster(&mut adapter);
        subagent_lifecycle(&mut adapter, "child", "completed");
        subagent_lifecycle(&mut adapter, "new", "started");
        assert!(!adapter.children.contains_key("child"));
        assert_eq!(adapter.children.len(), MAX_CHILDREN);
        // This child can now be evicted to admit the stale row.
        subagent_lifecycle(&mut adapter, "running-0", "completed");

        let rows = json!([{"id":"child","status":"running"}]);
        let late = subagent_roster(&mut adapter, json!({"id":"previous"}), rows.clone());
        assert!(late.events.is_empty());
        let roster = subagent_roster(&mut adapter, request, rows.clone());
        assert!(roster.events.is_empty());
        assert!(roster.writes.is_empty());
        assert_eq!(adapter.child_finished, ["running-0"]);

        let request = request_subagent_roster(&mut adapter);
        let current = subagent_roster(&mut adapter, request, rows);
        assert!(matches!(current.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child"
        ));
    }

    #[test]
    fn subagent_roster_filters_finished_children_before_limiting_discovery() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let mut rows = Vec::new();
        for index in 0..MAX_CHILDREN {
            let id = format!("finished-{index}");
            subagent_lifecycle(&mut adapter, &id, "completed");
            rows.push(json!({"id":id,"status":"running"}));
        }
        rows.push(json!({"id":"new","status":"running"}));

        let request = request_subagent_roster(&mut adapter);
        let roster = subagent_roster(&mut adapter, request, Value::Array(rows));
        assert!(matches!(roster.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
        ));
        assert_eq!(roster.writes.len(), 1);
        assert_eq!(roster.writes[0]["subagentId"], "new");
    }

    #[test]
    fn subagent_roster_accepts_a_live_restart_before_the_reply() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        subagent_lifecycle(&mut adapter, "child", "started");
        let request = request_subagent_roster(&mut adapter);
        subagent_lifecycle(&mut adapter, "child", "completed");
        subagent_lifecycle(&mut adapter, "child", "started");

        let roster = subagent_roster(
            &mut adapter,
            request,
            json!([{"id":"child","status":"running"}]),
        );
        assert!(matches!(roster.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child"
        ));
    }

    #[test]
    fn subagent_roster_refreshes_when_too_many_children_finish_in_flight() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let request = request_subagent_roster(&mut adapter);
        for index in 0..=MAX_ROSTER_FINISHED {
            subagent_lifecycle(&mut adapter, &format!("finished-{index}"), "completed");
        }

        let roster = subagent_roster(
            &mut adapter,
            request,
            json!([{"id":"finished-0","status":"running"}]),
        );
        assert!(roster.events.is_empty());
        assert_eq!(roster.writes.len(), 1);
        let retry = &roster.writes[0];
        assert_eq!(retry["type"], "get_subagents");
        let current = subagent_roster(
            &mut adapter,
            retry.clone(),
            json!([{"id":"new","status":"running"}]),
        );
        assert!(matches!(current.events.as_slice(),
            [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
        ));
    }

    /// Agents of one type are told apart by their short description; the
    /// type names one only when it has none, and the task prompt never does.
    #[test]
    fn subagents_go_by_their_description_then_their_type() {
        for (payload, label) in [
            (
                json!({"id":"child","agent":"explore","description":" Map the parser\nin detail","task":"Long prompt","progress":{"id":"child","status":"running"}}),
                "Map the parser",
            ),
            (
                json!({"id":"child","agent":"explore","progress":{"id":"child","status":"running","description":"Read logs"}}),
                "Read logs",
            ),
            (
                json!({"id":"child","agent":"explore","description":" \n","task":"Long prompt","progress":{"id":"child","status":"running"}}),
                "explore",
            ),
        ] {
            let mut adapter = Omp {
                ready: true,
                ..Default::default()
            };
            let started = adapter
                .receive(json!({"type":"subagent_lifecycle","payload":payload}))
                .unwrap();
            assert!(
                started.events.iter().any(|event| matches!(event,
                    Event::Subagent { id, kind, .. } if id == "child" && kind == label)),
                "{payload}"
            );
        }
        // OMP's progress frames name the agent's type, and their progress
        // need not repeat the description, which then still names it.
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        adapter.receive(json!({"type":"subagent_lifecycle","payload":{"id":"child","agent":"explore","status":"started","description":"Map the parser","progress":{"id":"child","status":"running"}}})).unwrap();
        let progress = adapter.receive(json!({"type":"subagent_progress","payload":{"agent":"explore","task":"Long prompt","progress":{"id":"child","status":"running"}}})).unwrap();
        assert!(progress.events.iter().any(|event| matches!(event,
            Event::Subagent { id, kind, .. } if id == "child" && kind.is_empty())));
    }

    fn rpc_chunks(body: &[u8], chunk_size: usize) -> Vec<Value> {
        body.chunks(chunk_size)
            .enumerate()
            .map(|(index, data)| {
                json!({
                    "type": "rpc_chunk",
                    "chunkId": "rpc-1",
                    "index": index,
                    "count": body.len().div_ceil(chunk_size),
                    "byteLength": body.len(),
                    "data": STANDARD.encode(data),
                })
            })
            .collect()
    }

    #[test]
    fn oversized_optional_child_history_preserves_parent_control() {
        const PACKET: usize = 256;
        let mut adapter = Omp {
            ready: true,
            chunks: chunks::Reader::with_limits(2048, PACKET, 512),
            ..Default::default()
        };
        adapter.activity.start_turn();
        let metadata = adapter.receive(json!({"type":"subagent_lifecycle","payload":{"progress":{"id":"child","status":"running"},"task":"review"}})).unwrap();
        let request_id = metadata.writes[0]["id"].as_str().unwrap();
        let data = json!({"messages": [
            {"role": "assistant", "timestamp": 1, "content": "€".repeat(250)},
        ]});
        // Use the field order OMP writes, and split a UTF-8 character at a
        // chunk boundary so the prefix cannot be parsed as a whole string.
        let body = format!(
            r#"{{"type":"response","id":"{request_id}","command":"get_subagent_messages","success":true,"data":{data}}}"#
        );
        assert!(
            body.as_bytes()
                .chunks(PACKET)
                .any(|part| std::str::from_utf8(part).is_err())
        );
        let mut frames = rpc_chunks(body.as_bytes(), PACKET);
        let last = frames.pop().unwrap();
        for frame in frames {
            assert!(adapter.receive(frame).unwrap().events.is_empty());
            assert!(adapter.child_requests.contains_key(request_id));
        }
        let dropped = adapter.receive(last).unwrap();
        assert!(dropped.events.iter().any(|event| matches!(event,
            Event::Subagent { id, description, .. }
                if id == "child" && description.contains("exceeds the display limit")
        )));
        assert!(!adapter.child_requests.contains_key(request_id));
        let live = adapter.receive(json!({"type":"subagent_event","payload":{"id":"child","event":{"type":"message_end","message":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"still live"}]}}}})).unwrap();
        assert!(
            live.events
                .iter()
                .any(|event| matches!(event, Event::SubagentItem { id, .. } if id == "child"))
        );
        assert!(adapter.command(Command::Interrupt).is_ok());
    }

    #[test]
    fn required_history_larger_than_a_child_preview_completes_opening() {
        use crate::chat::runtime::history_test::HistoryHarness;

        const PACKET: usize = 256;
        let mut adapter = Omp {
            chunks: chunks::Reader::with_limits(2048, PACKET, 512),
            ..Default::default()
        };
        let page = adapter.history_page(None);
        let content = "Saved output\n".repeat(60);
        let response = json!({
            "type": "response", "command": "get_messages_page", "id": page["id"],
            "success": true, "data": {
                "messages": [{"role": "assistant", "timestamp": 1, "content": content}],
                "nextCursor": null,
            },
        });
        let mut history = HistoryHarness::default();
        for frame in rpc_chunks(&serde_json::to_vec(&response).unwrap(), PACKET) {
            history.apply_step(adapter.receive(frame).unwrap());
        }
        assert!(history.ready);
        assert!(history.items.iter().any(|item| matches!(
            &item.content, ItemContent::Text { text, .. } if text == &content
        )));
    }

    #[test]
    fn child_partial_replaces_overlapping_history_and_preserves_configured_auto() {
        let mut adapter = Omp::default();
        let metadata = adapter.receive(json!({"type":"subagent_progress","payload":{"progress":{"id":"child","status":"running"}}})).unwrap();
        let live = json!({"type":"message_update","assistantMessageEvent":{"partial":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello world"}]},"type":"text_delta","contentIndex":0,"delta":" world"}});
        adapter
            .receive(json!({"type":"subagent_event","payload":{"id":"child","event":live}}))
            .unwrap();
        let hydrated = adapter.receive(json!({"type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages","success":true,"data":{"messages":[{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello world"}]}]}})).unwrap();
        assert!(
            !hydrated
                .events
                .iter()
                .any(|event| matches!(event, Event::SubagentTextDelta { .. }))
        );
        let items: Vec<_> = hydrated
            .events
            .iter()
            .filter_map(|event| match event {
                Event::SubagentItem { item, .. } => Some(item),
                _ => None,
            })
            .collect();
        assert!(
            matches!(items.as_slice(), [Item { content: ItemContent::Text { text, .. }, .. }] if text == "hello world")
        );
        let thinking = adapter
            .receive(
                json!({"type":"thinking_level_changed","thinkingLevel":"low","configured":"auto"}),
            )
            .unwrap();
        assert!(thinking.events.iter().any(
            |event| matches!(event, Event::Models { reasoning:Some(level), .. } if level == "auto")
        ));
    }

    fn child_failure_notices(step: &Step) -> Vec<(&str, &str)> {
        assert!(
            !step
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
        step.events
            .iter()
            .filter_map(|event| match event {
                Event::SubagentItem { id, item } => {
                    assert_eq!(id, "child");
                    chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                        .map(|reason| (item.id.as_str(), reason))
                }
                _ => None,
            })
            .collect()
    }

    fn child_reply(timestamp: u64, stop_reason: &str, reason: &str) -> Value {
        json!({
            "role":"assistant","timestamp":timestamp,"content":[],
            "stopReason":stop_reason,"errorMessage":reason
        })
    }

    fn child_frame(adapter: &mut Omp, event: Value) -> Step {
        adapter
            .receive(json!({"type":"subagent_event","payload":{"id":"child","event":event}}))
            .unwrap()
    }

    #[test]
    fn child_history_keeps_only_the_last_failure_of_each_failed_exchange() {
        let mut adapter = Omp::default();
        let metadata = adapter
            .receive(json!({"type":"subagent_progress","payload":{
                "progress":{"id":"child","status":"failed"}
            }}))
            .unwrap();
        let hydrated = adapter
            .receive(json!({
                "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
                "success":true,"data":{"messages":[
                    {"role":"user","timestamp":1,"content":"First request"},
                    child_reply(2,"error","Retried"),
                    child_reply(3,"error","First failure"),
                    {"role":"user","timestamp":4,"content":"Second request"},
                    child_reply(5,"error","Recovered"),
                    child_reply(6,"stop",""),
                    {"role":"user","timestamp":7,"content":"Third request"},
                    child_reply(8,"error","API quota exhausted")
                ]}
            }))
            .unwrap();
        assert_eq!(
            child_failure_notices(&hydrated),
            [
                ("assistant:3:provider-error", "First failure"),
                ("assistant:8:provider-error", "API quota exhausted"),
            ]
        );
    }

    #[test]
    fn live_child_errors_wait_for_terminal_end_and_share_history_identity() {
        let mut adapter = Omp::default();
        let metadata = adapter
            .receive(json!({"type":"subagent_progress","payload":{
                "progress":{"id":"child","status":"running"}
            }}))
            .unwrap();
        let retried = child_reply(1, "error", "Transient failure");
        let failed = child_reply(2, "error", "API quota exhausted");
        for event in [
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":retried}),
            json!({"type":"agent_end","isTerminal":false,"messages":[retried]}),
        ] {
            assert!(child_failure_notices(&child_frame(&mut adapter, event)).is_empty());
        }
        let hydrated = adapter
            .receive(json!({
                "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
                "success":true,"data":{"messages":[retried]}
            }))
            .unwrap();
        assert!(child_failure_notices(&hydrated).is_empty());
        assert!(
            child_failure_notices(&child_frame(
                &mut adapter,
                json!({"type":"message_end","message":failed})
            ))
            .is_empty()
        );
        let terminal = child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[failed]}),
        );
        assert_eq!(
            child_failure_notices(&terminal),
            [("assistant:2:provider-error", "API quota exhausted"),]
        );
        let mut reopened = Omp::default();
        let metadata = reopened
            .receive(json!({"type":"subagent_progress","payload":{
                "progress":{"id":"child","status":"failed"}
            }}))
            .unwrap();
        let restored = reopened
            .receive(json!({
                "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
                "success":true,"data":{"messages":[failed]}
            }))
            .unwrap();
        assert_eq!(
            child_failure_notices(&restored),
            child_failure_notices(&terminal)
        );

        for event in [
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":child_reply(3,"error","Recovered")}),
            json!({"type":"message_end","message":child_reply(4,"stop","")}),
            json!({"type":"agent_end"}),
        ] {
            assert!(child_failure_notices(&child_frame(&mut adapter, event)).is_empty());
        }
    }

    #[test]
    fn terminal_child_frame_can_settle_an_error_known_only_from_running_history() {
        let mut adapter = Omp::default();
        let metadata = adapter
            .receive(json!({"type":"subagent_progress","payload":{
                "progress":{"id":"child","status":"running"}
            }}))
            .unwrap();
        let hydrated = adapter
            .receive(json!({
                "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
                "success":true,"data":{"messages":[child_reply(1,"error","API quota exhausted")]}
            }))
            .unwrap();
        assert!(child_failure_notices(&hydrated).is_empty());
        let terminal = child_frame(&mut adapter, json!({"type":"agent_end","messages":[]}));
        assert_eq!(
            child_failure_notices(&terminal),
            [("assistant:1:provider-error", "API quota exhausted"),]
        );
        let repeated = child_frame(&mut adapter, json!({"type":"agent_end","messages":[]}));
        assert!(child_failure_notices(&repeated).is_empty());
    }

    fn child_progress(adapter: &mut Omp, status: &str) -> Step {
        adapter
            .receive(json!({"type":"subagent_progress","payload":{
                "progress":{"id":"child","status":status}
            }}))
            .unwrap()
    }

    fn child_failed(adapter: &mut Omp) -> Step {
        adapter
            .receive(
                json!({"type":"subagent_lifecycle","payload":{"id":"child","status":"failed"}}),
            )
            .unwrap()
    }

    fn child_history_response(
        adapter: &mut Omp,
        request: &Step,
        messages: &[Value],
        success: bool,
    ) -> Step {
        adapter
            .receive(json!({
                "type":"response","id":request.writes[0]["id"],"command":"get_subagent_messages",
                "success":success,"data":{"messages":messages}
            }))
            .unwrap()
    }

    #[test]
    fn buffered_child_failure_at_the_saved_reply_timestamp_stays_superseded() {
        for saw_message_end in [false, true] {
            let mut adapter = Omp::default();
            let requested = child_progress(&mut adapter, "running");
            let failed = child_reply(3, "error", "Recovered failure");
            let mut succeeded = child_reply(3, "stop", "");
            succeeded["content"] = json!([{"type":"text","text":"Recovered reply"}]);
            if saw_message_end {
                child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
            }
            child_frame(
                &mut adapter,
                json!({"type":"agent_end","messages":[failed]}),
            );
            child_failed(&mut adapter);
            let hydrated =
                child_history_response(&mut adapter, &requested, &[failed, succeeded], true);
            assert!(child_failure_notices(&hydrated).is_empty());
            assert!(hydrated.events.iter().any(|event| matches!(event,
                Event::SubagentItem { item: Item { content: ItemContent::Text { text, .. }, .. }, .. }
                    if text == "Recovered reply"
            )));
        }
    }

    #[test]
    fn child_history_overlap_leaves_an_identical_unfinished_message_live() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        let message = json!({"role":"assistant","timestamp":123,"content":[{"type":"text","text":"Same reply"}]});
        child_frame(
            &mut adapter,
            json!({"type":"message_end","message":message}),
        );
        child_frame(
            &mut adapter,
            json!({"type":"message_start","message":{"role":"assistant","timestamp":123}}),
        );
        child_frame(
            &mut adapter,
            json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta",
                "contentIndex":0,"delta":"Same reply","partial":message}}),
        );
        let hydrated = child_history_response(
            &mut adapter,
            &requested,
            std::slice::from_ref(&message),
            true,
        );
        let end = child_frame(
            &mut adapter,
            json!({"type":"message_end","message":message}),
        );
        let ids: Vec<_> = hydrated
            .events
            .iter()
            .chain(&end.events)
            .filter_map(|event| match event {
                Event::SubagentItem { item, .. } => Some(item.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            [
                "assistant:123:0",
                "assistant:123:occurrence:2:0",
                "assistant:123:occurrence:2:0"
            ]
        );
    }

    #[test]
    fn late_child_end_reuses_saved_reply_without_hiding_a_distinct_completion() {
        use crate::chat::runtime::history_test::HistoryHarness;

        for with_start in [false, true] {
            for same_completion in [false, true] {
                let mut adapter = Omp::default();
                let mut transcript = HistoryHarness::default();
                let requested = child_progress(&mut adapter, "running");
                transcript.apply(requested.events.clone());
                let saved = json!({"role":"assistant","timestamp":123,"completedAt":124,
                    "stopReason":"stop","content":[{"type":"thinking","thinking":"Check the file"},
                        {"type":"text","text":"The records match."}]});
                let mut earlier = saved.clone();
                earlier["completedAt"] = 123.into();
                earlier["content"][1]["text"] = "The records match the copy.".into();
                if with_start {
                    let start = child_frame(
                        &mut adapter,
                        json!({"type":"message_start","message":{
                            "role":"assistant","timestamp":123,"content":[]
                        }}),
                    );
                    assert!(start.events.is_empty());
                }
                let update = |adapter: &mut Omp, prefix: &str| {
                    child_frame(
                        adapter,
                        json!({"type":"message_update","assistantMessageEvent":{
                            "partial":{"role":"assistant","timestamp":123,
                                "content":[{"type":"thinking","thinking":"Check the file"},
                                    {"type":"text","text":prefix}]}
                        }}),
                    )
                };
                assert!(update(&mut adapter, "The records").events.is_empty());
                transcript.apply_step(child_history_response(
                    &mut adapter,
                    &requested,
                    &[earlier, saved.clone()],
                    true,
                ));
                assert!(matches!(
                    &transcript.snapshot.subagents[0].items[3].content,
                    ItemContent::Text { text, .. } if text == "The records match."
                ));
                assert!(update(&mut adapter, "The records match").events.is_empty());
                let mut end = saved;
                if !same_completion {
                    end["completedAt"] = 125.into();
                }
                transcript.apply_step(child_frame(
                    &mut adapter,
                    json!({"type":"message_end","message":end}),
                ));
                let rows: Vec<_> = transcript.snapshot.subagents[0]
                    .items
                    .iter()
                    .map(|item| item.id.as_str())
                    .collect();
                let mut expected = vec![
                    "assistant:123:0",
                    "assistant:123:1",
                    "assistant:123:occurrence:2:0",
                    "assistant:123:occurrence:2:1",
                ];
                if !same_completion {
                    expected.extend([
                        "assistant:123:occurrence:3:0",
                        "assistant:123:occurrence:3:1",
                    ]);
                }
                assert_eq!(rows, expected);
            }
        }
    }

    #[test]
    fn late_child_end_and_summary_do_not_restore_an_old_failure() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        let mut failed = child_reply(123, "error", "Earlier request failed");
        failed["content"] = json!([{"type":"text","text":"Reading records"}]);
        let succeeded = json!({"role":"assistant","timestamp":124,"stopReason":"stop",
            "content":[{"type":"text","text":"Read the records successfully."}]});
        let partial = json!({"role":"assistant","timestamp":123,
            "content":[{"type":"text","text":"Reading"}]});
        child_frame(
            &mut adapter,
            json!({"type":"message_update","assistantMessageEvent":{"partial":partial}}),
        );
        let hydrated =
            child_history_response(&mut adapter, &requested, &[failed.clone(), succeeded], true);
        assert!(child_failure_notices(&hydrated).is_empty());
        let end = child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
        assert!(end.events.is_empty());
        let summary = child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[failed]}),
        );
        assert!(summary.events.is_empty());
    }

    #[test]
    fn child_history_reuses_keys_for_content_seen_before_metadata() {
        let mut adapter = Omp::default();
        let mut message = child_reply(123, "error", "API quota exhausted");
        message["provider"] = "anthropic".into();
        message["responseId"] = "msg_early".into();
        message["content"] = json!([{"type":"text","text":"Early reply"}]);
        let start = json!({"role":"assistant","timestamp":123,"provider":"anthropic","content":[]});
        child_frame(
            &mut adapter,
            json!({"type":"message_start","message":start}),
        );
        let mut partial = start;
        partial["content"] = message["content"].clone();
        let update = child_frame(
            &mut adapter,
            json!({"type":"message_update","assistantMessageEvent":{"partial":partial}}),
        );
        let live = child_frame(
            &mut adapter,
            json!({"type":"message_end","message":message}),
        );
        assert_eq!(update.events, live.events);
        let terminal = child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[message]}),
        );
        assert_eq!(
            child_failure_notices(&terminal),
            [("assistant:123:provider-error", "API quota exhausted")]
        );
        let requested = child_progress(&mut adapter, "failed");
        let saved = child_history_response(&mut adapter, &requested, &[message], true);
        assert_eq!([live.events, terminal.events].concat(), saved.events);
    }

    #[test]
    fn child_history_overlap_keeps_a_distinct_completed_response_with_equal_text() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        let saved = json!({"role":"assistant","timestamp":123,"responseId":"msg_saved",
            "content":[{"type":"text","text":"Same reply"}],"stopReason":"stop"});
        let mut live = saved.clone();
        live["responseId"] = "msg_live".into();
        child_frame(&mut adapter, json!({"type":"message_end","message":live}));
        let hydrated = child_history_response(&mut adapter, &requested, &[saved], true);
        let ids: Vec<_> = hydrated
            .events
            .iter()
            .filter_map(|event| match event {
                Event::SubagentItem { item, .. } => Some(item.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["assistant:123:0", "assistant:123:occurrence:2:0"]);
    }

    #[test]
    fn replayed_child_end_closes_a_message_started_before_metadata() {
        let mut adapter = Omp::default();
        let start = json!({"role":"assistant","timestamp":123,"content":[]});
        child_frame(
            &mut adapter,
            json!({"type":"message_start","message":start}),
        );
        let requested = child_progress(&mut adapter, "running");
        let first = json!({"role":"assistant","timestamp":123,"stopReason":"stop",
            "content":[{"type":"text","text":"First reply"}]});
        child_frame(&mut adapter, json!({"type":"message_end","message":first}));
        child_history_response(&mut adapter, &requested, &[first], true);

        let next = child_frame(
            &mut adapter,
            json!({"type":"message_end","message":{"role":"assistant","timestamp":123,
                "content":[{"type":"text","text":"Second reply"}]}}),
        );
        assert!(
            matches!(next.events.as_slice(), [Event::SubagentItem { item, .. }]
            if item.id == "assistant:123:occurrence:2:0")
        );
    }

    #[test]
    fn child_summary_without_a_row_leaves_the_next_occurrence_available() {
        let mut adapter = Omp::default();
        let summary = child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[child_reply(123, "stop", "")]}),
        );
        assert!(summary.events.is_empty());

        let mut failed = child_reply(123, "error", "API quota exhausted");
        failed["content"] = json!([{"type":"text","text":"Failed reply"}]);
        let live = child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
        let terminal = child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[failed]}),
        );
        assert_eq!(
            child_failure_notices(&terminal),
            [("assistant:123:provider-error", "API quota exhausted")]
        );
        let requested = child_progress(&mut adapter, "failed");
        let saved = child_history_response(&mut adapter, &requested, &[failed], true);
        assert_eq!([live.events, terminal.events].concat(), saved.events);
    }

    #[test]
    fn summary_only_child_failures_reuse_active_keys_and_distinguish_completed_responses() {
        let mut adapter = Omp::default();
        let start = json!({"role":"assistant","timestamp":123,"content":[]});
        child_frame(
            &mut adapter,
            json!({"type":"message_start","message":start}),
        );
        for (response_id, expected) in [
            ("msg_first", "assistant:123:provider-error"),
            ("msg_second", "assistant:123:occurrence:2:provider-error"),
        ] {
            let mut failed = child_reply(123, "error", "API quota exhausted");
            failed["responseId"] = response_id.into();
            let terminal = json!({"type":"agent_end","messages":[failed]});
            let step = child_frame(&mut adapter, terminal.clone());
            assert_eq!(
                child_failure_notices(&step),
                [(expected, "API quota exhausted")]
            );
            assert!(child_frame(&mut adapter, terminal).events.is_empty());
        }
    }

    fn child_retry_cannot_start(adapter: &mut Omp, failed: &Value) {
        for event in [
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":failed}),
            json!({"type":"agent_end","isTerminal":false,"messages":[failed]}),
            json!({"type":"auto_retry_end","success":false,"attempt":1,"finalError":"Retry continuation failed locally"}),
        ] {
            assert!(child_failure_notices(&child_frame(adapter, event)).is_empty());
        }
    }

    #[test]
    fn failed_child_settles_a_retry_without_a_second_agent_end() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        child_history_response(&mut adapter, &requested, &[], true);
        let failed = child_reply(1, "error", "API quota exhausted");
        child_retry_cannot_start(&mut adapter, &failed);
        assert_eq!(
            child_failure_notices(&child_progress(&mut adapter, "failed")),
            [("assistant:1:provider-error", "API quota exhausted")]
        );
        assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
    }

    #[test]
    fn failed_child_settles_once_after_history_and_buffered_events() {
        let failed = child_reply(1, "error", "API quota exhausted");
        for messages in [None, Some(&[][..]), Some(std::slice::from_ref(&failed))] {
            let mut adapter = Omp::default();
            let requested = child_progress(&mut adapter, "running");
            child_retry_cannot_start(&mut adapter, &failed);
            assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
            let hydrated = child_history_response(
                &mut adapter,
                &requested,
                messages.unwrap_or_default(),
                messages.is_some(),
            );
            assert_eq!(
                child_failure_notices(&hydrated),
                [("assistant:1:provider-error", "API quota exhausted")]
            );
        }
    }

    #[test]
    fn terminal_child_statuses_preserve_a_full_content_buffer_until_history_arrives() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        for timestamp in 2..130 {
            child_frame(
                &mut adapter,
                json!({"type":"message_end","message":child_reply(timestamp,"stop","")}),
            );
        }
        child_progress(&mut adapter, "failed");
        child_failed(&mut adapter);

        let saved = json!({"role":"user","timestamp":1,"content":"Earlier saved prompt"});
        let hydrated = child_history_response(&mut adapter, &requested, &[saved], true);
        assert!(hydrated.events.iter().any(|event| matches!(
            event,
            Event::SubagentItem { item: Item { content: ItemContent::Text { text, .. }, .. }, .. }
                if text == "Earlier saved prompt"
        )));
    }

    #[test]
    fn child_retry_success_supersedes_a_failure_from_history_or_buffered_events() {
        let failed = child_reply(1, "error", "Transient failure");
        let succeeded = child_reply(2, "stop", "");
        for success_in_history in [true, false] {
            let mut adapter = Omp::default();
            let requested = child_progress(&mut adapter, "running");
            child_retry_cannot_start(&mut adapter, &failed);
            if !success_in_history {
                child_frame(&mut adapter, json!({"type":"agent_start"}));
                child_frame(
                    &mut adapter,
                    json!({"type":"message_end","message":succeeded}),
                );
            }
            // A failed child status can also follow a successful reply, for
            // example if the worker exits without the required result.
            assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
            let mut messages = vec![failed.clone()];
            if success_in_history {
                messages.push(succeeded.clone());
            }
            let hydrated = child_history_response(&mut adapter, &requested, &messages, true);
            assert!(child_failure_notices(&hydrated).is_empty());
        }
    }

    #[test]
    fn child_restart_during_hydration_keeps_the_preceding_runs_failure() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        let first_prompt = json!({"role":"user","timestamp":1,"content":"First request"});
        let failed = child_reply(2, "error", "API quota exhausted");
        child_retry_cannot_start(&mut adapter, &failed);
        assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
        child_progress(&mut adapter, "running");
        child_frame(
            &mut adapter,
            json!({"type":"message_end","message":{"role":"user","timestamp":3,"content":"Continue"}}),
        );
        child_frame(
            &mut adapter,
            json!({"type":"message_end","message":child_reply(4,"stop","")}),
        );
        let hydrated = child_history_response(&mut adapter, &requested, &[first_prompt], true);
        assert_eq!(
            child_failure_notices(&hydrated),
            [("assistant:2:provider-error", "API quota exhausted")]
        );
    }

    #[test]
    fn stopped_child_history_keeps_its_saved_failure() {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "aborted");
        let failed = child_reply(1, "error", "API quota exhausted");
        let hydrated = child_history_response(&mut adapter, &requested, &[failed], true);
        assert_eq!(
            child_failure_notices(&hydrated),
            [("assistant:1:provider-error", "API quota exhausted")]
        );
    }

    // Reduced from a real OMP 18.2.9 rpc-ui Muse capture. This build ACKs
    // ordinary prompts and emits agent_end, but never emits prompt_result.
    fn captured_legacy_run(
        acknowledge: bool,
        stop_reason: &str,
    ) -> (Omp, crate::model::RunId, Value) {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("01a131b1-7d42-7126-9a3c-e19d00316562".into()),
            ..Omp::default()
        };
        adapter.usage.cost_microusd = Some(0);
        let run = crate::model::RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Reply exactly: smoke test complete. Do not use tools.".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        if acknowledge {
            adapter
                .receive(json!({
                    "id":prompt.writes[0]["id"],"type":"response","command":"prompt","success":true
                }))
                .unwrap();
        }
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let message = json!({
            "role":"assistant","timestamp":1791835092020u64,
            "content":[{"type":"text","text":"smoke test complete"}],
            "usage":{"input":22426,"output":25,"cost":{"total":0.0022476}},
            "stopReason":stop_reason
        });
        let step = adapter
            .receive(json!({"type":"message_end","message":message}))
            .unwrap();
        assert!(step.events.iter().any(|event| matches!(event,
            Event::Item(Item { content: ItemContent::Text { text, thinking:false, .. }, .. })
                if text == "smoke test complete")));
        assert_eq!(
            step.events.contains(&Event::Execution {
                run,
                event: crate::agent_execution::ProviderEvent::Scope,
            }),
            acknowledge
        );
        (adapter, run, message)
    }

    #[test]
    fn captured_legacy_terminal_turn_finishes_after_its_idle_probe_without_prompt_result() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for (stop_reason, outcome) in [
            ("stop", Kind::Succeeded),
            ("aborted", Kind::Cancelled),
            ("error", Kind::Failed),
        ] {
            let (mut adapter, run, message) = captured_legacy_run(true, stop_reason);
            let end = adapter
                .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
                .unwrap();
            assert!(end.events.iter().any(|event| matches!(event,
                Event::Execution { run: actual, event:ProviderEvent::Settled } if *actual == run)));
            assert!(end.events.iter().any(|event| matches!(event,
                Event::Usage(usage) if usage.input_tokens == 22426 && usage.output_tokens == 25)));
            assert!(!end.events.iter().any(|event| matches!(
                event,
                Event::Execution {
                    event: ProviderEvent::Finished { .. },
                    ..
                }
            )));
            let probe = end
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            let stale = adapter
                .receive(
                    json!({"type":"response","id":"old","command":"get_state","success":true,
                "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
                )
                .unwrap();
            assert!(stale.events.is_empty());
            let finished = adapter
                .receive(
                    json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
                "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
                )
                .unwrap();
            assert!(finished.events.iter().any(|event| matches!(event,
                Event::Execution { run:actual, event:ProviderEvent::Finished { outcome:actual_outcome } }
                    if *actual == run && *actual_outcome == outcome)));
            assert!(adapter.execution.is_none());
        }
    }

    #[test]
    fn correlated_modern_result_wins_over_pending_legacy_probe() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for (status, outcome) in [("aborted", Kind::Cancelled), ("error", Kind::Failed)] {
            let (mut adapter, run, message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            let end = adapter
                .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
                .unwrap();
            let probe = end
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            let modern = adapter
                .receive(json!({"type":"prompt_result","id":request,"status":status}))
                .unwrap();
            assert!(modern.events.iter().any(|event| matches!(event,
                Event::Execution { run: actual, event:ProviderEvent::Finished { outcome: actual_outcome } }
                    if *actual == run && *actual_outcome == outcome)));
            let idle = adapter
                .receive(
                    json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
                "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
                )
                .unwrap();
            assert!(!idle.events.iter().any(|event| matches!(
                event,
                Event::Execution {
                    event: ProviderEvent::Finished { .. },
                    ..
                }
            )));
        }
    }

    #[test]
    fn modern_idle_probe_waits_for_the_correlated_cost_cap_result() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let initial_probe = adapter.request("get_state");
        let mut initial_state = state_reply(&initial_probe, "session");
        initial_state["data"]["isSettled"] = true.into();
        adapter.receive(initial_state).unwrap();
        let run = crate::model::RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/run-with-image-steer".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","id":request,"command":"prompt","success":true}))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        // OMP can run a tool after a stop, then refuse the next model request
        // at the cost cap without emitting another assistant message.
        let message = json!({"role":"assistant","timestamp":1,"stopReason":"stop","content":[
            {"type":"text","text":"I'll check."},
            {"type":"toolCall","id":"read-1","name":"read","arguments":{"path":"README.md"}}
        ]});
        adapter
            .receive(json!({"type":"message_end","messageId":"assistant-1","message":message}))
            .unwrap();
        let end = adapter
            .receive(
                json!({"type":"agent_end","isTerminal":true,"yielded":true,"messages":[message]}),
            )
            .unwrap();
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        // An extension's image steer can still be preparing outside the session
        // queue while RPC waits for it before writing the prompt's result.
        let mut state = state_reply(probe, "session");
        state["data"]["isSettled"] = true.into();
        let idle = adapter.receive(state).unwrap();
        let finished = |step: &Step| {
            step.events
                .iter()
                .filter_map(|event| match event {
                    Event::Execution {
                        run,
                        event: ProviderEvent::Finished { outcome },
                    } => Some((*run, *outcome)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(finished(&idle).is_empty());
        assert_eq!(
            adapter.execution.as_ref().map(|execution| execution.run),
            Some(run)
        );

        let reason = "Cost cap reached: the next model request was not sent.";
        let receipt = json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
            "sessionSettled":false,"error":{"code":"cost_cap","message":reason,"retryable":false}});
        let result = adapter.receive(receipt.clone()).unwrap();
        assert_eq!(finished(&result), [(run, Kind::Failed)]);
        assert!(
            result
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { message, .. } if message == reason))
        );
        assert!(adapter.execution.is_none());
        assert!(finished(&adapter.receive(receipt).unwrap()).is_empty());
    }

    #[test]
    fn terminal_run_usage_adds_current_run_once_to_prior_totals() {
        let (mut adapter, _, message) = captured_legacy_run(true, "stop");
        let before = chat::Usage {
            input_tokens: 100,
            output_tokens: 200,
            cost_microusd: Some(300),
            ..chat::Usage::default()
        };
        adapter.execution.as_mut().unwrap().usage_before = before.clone();
        adapter.usage = before;
        let second =
            json!({"role":"assistant","usage":{"input":50,"output":10,"cost":{"total":0.0001}}});
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message,second]}))
            .unwrap();
        assert!(end.events.iter().any(|event| matches!(event,
            Event::Usage(usage) if usage.input_tokens == 22576 && usage.output_tokens == 235 && usage.cost_microusd == Some(2647))));
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let later = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[second]}))
            .unwrap();
        assert!(
            !later
                .events
                .iter()
                .any(|event| matches!(event, Event::Usage(_)))
        );
        assert_eq!(adapter.usage.input_tokens, 22576);
        assert_eq!(adapter.usage.output_tokens, 235);
        assert_eq!(adapter.usage.cost_microusd, Some(2647));
    }

    #[test]
    fn legacy_model_work_without_a_result_releases_on_exact_idle() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};

        for (acknowledge_before_start, stop_reason, stop, expected) in [
            (true, "stop", false, Kind::Succeeded),
            (false, "stop", false, Kind::Succeeded),
            (false, "error", false, Kind::Failed),
            (true, "toolUse", true, Kind::Cancelled),
            (true, "toolUse", false, Kind::Interrupted),
            (true, "", false, Kind::Interrupted),
        ] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            let prompt = || Command::Prompt {
                text: "Run the review".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            let run = RunId::new();
            let send = adapter.command_for_run(run, prompt()).unwrap();
            let ack = json!({"type":"response","id":send.writes[0]["id"],
                "command":"prompt","success":true});
            if acknowledge_before_start {
                adapter.receive(ack.clone()).unwrap();
            }
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            if !acknowledge_before_start {
                adapter.receive(ack).unwrap();
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
            let answer = adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"assistant","timestamp":1,"stopReason":stop_reason,"content":[]
                }}))
                .unwrap();
            assert_eq!(
                answer.events.contains(&Event::Execution {
                    run,
                    event: ProviderEvent::Scope,
                }),
                acknowledge_before_start
            );
            if stop {
                let interrupt = adapter.command(Command::Interrupt).unwrap();
                assert_eq!(interrupt.writes[0]["type"], "abort");
            }
            let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert!(ended.events.contains(&Event::TurnSettled));
            assert_eq!(
                ended.execution_without_usage,
                (!acknowledge_before_start).then_some(run)
            );
            let ended_probe = ended
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();

            // v18.2.x supplies a status-less receipt only for the later
            // local-only command. The receipt cannot finish this run.
            let local = adapter
                .command(Command::Slash {
                    command: "/local-extension".into(),
                })
                .unwrap();
            let local_id = &local.writes[0]["id"];
            adapter
                .receive(json!({"type":"response","id":local_id,
                    "command":"prompt","success":true}))
                .unwrap();
            let consumed = adapter
                .receive(json!({"type":"prompt_result","id":local_id,"agentInvoked":false}))
                .unwrap();
            assert!(!consumed.events.iter().any(|event| matches!(
                event,
                Event::Execution { .. } | Event::TurnFinished { .. }
            )));
            let current_probe = consumed
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            assert!(
                adapter
                    .receive(state_reply(ended_probe, "session"))
                    .unwrap()
                    .events
                    .is_empty()
            );
            assert!(adapter.command_for_run(RunId::new(), prompt()).is_err());

            let idle = adapter
                .receive(state_reply(current_probe, "session"))
                .unwrap();
            assert!(idle.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Finished { outcome: expected },
            }));
            // Every outcome reaches the conversation, an unknown one too.
            assert_eq!(
                idle.events
                    .iter()
                    .filter_map(|event| match event {
                        Event::TurnFinished { outcome, .. } => Some(*outcome),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                [expected]
            );
            assert!(adapter.command_for_run(RunId::new(), prompt()).is_ok());
        }
    }

    #[test]
    fn continuing_or_newer_turns_cannot_complete_a_legacy_terminal_probe() {
        use crate::agent_execution::ProviderEvent;
        for continuing in [json!({"isTerminal":false}), json!({"willContinue":true})] {
            let (mut adapter, _, message) = captured_legacy_run(true, "stop");
            let mut frame = continuing;
            frame["type"] = "agent_end".into();
            frame["messages"] = json!([message]);
            let step = adapter.receive(frame).unwrap();
            assert!(!step.events.iter().any(|event| matches!(
                event,
                Event::Execution {
                    event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                    ..
                }
            )));
            assert!(adapter.execution.as_ref().unwrap().observing());
            let resumed = adapter.receive(json!({"type":"agent_start"})).unwrap();
            assert!(!resumed.events.contains(&Event::TurnStarted));
            assert!(!resumed.events.contains(&Event::TurnStartConfirmed));
        }
        let (mut adapter, _, message) = captured_legacy_run(true, "stop");
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let newer = adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(newer.events.contains(&Event::TurnStartConfirmed));
        let stale = adapter
            .receive(
                json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
            "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
            )
            .unwrap();
        assert!(!stale.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
        // The old outcome remains available, but finishing it requires a new
        // idle reply obtained after the newer turn's terminal boundary.
        let later = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        let fresh = later
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let finished = adapter
            .receive(
                json!({"type":"response","id":fresh["id"],"command":"get_state","success":true,
            "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
            )
            .unwrap();
        assert!(finished.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished {
                    outcome: crate::notifications::Kind::Succeeded
                },
                ..
            }
        )));
    }

    #[test]
    fn legacy_probe_requires_explicit_idle() {
        use crate::agent_execution::ProviderEvent;
        for state in [
            json!({"isStreaming":false}),
            json!({"isCompacting":false}),
            json!({"isStreaming":true,"isCompacting":false}),
            json!({"isStreaming":false,"isCompacting":true}),
        ] {
            let (mut adapter, _, message) = captured_legacy_run(true, "stop");
            let end = adapter
                .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
                .unwrap();
            let probe = end
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            let mut state = state;
            state["sessionId"] = adapter.session_id.clone().into();
            let reply = adapter.receive(json!({"type":"response","id":probe["id"],"command":"get_state","success":true,"data":state})).unwrap();
            assert!(!reply.events.iter().any(|event| matches!(
                event,
                Event::Execution {
                    event: ProviderEvent::Finished { .. },
                    ..
                }
            )));
        }
    }

    #[test]
    fn legacy_probe_ignores_idle_sample_from_before_maintenance() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let session = adapter.session_id.clone().unwrap();
        adapter
            .receive(json!({"type":"auto_compaction_start"}))
            .unwrap();
        assert!(adapter.compacting());
        let stale = adapter.receive(state_reply(probe, &session)).unwrap();
        assert!(adapter.activity.is_busy() && adapter.execution.is_some());
        assert!(
            adapter.compacting(),
            "a stale idle sample ends no compaction"
        );
        assert!(!stale.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            } | Event::Status { busy: false, .. }
        )));

        let compacted = adapter
            .receive(json!({"type":"auto_compaction_end"}))
            .unwrap();
        assert!(!adapter.compacting());
        let probe = compacted
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let idle = adapter.receive(state_reply(probe, &session)).unwrap();
        assert!(idle.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: Kind::Succeeded } }
                if *actual == run)));
        assert!(adapter.execution.is_none());
    }

    #[test]
    fn legacy_statusless_consumed_prompt_is_correlated_and_finishes_once() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, _) = captured_legacy_run(true, "stop");
        let request = adapter.execution.as_ref().unwrap().request.clone();
        let unrelated = adapter
            .receive(json!({"type":"prompt_result","id":"old","agentInvoked":false}))
            .unwrap();
        assert!(!unrelated.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
        let result = adapter
            .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
            .unwrap();
        assert!(result.events.iter().any(|event| matches!(event,
            Event::Execution { run:actual, event:ProviderEvent::Finished { outcome:Kind::Succeeded } } if *actual == run)));
        let duplicate = adapter
            .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
            .unwrap();
        assert!(!duplicate.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
    }

    #[test]
    fn accepted_prompt_finishes_only_from_its_correlated_prompt_result() {
        use crate::agent_execution::ProviderEvent;
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let run = crate::model::RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "owned prompt".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let old_end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(
            !old_end
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. }))
        );
        adapter
            .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        for pause in [
            json!({"type":"agent_end","isTerminal":false}),
            json!({"type":"agent_end","isTerminal":false,"yielded":false}),
        ] {
            let intermediate = adapter.receive(pause).unwrap();
            assert!(!intermediate.events.iter().any(|event| matches!(
                event,
                Event::Execution {
                    event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                    ..
                }
            )));
        }
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(end.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event: ProviderEvent::Settled } if *actual == run)));
        assert!(!end.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            } | Event::TurnFinished { .. }
        )));
        let unrelated = adapter
            .receive(
                json!({"type":"prompt_result","id":"old","status":"completed","agentInvoked":true}),
            )
            .unwrap();
        assert!(
            !unrelated
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. }))
        );
        let result = adapter
            .receive(
                json!({"type":"prompt_result","id":request,"status":"aborted","agentInvoked":true}),
            )
            .unwrap();
        assert!(result.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: crate::notifications::Kind::Cancelled } } if *actual == run)));
        assert!(result.events.iter().any(|event| matches!(
            event,
            Event::TurnFinished {
                outcome: crate::notifications::Kind::Cancelled,
                ..
            }
        )));
        assert!(adapter.execution.is_none());
        let next = crate::model::RunId::new();
        adapter
            .command_for_run(
                next,
                Command::Prompt {
                    text: "next prompt".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let late = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(
            !late
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. } | Event::TurnFinished { .. }))
        );
        assert_eq!(adapter.execution.as_ref().unwrap().run, next);
        assert!(!adapter.execution.as_ref().unwrap().settled());
    }

    #[test]
    fn exact_result_and_terminal_boundary_publish_one_outcome_in_either_order() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for result_first in [false, true] {
            let (mut adapter, run, mut message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            let result = json!({"type":"prompt_result","id":request,"agentInvoked":true,
                "status":"error","error":{"message":"Cost cap reached"}});
            let different_result = json!({"type":"prompt_result","id":request,"agentInvoked":true,
                "status":"aborted","error":{"message":"Different result"}});
            message["stopReason"] = "error".into();
            message["errorMessage"] = "The next model call exceeded its cost cap".into();
            let assistant = json!({"type":"message_end","message":message});
            let end = json!({"type":"agent_end","isTerminal":true,"messages":[message]});
            let frames = if result_first {
                let reply = json!({"type":"response","command":"prompt","id":request,
                    "success":false,"error":"Different reply"});
                vec![
                    result.clone(),
                    result,
                    different_result,
                    reply,
                    json!({"type":"agent_start"}),
                    assistant,
                    end.clone(),
                    end,
                ]
            } else {
                vec![
                    assistant,
                    end.clone(),
                    end,
                    result.clone(),
                    result,
                    different_result,
                ]
            };
            let key = format!("omp-request:{request}");
            let mut events = Vec::new();
            for frame in frames {
                let before_end = result_first && frame["type"] != "agent_end";
                let step = adapter.receive(frame).unwrap();
                if before_end {
                    assert!(adapter.activity.is_busy());
                    assert!(!step.events.iter().any(|event| matches!(
                        event,
                        Event::TurnStarted
                            | Event::TurnStartConfirmed
                            | Event::TurnSettled
                            | Event::TurnFinished { .. }
                            | Event::Error { .. }
                            | Event::Execution {
                                event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                                ..
                            }
                    )));
                }
                events.extend(step.events);
            }
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        Event::Execution {
                            run,
                            event: ProviderEvent::Finished { outcome },
                        } => Some((*run, *outcome)),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                [(run, Kind::Failed)]
            );
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        Event::TurnFinished { key, outcome } => Some((key.as_deref(), *outcome)),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                [(Some(key.as_str()), Kind::Failed)]
            );
            let usage = events.iter().position(|event| matches!(
                event,
                Event::Usage(usage) if usage.input_tokens == 22426 && usage.output_tokens == 25
            )).expect("the terminal frame supplies the run's usage");
            let settled = events.iter().position(|event| matches!(
                event,
                Event::Execution { run: actual, event: ProviderEvent::Settled } if *actual == run
            )).expect("the result summary is frozen once");
            assert!(usage < settled);
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        Event::Error { message, .. } => Some(message.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                ["The next model call exceeded its cost cap"]
            );
            assert!(!adapter.activity.is_busy());
        }
    }

    #[test]
    fn a_direct_prompt_reserves_admission_until_its_exact_disposition() {
        for terminal in ["refusal", "consumed", "result"] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            let prompt = || Command::Prompt {
                text: "One message".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            let sent = adapter.command(prompt()).unwrap();
            assert!(sent.events.contains(&Event::Status {
                busy: true,
                detail: "Working".into(),
            }));
            let id = &sent.writes[0]["id"];
            let probe = adapter.request("get_state");
            for frame in [
                state_reply(&probe, "session"),
                json!({"type":"response","command":"prompt","id":"older","success":false}),
                json!({"type":"response","command":"prompt","id":id}),
                abort_reply(&adapter.command(Command::Interrupt).unwrap().writes[0]),
            ] {
                let step = adapter.receive(frame).unwrap();
                assert!(
                    !step
                        .events
                        .iter()
                        .any(|event| matches!(event, Event::Status { busy: false, .. }))
                );
                assert!(adapter.command(prompt()).is_err());
            }
            let frame = match terminal {
                "refusal" => json!({"type":"response","command":"prompt","id":id,"success":false}),
                "consumed" => json!({"type":"response","command":"prompt","id":id,"success":true,
                    "data":{"agentInvoked":false}}),
                _ => json!({"type":"prompt_result","id":id,"status":"completed"}),
            };
            let finished = adapter.receive(frame).unwrap();
            assert!(finished.events.contains(&Event::Status {
                busy: false,
                detail: "Ready".into(),
            }));
            assert!(adapter.command(prompt()).is_ok());
        }
    }

    #[test]
    fn a_direct_prompt_hands_admission_to_the_started_parent_in_either_order() {
        for ack_first in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let prompt = || Command::Prompt {
                text: "One message".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            let sent = adapter.command(prompt()).unwrap();
            let ack = json!({"type":"response","command":"prompt","id":sent.writes[0]["id"],
                "success":true});
            let start = json!({"type":"agent_start"});
            let sequence = if ack_first {
                [ack, start]
            } else {
                [start, ack]
            };
            for frame in sequence {
                adapter.receive(frame).unwrap();
                assert!(adapter.command(prompt()).is_err());
            }
            assert!(adapter.direct_prompt.is_none());
            adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert!(adapter.command(prompt()).is_ok());
        }
    }

    #[test]
    fn only_an_exact_unaccepted_prompt_can_report_a_refusal_for_recovery() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "The person's request".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let sent = adapter.command(prompt()).unwrap();
        let id = sent.writes[0]["id"].as_str().unwrap();
        assert!(
            matches!(sent.prompt_acknowledgement, Some(PromptAcknowledgement::Pending(ref request)) if request == id)
        );
        for frame in [
            json!({"type":"agent_start"}),
            json!({"type":"response","command":"prompt","id":"earlier","success":false}),
        ] {
            assert!(
                adapter
                    .receive(frame)
                    .unwrap()
                    .prompt_acknowledgement
                    .is_none()
            );
        }
        let refusal = json!({"type":"response","command":"prompt","id":id,"success":false,"error":"Another turn is running."});
        let refused = adapter.receive(refusal.clone()).unwrap();
        assert!(
            matches!(refused.prompt_acknowledgement, Some(PromptAcknowledgement::Settled { request, result: Err(error) })
            if request == id && error == "Oh My Pi refused the prompt. Another turn is running.")
        );
        assert!(adapter.activity.is_busy(), "the other turn is still active");

        adapter.receive(json!({"type":"agent_end"})).unwrap();
        let sent = adapter.command(prompt()).unwrap();
        let next = sent.writes[0]["id"].as_str().unwrap();
        assert!(
            adapter
                .receive(refusal)
                .unwrap()
                .prompt_acknowledgement
                .is_none()
        );
        let accepted = adapter
            .receive(json!({"type":"response","command":"prompt","id":next,"success":true}))
            .unwrap();
        assert!(
            matches!(accepted.prompt_acknowledgement, Some(PromptAcknowledgement::Settled { request, result: Ok(()) }) if request == next)
        );
        let failed_turn = json!({"type":"prompt_result","id":next,"agentInvoked":false,"status":"error","error":{"message":"Later failure"}});
        assert!(
            adapter
                .receive(failed_turn)
                .unwrap()
                .prompt_acknowledgement
                .is_none()
        );
    }

    #[test]
    fn exact_acceptance_cannot_reuse_an_unscoped_start_that_has_already_ended() {
        let prompt = || Command::Prompt {
            text: "One message".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        for legacy_stop in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            let sent = adapter.command(prompt()).unwrap();
            let ack = json!({"type":"response","command":"prompt","id":sent.writes[0]["id"],
                "success":true});
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            let terminal = if legacy_stop {
                adapter
                    .receive(json!({"type":"agent_end","isTerminal":false}))
                    .unwrap();
                let stop = adapter.command(Command::Interrupt).unwrap();
                let probe = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
                state_reply(&probe.writes[0], "session")
            } else {
                json!({"type":"agent_end"})
            };
            let retired = adapter.receive(terminal).unwrap();
            assert!(retired.events.contains(&Event::TurnSettled));
            let accepted = adapter.receive(ack).unwrap();
            for step in [retired, accepted] {
                assert!(
                    !step
                        .events
                        .iter()
                        .any(|event| matches!(event, Event::Status { busy: false, .. }))
                );
            }
            assert!(adapter.command(prompt()).is_err());
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert!(adapter.command(prompt()).is_ok());
        }
    }

    #[test]
    fn legacy_direct_prompt_recovers_after_an_exact_post_ack_idle_sample() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};

        for managed in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            let prompt = || Command::Prompt {
                text: "One message".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            let run = managed.then(RunId::new);
            let sent = if let Some(run) = run {
                adapter.command_for_run(run, prompt()).unwrap()
            } else {
                adapter.command(prompt()).unwrap()
            };
            let id = &sent.writes[0]["id"];
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"assistant","timestamp":1,"stopReason":"stop","content":[]
                }}))
                .unwrap();
            let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
            let pre_ack = ended
                .writes
                .iter()
                .find(|request| request["type"] == "get_state")
                .unwrap();
            let ack = json!({"type":"response","command":"prompt","id":id,"success":true});
            let accepted = adapter.receive(ack.clone()).unwrap();
            let [post_ack] = accepted.writes.as_slice() else {
                panic!("expected the exact acknowledgment to request one idle sample");
            };
            assert_eq!(post_ack["type"], "get_state");
            assert!(adapter.receive(ack).unwrap().writes.is_empty());
            assert!(adapter.command(prompt()).is_err());
            assert!(
                adapter
                    .receive(state_reply(pre_ack, "session"))
                    .unwrap()
                    .events
                    .is_empty()
            );

            let ready = adapter.receive(state_reply(post_ack, "session")).unwrap();
            assert!(ready.events.contains(&Event::Status {
                busy: false,
                detail: "Ready".into(),
            }));
            assert!(!ready.events.contains(&Event::TurnSettled));
            // The reply came before the acknowledgment that would tie it to
            // a managed prompt, so that turn ends without a known outcome.
            assert_eq!(
                ready
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        Event::TurnFinished { outcome, .. } => Some(*outcome),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                run.map(|_| Kind::Interrupted)
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                ready.events.iter().find_map(|event| match event {
                    Event::Execution {
                        run,
                        event: ProviderEvent::Finished { outcome },
                    } => Some((*run, *outcome)),
                    _ => None,
                }),
                run.map(|run| (run, Kind::Interrupted))
            );
            if managed {
                assert!(adapter.command_for_run(RunId::new(), prompt()).is_ok());
            } else {
                assert!(adapter.command(prompt()).is_ok());
            }
        }
    }

    #[test]
    fn stopping_a_pending_slash_command_holds_managed_sends_for_its_receipt() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            async_slash_commands: Some(HashMap::from([(
                "slow-extension".to_owned(),
                AsyncSlashCommand::Extension,
            )])),
            ..Omp::default()
        };
        let prompt = |text: &str| Command::Prompt {
            text: text.into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let run = RunId::new();
        let send = adapter
            .command_for_run(run, prompt("/slow-extension"))
            .unwrap();
        let id = &send.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let stopped = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();

        assert!(stopped.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Cancelled
            },
        }));
        assert!(matches!(
            &stopped.execution_capture,
            Some(ExecutionCapture::Discard { run: actual, .. }) if *actual == run
        ));
        assert!(!adapter.activity.is_busy());
        assert!(
            adapter
                .command_for_run(RunId::new(), prompt("Next"))
                .is_err()
        );

        adapter
            .receive(json!({"type":"prompt_result","id":id,"agentInvoked":false}))
            .unwrap();
        assert!(
            adapter
                .command_for_run(RunId::new(), prompt("Next"))
                .is_ok()
        );
    }

    #[test]
    fn stop_releases_an_acknowledged_prompt_that_never_started() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for started_during_abort in [false, true] {
            let (mut adapter, run, prompt) = managed_test_prompt();
            adapter
                .receive(json!({"type":"response","command":"prompt",
                    "id":prompt.writes[0]["id"],"success":true}))
                .unwrap();
            let interrupt = adapter.command(Command::Interrupt).unwrap();
            let abort = &interrupt.writes[0];
            assert!(adapter.activity.is_busy());
            if started_during_abort {
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
            let unrelated = adapter
                .receive(abort_reply(&json!({"id":"other"})))
                .unwrap();
            assert!(unrelated.events.is_empty());

            let stopped = adapter.receive(abort_reply(abort)).unwrap();
            assert_eq!(adapter.activity.is_busy(), started_during_abort);
            assert_eq!(
                stopped.execution_without_usage,
                (!started_during_abort).then_some(run)
            );
            assert_eq!(
                stopped.events.contains(&Event::Execution {
                    run,
                    event: ProviderEvent::Finished {
                        outcome: Kind::Cancelled
                    },
                }),
                !started_during_abort
            );
            assert_eq!(
                stopped.events.contains(&Event::Status {
                    busy: false,
                    detail: "Ready".into(),
                }),
                !started_during_abort
            );
            assert!(
                adapter
                    .receive(abort_reply(abort))
                    .unwrap()
                    .events
                    .is_empty()
            );
        }
    }

    #[test]
    fn switching_conversations_preserves_a_finished_legacy_run() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};

        for (frozen, modern, expected) in [
            (false, false, Kind::Interrupted),
            (true, true, Kind::Interrupted),
            (true, false, Kind::Succeeded),
        ] {
            let (mut adapter, run, message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            let result = json!({"type":"prompt_result","id":request,"status":"completed"});
            if frozen {
                adapter
                    .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
                    .unwrap();
                // A new loop invalidates the old run's idle probe.
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            } else {
                adapter.receive(result.clone()).unwrap();
            }

            let state = adapter.request("get_state");
            let mut response = state_reply(&state, "different-conversation");
            if modern {
                response["data"]["isSettled"] = true.into();
            }
            let switched = adapter.receive(response).unwrap();
            assert!(matches!(
                &switched.events[..2],
                [
                    Event::Execution {
                        run: actual,
                        event: ProviderEvent::Finished { outcome }
                    },
                    Event::Reset { .. }
                ] if *actual == run && *outcome == expected
            ));
            assert!(
                !switched
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. } | Event::TurnFinished { .. }))
            );
            assert_eq!(
                adapter.session_id.as_deref(),
                Some("different-conversation")
            );
            let page = switched
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_messages_page")
                .unwrap();
            adapter
                .receive(page_reply(page, "New history", None))
                .unwrap();
            let next = crate::model::RunId::new();
            adapter
                .command_for_run(
                    next,
                    Command::Prompt {
                        text: "Continue in the new conversation".into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            let late = adapter.receive(result).unwrap();
            assert!(
                !late
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Execution { .. }))
            );
            let refused = adapter
                .receive(json!({"type":"response","id":request,"command":"prompt",
                    "success":false,"error":"A refusal from the old conversation"}))
                .unwrap();
            assert!(refused.events.is_empty());
            assert!(refused.writes.is_empty());
            assert_eq!(adapter.execution.as_ref().unwrap().run, next);
        }
    }

    #[test]
    fn newer_interactive_turn_finishes_while_older_managed_result_is_pending() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.as_ref().unwrap().request.clone();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","timestamp":2,"stopReason":"stop",
                "content":[{"type":"text","text":"New conversation reply"}]
            }}))
            .unwrap();
        let newer = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(newer.events.contains(&Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        }));
        assert!(adapter.execution.as_ref().is_some_and(|old| old.run == run));

        let older = adapter
            .receive(json!({"type":"prompt_result","id":request,
                "status":"aborted","agentInvoked":true}))
            .unwrap();
        assert!(older.suppress_current_notification);
        assert!(older.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: Kind::Cancelled } }
                if *actual == run)));
    }

    #[test]
    fn failed_assistant_message_keeps_provider_error_reason() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("01a131b1-7d42-7126-9a3c-e19d00316562".into()),
            ..Omp::default()
        };
        let prompt = adapter
            .command(Command::Prompt {
                text: "Hello".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            })
            .unwrap();
        let message = json!({
            "role":"assistant","timestamp":1,"content":[],
            "stopReason":"error","errorMessage":"API quota exhausted"
        });
        let frames = [
            json!({"type":"response","command":"prompt","id":prompt.writes[0]["id"],"success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":message}),
            json!({"type":"agent_end","isTerminal":true,"messages":[message]}),
        ];
        let mut events = Vec::new();
        for (index, frame) in frames.into_iter().enumerate() {
            let step = adapter.receive(frame).unwrap();
            if index < 3 {
                assert!(
                    !step
                        .events
                        .iter()
                        .any(|event| matches!(event, Event::Error { .. })),
                    "an intermediate reply must not surface a terminal error: {step:#?}"
                );
            }
            events.extend(step.events);
        }
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::TurnFinished {
                    outcome: crate::notifications::Kind::Failed,
                    ..
                }
            )),
            "the turn must have failed: {events:#?}"
        );
        assert!(
            events.iter().any(|event| matches!(event,
                Event::Error { message, fatal: false } if message == "API quota exhausted")),
            "provider reason was discarded: {events:#?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Error { .. }))
                .count(),
            1
        );
        let mut snapshot = chat::Snapshot {
            ready: true,
            ..Default::default()
        };
        chat::runtime::project_events_for_test(&mut snapshot, events);
        assert_eq!(snapshot.error.as_deref(), Some("API quota exhausted"));
        assert!(snapshot.ready);
        assert!(!snapshot.busy);
        let duplicate = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(
            !duplicate
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
    }

    fn correlated_failure_events(
        adapter: &mut Omp,
        reason: Option<&str>,
        result_before_end: bool,
    ) -> Vec<Event> {
        let prompt = adapter
            .command_for_run(
                crate::model::RunId::new(),
                Command::Prompt {
                    text: "Hello".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let mut message = json!({
            "role":"assistant","timestamp":1,"content":[],"stopReason":"error"
        });
        if let Some(reason) = reason {
            message["errorMessage"] = reason.into();
        }
        let mut events = prompt.events;
        for frame in [
            json!({"type":"response","command":"prompt","id":request,"success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":message}),
        ] {
            let step = adapter.receive(frame).unwrap();
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. })),
                "an intermediate reply must not report an error: {step:#?}"
            );
            events.extend(step.events);
        }
        let end = json!({"type":"agent_end","isTerminal":true,"messages":[message]});
        let result = json!({
            "type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Different prompt result reason"}
        });
        let terminal_frames = if result_before_end {
            [result, end]
        } else {
            [end, result]
        };
        for frame in terminal_frames {
            if frame["type"] == "prompt_result" {
                assert!(
                    adapter.execution.is_some(),
                    "the correlated result path must be live"
                );
            }
            events.extend(adapter.receive(frame).unwrap().events);
        }
        assert!(adapter.execution.is_none());
        events
    }

    #[test]
    fn correlated_terminal_error_snapshot_contains_provider_reason_once() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let prompt = adapter
            .command_for_run(
                crate::model::RunId::new(),
                Command::Prompt {
                    text: "Hello".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let message = json!({
            "role":"assistant","timestamp":1,"content":[],
            "stopReason":"error","errorMessage":"API quota exhausted"
        });
        let mut events = prompt.events;
        for frame in [
            json!({"type":"response","command":"prompt","id":request,"success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":message}),
            json!({"type":"agent_end","isTerminal":true,"messages":[message]}),
            json!({
                "type":"prompt_result","id":request,"status":"error",
                "error":{"message":"Different prompt result reason"}
            }),
        ] {
            events.extend(adapter.receive(frame).unwrap().events);
        }
        let mut snapshot = chat::Snapshot {
            ready: true,
            ..Default::default()
        };
        chat::runtime::project_events_for_test(&mut snapshot, events);

        let occurrences = snapshot
            .items
            .iter()
            .map(|item| {
                serde_json::to_string(&item.content)
                    .unwrap()
                    .matches("API quota exhausted")
                    .count()
            })
            .sum::<usize>()
            + snapshot
                .error
                .as_deref()
                .unwrap_or_default()
                .matches("API quota exhausted")
                .count();
        assert_eq!(
            occurrences, 1,
            "the provider reason must occur once across transcript items and snapshot.error: items={:?}, error={:?}",
            snapshot.items, snapshot.error
        );
        assert_eq!(snapshot.error.as_deref(), Some("API quota exhausted"));
        assert!(snapshot.items.is_empty());
        assert!(snapshot.ready);
        assert!(!snapshot.busy);
    }

    #[test]
    fn correlated_terminal_error_preserves_the_assistant_reason_once() {
        for result_before_end in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            // Reusing the adapter also verifies that the report record resets
            // for a later turn rather than suppressing its provider error.
            for reason in ["API quota exhausted", "Next turn provider reason"] {
                let events =
                    correlated_failure_events(&mut adapter, Some(reason), result_before_end);
                let errors = events
                    .iter()
                    .filter_map(|event| match event {
                        Event::Error { message, .. } => Some(message.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    errors,
                    vec![reason],
                    "the provider reason must be reported exactly once"
                );
                let mut snapshot = chat::Snapshot {
                    ready: true,
                    ..Default::default()
                };
                chat::runtime::project_events_for_test(&mut snapshot, events);
                assert_eq!(snapshot.error.as_deref(), Some(reason));
                assert!(!snapshot.busy);
            }
        }
    }

    #[test]
    fn correlated_failure_without_assistant_reason_keeps_prompt_result_error() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        // Start with a reported assistant error to check that its text cannot
        // leak into later turns whose explanation is only in prompt_result.
        correlated_failure_events(&mut adapter, Some("Previous turn reason"), false);
        for result_before_end in [false, true] {
            for reason in [None, Some(""), Some(" \n ")] {
                let events = correlated_failure_events(&mut adapter, reason, result_before_end);
                let errors = events
                    .iter()
                    .filter_map(|event| match event {
                        Event::Error { message, .. } => Some(message.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(errors, vec!["Different prompt result reason"]);
                let mut snapshot = chat::Snapshot {
                    ready: true,
                    ..Default::default()
                };
                chat::runtime::project_events_for_test(&mut snapshot, events);
                assert_eq!(
                    snapshot.error.as_deref(),
                    Some("Different prompt result reason")
                );
            }
        }
    }

    type Notice = (
        crate::notifications::Evidence,
        crate::notifications::Content,
    );

    struct ManagedReplay {
        snapshot: chat::Snapshot,
        runs: Vec<(RunId, State, ResultSummary)>,
        notices: Vec<Notice>,
    }

    fn replay_managed_frames(
        adapter: &mut Omp,
        prompt: Step,
        frames: impl IntoIterator<Item = Value>,
    ) -> ManagedReplay {
        replay_managed_steps(
            prompt,
            frames
                .into_iter()
                .map(|frame| adapter.receive(frame).unwrap()),
        )
    }

    fn replay_managed_steps(
        prompt: Step,
        decoded: impl IntoIterator<Item = Step>,
    ) -> ManagedReplay {
        let (replay, outcome) = replay_prompt_steps(Command::Refresh, prompt, decoded);
        outcome.unwrap();
        replay
    }

    fn replay_prompt_steps(
        send_prompt: Command,
        prompt: Step,
        decoded: impl IntoIterator<Item = Step>,
    ) -> (ManagedReplay, Result<(), crate::chat::runtime::Rejection>) {
        use crate::{
            agent_execution::Update as RunUpdate,
            chat::runtime::{Handle, Update, preflight},
            model::LaunchRecipe,
        };

        struct Replay {
            steps: VecDeque<Step>,
            started: Option<crossbeam_channel::Sender<()>>,
        }
        impl Adapter for Replay {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Default::default()
                })
            }

            fn command(&mut self, command: Command) -> Result<Step, String> {
                match command {
                    Command::Refresh | Command::Prompt { .. } => {
                        if let Some(started) = self.started.take() {
                            started.send(()).unwrap();
                        }
                        self.steps
                            .pop_front()
                            .ok_or("fixture steps exhausted".into())
                    }
                    Command::Interrupt if self.steps.is_empty() => Ok(Step {
                        events: vec![Event::Status {
                            busy: false,
                            detail: "Fixture stopped".into(),
                        }],
                        ..Default::default()
                    }),
                    _ => Err("Unexpected fixture command".into()),
                }
            }

            fn receive(&mut self, _: Value) -> Result<Step, String> {
                Err("The decoded fixture has no provider writes".into())
            }
        }

        let mut steps = VecDeque::from([prompt]);
        steps.extend(decoded);
        steps.iter_mut().for_each(|step| step.writes.clear());
        let count = steps.len();

        let directory = crate::test_fixture::tempdir().unwrap();
        let spec = ProcessSpec::from(&LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        });
        let (started, first_command) = crossbeam_channel::bounded(1);
        let mut replay = Replay {
            steps,
            started: Some(started),
        };
        let mut initial = replay.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let (send, receive) = crossbeam_channel::unbounded();
        let (send_notice, receive_notices) = crossbeam_channel::unbounded();
        let handle = Handle::start(
            spec,
            Box::new(replay),
            initial,
            store,
            None,
            move |update| match update {
                Update::Execution {
                    run,
                    update: RunUpdate::Finished { state, result },
                } => {
                    let _ = send.send((run, state, result));
                }
                Update::AttentionContext {
                    evidence,
                    content: Some(content),
                } => {
                    let _ = send_notice.send((evidence, content));
                }
                _ => {}
            },
        )
        .unwrap();
        handle.check_update_readiness().unwrap();
        let outcome = std::thread::scope(|scope| {
            let prompt = scope.spawn(|| handle.try_command(send_prompt));
            first_command
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap();
            // An interactive send waits for its receipt while the actor
            // processes the provider frames represented by Refresh here.
            for _ in 1..count {
                handle.command(Command::Refresh).unwrap();
            }
            prompt.join().unwrap()
        });
        let snapshot = handle.snapshot(None).unwrap();
        handle.close().unwrap();

        (
            ManagedReplay {
                snapshot,
                runs: receive.try_iter().collect(),
                notices: receive_notices.try_iter().collect(),
            },
            outcome,
        )
    }

    fn start_extension_run() -> (Omp, RunId, Step) {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        adapter
            .receive(json!({"type":"available_commands_update",
            "commands":[{"name":"wait-for-extension","source":"extension"}]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/wait-for-extension".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        (adapter, run, prompt)
    }

    #[test]
    fn modern_extension_result_without_an_observed_turn_discards_conversation_usage() {
        let (mut adapter, run, prompt) = start_extension_run();
        let request = &prompt.writes[0]["id"];
        let frames = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"response","command":"get_session_stats","success":true,
                "data":{"tokens":{"input":31,"output":17},"cost":0.001}}),
            json!({"type":"prompt_result","id":request,"status":"aborted","agentInvoked":true}),
        ];

        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        assert_eq!(updates, [(run, State::Cancelled, ResultSummary::default())]);
        assert_eq!(snapshot.usage.input_tokens, 31);
        assert_eq!(snapshot.usage.output_tokens, 17);
    }

    #[test]
    fn local_only_acknowledgement_and_refusal_discard_an_independent_turn() {
        const REFUSAL: &str = "Extension command refused";
        for (response, state, diagnostic) in [
            (
                json!({"success":true,"data":{"agentInvoked":false}}),
                State::Succeeded,
                None,
            ),
            (
                json!({"success":false,"error":REFUSAL}),
                State::Failed,
                Some(REFUSAL.into()),
            ),
        ] {
            let (mut adapter, run, prompt) = start_extension_run();
            let request = &prompt.writes[0]["id"];
            let answer = json!({"role":"assistant","timestamp":1,"stopReason":"error",
                "errorMessage":"Independent turn failed",
                "content":[{"type":"text","text":"Independent reply"}],
                "usage":{"input":31,"output":17}});
            let mut steps: Vec<_> = [
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":answer}),
                json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
            ]
            .into_iter()
            .map(|frame| adapter.receive(frame).unwrap())
            .collect();
            let mut response = response;
            response["type"] = "response".into();
            response["id"] = request.clone();
            response["command"] = "prompt".into();
            let receipt = adapter.receive(response).unwrap();
            assert!(
                !receipt
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { key: Some(_), .. }))
            );
            steps.push(receipt);

            let ManagedReplay {
                snapshot,
                runs: updates,
                ..
            } = replay_managed_steps(prompt, steps);
            assert_eq!(
                updates,
                [(
                    run,
                    state,
                    ResultSummary {
                        diagnostic,
                        ..ResultSummary::default()
                    }
                )]
            );
            assert_eq!(snapshot.usage.input_tokens, 31);
            assert_eq!(snapshot.usage.output_tokens, 17);
            assert!(snapshot.items.iter().any(|item| matches!(&item.content,
                ItemContent::Text { text, .. } if text == "Independent reply"
            )));
        }
    }

    #[test]
    fn independent_omp_reply_and_session_usage_stay_out_of_the_extension_receipt() {
        let (mut adapter, run, prompt) = start_extension_run();
        let request = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Independent reply"}],
            "usage":{"input":31,"output":17,"cost":{"total":0.001}}});
        let receipt = json!({"type":"prompt_result","id":request,"agentInvoked":false});
        let frames = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
            json!({"type":"response","command":"get_session_stats","success":true,
                "data":{"tokens":{"input":31,"output":17},"cost":0.001}}),
            receipt.clone(),
            receipt,
        ];
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!((*finished_run, *state), (run, State::Succeeded));
        assert_eq!(result, &ResultSummary::default());
        assert_eq!(snapshot.usage.input_tokens, 31);
        assert_eq!(snapshot.usage.output_tokens, 17);
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Independent reply"
        )));
    }

    #[test]
    fn modern_extension_receipt_keeps_reply_and_usage_and_reports_failures_once() {
        for (status, stop_reason, expected) in [
            ("completed", "stop", State::Succeeded),
            ("error", "error", State::Failed),
        ] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            adapter
                .receive(json!({"type":"available_commands_update",
                "commands":[{"name":"review","source":"extension"}]}))
                .unwrap();
            let run = RunId::new();
            let prompt = adapter
                .command_for_run(
                    run,
                    Command::Prompt {
                        text: "/review change".into(),
                        attachments: Vec::new(),
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            let request = &prompt.writes[0]["id"];
            let answer = json!({"role":"assistant","timestamp":1,"stopReason":stop_reason,
                "errorMessage":"Model failed", "content":[{"type":"text","text":"Review reply"}],
                "usage":{"input":31,"output":17}});
            let frames = [
                json!({"type":"agent_start"}),
                json!({"type":"response","id":request,"command":"prompt","success":true}),
                json!({"type":"message_end","message":answer}),
                json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
            ];
            let mut steps: Vec<_> = frames
                .into_iter()
                .map(|frame| adapter.receive(frame).unwrap())
                .collect();
            let mut receipt = json!({"type":"prompt_result","id":request,"status":status,
                "agentInvoked":true});
            if expected == State::Failed {
                receipt["error"] = json!({"message":"Model failed"});
            }
            let receipt = adapter.receive(receipt).unwrap();
            assert!(
                !receipt
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. }))
            );
            steps.push(receipt);
            let ManagedReplay {
                snapshot,
                runs: updates,
                ..
            } = replay_managed_steps(prompt, steps);
            let [(finished_run, state, result)] = updates.as_slice() else {
                panic!("expected one finished run, got {updates:?}");
            };
            assert_eq!((*finished_run, *state), (run, expected));
            assert_eq!(result.text, "Review reply");
            assert_eq!(result.usage.input_tokens, 31);
            assert_eq!(result.usage.output_tokens, 17);
            let diagnostic = (expected == State::Failed).then_some("Model failed");
            assert_eq!(result.diagnostic.as_deref(), diagnostic);
            assert_eq!(snapshot.error.as_deref(), diagnostic);
        }
    }

    #[test]
    fn modern_extension_receipt_supplies_the_terminal_outcome() {
        use crate::notifications::Kind;

        let (mut adapter, run, prompt) = start_extension_run();
        let id = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Partial reply"}],"usage":{"input":31,"output":17}});
        let frames = [
            json!({"type":"response","id":id,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","messages":[answer]}),
            json!({"type":"prompt_result","id":id,"status":"error","agentInvoked":true,
                "error":{"message":"Cost cap reached"}}),
        ];
        let ManagedReplay { runs, notices, .. } =
            replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished, State::Failed, result)] = runs.as_slice() else {
            panic!("expected one failed run, got {runs:?}");
        };
        assert_eq!(*finished, run);
        assert_eq!(result.text, "Partial reply");
        assert_eq!(result.diagnostic.as_deref(), Some("Cost cap reached"));
        let outcomes: Vec<_> = notices.iter().map(|(evidence, _)| evidence.kind).collect();
        assert_eq!(outcomes, [Kind::Failed]);
    }

    #[test]
    fn modern_local_extension_failure_does_not_change_a_newer_turn() {
        use crate::notifications::Kind;

        let (mut adapter, run, prompt) = start_extension_run();
        let id = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
        let newer_answer = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"Newer independent reply"}]});
        let frames = [
            json!({"type":"response","id":id,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","messages":[answer]}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":newer_answer}),
            json!({"type":"agent_end","messages":[newer_answer]}),
            json!({"type":"agent_start"}),
            json!({"type":"prompt_result","id":id,"status":"error","agentInvoked":false,
                "error":{"message":"Extension refused"}}),
        ];
        let ManagedReplay {
            snapshot,
            runs,
            notices,
        } = replay_managed_frames(&mut adapter, prompt, frames);
        assert_eq!(
            runs,
            [(
                run,
                State::Failed,
                ResultSummary {
                    diagnostic: Some("Extension refused".into()),
                    ..ResultSummary::default()
                }
            )]
        );
        assert!(snapshot.error.is_none());
        assert!(snapshot.busy);
        let [(newer, content), (older, _)] = notices.as_slice() else {
            panic!("expected the newer completion and late failure, got {notices:?}");
        };
        assert_eq!(newer.kind, Kind::Succeeded);
        assert_eq!(content.preview, "Newer independent reply");
        assert_eq!(older.kind, Kind::Failed);
    }

    #[test]
    fn legacy_extension_idle_interrupts_and_blocks_managed_sends_until_the_exact_receipt() {
        for late_failure in [false, true] {
            replay_legacy_extension_recovery(late_failure);
        }
    }

    fn replay_legacy_extension_recovery(late_failure: bool) {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        adapter
            .receive(json!({"type":"available_commands_update",
            "commands":[{"name":"wait-for-extension","source":"extension"}]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/wait-for-extension".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let id = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
        let mut steps: Vec<_> = [
            json!({"type":"response","id":id,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","messages":[answer]}),
        ]
        .into_iter()
        .map(|frame| adapter.receive(frame).unwrap())
        .collect();
        let probe = steps
            .last()
            .unwrap()
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let mut queued = state_reply(probe, "session");
        queued["data"]["queuedMessageCount"] = 1.into();
        let queued = adapter.receive(queued).unwrap();
        assert!(
            adapter
                .execution
                .as_ref()
                .is_some_and(|execution| execution.run == run)
        );
        steps.push(queued);
        let probe = adapter.receive(json!({"type":"queue_update"})).unwrap();
        steps.push(
            adapter
                .receive(state_reply(&probe.writes[0], "session"))
                .unwrap(),
        );

        let next_run = RunId::new();
        let follow_up = || Command::Prompt {
            text: "Follow up".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        assert!(adapter.command_for_run(next_run, follow_up()).is_err());
        steps.push(
            adapter
                .receive(json!({"type":"prompt_result","id":"unrelated",
            "agentInvoked":false}))
                .unwrap(),
        );
        assert!(adapter.command_for_run(next_run, follow_up()).is_err());
        let release = if late_failure {
            json!({"type":"response","id":id,"command":"prompt","success":false,
                "error":"The extension failed after returning to idle."})
        } else {
            json!({"type":"prompt_result","id":id,"agentInvoked":false})
        };
        let release = adapter.receive(release).unwrap();
        assert_eq!(release.suppress_current_notification, late_failure);
        steps.push(release);
        let next = adapter.command_for_run(next_run, follow_up()).unwrap();
        let done = adapter
            .receive(json!({"type":"prompt_result","id":next.writes[0]["id"],"agentInvoked":false}))
            .unwrap();
        steps.extend([next, done]);
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_steps(prompt, steps);
        let [(finished_run, state, result), (followup, followup_state, _)] = updates.as_slice()
        else {
            panic!("expected two finished runs, got {updates:?}");
        };
        assert_eq!((*finished_run, *state), (run, State::Interrupted));
        assert!(result.text.is_empty());
        assert_eq!(result.usage, chat::Usage::default());
        assert_eq!(
            result.diagnostic.as_deref(),
            Some(
                "Oh My Pi went idle without reporting this slash command's result, so its reply and usage weren't recorded. The command may still be running."
            )
        );
        assert_eq!((*followup, *followup_state), (next_run, State::Succeeded));
        assert!(snapshot.error.is_none());
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Independent reply"
        )));
    }

    #[test]
    fn yielded_prompt_freezes_its_receipt_while_the_conversation_keeps_working() {
        for (result_before_yield, result_after_next_loop) in
            [(false, true), (false, false), (true, false)]
        {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let run = crate::model::RunId::new();
            let prompt = adapter
                .command_for_run(
                    run,
                    Command::Prompt {
                        text: "Check the original work".into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            let request = prompt.writes[0]["id"].clone();
            let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
                "content":[{"type":"text","text":"Original answer."}],"usage":{"input":11,"output":3}});
            let background = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
                "content":[{"type":"text","text":"Background answer."}],"usage":{"input":97,"output":61}});
            let receipt = json!({"type":"prompt_result","id":request,"status":"completed",
                "agentInvoked":true,"sessionSettled":false});
            let mut frames = vec![
                json!({"type":"response","id":request,"command":"prompt","success":true}),
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":answer}),
            ];
            if result_before_yield {
                frames.push(receipt.clone());
            }
            frames.push(json!({"type":"agent_end","isTerminal":false,"yielded":true,
                "awaitingAsyncWork":true,"messages":[answer]}));
            if result_after_next_loop {
                frames.extend([
                    json!({"type":"agent_start"}),
                    json!({"type":"message_end","message":background}),
                ]);
            }
            if !result_before_yield {
                frames.push(receipt);
            }

            let ManagedReplay {
                snapshot,
                runs: updates,
                ..
            } = replay_managed_frames(&mut adapter, prompt, frames);
            let [(finished_run, state, result)] = updates.as_slice() else {
                panic!("expected one finished run, got {updates:?}");
            };
            assert_eq!(*finished_run, run);
            assert_eq!(*state, State::Succeeded);
            assert_eq!(result.text, "Original answer.");
            assert_eq!(result.usage.input_tokens, 11);
            assert_eq!(result.usage.output_tokens, 3);
            assert!(snapshot.busy && snapshot.parent_turn_active);
            let replies: Vec<_> = snapshot
                .items
                .iter()
                .filter_map(|item| match &item.content {
                    ItemContent::Text { text, .. } if item.role == Role::Assistant => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect();
            let expected = if result_after_next_loop {
                &["Original answer.", "Background answer."][..]
            } else {
                &["Original answer."][..]
            };
            assert_eq!(replies, expected);
        }
    }

    #[test]
    fn an_exact_result_after_yield_sets_the_outcome_of_the_later_terminal_boundary() {
        assert_failed_prompt_outcome_at_terminal(false);
    }

    #[test]
    fn failed_prompt_outcome_survives_a_successful_background_loop() {
        assert_failed_prompt_outcome_at_terminal(true);
    }

    fn assert_failed_prompt_outcome_at_terminal(background_loop: bool) {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.as_ref().unwrap().request.clone();
        let paused = adapter
            .receive(
                json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}),
            )
            .unwrap();
        assert!(paused.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Settled,
        }));
        assert!(!paused.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            } | Event::TurnSettled
                | Event::TurnFinished { .. }
        )));
        if background_loop {
            adapter.receive(json!({"type":"agent_start"})).unwrap();
        }
        let exact = adapter
            .receive(
                json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
                "sessionSettled":false,"error":{"message":"The request reached its cost cap."}}),
            )
            .unwrap();
        assert!(exact.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Failed
            },
        }));
        assert!(
            !exact
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
        );
        assert!(adapter.activity.is_busy());
        let last_message = if background_loop {
            let background = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
                "content":[{"type":"text","text":"Background work completed."}]});
            adapter
                .receive(json!({"type":"message_end","message":background}))
                .unwrap();
            background
        } else {
            message
        };
        let ended = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[last_message]}))
            .unwrap();
        assert!(ended.events.contains(&Event::TurnSettled));
        assert!(ended.events.contains(&Event::TurnFinished {
            key: None,
            outcome: Kind::Failed,
        }));
        assert!(!adapter.activity.is_busy());

        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"message_end","message":last_message}))
            .unwrap();
        let next = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(next.events.contains(&Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        }));
    }

    #[test]
    fn failed_receipt_arriving_after_the_background_loop_finishes_announces_once() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for (newer_parent, background_failed) in [(false, false), (true, false), (false, true)] {
            let (mut adapter, run, message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            for frame in [
                json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}),
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                    "stopReason":if background_failed { "error" } else { "stop" },
                    "errorMessage":"Background request failed.","content":[]}}),
            ] {
                let step = adapter.receive(frame).unwrap();
                assert!(
                    !step
                        .events
                        .iter()
                        .any(|event| matches!(event, Event::TurnFinished { .. }))
                );
            }
            let ended = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert_eq!(
                ended.events.contains(&Event::TurnFinished {
                    key: None,
                    outcome: Kind::Failed
                }),
                background_failed
            );
            assert_eq!(
                ended.events.contains(&Event::Error {
                    message: "Background request failed.".into(),
                    fatal: false
                }),
                background_failed
            );
            if newer_parent {
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
            let receipt = json!({"type":"prompt_result","id":request,"status":"error",
                "agentInvoked":true,"sessionSettled":!newer_parent,"error":{"message":"Cost cap reached."}});
            let exact = adapter.receive(receipt.clone()).unwrap();
            assert!(exact.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Finished {
                    outcome: Kind::Failed
                },
            }));
            assert_eq!(
                exact.suppress_current_notification,
                newer_parent || background_failed
            );
            assert_eq!(adapter.activity.is_busy(), newer_parent);
            assert_eq!(
                exact.events.contains(&Event::TurnFinished {
                    key: Some(format!("omp-request:{request}")),
                    outcome: Kind::Failed,
                }),
                !background_failed
            );
            assert_eq!(exact.detached_turn_content.is_some(), newer_parent);
            assert!(adapter.receive(receipt).unwrap().events.is_empty());
            if newer_parent {
                adapter
                    .receive(json!({"type":"message_end","message":{"role":"assistant",
                        "timestamp":3,"stopReason":"stop","content":[]}}))
                    .unwrap();
                let terminal = adapter
                    .receive(json!({"type":"agent_end","isTerminal":true}))
                    .unwrap();
                assert!(terminal.events.contains(&Event::TurnFinished {
                    key: None,
                    outcome: Kind::Succeeded,
                }));
            }
        }
    }

    fn managed_test_prompt() -> (Omp, RunId, Step) {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("original".into()),
            ..Omp::default()
        };
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Review the original work".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        (adapter, run, prompt)
    }

    #[test]
    fn interrupted_yielded_receipt_cannot_change_the_new_conversations_success() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.as_ref().unwrap().request.clone();
        adapter
            .receive(
                json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}),
            )
            .unwrap();
        let state = adapter.request("get_state");
        let switched = adapter.receive(state_reply(&state, "new")).unwrap();
        assert!(switched.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Interrupted,
            },
        }));
        let page = switched
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_messages_page")
            .unwrap();
        adapter
            .receive(page_reply(page, "New history", None))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();

        let failure = json!({"type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Cost cap reached."}});
        let late = adapter.receive(failure.clone()).unwrap();
        assert!(late.suppress_current_notification);
        assert_eq!(
            late.detached_turn_content.map(|content| content.preview),
            Some("Cost cap reached.".into())
        );
        assert_eq!(
            late.events,
            [Event::TurnFinished {
                key: Some(format!("omp-request:{request}")),
                outcome: Kind::Failed,
            }]
        );
        for old_result in [
            failure,
            json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":false}),
        ] {
            let exact = adapter.receive(old_result).unwrap();
            assert!(exact.events.is_empty());
            assert!(exact.writes.is_empty());
            assert!(adapter.activity.is_busy());
        }

        adapter
            .receive(
                json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                "stopReason":"stop","content":[]}}),
            )
            .unwrap();
        let terminal = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(terminal.events.contains(&Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        }));
    }

    #[test]
    fn late_failed_receipt_notifies_without_finishing_the_new_conversation() {
        use crate::notifications::Kind;
        for (start_before_receipt, finish_before_receipt, finish_after_receipt) in [
            (false, false, true),
            (true, false, true),
            (true, false, false),
            (true, true, false),
        ] {
            let (mut adapter, run, prompt) = managed_test_prompt();
            let request = prompt.writes[0]["id"].as_str().unwrap();
            let terminal = json!({"type":"agent_end","isTerminal":true});
            let mut steps: Vec<_> = [
                json!({"type":"response","id":request,"command":"prompt","success":true}),
                json!({"type":"agent_start"}),
                json!({"type":"agent_end","isTerminal":false,"yielded":true}),
                terminal.clone(),
            ]
            .into_iter()
            .map(|frame| adapter.receive(frame).unwrap())
            .collect();
            let state = steps
                .last()
                .unwrap()
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            let mut switched = state_reply(state, "new");
            switched["data"]["sessionName"] = "New conversation".into();
            steps.push(adapter.receive(switched).unwrap());
            if start_before_receipt {
                steps.push(adapter.receive(json!({"type":"agent_start"})).unwrap());
            }
            let new_answer = json!({"type":"message_end","message":{"role":"assistant",
                "timestamp":2,"stopReason":"stop","content":[{"type":"text","text":"New answer."}]}});
            if finish_before_receipt {
                steps.push(adapter.receive(new_answer.clone()).unwrap());
                steps.push(adapter.receive(terminal.clone()).unwrap());
            }

            let failed = json!({"type":"prompt_result","id":request,"status":"error",
                "error":{"message":"Cost cap reached."}});
            let exact = adapter.receive(failed.clone()).unwrap();
            let key = format!("omp-request:{request}");
            assert!(exact.events.contains(&Event::TurnFinished {
                key: Some(key.clone()),
                outcome: Kind::Failed,
            }));
            assert!(!exact.events.contains(&Event::TurnSettled));
            steps.push(exact);
            steps.push(adapter.receive(failed).unwrap());

            if !start_before_receipt {
                steps.push(adapter.receive(json!({"type":"agent_start"})).unwrap());
            }
            if finish_after_receipt {
                steps.push(adapter.receive(new_answer).unwrap());
                steps.push(adapter.receive(terminal).unwrap());
            }
            let replay = replay_managed_steps(prompt, steps);
            let finish_new_turn = finish_before_receipt || finish_after_receipt;
            assert_eq!(replay.runs.len(), 1);
            assert_eq!(
                (replay.runs[0].0, replay.runs[0].1),
                (run, State::Interrupted)
            );
            assert_eq!(replay.notices.len(), 1 + usize::from(finish_new_turn));
            let (evidence, content) = &replay.notices[usize::from(finish_before_receipt)];
            assert_eq!((&evidence.key, evidence.kind), (&key, Kind::Failed));
            assert_eq!(content.preview, "Cost cap reached.");
            assert!(content.conversation.is_empty());
            assert_eq!(replay.snapshot.session_id.as_deref(), Some("new"));
            assert_eq!(replay.snapshot.error, None);
            assert_eq!(replay.snapshot.parent_turn_active, !finish_new_turn);
            if finish_new_turn {
                let (evidence, content) = &replay.notices[usize::from(finish_after_receipt)];
                assert_eq!(evidence.kind, Kind::Succeeded);
                assert_eq!(content.preview, "New answer.");
            }
        }
    }

    #[test]
    fn carried_prompt_failure_notifies_with_its_reason_after_a_successful_loop() {
        use crate::notifications::Kind;
        let (mut adapter, _, prompt) = managed_test_prompt();
        let request = &prompt.writes[0]["id"];
        let terminal = json!({"type":"agent_end","isTerminal":true});
        let frames = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"agent_end","isTerminal":false,"yielded":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                "stopReason":"stop","content":[{"type":"text","text":"New answer."}]}}),
            json!({"type":"prompt_result","id":request,"status":"error",
                "error":{"message":"Cost cap reached."}}),
            terminal.clone(),
            terminal,
        ];
        let replay = replay_managed_frames(&mut adapter, prompt, frames);
        let [(evidence, content)] = replay.notices.as_slice() else {
            panic!("expected one failure notice, got {:?}", replay.notices);
        };
        assert_eq!(evidence.kind, Kind::Failed);
        assert_eq!(content.preview, "Cost cap reached.");
        assert!(adapter.failed_prompt.is_none());
        assert!(adapter.loop_end.is_none());
    }

    #[test]
    fn terminal_without_an_observed_start_retires_a_legacy_pause() {
        use crate::notifications::Kind;
        let mut adapter = Omp::default();
        adapter
            .receive(json!({"type":"message_end","message":{"role":"assistant",
            "timestamp":1,"stopReason":"stop","content":[]}}))
            .unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        assert!(adapter.legacy_pause);
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(!adapter.legacy_pause);
        assert!(matches!(
            adapter.loop_end,
            Some(LoopEnd::Finished(Kind::Succeeded))
        ));
        assert!(!adapter.activity.is_busy());
        assert!(
            !end.events
                .iter()
                .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
        );
    }

    #[test]
    fn a_late_prompt_refusal_leaves_the_newer_turns_error_unchanged_until_it_ends() {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let request = &prompt.writes[0]["id"];
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"agent_end","isTerminal":true}),
            json!({"type":"agent_start"}),
            json!({"type":"response","command":"prompt","id":request,"success":false,
                "error":"The request was refused."}),
        ];
        let replay = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
            panic!("expected one failed run, got {:?}", replay.runs);
        };
        assert_eq!(*finished, run);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("The request was refused.")
        );
        assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
        assert_eq!(replay.snapshot.error, None);
        assert!(replay.notices.is_empty());
    }

    #[test]
    fn a_managed_prompt_refusal_cannot_claim_the_independent_turns_error_or_usage() {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let request = &prompt.writes[0]["id"];
        let refusal = json!({"type":"response","command":"prompt","id":request,"success":false,
            "error":"The request was refused."});
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"response","command":"get_session_stats","success":true,
                "data":{"tokens":{"input":97,"output":61}}}),
            json!({"type":"response","command":"get_available_models","success":false,
                "error":"Could not load available models."}),
            refusal.clone(),
            refusal,
        ];
        let replay = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
            panic!("expected one failed run, got {:?}", replay.runs);
        };
        assert_eq!(*finished, run);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("The request was refused.")
        );
        assert_eq!(result.usage, chat::Usage::default());
        assert_eq!(replay.snapshot.usage.output_tokens, 61);
        assert_eq!(
            replay.snapshot.error.as_deref(),
            Some("Could not load available models.")
        );
        assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
        assert!(replay.notices.is_empty());
    }

    #[test]
    fn an_old_managed_failure_cannot_replace_a_new_submission_waiting_for_admission() {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let request = &prompt.writes[0]["id"];
        let mut steps = vec![
            adapter
                .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
                .unwrap(),
            adapter.receive(json!({"type":"agent_start"})).unwrap(),
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap(),
            adapter
                .command(Command::Prompt {
                    text: "Send the follow-up".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                })
                .unwrap(),
        ];
        steps.push(
            adapter
                .receive(json!({"type":"response","command":"prompt","id":request,
            "success":false,"error":"The earlier prompt failed."}))
                .unwrap(),
        );
        let replay = replay_managed_steps(prompt, steps);
        let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
            panic!("expected one failed run, got {:?}", replay.runs);
        };
        assert_eq!(*finished, run);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("The earlier prompt failed.")
        );
        assert!(replay.snapshot.busy);
        assert_eq!(replay.snapshot.error, None);
    }

    #[test]
    fn a_composer_prompt_refusal_is_visible_once_and_keeps_the_extension_turn_working() {
        let long_reason = "雪".repeat(22_000);
        for (reason, heading, body) in [
            (
                "Another turn is already running.\r\nWait for it to finish.",
                "Your prompt was not sent. Another turn is already running.".to_owned(),
                "Wait for it to finish.",
            ),
            (
                long_reason.as_str(),
                format!("Your prompt was not sent. {}…", "雪".repeat(53)),
                long_reason.as_str(),
            ),
        ] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let send = Command::Prompt {
                text: "Review this attachment".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            let prompt = adapter.command(send.clone()).unwrap();
            let request = &prompt.writes[0]["id"];
            let refusal = json!({"type":"response","command":"prompt","id":request,"success":false,
                "error":reason});
            let frames = [
                json!({"type":"agent_start"}),
                json!({"type":"response","command":"get_available_models","success":false,
                    "error":"Could not load available models."}),
                json!({"type":"response","command":"prompt","id":request,"error":"Unconfirmed"}),
                refusal.clone(),
                json!({"type":"response","command":"prompt","id":request,"success":true}),
                json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":false,
                    "error":{"message":reason}}),
                refusal,
            ];
            let (replay, outcome) = replay_prompt_steps(
                send,
                prompt,
                frames.map(|frame| adapter.receive(frame).unwrap()),
            );
            assert!(
                matches!(outcome, Err(crate::chat::runtime::Rejection::Refused(error))
                if error.starts_with(crate::chat::failure::OMP_PROMPT_REFUSED))
            );
            assert!(replay.runs.is_empty());
            assert!(replay.notices.is_empty());
            assert_eq!(
                replay.snapshot.error.as_deref(),
                Some("Could not load available models.")
            );
            assert_eq!(replay.snapshot.detail, "Working");
            assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
            let [notice] = replay.snapshot.items.as_slice() else {
                panic!(
                    "expected one refusal notice, got {:?}",
                    replay.snapshot.items
                );
            };
            assert_eq!(notice.role, Role::System);
            assert!(matches!(
                &notice.content,
                ItemContent::Delivery { kind: chat::DeliveryKind::Notice, summary, body: details, .. }
                    if summary == &heading && details == body
            ));
        }
    }

    #[test]
    fn only_an_uninvoked_failed_prompt_result_reports_an_acknowledged_prompt_failure() {
        for invoked in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let prompt = adapter
                .command(Command::Prompt {
                    text: "Run the check".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                })
                .unwrap();
            let request = &prompt.writes[0]["id"];
            adapter
                .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
                .unwrap();
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            assert!(adapter.direct_prompt.is_none());

            let failure = adapter
                .receive(json!({"type":"prompt_result","id":request,"status":"error",
            "agentInvoked":invoked,"error":{"message":"The model connection failed."}}))
                .unwrap();
            if invoked {
                assert!(failure.events.is_empty());
            } else {
                assert!(matches!(failure.events.as_slice(),
                    [Event::Item(Item { content: ItemContent::Delivery { summary, .. }, .. })]
                        if summary == "Oh My Pi reported a prompt failure. The model connection failed."
                ));
            }
            let duplicate = adapter
                .receive(json!({"type":"response","command":"prompt","id":request,
            "success":false,"error":"The model connection failed."}))
                .unwrap();
            assert!(duplicate.events.is_empty());
            assert!(adapter.activity.turn_started());
        }
    }

    #[test]
    fn terminal_before_capture_prevents_a_late_ack_from_claiming_background_output() {
        for ack_before_terminal in [false, true] {
            let (mut adapter, run, prompt) = managed_test_prompt();
            let request = &prompt.writes[0]["id"];
            let mut frames = vec![json!({"type":"agent_start"})];
            let ack = json!({"type":"response","id":request,"command":"prompt","success":true});
            let terminal = json!({"type":"agent_end","isTerminal":true});
            if ack_before_terminal {
                frames.extend([ack, terminal]);
            } else {
                frames.extend([terminal, ack]);
            }
            frames.extend([
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                    "stopReason":"stop","content":[{"type":"text","text":"Background reply."}]}}),
                json!({"type":"response","command":"get_session_stats","success":true,
                    "data":{"tokens":{"input":97,"output":61}}}),
                json!({"type":"prompt_result","id":request,"status":"completed"}),
            ]);
            let replay = replay_managed_frames(&mut adapter, prompt, frames);
            let [(finished, state, result)] = replay.runs.as_slice() else {
                panic!("expected one run, got {:?}", replay.runs);
            };
            assert_eq!((*finished, *state), (run, State::Succeeded));
            assert!(result.text.is_empty());
            assert_eq!(result.usage, chat::Usage::default());
            assert_eq!(replay.snapshot.usage.output_tokens, 61);
            assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
            assert!(
                replay
                    .snapshot
                    .items
                    .iter()
                    .any(|item| matches!(&item.content,
                ItemContent::Text { text, .. } if text == "Background reply."))
            );
            assert!(replay.notices.is_empty());
        }
    }

    #[test]
    fn settled_prompt_receipt_checks_current_session_activity_without_a_terminal_frame() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for (receipt_settled, newer_loop, provider_settled) in [
            (true, false, true),
            (true, true, true),
            (true, false, false),
            (false, false, true),
        ] {
            let (mut adapter, run, message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            adapter
                .receive(json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}))
                .unwrap();
            let exact = adapter
                .receive(
                    json!({"type":"prompt_result","id":request,"status":"completed",
                    "agentInvoked":true,"sessionSettled":receipt_settled}),
                )
                .unwrap();
            assert!(exact.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Finished {
                    outcome: Kind::Succeeded
                },
            }));
            assert!(adapter.activity.is_busy());
            let probe_step = if receipt_settled {
                exact
            } else {
                assert!(exact.writes.is_empty());
                adapter.receive(json!({"type":"session_settled"})).unwrap()
            };
            let probe = probe_step
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            let mut reply = state_reply(probe, adapter.session_id.as_deref().unwrap());
            reply["data"]["isSettled"] = provider_settled.into();
            if newer_loop {
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
            let state = adapter.receive(reply).unwrap();
            let settled = provider_settled && !newer_loop;
            assert_eq!(adapter.activity.is_busy(), !settled);
            assert!(state.events.contains(&Event::Status {
                busy: !settled,
                detail: if settled { "Ready" } else { "Working" }.into(),
            }));
            assert_eq!(state.events.contains(&Event::TurnSettled), settled);
            assert_eq!(
                state.events.contains(&Event::TurnFinished {
                    key: None,
                    outcome: Kind::Succeeded,
                }),
                settled
            );
            if settled {
                let late = adapter
                    .receive(json!({"type":"agent_end","isTerminal":true}))
                    .unwrap();
                assert!(
                    !late.events.iter().any(|event| matches!(
                        event,
                        Event::TurnSettled | Event::TurnFinished { .. }
                    ))
                );
            }
        }
    }

    #[test]
    fn maintenance_pause_can_settle_without_a_second_agent_end() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for (receipt_first, receipt_settled, resume) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (true, false, true),
        ] {
            let (mut adapter, run, message) = captured_legacy_run(true, "stop");
            let request = adapter.execution.as_ref().unwrap().request.clone();
            let receipt = json!({"type":"prompt_result","id":request,"status":"completed",
                "agentInvoked":true,"sessionSettled":receipt_settled});
            let pause = json!({"type":"agent_end","isTerminal":false,"yielded":false,
                "messages":[message]});
            let (first, second) = if receipt_first {
                (receipt.clone(), pause)
            } else if receipt_settled {
                (pause, receipt.clone())
            } else {
                (pause, json!({"type":"session_settled"}))
            };
            let first = adapter.receive(first).unwrap();
            assert!(first.writes.is_empty());
            let second = adapter.receive(second).unwrap();
            let probe = if receipt_first && !receipt_settled {
                assert!(second.writes.is_empty());
                adapter.receive(json!({"type":"session_settled"})).unwrap()
            } else {
                second
            };
            let only_capture_scope = |event: &Event| {
                matches!(event, Event::Execution {
                    run: scoped,
                    event: ProviderEvent::Scope,
                } if *scoped == run)
            };
            assert!(probe.events.iter().all(|event| {
                only_capture_scope(event) || matches!(event, Event::Status { busy: true, .. })
            }));
            assert!(adapter.activity.is_busy());
            let [state_request] = probe.writes.as_slice() else {
                panic!("expected one exact state probe, got {:?}", probe.writes);
            };
            assert_eq!(state_request["type"], "get_state");
            let mut reply = state_reply(state_request, adapter.session_id.as_deref().unwrap());
            reply["data"]["isSettled"] = true.into();
            if resume {
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
            let state = adapter.receive(reply).unwrap();
            assert_eq!(adapter.activity.is_busy(), resume);
            assert_eq!(state.events.contains(&Event::TurnSettled), !resume);
            let finished = Event::Execution {
                run,
                event: ProviderEvent::Finished {
                    outcome: Kind::Succeeded,
                },
            };
            let deferred = receipt_first || receipt_settled;
            assert_eq!(state.events.contains(&finished), deferred && !resume);
            if !deferred {
                let result = adapter.receive(receipt.clone()).unwrap();
                assert!(result.events.contains(&finished));
            }
            let duplicate = adapter.receive(receipt).unwrap();
            assert!(duplicate.writes.is_empty());
            assert!(duplicate.events.iter().all(only_capture_scope));
        }
    }

    #[test]
    fn a_loop_started_before_the_prompt_ack_does_not_own_the_receipt() {
        use crate::agent_execution::State;
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let run = crate::model::RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Check the requested work".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let background = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Earlier background work."}],"usage":{"input":97,"output":61}});
        let answer = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"Requested answer."}],"usage":{"input":11,"output":3}});
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"message_end","message":background}),
            json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[background]}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[answer]}),
            json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true,"sessionSettled":false}),
        ];
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!((*finished_run, *state), (run, State::Succeeded));
        assert_eq!(result.text, "Requested answer.");
        assert_eq!(result.usage.input_tokens, 11);
        assert_eq!(result.usage.output_tokens, 3);
        assert!(snapshot.busy && snapshot.parent_turn_active);
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Earlier background work.")));
    }

    #[test]
    fn legacy_managed_custom_and_mcp_prompts_are_refused_before_dispatch() {
        for (source, name, message) in [
            ("custom", "review", "/review files"),
            ("mcp_prompt", "fetch", "/fetch"),
        ] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            adapter
                .receive(
                    json!({"type":"response","command":"get_available_commands","success":true,
                    "data":{"commands":[{"name":name,"source":source}]}}),
                )
                .unwrap();
            let command = || Command::Prompt {
                text: message.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            };

            let Err(error) = adapter.command_for_run(RunId::new(), command()) else {
                panic!(
                    "A legacy provider could run {message} and return an independent turn's reply"
                );
            };
            assert!(error.contains("Upgrade Oh My Pi"), "{error}");
            assert!(
                error.contains(message.split(' ').next().unwrap()),
                "{error}"
            );
            assert!(adapter.execution.is_none());
            assert_eq!(
                adapter.command(command()).unwrap().writes[0]["message"],
                message
            );
        }
    }

    #[test]
    fn legacy_managed_slash_dispatch_uses_the_latest_catalog() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let command = || Command::Prompt {
            text: "/review files".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let run = RunId::new();
        let Err(error) = adapter.command_for_run(run, command()) else {
            panic!("A legacy slash command was dispatched without a catalog");
        };
        assert!(error.contains("command list loads"), "{error}");

        for source in ["custom", "file"] {
            adapter
                .receive(json!({"type":"available_commands_update",
                    "commands":[{"name":"review","source":source}]}))
                .unwrap();
            let result = adapter.command_for_run(run, command());
            assert_eq!(result.is_ok(), source == "file");
        }
    }

    #[test]
    fn legacy_skill_can_use_a_model_turn_acknowledged_before_start() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        adapter
            .receive(json!({"type":"available_commands_update", "commands":[
                {"name":"skill:review", "source":"skill"}
            ]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/skill:review".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let confirmation = adapter
            .receive(json!({"type":"response","id":request,"command":"prompt",
                "success":true,"data":{"agentInvoked":true}}))
            .unwrap();
        assert!(
            matches!(confirmation.execution_capture, Some(ExecutionCapture::Confirm(id)) if id == run)
        );
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(adapter.execution.as_ref().is_some_and(Execution::capturing));
    }

    #[test]
    fn legacy_managed_prompt_starting_with_a_path_is_not_a_slash_command() {
        assert_eq!(slash_name("/tmp/log.txt summarize this"), None);
        assert_eq!(
            slash_name("/github:pr/review now"),
            Some("github:pr/review")
        );
        assert_eq!(slash_name("/review files"), Some("review"));

        // Before the catalog loads, a path prompt is admitted and its bare
        // ACK leaves the turn attributable; a command name is still pending.
        for (text, pending) in [("/tmp/log.txt summarize this", false), ("/fetch", true)] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            if pending {
                adapter
                    .receive(json!({"type":"available_commands_update","commands":[]}))
                    .unwrap();
            }
            let prompt = adapter
                .command_for_run(
                    RunId::new(),
                    Command::Prompt {
                        text: text.into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            assert_eq!(
                matches!(
                    prompt.execution_capture,
                    Some(ExecutionCapture::Provisional)
                ),
                pending,
                "{text}"
            );
            assert_eq!(
                adapter.execution.as_ref().unwrap().slash_receipt_pending,
                pending,
                "{text}"
            );
        }
    }

    #[test]
    fn stale_legacy_catalog_cannot_attach_an_independent_reply_to_a_run() {
        for commands in [json!([]), json!([{"name":"fetch", "source":"file"}])] {
            for ack_before_turn in [true, false] {
                let mut adapter = Omp {
                    ready: true,
                    started: true,
                    session_id: Some("session".into()),
                    ..Omp::default()
                };
                adapter
                    .receive(json!({"type":"available_commands_update", "commands":commands}))
                    .unwrap();
                let run = RunId::new();
                let prompt = adapter
                    .command_for_run(
                        run,
                        Command::Prompt {
                            text: "/fetch".into(),
                            attachments: vec![],
                            mode: PromptMode::Send,
                        },
                    )
                    .unwrap();
                let request = prompt.writes[0]["id"].clone();
                let mut ack =
                    json!({"type":"response","id":request,"command":"prompt","success":true});
                if !ack_before_turn {
                    // Even an explicit acknowledgement cannot identify a turn
                    // that already ended before this request was admitted.
                    ack["data"] = json!({"agentInvoked":true});
                }
                let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
                    "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
                let mut frames = vec![
                    json!({"type":"agent_start"}),
                    json!({"type":"message_end","message":answer}),
                    json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
                ];
                if ack_before_turn {
                    frames.insert(0, ack);
                } else {
                    frames.push(ack);
                }
                // The delayed catalog update reveals the handler was already active.
                frames.push(json!({"type":"available_commands_update", "commands":[
                    {"name":"fetch", "source":"mcp_prompt"}
                ]}));
                frames.push(
                    json!({"type":"response","command":"get_session_stats","success":true,
                    "data":{"tokens":{"input":31,"output":17}}}),
                );
                let steps = frames
                    .into_iter()
                    .map(|frame| adapter.receive(frame).unwrap())
                    .collect::<Vec<_>>();
                let probe = steps
                    .iter()
                    .rev()
                    .flat_map(|step| &step.writes)
                    .find(|request| request["type"] == "get_state")
                    .unwrap();
                let idle = adapter.receive(state_reply(probe, "session")).unwrap();
                let ManagedReplay { snapshot, runs, .. } =
                    replay_managed_steps(prompt, steps.into_iter().chain([idle]));
                let [(actual_run, state, result)] = runs.as_slice() else {
                    panic!("expected one completed receipt, got {runs:?}");
                };
                assert_eq!((*actual_run, *state), (run, State::Interrupted));
                assert!(result.text.is_empty());
                assert_eq!(result.usage, chat::Usage::default());
                assert!(snapshot.items.iter().any(|item| matches!(&item.content,
                    ItemContent::Text { text, .. } if text == "Independent reply")));
                assert_eq!(snapshot.usage.input_tokens, 31);
                assert_eq!(
                    result.diagnostic.as_deref(),
                    Some(UNCONFIRMED_SLASH_COMMAND)
                );
                let follow_up = || Command::Prompt {
                    text: "Follow up".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                };
                assert!(adapter.command_for_run(RunId::new(), follow_up()).is_err());
                adapter
                    .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
                    .unwrap();
                assert!(adapter.command_for_run(RunId::new(), follow_up()).is_ok());
            }
        }
    }

    #[test]
    fn modern_managed_mcp_prompt_waits_for_its_result() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let probe = adapter.request("get_state");
        let mut state = state_reply(&probe, "session");
        // The presence of the flag identifies the protocol capability.
        state["data"]["isSettled"] = json!(false);
        adapter.receive(state).unwrap();
        adapter
            .receive(json!({"type":"available_commands_update",
                "commands":[{"name":"fetch","source":"mcp_prompt"}]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/fetch".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Fetched prompt reply"}],"usage":{"input":11,"output":3}});
        for frame in [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
        ] {
            adapter.receive(frame).unwrap();
        }
        let terminal = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[answer]}))
            .unwrap();
        let probe = terminal
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        // An incomplete follow-up snapshot cannot turn legacy settlement back on.
        adapter.receive(state_reply(probe, "session")).unwrap();
        assert!(adapter.execution.is_some());

        let result = adapter
            .receive(json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true}))
            .unwrap();
        assert!(result.events.iter().any(|event| matches!(event, Event::Execution {
            run: finished,
            event: crate::agent_execution::ProviderEvent::Finished { outcome: crate::notifications::Kind::Succeeded },
        } if *finished == run)));
        assert!(adapter.execution.is_none());
    }

    #[test]
    fn modern_mcp_does_not_capture_a_turn_that_ended_before_acknowledgement() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let probe = adapter.request("get_state");
        let mut state = state_reply(&probe, "session");
        state["data"]["isSettled"] = json!(true);
        adapter.receive(state).unwrap();
        adapter
            .receive(json!({"type":"available_commands_update", "commands":[
                {"name":"fetch", "source":"mcp_prompt"}
            ]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/fetch".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","messages":[answer]}),
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true}),
        ];
        let ManagedReplay { snapshot, runs, .. } =
            replay_managed_frames(&mut adapter, prompt, frames);
        assert_eq!(runs, [(run, State::Succeeded, ResultSummary::default())]);
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Independent reply")));
    }

    #[test]
    fn modern_direct_prompt_waits_for_its_result_when_idle_precedes_acceptance() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let initial = adapter.request("get_state");
        let mut state = state_reply(&initial, "session");
        state["data"]["isSettled"] = json!(true);
        adapter.receive(state).unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/fetch".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter.receive(json!({"type":"agent_end"})).unwrap();
        let accepted = adapter
            .receive(json!({"type":"response","id":request,
            "command":"prompt","success":true}))
            .unwrap();
        adapter
            .receive(state_reply(&accepted.writes[0], "session"))
            .unwrap();
        assert!(adapter.direct_prompt.is_some());
        assert!(adapter.execution.is_some());

        let result = adapter
            .receive(json!({"type":"prompt_result","id":request,
            "status":"completed","agentInvoked":false}))
            .unwrap();
        assert!(result.events.contains(&Event::Execution {
            run,
            event: crate::agent_execution::ProviderEvent::Finished {
                outcome: crate::notifications::Kind::Succeeded,
            },
        }));
        assert!(adapter.direct_prompt.is_none());
        assert!(adapter.execution.is_none());
    }

    #[test]
    fn late_prompt_failure_reaches_the_frozen_run_without_changing_the_newer_turn() {
        assert_late_prompt_failure(true, None);
    }

    #[test]
    fn a_yielded_failure_keeps_the_original_assistant_diagnostic() {
        assert_late_prompt_failure(false, Some("The original model request failed."));
    }

    fn assert_late_prompt_failure(is_terminal: bool, assistant_error: Option<&str>) {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Check the old work".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let mut old_message = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Old answer."}],"usage":{"input":11,"output":3}});
        if let Some(reason) = assistant_error {
            old_message["stopReason"] = "error".into();
            old_message["errorMessage"] = reason.into();
        }
        let newer_message = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"Newer answer."}],"usage":{"input":97,"output":61}});
        let reason = format!(
            "Cost cap reached at the next model request. {}",
            "雪".repeat(6000)
        );
        let receipt = json!({"type":"prompt_result","id":request,"status":"error",
            "agentInvoked":true,"error":{"code":"cost_cap","message":reason}});
        let frames = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":old_message}),
            json!({"type":"agent_end","isTerminal":is_terminal,"yielded":true,"messages":[old_message]}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":newer_message}),
            json!({"type":"prompt_result","id":"different","status":"error",
                "error":{"message":"Foreign failure"}}),
            receipt.clone(),
            receipt,
        ];
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!(*finished_run, run);
        assert_eq!(*state, State::Failed);
        assert_eq!(result.text, "Old answer.");
        assert_eq!(result.usage.input_tokens, 11);
        assert_eq!(result.usage.output_tokens, 3);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some(
                assistant_error
                    .unwrap_or(&reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)])
            )
        );
        assert!(snapshot.busy && snapshot.parent_turn_active);
        assert_eq!(snapshot.error, None);
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Newer answer."
        )));
    }

    #[test]
    fn prompt_failures_before_agent_start_keep_the_exact_bounded_reason() {
        for from_receipt in [false, true] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let run = RunId::new();
            let prompt = adapter
                .command_for_run(
                    run,
                    Command::Prompt {
                        text: "Check the release checklist".into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            let request = prompt.writes[0]["id"].clone();
            let reason = format!("Prompt could not start. {}", "雪".repeat(6000));
            let mut frames = vec![
                json!({"type":"response","id":"different","command":"prompt","success":false,
                    "error":"Unrelated command failure"}),
                json!({"type":"prompt_result","id":"different","status":"error","agentInvoked":true,
                    "sessionSettled":true,"error":{"message":"Unrelated receipt failure"}}),
            ];
            let failure = if from_receipt {
                frames.push(
                    json!({"type":"response","id":request,"command":"prompt","success":true}),
                );
                json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
                    "sessionSettled":true,"error":{"code":"cost_cap","message":reason,"retryable":false}})
            } else {
                json!({"type":"response","id":request,"command":"prompt","success":false,"error":reason})
            };
            frames.extend([failure.clone(), failure]);
            let ManagedReplay {
                snapshot,
                runs: updates,
                ..
            } = replay_managed_frames(&mut adapter, prompt, frames);
            let [(finished_run, state, result)] = updates.as_slice() else {
                panic!("expected one finished run, got {updates:?}");
            };
            assert_eq!(*finished_run, run);
            assert_eq!(*state, State::Failed);
            assert!(result.text.is_empty());
            assert_eq!(result.usage, chat::Usage::default());
            assert_eq!(
                result.diagnostic.as_deref(),
                Some(&reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)])
            );
            assert_eq!(snapshot.error.as_deref(), Some(reason.as_str()));
            assert!(!snapshot.parent_turn_active);
        }
    }

    #[test]
    fn correlated_error_record_stays_with_its_turn_after_a_newer_start() {
        let (mut adapter, _, _) = captured_legacy_run(true, "error");
        let request = adapter.execution.as_ref().unwrap().request.clone();
        let mut events = adapter.receive(json!({"type":"message_end","message":{
            "role":"assistant","content":[],"stopReason":"error","errorMessage":"Original provider reason"
        }})).unwrap().events;
        events.extend(
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap()
                .events,
        );
        events.extend(
            adapter
                .receive(json!({"type":"agent_start"}))
                .unwrap()
                .events,
        );
        events.extend(adapter.receive(json!({"type":"message_end","message":{
            "role":"assistant","content":[],"stopReason":"error","errorMessage":"New turn provider reason"
        }})).unwrap().events);
        let old_result = adapter
            .receive(json!({
                "type":"prompt_result","id":request,"status":"error",
                "error":{"message":"Different prompt result reason"}
            }))
            .unwrap();
        assert!(old_result.suppress_current_notification);
        assert!(!old_result.events.iter().any(|event| matches!(
            event,
            Event::Error { .. }
                | Event::Execution {
                    event: crate::agent_execution::ProviderEvent::Scope,
                    ..
                }
        )));
        events.extend(old_result.events);
        events.extend(
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap()
                .events,
        );
        let errors = events
            .iter()
            .filter_map(|event| match event {
                Event::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            errors,
            vec!["Original provider reason", "New turn provider reason"]
        );
        let mut snapshot = chat::Snapshot {
            ready: true,
            ..Default::default()
        };
        chat::runtime::project_events_for_test(&mut snapshot, events);
        assert_eq!(snapshot.error.as_deref(), Some("New turn provider reason"));

        // A local-only result can complete a later correlated prompt without
        // agent_start, so submission must reset the active report record too.
        let prompt = adapter
            .command_for_run(
                crate::model::RunId::new(),
                Command::Prompt {
                    text: "Hello".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let result = adapter
            .receive(json!({
                "type":"prompt_result","id":prompt.writes[0]["id"],"status":"error",
                "error":{"message":"Local prompt result reason"}
            }))
            .unwrap();
        let errors = result
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(errors, vec!["Local prompt result reason"]);
    }

    #[test]
    fn terminal_error_uses_only_the_last_assistant_failure_reason() {
        use crate::notifications::Kind;
        for (stop_reason, reason, outcome, expected) in [
            ("stop", json!("stale reason"), Kind::Succeeded, None),
            ("aborted", json!("stale reason"), Kind::Cancelled, None),
            (
                "error",
                json!("Replacement reason"),
                Kind::Failed,
                Some("Replacement reason"),
            ),
            ("error", Value::Null, Kind::Failed, None),
            ("error", json!(""), Kind::Failed, None),
            ("error", json!(" \n "), Kind::Failed, None),
        ] {
            let mut adapter = Omp::default();
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            let failed = adapter.receive(json!({"type":"message_end","message":{
                "role":"assistant","content":[],"stopReason":"error","errorMessage":"API quota exhausted"
            }})).unwrap();
            let intermediate = adapter
                .receive(json!({"type":"agent_end","isTerminal":false}))
                .unwrap();
            assert!(
                !failed
                    .events
                    .iter()
                    .chain(&intermediate.events)
                    .any(|event| matches!(event, Event::Error { .. } | Event::TurnFinished { .. }))
            );
            let reply = adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"assistant","content":[],"stopReason":stop_reason,"errorMessage":reason
                }}))
                .unwrap();
            assert!(
                !reply
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. }))
            );
            let terminal = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert!(terminal.events.iter().any(|event| matches!(event,
                Event::TurnFinished { outcome: actual, .. } if *actual == outcome)));
            let errors = terminal
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::Error {
                        message,
                        fatal: false,
                    } => Some(message.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(errors, expected.into_iter().collect::<Vec<_>>());
        }
    }

    #[test]
    fn history_restores_only_the_latest_assistant_error_after_all_pages() {
        for (later, expected) in [
            (json!({"role":"user","content":"retry"}), None),
            (
                json!({"role":"assistant","content":[],"stopReason":"stop"}),
                None,
            ),
            (
                json!({"role":"assistant","content":[],"stopReason":"error","errorMessage":"Replacement reason"}),
                Some("Replacement reason"),
            ),
        ] {
            let mut adapter = Omp::default();
            let request = adapter.history_page(None);
            let first = adapter.receive(json!({
                "type":"response","command":"get_messages_page","id":request["id"],"success":true,
                "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"API quota exhausted"}],"nextCursor":"next"}
            })).unwrap();
            assert!(
                !first
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. }))
            );
            let last = adapter.receive(json!({
                "type":"response","command":"get_messages_page","id":first.writes[0]["id"],"success":true,
                "data":{"messages":[later]}
            })).unwrap();
            let mut snapshot = chat::Snapshot::default();
            chat::runtime::project_events_for_test(&mut snapshot, last.events);
            assert_eq!(snapshot.error.as_deref(), expected);
            assert!(snapshot.ready);
            assert!(!snapshot.busy);
        }
    }

    #[test]
    fn live_turn_invalidates_the_error_in_pending_history_pages() {
        let mut adapter = Omp::default();
        let request = adapter.history_page(None);
        let first = adapter.receive(json!({
            "type":"response","command":"get_messages_page","id":request["id"],"success":true,
            "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Old reason"}],"nextCursor":"next"}
        })).unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","content":[],"stopReason":"stop"
            }}))
            .unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        let last = adapter.receive(json!({
            "type":"response","command":"get_messages_page","id":first.writes[0]["id"],"success":true,
            "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Old reason"}]}
        })).unwrap();
        assert!(
            !last
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
    }

    #[test]
    fn attention_waits_for_agent_end_and_ignores_compaction_and_tools() {
        use crate::notifications::Kind;
        for (reason, expected) in [
            ("stop", Some(Kind::Succeeded)),
            ("error", Some(Kind::Failed)),
            ("aborted", Some(Kind::Cancelled)),
            ("toolUse", None),
        ] {
            let mut adapter = Omp::default();
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            let message = adapter.receive(json!({"type":"message_end","message":{"role":"assistant","stopReason":reason,"content":[]}})).unwrap();
            assert!(
                !message
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { .. }))
            );
            let compact = adapter
                .receive(json!({"type":"auto_compaction_end"}))
                .unwrap();
            assert!(
                !compact
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { .. }))
            );
            let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert_eq!(
                ended.events.iter().find_map(|event| match event {
                    Event::TurnFinished { outcome, .. } => Some(*outcome),
                    _ => None,
                }),
                expected
            );
            let duplicate = adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert!(
                !duplicate
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { .. }))
            );
        }
    }

    #[test]
    fn ending_auto_compaction_keeps_a_continuing_turn_busy() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "Another prompt".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };

        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false,"yielded":false}))
            .unwrap();
        adapter
            .receive(json!({"type":"auto_compaction_start","reason":"overflow"}))
            .unwrap();
        let compacted = adapter
            .receive(json!({"type":"auto_compaction_end","aborted":false,"willRetry":true}))
            .unwrap();
        assert!(compacted.events.contains(&Event::Status {
            busy: true,
            detail: "Working".into(),
        }));
        assert!(adapter.command(prompt()).is_err());
        assert!(
            !compacted
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
        );
        let request = compacted
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        // The provider may have no active stream until it starts the retry.
        let snapshot = adapter.receive(state_reply(request, "session")).unwrap();
        assert!(snapshot.events.contains(&Event::Status {
            busy: true,
            detail: "Working".into(),
        }));
        assert!(adapter.command(prompt()).is_err());

        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let finished = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"yielded":true}))
            .unwrap();
        assert!(finished.events.contains(&Event::TurnSettled));
        assert!(finished.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(adapter.command(prompt()).is_ok());
    }

    #[test]
    fn an_old_abort_recovers_after_a_paused_turn_stops_without_a_terminal_event() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();

        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let abort = &interrupt.writes[0];
        adapter
            .receive(json!({"type":"auto_compaction_start","reason":"overflow"}))
            .unwrap();
        let maintenance = adapter
            .receive(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false}))
            .unwrap();
        let old_state = maintenance
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        adapter.receive(state_reply(old_state, "session")).unwrap();
        assert!(adapter.activity.is_busy());

        let wrong_abort = json!({"id":"different-abort"});
        assert!(
            adapter
                .receive(abort_reply(&wrong_abort))
                .unwrap()
                .writes
                .is_empty()
        );
        let acknowledged = adapter.receive(abort_reply(abort)).unwrap();
        let probe = &acknowledged.writes[0];
        assert_eq!(probe["type"], "get_state");
        assert!(adapter.activity.is_busy());

        let stopped = adapter.receive(state_reply(probe, "session")).unwrap();
        assert!(stopped.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(stopped.events.contains(&Event::TurnSettled));
        assert!(
            !stopped
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. }))
        );
        // With no run to answer for it, the turn itself still says that its
        // outcome is unknown, once.
        assert_eq!(
            stopped
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnFinished { key: None, outcome } => Some(*outcome),
                    Event::TurnFinished { .. } => unreachable!(),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [crate::notifications::Kind::Interrupted]
        );
        assert!(
            adapter
                .command(Command::Prompt {
                    text: "A new prompt".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                })
                .is_ok()
        );
        assert!(
            adapter
                .receive(abort_reply(abort))
                .unwrap()
                .writes
                .is_empty()
        );
    }

    #[test]
    fn an_old_abort_reply_or_idle_probe_cannot_retire_a_newer_turn() {
        for acknowledge_before_start in [false, true] {
            let mut adapter = Omp {
                ready: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            adapter.receive(json!({"type":"agent_start"})).unwrap();
            adapter
                .receive(json!({"type":"agent_end","isTerminal":false}))
                .unwrap();
            let interrupt = adapter.command(Command::Interrupt).unwrap();
            let abort = &interrupt.writes[0];
            let probe = acknowledge_before_start.then(|| {
                adapter
                    .receive(abort_reply(abort))
                    .unwrap()
                    .writes
                    .remove(0)
            });

            adapter.receive(json!({"type":"agent_start"})).unwrap();
            let stale = if let Some(probe) = probe {
                adapter.receive(state_reply(&probe, "session")).unwrap()
            } else {
                adapter.receive(abort_reply(abort)).unwrap()
            };
            assert!(stale.writes.is_empty());
            assert!(!stale.events.iter().any(|event| matches!(
                event,
                Event::Status { busy: false, .. } | Event::TurnSettled | Event::TurnFinished { .. }
            )));
            assert!(adapter.activity.is_busy());
            let finished = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert!(finished.events.contains(&Event::TurnSettled));
            assert!(!adapter.activity.is_busy());
        }
    }

    #[test]
    fn an_abort_ack_preserves_the_exact_outcome_on_modern_omp() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, _) = captured_legacy_run(true, "stop");
        let prompt = adapter.execution.as_ref().unwrap().request.clone();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
        let mut state = state_reply(
            &acknowledged.writes[0],
            adapter.session_id.as_deref().unwrap(),
        );
        state["data"]["isSettled"] = true.into();
        let idle = adapter.receive(state).unwrap();
        assert!(adapter.activity.is_busy());
        assert!(!idle.events.iter().any(|event| matches!(
            event,
            Event::Execution { .. } | Event::TurnSettled | Event::TurnFinished { .. }
        )));
        // Main defers an observing run's exact result to its terminal frame.
        let mut result = adapter
            .receive(json!({"type":"prompt_result","id":prompt,"status":"completed"}))
            .unwrap();
        result.events.extend(
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap()
                .events,
        );
        assert!(result.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Succeeded
            },
        }));
    }

    fn stop_legacy_pause(adapter: &mut Omp) -> Step {
        stop_legacy_pause_as(adapter, false)
    }

    fn stop_legacy_pause_as(adapter: &mut Omp, reader: bool) -> Step {
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let interrupt = if reader {
            adapter.interrupt_by_reader().unwrap()
        } else {
            adapter.command(Command::Interrupt).unwrap()
        };
        let mut acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
        let session = adapter.session_id.clone().unwrap();
        let mut idle = adapter
            .receive(state_reply(&acknowledged.writes[0], &session))
            .unwrap();
        acknowledged.events.append(&mut idle.events);
        idle.events = acknowledged.events;
        idle
    }

    #[test]
    fn a_reader_stop_follows_a_submitted_prompt_that_starts_during_abort() {
        use crate::chat::runtime::history_test::HistoryHarness;

        for (acknowledged, abort_reply_first) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let (mut adapter, _, prompt) = managed_test_prompt();
            let mut live = HistoryHarness::default();
            let request = prompt.writes[0]["id"].clone();
            live.apply_step(prompt);
            let ack = json!({"type":"response","command":"prompt", "id":request,"success":true});
            if acknowledged {
                live.apply_step(adapter.receive(ack.clone()).unwrap());
            }
            assert!(live.busy && !live.parent_turn_active);

            // Each press sends an unscoped abort immediately, even before
            // the prompt acknowledgement and while replies are outstanding.
            let mut attempts = Vec::new();
            for _ in 0..3 {
                let stop = adapter.interrupt_by_reader().unwrap();
                assert_eq!(stop.writes.len(), 1);
                assert_eq!(stop.writes[0]["type"], "abort");
                attempts.push(stop.writes[0].clone());
            }
            live.apply_step(adapter.receive(json!({"type":"agent_start"})).unwrap());
            if !acknowledged {
                live.apply_step(adapter.receive(ack).unwrap());
            }
            let terminal = json!({"type":"agent_end","isTerminal":true});
            let ended = if abort_reply_first {
                None
            } else {
                let ended = adapter.receive(terminal.clone()).unwrap();
                let probe = write(&ended, "get_state");
                live.apply_step(ended);
                Some(probe)
            };
            let accepted = adapter.receive(abort_reply(&attempts[0])).unwrap();
            assert!(
                accepted.writes.is_empty(),
                "startup attribution does not probe"
            );
            assert!(accepted.events.contains(&Event::ReaderStopAccepted));
            live.apply_step(accepted);
            live.apply_step(
                adapter
                    .receive(json!({"type":"response","command":"abort",
                        "id":attempts[1]["id"],"success":false,"error":"Already stopped"
                    }))
                    .unwrap(),
            );

            let probe = ended.unwrap_or_else(|| {
                let ended = adapter.receive(terminal).unwrap();
                let probe = write(&ended, "get_state");
                live.apply_step(ended);
                probe
            });
            let idle = adapter.receive(state_reply(&probe, "original")).unwrap();
            live.apply_step(idle);
            assert_eq!(live.turn_generation, 1);
            assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
            assert!(live.unknown_turn_stopped_by_reader);
        }
    }

    #[test]
    fn a_refused_reader_stop_does_not_reclassify_the_omp_tool_use_ending() {
        use crate::chat::runtime::history_test::HistoryHarness;

        for before_start in [false, true] {
            let (mut adapter, _, prompt) = managed_test_prompt();
            let mut live = HistoryHarness::default();
            let request = prompt.writes[0]["id"].clone();
            live.apply_step(prompt);
            live.apply_step(
                adapter
                    .receive(json!({"type":"response","command":"prompt",
                "id":request,"success":true}))
                    .unwrap(),
            );

            let start = json!({"type":"agent_start"});
            if !before_start {
                live.apply_step(adapter.receive(start.clone()).unwrap());
            }
            let stop = adapter.interrupt_by_reader().unwrap();
            let abort = &stop.writes[0];
            if before_start {
                live.apply_step(adapter.receive(start).unwrap());
            }
            live.apply_step(
                adapter
                    .receive(json!({"type":"response","command":"abort",
                "id":abort["id"],"success":false,"error":"Abort rejected"}))
                    .unwrap(),
            );
            live.apply_step(
                adapter
                    .receive(json!({"type":"message_end","message":{
                        "role":"assistant","timestamp":1,"stopReason":"toolUse","content":[]
                    }}))
                    .unwrap(),
            );
            let ended = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            let probe = ended
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap()
                .clone();
            live.apply_step(ended);
            live.apply_step(adapter.receive(state_reply(&probe, "original")).unwrap());
            assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
            assert!(!live.unknown_turn_stopped_by_reader);
        }
    }

    #[test]
    fn a_reader_stop_during_idle_compaction_does_not_follow_a_pending_prompt() {
        let (mut adapter, _, prompt) = managed_test_prompt();
        adapter
            .receive(json!({"type":"response","command":"prompt",
                    "id":prompt.writes[0]["id"],"success":true}))
            .unwrap();
        adapter
            .receive(json!({"type":"auto_compaction_start","reason":"idle"}))
            .unwrap();
        let stop = adapter.interrupt_by_reader().unwrap();
        assert_eq!(stop.writes[0]["type"], "abort");
        adapter
            .receive(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false}))
            .unwrap();
        let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(started.events.contains(&Event::TurnStarted));
        let accepted = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
        assert!(!accepted.events.contains(&Event::ReaderStopAccepted));
    }

    #[test]
    fn an_unknown_turn_is_restored_only_for_the_same_saved_omp_exchange() {
        use crate::chat::runtime::history_test::HistoryHarness;
        const SESSION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("outcomes");
        let mut old = Omp {
            ready: true,
            started: true,
            session_id: Some(SESSION.into()),
            saved_outcome: Some(saved_outcome::SavedOutcome::new(root.clone(), false)),
            ..Omp::default()
        };
        let prompt = json!({"role":"user","timestamp":5,"content":"Inspect the repository"});
        let reply = json!({"role":"assistant","timestamp":6,"content":[{"type":"text","text":"Partial work"}]});
        let mut live = HistoryHarness::default();
        live.apply_step(
            old.receive(json!({"type":"message_start","message":prompt}))
                .unwrap(),
        );
        live.apply_step(old.receive(json!({"type":"agent_start"})).unwrap());
        live.apply_step(
            old.receive(json!({"type":"message_end","message":reply}))
                .unwrap(),
        );
        live.apply_step(stop_legacy_pause_as(&mut old, true));
        assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(live.unknown_turn_stopped_by_reader);
        old.receive(json!({"type":"message_start","message":{
            "role":"user","timestamp":7,"content":"A later prompt before its start"
        }}))
        .unwrap();
        old.maintain_turn_outcome(Some(chat::UnknownTurnOutcome {
            finished_at: 42,
            stopped_by_reader: live.unknown_turn_stopped_by_reader,
        }));
        drop(old);

        let reopen = |messages: Vec<Value>| {
            let mut adapter = Omp {
                expected_session: Some(SESSION.into()),
                saved_outcome: Some(saved_outcome::SavedOutcome::new(root.clone(), true)),
                ..Omp::default()
            };
            let mut live = HistoryHarness::default();
            let state = adapter.request("get_state");
            let attached = adapter.receive(state_reply(&state, SESSION)).unwrap();
            let page = write(&attached, "get_messages_page");
            live.apply_step(attached);
            live.apply_step(adapter.receive(json!({"type":"response","command":"get_messages_page",
                "id":page["id"],"success":true,"data":{"messages":messages,"nextCursor":null}
            })).unwrap());
            (adapter, live)
        };
        let mut edited = reply.clone();
        edited["content"][0]["text"] = "Later work".into();
        let (mut mismatched, mismatch) = reopen(vec![prompt.clone(), edited]);
        assert_eq!(mismatch.finished_at, None);
        assert_ne!(mismatch.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(!mismatch.unknown_turn_stopped_by_reader);
        let (mut reopened, restored) = reopen(vec![prompt.clone(), reply.clone()]);
        assert_eq!(restored.finished_at, Some(42));
        assert_eq!(restored.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(restored.unknown_turn_stopped_by_reader);
        assert!(
            restored.completions.is_empty(),
            "restoring history must not notify again"
        );

        let active_receipt = crate::instance::owned_lock(
            &root.join(format!("{SESSION}.json")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let refusal = reopened
            .command(Command::Prompt {
                text: "A later prompt".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            })
            .unwrap_err();
        assert!(refusal.contains("Could not save the previous Oh My Pi turn state"));
        drop(active_receipt);

        // Previously another conversation could hold this shared lock while
        // the start queued an unlink that died with the actor. Returning via
        // /tree makes the old projected exchange match again.
        let _other_conversation = crate::instance::owned_lock(
            &directory.path().join("receipts.lock"),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        mismatched.receive(json!({"type":"agent_start"})).unwrap();
        drop(mismatched);
        let (_, after_mismatch_start) = reopen(vec![prompt.clone(), reply.clone()]);
        assert_eq!(after_mismatch_start.finished_at, None);

        let mut restored = restored;
        restored.apply_step(reopened.receive(json!({"type":"agent_start"})).unwrap());
        assert_eq!(restored.turn_generation, live.turn_generation);
        assert!(!restored.unknown_turn_stopped_by_reader);
        // An unconfirmed stop from outside the reader's chat closes the
        // replacement process's first turn, with the same generation.
        restored.apply_step(stop_legacy_pause(&mut reopened));
        assert_eq!(restored.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(!restored.unknown_turn_stopped_by_reader);
        reopened.maintain_turn_outcome(Some(chat::UnknownTurnOutcome {
            finished_at: 43,
            stopped_by_reader: restored.unknown_turn_stopped_by_reader,
        }));
        let (_, after_new_start) = reopen(vec![prompt, reply]);
        assert_eq!(after_new_start.finished_at, None);
    }

    #[test]
    fn a_legacy_stop_between_loops_interrupts_the_paused_managed_run() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let (mut adapter, run, _) = captured_legacy_run(true, "stop");
        let idle = stop_legacy_pause(&mut adapter);
        assert!(!adapter.activity.is_busy());
        assert!(adapter.execution.is_none());
        assert!(idle.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Interrupted
            },
        }));
        // The original prompt may have succeeded before OMP rewrote its end,
        // so the conversation is told its outcome is unknown: neither a
        // success nor a cancellation, and not left to read as a finish.
        let outcomes: Vec<_> = idle
            .events
            .iter()
            .filter_map(|event| match event {
                Event::TurnFinished { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect();
        assert_eq!(outcomes, [Kind::Interrupted]);
        assert_eq!(idle.execution_without_usage, Some(run));
        assert!(
            adapter
                .command_for_run(
                    crate::model::RunId::new(),
                    Command::Prompt {
                        text: "Next".into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .is_ok()
        );
    }

    #[test]
    fn a_legacy_stop_between_loops_holds_sends_for_a_pending_slash_receipt() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            async_slash_commands: Some(HashMap::from([(
                "slow-extension".to_owned(),
                AsyncSlashCommand::Extension,
            )])),
            ..Omp::default()
        };
        let prompt = |text: &str| Command::Prompt {
            text: text.into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let run = RunId::new();
        let send = adapter
            .command_for_run(run, prompt("/slow-extension"))
            .unwrap();
        let id = &send.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(adapter.execution.as_ref().unwrap().slash_receipt_pending);

        let idle = stop_legacy_pause(&mut adapter);
        assert!(idle.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Interrupted
            },
        }));
        assert!(matches!(
            &idle.execution_capture,
            Some(ExecutionCapture::Discard { run: actual, .. }) if *actual == run
        ));
        assert!(
            !idle
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { key: Some(_), .. }))
        );
        assert!(!adapter.activity.is_busy());
        assert!(
            adapter
                .command_for_run(RunId::new(), prompt("Next"))
                .is_err()
        );
        adapter
            .receive(json!({"type":"prompt_result","id":id,"agentInvoked":false}))
            .unwrap();
        assert!(
            adapter
                .command_for_run(RunId::new(), prompt("Next"))
                .is_ok()
        );
    }

    #[test]
    fn stale_legacy_abort_proof_cannot_settle_a_resumed_managed_turn() {
        use crate::{agent_execution::ProviderEvent, notifications::Kind};
        for acknowledge_before_resume in [false, true] {
            let (mut adapter, run, _) = captured_legacy_run(true, "stop");
            let prompt = adapter.execution.as_ref().unwrap().request.clone();
            let interrupt = adapter.command(Command::Interrupt).unwrap();
            adapter
                .receive(json!({"type":"agent_end","isTerminal":false}))
                .unwrap();
            let ack = abort_reply(&interrupt.writes[0]);
            let probe = acknowledge_before_resume.then(|| {
                let step = adapter.receive(ack.clone()).unwrap();
                state_reply(&step.writes[0], adapter.session_id.as_deref().unwrap())
            });

            adapter.receive(json!({"type":"agent_start"})).unwrap();
            adapter
                .receive(json!({"type":"agent_end","isTerminal":false}))
                .unwrap();
            let stale = adapter.receive(probe.unwrap_or(ack)).unwrap();
            assert!(stale.writes.is_empty());
            assert!(!stale.events.iter().any(|event| matches!(
                event,
                Event::Execution { .. } | Event::TurnSettled | Event::TurnFinished { .. }
            )));
            assert!(adapter.activity.is_busy());
            let mut result = adapter
                .receive(json!({"type":"prompt_result","id":prompt,"status":"completed"}))
                .unwrap();
            result.events.extend(
                adapter
                    .receive(json!({"type":"agent_end","isTerminal":true}))
                    .unwrap()
                    .events,
            );
            assert!(result.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Finished {
                    outcome: Kind::Succeeded
                },
            }));
        }
    }

    #[test]
    fn a_legacy_abort_does_not_settle_an_unaccepted_managed_prompt() {
        let (mut adapter, _, _) = captured_legacy_run(false, "stop");
        let prompt = adapter.execution.as_ref().unwrap().request.clone();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
        assert!(acknowledged.writes.is_empty());
        assert!(adapter.activity.is_busy());
        assert_eq!(
            adapter
                .execution
                .as_ref()
                .map(|execution| execution.request.as_str()),
            Some(prompt.as_str()),
        );
    }

    #[test]
    fn an_idle_compaction_returns_to_ready_without_settling_a_turn() {
        let mut adapter = Omp {
            ready: true,
            ..Omp::default()
        };

        let compacting = adapter
            .receive(json!({"type":"auto_compaction_start","reason":"idle"}))
            .unwrap();
        assert!(compacting.events.contains(&Event::Status {
            busy: true,
            detail: "Compacting".into(),
        }));
        let compacted = adapter
            .receive(json!({"type":"auto_compaction_end","aborted":false,"willRetry":false}))
            .unwrap();
        assert!(compacted.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(
            !compacted
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
        );
    }

    #[test]
    fn a_state_reply_from_before_a_turn_keeps_its_activity_and_updates_metadata() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let request = adapter.request("get_state");
        adapter.receive(json!({"type":"agent_start"})).unwrap();

        let mut reply = state_reply(&request, "session");
        reply["data"]["sessionName"] = "Updated session name".into();
        reply["data"]["interruptMode"] = "wait".into();
        let step = adapter.receive(reply).unwrap();

        assert!(step.events.contains(&Event::Status {
            busy: true,
            detail: "Working".into(),
        }));
        assert!(step.events.contains(&Event::Session {
            id: "session".into(),
            title: Some("Updated session name".into()),
        }));
        assert!(step.events.contains(&Event::InterruptMode("wait".into())));
    }

    #[test]
    fn switching_sessions_rechecks_unscoped_activity_before_loading_history() {
        for turn_in_new_session in [false, true] {
            let mut adapter = Omp {
                ready: true,
                session_id: Some("old".into()),
                ..Omp::default()
            };
            let request = adapter.request("get_state");
            adapter.receive(json!({"type":"agent_start"})).unwrap();

            let switched = adapter.receive(state_reply(&request, "new")).unwrap();
            assert_eq!(adapter.session_id.as_deref(), Some("new"));
            assert!(switched.events.contains(&Event::Ready(false)));
            assert!(switched.events.contains(&Event::Status {
                busy: true,
                detail: "Loading conversation".into(),
            }));
            assert_eq!(switched.writes.len(), 1);
            assert_eq!(switched.writes[0]["type"], "get_state");
            assert_ne!(switched.writes[0]["id"], request["id"]);

            if turn_in_new_session {
                // The start arrived after the new session was confirmed.
                let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
                assert!(started.events.contains(&Event::TurnStartConfirmed));
            }
            let mut loaded = adapter
                .receive(state_reply(&switched.writes[0], "new"))
                .unwrap();
            if turn_in_new_session {
                assert!(loaded.writes.is_empty());
                assert!(adapter.activity.is_busy());
                let ended = adapter
                    .receive(json!({"type":"agent_end","isTerminal":true}))
                    .unwrap();
                assert!(ended.events.contains(&Event::TurnSettled));
                let request = ended
                    .writes
                    .iter()
                    .find(|frame| frame["type"] == "get_state")
                    .unwrap();
                loaded = adapter.receive(state_reply(request, "new")).unwrap();
            }
            assert_eq!(loaded.writes.len(), 1);
            assert_eq!(loaded.writes[0]["type"], "get_messages_page");
            assert!(!adapter.activity.is_busy());
            let history = adapter
                .receive(page_reply(&loaded.writes[0], "New history", None))
                .unwrap();
            assert!(history.events.contains(&Event::Ready(true)));
        }
    }

    #[test]
    fn intermediate_agent_end_does_not_announce_or_settle_the_run() {
        let mut adapter = Omp::default();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter.receive(json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[]}})).unwrap();
        let intermediate = adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        assert!(
            !intermediate
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. } | Event::TurnSettled))
        );
        assert!(adapter.activity.is_busy());
        let terminal = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(terminal.events.iter().any(|event| matches!(
            event,
            Event::TurnFinished {
                outcome: crate::notifications::Kind::Succeeded,
                ..
            }
        )));
        assert!(
            terminal
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnSettled))
        );
    }

    #[test]
    fn an_omp_resume_requires_a_new_reply_to_prove_the_parent_outcome() {
        for yielded in [None, Some(true)] {
            let mut adapter = Omp::default();
            let start = json!({"type":"agent_start"});
            adapter.receive(start.clone()).unwrap();
            adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"assistant","stopReason":"stop","content":[]
                }}))
                .unwrap();
            let mut pause = json!({"type":"agent_end","isTerminal":false});
            if let Some(yielded) = yielded {
                pause["yielded"] = yielded.into();
            }
            adapter.receive(pause).unwrap();
            let resumed = adapter.receive(start).unwrap();
            assert!(adapter.activity.is_busy());
            assert!(!resumed.events.contains(&Event::TurnStarted));
            assert!(!resumed.events.contains(&Event::TurnStartConfirmed));
            let terminal = adapter.receive(json!({"type":"agent_end"})).unwrap();
            assert!(terminal.events.contains(&Event::TurnSettled));
            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { .. }))
            );
        }
    }

    /// oh-my-pi lists a skill as the command `skill:name`, which it runs from
    /// anywhere in a message, and loads only the first a message names.
    #[test]
    fn skills_are_listed_apart_from_commands_and_load_first_only() {
        let events = commands(&json!({"commands":[
            {"name":"compact","description":"Compact","source":"builtin"},
            {"name":"skill:review","description":"Review","source":"skill"},
            {"name":"skill:odd","description":"Not a skill","source":"prompt"},
        ]}));
        assert!(matches!(&events[0], Event::Commands(commands)
            if commands.iter().map(|c| c.name.as_str()).eq(["compact", "skill:odd"])));
        assert!(matches!(&events[1], Event::Skills(skills)
            if skills.len() == 1 && skills[0].name == "review" && skills[0].invocation == "/skill:review"));
    }

    #[test]
    fn usage_refresh_keeps_context_and_cumulative_totals_together() {
        let mut adapter = Omp::default();
        adapter.receive(json!({"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":100,"output":17},"cost":0.01}})).unwrap();
        let request = adapter.request("get_state");
        let step = adapter.receive(json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":"session","contextUsage":{"tokens":400,"contextWindow":1000}}})).unwrap();
        assert!(step.events.iter().any(|event| matches!(event, Event::Usage(usage)
            if usage.input_tokens == 100 && usage.output_tokens == 17 && usage.context_tokens == 400)));
        let step = adapter.receive(json!({"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":120,"output":23},"cost":0.02}})).unwrap();
        assert!(step.events.iter().any(|event| matches!(event, Event::Usage(usage)
            if usage.output_tokens == 23 && usage.context_tokens == 400 && usage.context_limit == 1000)));
    }

    /// The heading the surface draws over a conversation is the conversation's
    /// own name. A reader saw `irc` there, because the harness had labelled
    /// the session with the kind of event it was carrying.
    #[test]
    fn a_session_label_that_is_an_event_kind_is_not_a_heading() {
        let titled = |name: Value| {
            let mut adapter = Omp::default();
            let request = adapter.request("get_state");
            let step = adapter
                .receive(json!({"type":"response","id":request["id"],"command":"get_state","success":true,
                    "data":{"sessionId":"session","sessionName":name}}))
                .unwrap();
            step.events.iter().find_map(|event| match event {
                Event::Session { title, .. } => Some(title.clone()),
                _ => None,
            })
        };

        for label in ["irc", "system_notice", "#general", "notify:3", ""] {
            assert_eq!(
                titled(json!(label)),
                Some(None),
                "{label:?} is an internal label, not the name of a conversation"
            );
        }
        assert_eq!(
            titled(json!("Rework the status line")),
            Some(Some("Rework the status line".into())),
            "a conversation the reader named keeps its heading"
        );
        assert_eq!(titled(Value::Null), Some(None));
    }

    #[test]
    fn a_completed_turn_refreshes_the_provider_session_name() {
        let mut adapter = Omp::default();
        let state = |request: &Value, name: &str| {
            json!({"type":"response", "id":request["id"], "command":"get_state", "success":true,
                "data":{"sessionId":"session", "sessionName":name}})
        };
        let title = |title: &str| Event::Session {
            id: "session".into(),
            title: Some(title.into()),
        };
        let request = adapter.request("get_state");
        let initial = adapter
            .receive(state(&request, "Original session name"))
            .unwrap();
        assert!(initial.events.contains(&title("Original session name")));

        let ended = adapter
            .receive(json!({"type":"agent_end", "isTerminal":true}))
            .unwrap();
        let request = ended
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let refreshed = adapter.receive(state(request, "Renamed session")).unwrap();
        assert!(refreshed.events.contains(&title("Renamed session")));
    }

    /// Compaction's only visible effect is the context figure, so the reply
    /// to one has to ask for the session's state again. The surface draws
    /// that figure as a ring beside the composer's compact control, and a
    /// control whose effect never arrives reads as a control that does
    /// nothing.
    #[test]
    fn a_compaction_reply_asks_for_the_session_state_again() {
        let mut adapter = Omp {
            ready: true,
            ..Omp::default()
        };
        let requested = adapter.command(Command::Compact).unwrap();
        assert_eq!(requested.writes[0]["type"], "compact");
        assert!(adapter.compaction_pending());
        assert!(
            !adapter.compacting(),
            "submission does not confirm compaction"
        );
        let stale = adapter
            .receive(json!({
                "type":"response","id":"another","command":"compact","success":true,
            }))
            .unwrap();
        assert!(stale.writes.is_empty());
        assert!(adapter.compaction_pending());
        let step = adapter
            .receive(json!({"type":"response","id":requested.writes[0]["id"],"command":"compact","success":true,"data":{}}))
            .unwrap();
        assert!(!adapter.compaction_pending());
        assert!(step.compaction.is_none());
        let kinds = step
            .writes
            .iter()
            .map(|frame| frame["type"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        for expected in ["get_state", "get_session_stats"] {
            assert!(
                kinds.contains(&expected.to_owned()),
                "the compacted session's {expected} is never asked for: {kinds:?}"
            );
        }
        let state = step
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let refreshed = adapter
            .receive(json!({
                "type":"response","id":state["id"],"command":"get_state","success":true,
                "data":{"sessionId":"session","isStreaming":false,"isCompacting":false}
            }))
            .unwrap();
        assert!(
            refreshed
                .writes
                .iter()
                .all(|frame| frame["type"] != "get_messages_page")
        );
    }

    #[test]
    fn tracked_compaction_settles_only_on_its_matching_omp_reply() {
        let mut adapter = Omp {
            ready: true,
            ..Omp::default()
        };
        for (success, expected) in [
            (json!(true), CompactionOutcome::Completed),
            (
                json!(false),
                CompactionOutcome::Failed("Conversation is already compacted".into()),
            ),
            (
                Value::Null,
                CompactionOutcome::Unconfirmed(
                    "OMP did not report whether compaction succeeded".into(),
                ),
            ),
        ] {
            let request = adapter.tracked_compaction().unwrap();
            assert!(request.compaction.is_none());
            let id = request.writes[0]["id"].as_str().unwrap();
            let reply = |id: &str| {
                json!({
                    "type": "response", "id": id, "command": "compact",
                    "success": success, "error": "Conversation is already compacted",
                })
            };

            let stale = adapter.receive(reply("previous-request")).unwrap();
            assert!(stale.compaction.is_none());
            assert!(stale.writes.is_empty());
            assert!(adapter.compaction_pending());

            let settled = adapter.receive(reply(id)).unwrap();
            assert_eq!(settled.compaction, Some(expected));
            assert!(!adapter.compaction_pending());
            assert!(adapter.receive(reply(id)).unwrap().compaction.is_none());
        }
    }

    /// OMP answers every `compact` request by its ID, so a conversation
    /// switch while one runs leaves it to that reply rather than wedging it.
    #[test]
    fn a_compaction_outlasting_a_conversation_switch_settles_on_its_reply() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("old".into()),
            ..Omp::default()
        };
        let request = adapter.tracked_compaction().unwrap();
        let id = request.writes[0]["id"].as_str().unwrap().to_owned();
        let state = adapter.request("get_state");
        let switched = adapter.receive(state_reply(&state, "new")).unwrap();
        assert!(matches!(&switched.events[0], Event::Reset { .. }));
        assert!(adapter.compaction_pending());
        let settled = adapter
            .receive(json!({"type":"response","id":id,"command":"compact","success":true}))
            .unwrap();
        assert_eq!(settled.compaction, Some(CompactionOutcome::Completed));
        assert!(!adapter.compaction_pending());
    }

    #[test]
    fn exact_resume_refuses_a_different_conversation() {
        let mut adapter = Omp {
            expected_session: Some("expected".into()),
            ..Default::default()
        };
        let request = adapter.request("get_state");
        assert!(adapter.receive(json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":"other"}})).is_err());
        assert!(!adapter.ready);
    }

    #[test]
    fn notification_questions_preserve_omp_messages_without_prefill_values() {
        for method in ["select", "input", "editor", "confirm"] {
            let question = |message: &str, prefill: &str| {
                json!({
                    "type":"extension_ui_request", "id":"migration", "method":method,
                    "title":"Migration strategy", "message":message,
                    "placeholder":"Choose a strategy", "prefill":prefill,
                    "options":["Keep", "Replace"]
                })
            };
            let receipts = crate::chat::runtime::notification_frames_for_test(
                Box::new(Omp {
                    ready: true,
                    ..Default::default()
                }),
                vec![
                    question(
                        "Which migration strategy should be used?",
                        "PRIVATE_PREFILL",
                    ),
                    question("Updated question: keep config_file.rs?", "PRIVATE_PREFILL"),
                    question(
                        "Updated question: keep config_file.rs?",
                        "EDITED_PRIVATE_PREFILL",
                    ),
                ],
                false,
            );
            assert_eq!(
                receipts.len(),
                2,
                "prefill changes must not notify: {method}"
            );
            for (index, expected) in [
                "Which migration strategy should be used?",
                "Updated question: keep config_file.rs?",
            ]
            .into_iter()
            .enumerate()
            {
                let (evidence, content) = &receipts[index];
                assert_eq!(evidence.kind, crate::notifications::Kind::Waiting);
                assert_eq!(
                    content.request,
                    Some(crate::notifications::RequestType::Question)
                );
                assert!(
                    content.preview.starts_with(expected),
                    "{method}: {}",
                    content.preview
                );
                assert!(!content.preview.contains("PRIVATE_PREFILL"));
            }
            assert_ne!(receipts[0].0.key, receipts[1].0.key);
        }
    }

    #[test]
    fn extension_questions_include_fieldless_confirmation_without_tool_approval() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        for method in ["select", "input", "editor", "confirm"] {
            let requested = adapter.receive(json!({"type":"extension_ui_request","id":method,"method":method,"title":"Question","message":"Continue?","options":["One","Two"]})).unwrap();
            assert!(
                matches!(&requested.events[0], Event::Request(request) if request.kind == crate::chat::RequestKind::Question && request.fields.is_empty() == (method == "confirm"))
            );
            let response = adapter
                .command(Command::Answer {
                    request_id: method.into(),
                    action: "submit".into(),
                    answers: vec![Answer {
                        field: "value".into(),
                        values: vec!["One".into()],
                    }],
                })
                .unwrap();
            let expected = if method == "confirm" {
                json!({"type":"extension_ui_response","id":method,"confirmed":true})
            } else {
                json!({"type":"extension_ui_response","id":method,"value":"One"})
            };
            assert_eq!(response.writes, vec![expected]);
        }
    }

    #[test]
    fn cancelled_interaction_cannot_be_answered_or_approved_late() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let request = adapter.receive(json!({"type":"extension_ui_request","id":"permission","method":"confirm","title":"Allow write?","message":"src/main.rs"})).unwrap();
        assert!(request.writes.is_empty());
        assert!(
            matches!(&request.events[0], Event::Request(request) if request.actions.iter().any(|choice|choice.id=="cancel"))
        );
        adapter.receive(json!({"type":"extension_ui_request","id":"cancel-notice","method":"cancel","targetId":"permission"})).unwrap();
        assert!(
            adapter
                .command(Command::Answer {
                    request_id: "permission".into(),
                    action: "submit".into(),
                    answers: Vec::new()
                })
                .is_err()
        );
    }

    #[test]
    fn paired_live_and_saved_history_preserves_command_and_answer_through_store() {
        use crate::chat::runtime::history_test::HistoryHarness;

        let user = json!({"role":"user","timestamp":1,"content":"Print hello"});
        let call = json!({"role":"assistant","timestamp":2,"content":[{
            "type":"toolCall","id":"paired-command","name":"bash",
            "arguments":{"command":"printf hello"}}]});
        let result = json!({"role":"toolResult","timestamp":3,
            "toolCallId":"paired-command","toolName":"bash","isError":false,
            "content":[{"type":"text","text":"hello"}],"details":{"exitCode":0}});
        let answer = json!({"role":"assistant","timestamp":4,"stopReason":"stop",
            "content":[{"type":"text","text":"Hello"}]});
        let mut live_adapter = Omp::default();
        let mut live = HistoryHarness::default();
        for frame in [
            json!({"type":"message_start","message":user.clone()}),
            json!({"type":"agent_start"}),
            json!({"type":"tool_execution_start","toolCallId":"paired-command",
                "toolName":"bash","args":{"command":"printf hello"}}),
            json!({"type":"tool_execution_end","toolCallId":"paired-command",
                "toolName":"bash","isError":false,"result":{
                    "content":[{"type":"text","text":"hello"}],"details":{"exitCode":0}}}),
            json!({"type":"message_update","message":{"role":"assistant","timestamp":4},
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hel"}}),
            json!({"type":"message_update","message":{"role":"assistant","timestamp":4},
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"lo"}}),
            json!({"type":"message_end","message":answer.clone()}),
            json!({"type":"agent_end","isTerminal":true,"messages":[answer.clone()]}),
        ] {
            live.apply(live_adapter.receive(frame).unwrap().events);
        }

        let mut saved_adapter = Omp::default();
        let page = saved_adapter.history_page(None);
        let mut saved = HistoryHarness::default();
        saved.apply(
            saved_adapter
                .receive(json!({"type":"response","id":page["id"],
                    "command":"get_messages_page","success":true,"data":{
                        "messages":[user,call,result,answer],"nextCursor":null,"totalMessages":4}}))
                .unwrap()
                .events,
        );

        // Saved calls and results are separate messages, but restore the same
        // command row; reading them must not announce a fresh completion.
        assert!(matches!(
            live.completions.as_slice(),
            [Event::TurnFinished {
                outcome: crate::notifications::Kind::Succeeded,
                ..
            }]
        ));
        live.assert_matches(&mut saved);
        assert_eq!(live.snapshot.items.len(), 3);
        assert_eq!(live.snapshot.items[0].id, "user:1:0");
        assert_eq!(live.snapshot.items[0].role, Role::User);
        assert!(
            matches!(&live.snapshot.items[0].content, ItemContent::Text {
            text, thinking: false, phase: Phase::Final,
        } if text == "Print hello")
        );
        assert_eq!(live.snapshot.items[1].id, "tool:paired-command");
        assert_eq!(live.snapshot.items[1].role, Role::Assistant);
        assert!(
            matches!(&live.snapshot.items[1].content, ItemContent::Command {
            command, action: CommandAction::Run, status: ToolStatus::Succeeded,
            output, exit_code: Some(0), ..
        } if command == "printf hello" && output == "hello")
        );
        assert_eq!(live.snapshot.items[2].id, "assistant:4:0");
        assert_eq!(live.snapshot.items[2].role, Role::Assistant);
        assert!(
            matches!(&live.snapshot.items[2].content, ItemContent::Text {
            text, thinking: false, phase: Phase::Final,
        } if text == "Hello")
        );
    }

    #[test]
    fn same_timestamp_messages_survive_live_and_paged_reopen() {
        use crate::chat::runtime::history_test::HistoryHarness;

        let first = json!({"role":"user","timestamp":123,"content":"First queued prompt"});
        let second = json!({"role":"user","timestamp":123,"content":"Second queued prompt"});
        let third = json!({"role":"user","timestamp":123,"content":"Second queued prompt"});
        let intervening = json!({"role":"assistant","timestamp":124,"content":"Intervening reply"});
        let mut live_adapter = Omp::default();
        let mut live = HistoryHarness::default();
        for message in [&first, &intervening, &second, &third] {
            for kind in ["message_start", "message_end"] {
                live.apply_step(
                    live_adapter
                        .receive(json!({"type":kind,"message":message}))
                        .unwrap(),
                );
            }
        }
        let items = live.items();
        let prompts: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.content {
                ItemContent::Text { text, .. } if item.role == Role::User => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            prompts,
            [
                "First queued prompt",
                "Second queued prompt",
                "Second queued prompt"
            ]
        );

        let mut reopened = Omp::default();
        let mut saved = HistoryHarness::default();
        let first_page = reopened.history_page(None);
        let page = |request: &Value, messages: Value, cursor: Option<&str>| {
            json!({"type":"response","id":request["id"],"command":"get_messages_page",
                "success":true,"data":{"messages":messages,"nextCursor":cursor,"totalMessages":4}})
        };
        let step = reopened
            .receive(page(&first_page, json!([first, intervening]), Some("next")))
            .unwrap();
        let next = step.writes[0].clone();
        saved.apply_step(step);
        saved.apply_step(
            reopened
                .receive(page(&next, json!([second, third]), None))
                .unwrap(),
        );
        live.assert_matches(&mut saved);

        // A resumed turn can emit another message at that same timestamp.
        saved.apply_step(
            reopened
                .receive(json!({"type":"message_end","message":{
                    "role":"user","timestamp":123,"content":"Queued after reopening"
                }}))
                .unwrap(),
        );
        assert_eq!(saved.items().len(), 5);
    }

    #[test]
    fn same_timestamp_assistant_messages_stream_in_their_own_rows() {
        use crate::chat::runtime::history_test::HistoryHarness;

        let mut adapter = Omp::default();
        let mut live = HistoryHarness::default();
        for (index, prefix) in ["First", "Second"].into_iter().enumerate() {
            let message = json!({"role":"assistant","timestamp":123});
            let apply = |adapter: &mut Omp, live: &mut HistoryHarness, frame: Value| {
                live.apply_step(adapter.receive(frame).unwrap());
            };
            apply(
                &mut adapter,
                &mut live,
                json!({"type":"message_start","message":message}),
            );
            for delta in [prefix, " reply"] {
                apply(
                    &mut adapter,
                    &mut live,
                    json!({
                        "type":"message_update","message":message,
                        "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":delta}
                    }),
                );
            }
            let partial = live.items();
            assert_eq!(partial.len(), index + 1);
            let text = format!("{prefix} reply");
            assert!(
                matches!(&partial[index].content, ItemContent::Text { text: body, .. } if body == &text)
            );
            apply(
                &mut adapter,
                &mut live,
                json!({"type":"message_end","message":{
                    "role":"assistant","timestamp":123,"content":[{"type":"text","text":text}]
                }}),
            );
            let completed = live.items();
            assert_eq!(completed.len(), index + 1);
            assert_eq!(completed[index].id, partial[index].id);
            assert!(
                matches!(&completed[index].content, ItemContent::Text { text: body, .. } if body == &text)
            );
        }
    }

    #[test]
    fn late_response_ids_and_live_rpc_ids_share_saved_occurrence_keys() {
        use crate::chat::runtime::history_test::HistoryHarness;

        let mut adapter = Omp::default();
        let mut live = HistoryHarness::default();
        let first = json!({"role":"assistant","timestamp":123,"provider":"anthropic",
            "responseId":"reply-one","content":[{"type":"text","text":"First reply"}]});
        let second = json!({"role":"assistant","timestamp":123,
            "content":[{"type":"text","text":"Second reply"}]});
        for frame in [
            json!({"type":"message_start","message":{"role":"assistant","timestamp":123,
                "provider":"anthropic","content":[]}}),
            json!({"type":"message_update","message":{"role":"assistant","timestamp":123},
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"First reply"}}),
            json!({"type":"message_end","message":first}),
            json!({"type":"message_start","messageId":"reply-two","message":{"role":"assistant","timestamp":123}}),
            json!({"type":"message_end","messageId":"reply-two","message":second}),
        ] {
            live.apply_step(adapter.receive(frame).unwrap());
        }
        let live_items = live.items();
        assert_eq!(
            live_items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["assistant:123:0", "assistant:123:occurrence:2:0"]
        );

        let mut reopened = Omp::default();
        let request = reopened.history_page(None);
        let mut saved = HistoryHarness::default();
        saved.apply_step(
            reopened
                .receive(json!({"type":"response","id":request["id"],
            "command":"get_messages_page","success":true,
            "data":{"messages":[first,second],"nextCursor":null}}))
                .unwrap(),
        );
        live.assert_matches(&mut saved);
    }

    #[test]
    fn streamed_and_completed_text_share_identity_and_commands_are_visible() {
        let mut adapter = Omp::default();
        let delta = adapter.receive(json!({"type":"message_update","message":{"role":"assistant","timestamp":123},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"hello"}})).unwrap();
        let end = adapter.receive(json!({"type":"message_end","message":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello"}]}})).unwrap();
        let Event::TextDelta { id, .. } = &delta.events[0] else {
            panic!("delta")
        };
        assert!(matches!(&end.events[0],Event::Item(item) if &item.id==id));
        let command = adapter
            .receive(json!({"type":"command_output","text":"Current model: example"}))
            .unwrap();
        assert!(
            matches!(&command.events[0],Event::Item(Item{content:ItemContent::Text{text,..},..}) if text=="Current model: example")
        );
    }

    #[test]
    fn state_queue_contents_preserve_duplicates_and_older_providers_use_local_queueing() {
        for contents in [None, Some(json!(["next", "next", ""]))] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                ..Omp::default()
            };
            let request = adapter.request("get_state");
            let mut data = json!({"sessionId":"session", "isStreaming":true});
            if let Some(contents) = &contents {
                data["queuedMessages"] = json!({"followUp":contents});
            }
            let response = adapter.receive(json!({"type":"response", "command":"get_state", "id":request["id"], "success":true,"data":data})).unwrap();
            assert!(response.events.iter().any(|event| matches!(event, Event::Capabilities(caps) if caps.queue == contents.is_some())));
            assert!(response.events.iter().any(|event| matches!(event, Event::Capabilities(caps) if !caps.stop_subagent && !caps.interrupt_stops_background)));
            if contents.is_some() {
                assert!(response.events.iter().any(|event| matches!(event, Event::QueueChanged(messages) if messages.len()==3 && messages[0].text==messages[1].text && messages[2].text.is_empty())));
            }
        }
    }

    #[test]
    fn queue_ack_and_live_user_echo_refresh_authoritative_state() {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let ack = adapter
            .receive(json!({"type":"response","command":"follow_up","id":"queue-1","success":true}))
            .unwrap();
        assert_eq!(ack.writes[0]["type"], "get_state");
        let echo = adapter.receive(json!({"type":"message_start","message":{"role":"user","timestamp":123,"content":"next"}})).unwrap();
        assert_eq!(echo.writes[0]["type"], "get_state");
    }

    fn state_reply(request: &Value, id: &str) -> Value {
        json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":id,"isStreaming":false,"isCompacting":false}})
    }

    fn abort_reply(request: &Value) -> Value {
        json!({"type":"response","id":request["id"],"command":"abort","success":true})
    }

    fn page_reply(request: &Value, message: &str, cursor: Option<&str>) -> Value {
        json!({"type":"response","id":request["id"],"command":"get_messages_page","success":true,"data":{"messages":[{"role":"user","timestamp":1,"content":message}],"nextCursor":cursor,"totalMessages":if cursor.is_some(){2}else{1}}})
    }

    fn page_failure(request: &Value, code: &str) -> Value {
        json!({"type":"response","id":request["id"],"command":"get_messages_page","success":false,"code":code,"error":"History unavailable"})
    }

    fn write(step: &Step, kind: &str) -> Value {
        step.writes
            .iter()
            .find(|frame| frame["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} in {:?}", step.writes))
            .clone()
    }

    #[test]
    fn history_recovery_loads_the_active_snapshot_before_enabling_commands() {
        use crate::chat::runtime::history_test::HistoryHarness;

        for branched in [false, true] {
            for published_prefix in [false, true] {
                for code in ["session_busy", "stale_cursor"] {
                    let mut adapter = Omp::default();
                    let mut stored = HistoryHarness::default();
                    let hello = adapter.receive(json!({"type":"ready"})).unwrap();
                    let refresh = adapter.receive(json!({"type":"response","id":hello.writes[0]["id"],"command":"negotiate_protocol","success":true})).unwrap();
                    let state = write(&refresh, "get_state");
                    let mut loaded = adapter.receive(state_reply(&state, "original")).unwrap();
                    let mut page = write(&loaded, "get_messages_page");
                    stored.apply_step(loaded);
                    let session = if branched {
                        stored.apply_step(
                            adapter
                                .receive(page_reply(&page, "Original history", None))
                                .unwrap(),
                        );
                        let branch = adapter
                            .command(Command::Branch {
                                id: Some("entry".into()),
                            })
                            .unwrap();
                        let switched = adapter.receive(json!({"type":"response","id":branch.writes[0]["id"],"command":"branch","success":true,"data":{"text":"Selected prompt"}})).unwrap();
                        let state = write(&switched, "get_state");
                        stored.apply_step(switched);
                        loaded = adapter.receive(state_reply(&state, "branched")).unwrap();
                        page = write(&loaded, "get_messages_page");
                        stored.apply_step(loaded);
                        "branched"
                    } else {
                        "original"
                    };
                    if published_prefix {
                        let partial = adapter
                            .receive(page_reply(&page, "Earlier page", Some("next")))
                            .unwrap();
                        page = write(&partial, "get_messages_page");
                        stored.apply_step(partial);
                        assert_eq!(stored.items().len(), 1);
                    }

                    let refused = adapter.receive(page_failure(&page, code)).unwrap();
                    assert!(
                        refused.events.is_empty(),
                        "branched={branched} published_prefix={published_prefix} code={code}"
                    );
                    assert!(adapter.command(Command::ListBranches).is_err());
                    assert_eq!(adapter.initialization_pending(), !branched);
                    let probe = if code == "session_busy" {
                        assert!(refused.writes.is_empty());
                        let at = adapter.metadata_wake().unwrap().retry_at.unwrap();
                        assert!(
                            adapter
                                .history_wake(at - Duration::from_millis(1))
                                .is_none()
                        );
                        let first_probe = adapter.history_wake(at).unwrap();
                        let mut still_busy = state_reply(&first_probe.writes[0], session);
                        still_busy["data"]["isCompacting"] = true.into();
                        let waiting = adapter.receive(still_busy).unwrap();
                        assert!(waiting.writes.is_empty());
                        assert!(!stored.ready);
                        let at = adapter.metadata_wake().unwrap().retry_at.unwrap();
                        write(&adapter.history_wake(at).unwrap(), "get_state")
                    } else {
                        write(&refused, "get_state")
                    };
                    let resumed = adapter.receive(state_reply(&probe, session)).unwrap();
                    let retry = write(&resumed, "get_messages_page");
                    let kept_prefix = published_prefix && code == "session_busy";
                    assert_eq!(retry["cursor"].as_str(), kept_prefix.then_some("next"));
                    stored.apply_step(resumed);
                    assert_eq!(stored.items().len(), usize::from(kept_prefix));

                    // Even a duplicate error for the abandoned request must
                    // leave the replacement page and its deadline intact.
                    let late = adapter
                        .receive(page_failure(&page, "stale_cursor"))
                        .unwrap();
                    assert!(late.events.is_empty() && late.writes.is_empty());
                    let mut completed = page_reply(&retry, "Current history", None);
                    completed["data"]["messages"][0]["timestamp"] = 2.into();
                    stored.apply_step(adapter.receive(completed).unwrap());

                    let texts = stored
                        .items()
                        .into_iter()
                        .map(|item| match item.content {
                            ItemContent::Text { text, .. } => text,
                            other => panic!("unexpected item: {other:?}"),
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        texts,
                        if kept_prefix {
                            vec!["Earlier page", "Current history"]
                        } else {
                            vec!["Current history"]
                        }
                    );
                    assert_eq!(stored.session_id.as_deref(), Some(session));
                    if branched {
                        assert_eq!(stored.composer.as_deref(), Some("Selected prompt"));
                    }
                    assert!(stored.ready);
                    assert!(!adapter.initialization_pending());
                    assert!(adapter.metadata_wake().is_none());
                    assert_eq!(
                        write(
                            &adapter
                                .command(Command::Prompt {
                                    text: "Continue the conversation".into(),
                                    attachments: Vec::new(),
                                    mode: PromptMode::Send,
                                })
                                .unwrap(),
                            "prompt"
                        )["message"],
                        "Continue the conversation"
                    );
                }
            }
        }
    }

    #[test]
    fn history_recovery_timeout_closes_first_attach_and_allows_refresh_after_branch() {
        for started in [false, true] {
            let mut adapter = Omp {
                started,
                session_id: Some("current".into()),
                ..Default::default()
            };
            let page = adapter.history_page(None);
            adapter
                .receive(page_failure(&page, "session_busy"))
                .unwrap();
            let at = adapter.metadata_wake().unwrap().retry_at.unwrap();
            let probe = write(&adapter.history_wake(at).unwrap(), "get_state");
            let deadline = adapter.metadata_wake().unwrap().retry_at.unwrap();
            let timeout = adapter.history_wake(deadline).unwrap();
            assert!(adapter.metadata_wake().is_none());
            assert!(timeout.writes.is_empty());
            if started {
                assert!(matches!(&timeout.events[..], [Event::HistoryError(_)]));
                let late = adapter.receive(state_reply(&probe, "current")).unwrap();
                assert!(late.writes.is_empty());
                let refresh = adapter.command(Command::Refresh).unwrap();
                let state = write(&refresh, "get_state");
                let resumed = adapter.receive(state_reply(&state, "current")).unwrap();
                let page = write(&resumed, "get_messages_page");
                let loaded = adapter
                    .receive(page_reply(&page, "Restored", None))
                    .unwrap();
                assert!(loaded.events.contains(&Event::HistoryRecovered));
                assert!(loaded.events.contains(&Event::Ready(true)));
            } else {
                assert!(matches!(
                    &timeout.events[..],
                    [Event::Error { fatal: true, .. }]
                ));
                assert!(adapter.command(Command::Refresh).is_err());
            }
        }
    }

    #[test]
    fn history_restart_keeps_the_active_sessions_extension_request() {
        use crate::chat::runtime::history_test::HistoryHarness;

        let mut adapter = Omp {
            session_id: Some("branch".into()),
            started: true,
            ..Default::default()
        };
        let mut stored = HistoryHarness::default();
        let first = adapter.history_page(None);
        let partial = adapter
            .receive(page_reply(&first, "Obsolete", Some("next")))
            .unwrap();
        let page = write(&partial, "get_messages_page");
        stored.apply_step(partial);
        stored.apply_step(adapter.receive(json!({"type":"extension_ui_request","id":"confirm","method":"confirm","title":"Continue?"})).unwrap());

        let stale = adapter
            .receive(page_failure(&page, "stale_cursor"))
            .unwrap();
        let state = write(&stale, "get_state");
        let restarted = adapter.receive(state_reply(&state, "branch")).unwrap();
        stored.apply_step(restarted);
        assert!(stored.items().is_empty());
        assert!(
            stored
                .requests
                .iter()
                .any(|request| request.id == "confirm")
        );
        let answer = adapter
            .command(Command::Answer {
                request_id: "confirm".into(),
                action: "submit".into(),
                answers: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            answer.writes,
            [json!({"type":"extension_ui_response","id":"confirm","confirmed":true})]
        );
    }

    #[test]
    fn empty_history_confirms_the_opening_only_after_valid_pages() {
        for (messages, expected) in [(json!([]), true), (Value::Null, false)] {
            let mut adapter = Omp::default();
            let first = adapter.history_page(None);
            let partial = adapter
                .receive(json!({
                    "type":"response","id":first["id"],"command":"get_messages_page","success":true,
                    "data":{"messages":messages,"nextCursor":"next"}
                }))
                .unwrap();
            assert!(!partial.events.contains(&Event::OpeningHistoryComplete));
            let finished = adapter
                .receive(json!({
                    "type":"response","id":partial.writes[0]["id"],"command":"get_messages_page","success":true,
                    "data":{"messages":[]}
                }))
                .unwrap();
            assert_eq!(
                finished.events.contains(&Event::OpeningHistoryComplete),
                expected
            );
            assert!(
                !finished
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::OpeningTitle(_)))
            );
        }
    }

    #[test]
    fn asynchronous_local_session_switch_reloads_history_and_rejects_old_pages() {
        let mut adapter = Omp {
            session_id: Some("old".into()),
            ..Default::default()
        };
        let initial = adapter.request("get_state");
        let initial = adapter.receive(state_reply(&initial, "old")).unwrap();
        let first_page = initial
            .writes
            .iter()
            .find(|request| request["type"] == "get_messages_page")
            .unwrap();
        let old = adapter
            .receive(page_reply(
                first_page,
                "Old conversation",
                Some("old-cursor"),
            ))
            .unwrap();
        let stale_page = &old.writes[0];
        assert_eq!(stale_page["cursor"], "old-cursor");
        adapter.receive(json!({"type":"extension_ui_request","id":"old-permission","method":"confirm","title":"Allow?"})).unwrap();
        let acknowledged = adapter
            .receive(json!({"type":"response","id":"slash","command":"prompt","success":true}))
            .unwrap();
        assert!(acknowledged.writes.is_empty());
        let completed = adapter
            .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
            .unwrap();
        let state = completed
            .writes
            .iter()
            .find(|request| request["type"] == "get_state")
            .unwrap();
        let switched = adapter.receive(state_reply(state, "new")).unwrap();
        assert!(matches!(&switched.events[0], Event::Reset { .. }));
        assert!(
            switched
                .events
                .iter()
                .any(|event| matches!(event,Event::Session {id,..} if id=="new"))
        );
        assert_eq!(adapter.session_id.as_deref(), Some("new"));
        let page = switched
            .writes
            .iter()
            .find(|request| request["type"] == "get_messages_page")
            .unwrap();
        assert!(page.get("cursor").is_none());
        let stale = adapter
            .receive(page_reply(
                stale_page,
                "Stale conversation",
                Some("stale-next"),
            ))
            .unwrap();
        assert!(stale.events.is_empty());
        assert!(stale.writes.is_empty());
        let stale_failure = adapter
            .receive(page_failure(stale_page, "session_busy"))
            .unwrap();
        assert!(stale_failure.events.is_empty() && stale_failure.writes.is_empty());
        assert!(adapter.metadata_wake().is_none());
        assert!(!adapter.ready);
        let loaded = adapter
            .receive(page_reply(page, "New conversation", Some("new-cursor")))
            .unwrap();
        assert!(loaded.events.iter().any(|event|matches!(event,Event::Item(Item {content:ItemContent::Text {text,..},..}) if text=="New conversation")));
        assert!(!loaded.events.iter().any(|event| matches!(
            event,
            Event::OpeningTitle(_) | Event::OpeningHistoryComplete
        )));
        assert_eq!(loaded.writes[0]["cursor"], "new-cursor");
        let finished = adapter
            .receive(page_reply(&loaded.writes[0], "Second page", None))
            .unwrap();
        let naming_events = finished
            .events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    Event::OpeningTitle(_) | Event::OpeningHistoryComplete
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            naming_events,
            [
                &Event::OpeningTitle(chat::OpeningTitle::Prompt("New conversation".into())),
                &Event::OpeningHistoryComplete,
            ]
        );
        assert!(
            finished
                .events
                .iter()
                .any(|event| matches!(event, Event::Status { busy: false, .. }))
        );
        assert!(adapter.ready);
        // A sender waits for this rather than for a refusal.
        assert!(finished.events.contains(&Event::Ready(true)));
        assert!(
            adapter
                .command(Command::Answer {
                    request_id: "old-permission".into(),
                    action: "submit".into(),
                    answers: Vec::new()
                })
                .is_err()
        );
    }

    #[test]
    fn stale_state_reply_cannot_restore_old_cli_identity() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("old".into()),
            ..Default::default()
        };
        let previous = adapter.request("get_state");
        let completion = adapter
            .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
            .unwrap();
        let current = completion
            .writes
            .iter()
            .find(|request| request["type"] == "get_state")
            .unwrap();
        adapter.receive(state_reply(current, "new")).unwrap();
        let stale = adapter.receive(state_reply(&previous, "old")).unwrap();
        assert!(stale.events.is_empty());
        assert!(stale.writes.is_empty());
        assert_eq!(adapter.session_id.as_deref(), Some("new"));
    }

    #[test]
    fn local_command_preserves_same_session_history_and_pending_permission() {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("same".into()),
            ..Default::default()
        };
        adapter.receive(json!({"type":"extension_ui_request","id":"permission","method":"confirm","title":"Allow?"})).unwrap();
        let completion = adapter
            .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
            .unwrap();
        let state = completion
            .writes
            .iter()
            .find(|request| request["type"] == "get_state")
            .unwrap();
        let unchanged = adapter.receive(state_reply(state, "same")).unwrap();
        assert!(
            !unchanged
                .events
                .iter()
                .any(|event| matches!(event, Event::Reset { .. }))
        );
        assert!(
            !unchanged
                .writes
                .iter()
                .any(|request| request["type"] == "get_messages_page")
        );
        let answer = adapter
            .command(Command::Answer {
                request_id: "permission".into(),
                action: "submit".into(),
                answers: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            answer.writes,
            vec![json!({"type":"extension_ui_response","id":"permission","confirmed":true})]
        );
        let slash = adapter
            .command(Command::Slash {
                command: "/check".into(),
            })
            .unwrap();
        let failure = adapter.receive(json!({"type":"response","id":slash.writes[0]["id"],"command":"prompt","success":false,"error":"Extension failed"})).unwrap();
        assert!(
            matches!(&failure.events[0],Event::Error {message,fatal:false} if message=="Extension failed")
        );
        assert!(failure.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into()
        }));
    }

    /// A reply the conversation needs before it takes commands that fails
    /// ends it, since it could never be ready; once ready, the same failure
    /// is only reported.
    #[test]
    fn a_failed_start_ends_the_conversation() {
        // Once started, a conversation loading another session is not ready
        // but is still not ended.
        for started in [false, true] {
            let mut adapter = Omp {
                started,
                ..Default::default()
            };
            assert_eq!(adapter.initialization_pending(), !started);
            let state = adapter.request("get_state");
            let failure = adapter
                .receive(json!({"type":"response","id":state["id"],"command":"get_state","success":false,"error":"No session"}))
                .unwrap();
            assert!(
                matches!(&failure.events[0], Event::Error { message, fatal } if message == "No session" && *fatal != started),
                "{:?}",
                failure.events
            );
        }
    }

    #[test]
    fn a_shell_tool_keeps_the_command_it_ran_once_only_its_result_is_left() {
        let mut adapter = Omp::default();
        let started = adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"},"intent":"Checking the crate"})).unwrap();
        assert!(matches!(&started.events[0],
            Event::Item(Item { content: ItemContent::Command { command, working_directory, action: CommandAction::Run, status: ToolStatus::Running, output, .. }, .. })
            if command == "cargo check" && working_directory == "/repo" && output.is_empty()));
        let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","isError":true,"result":{"content":[{"type":"text","text":"error[E0425]"}],"details":{"exitCode":101,"wallTimeMs":1520.5}}})).unwrap();
        let Event::Item(item) = &finished.events[0] else {
            panic!("item")
        };
        assert_eq!(item.id, "tool:call");
        assert!(matches!(&item.content,
            ItemContent::Command { label, command, working_directory, action: CommandAction::Run, status: ToolStatus::Failed, exit_code: Some(101), duration_ms: Some(1521), output }
            if label.is_empty() && command == "cargo check" && working_directory == "/repo" && output == "error[E0425]"));
        // The same completion arrives again as the tool-result message, which
        // must not degrade the step it already produced.
        let repeated = adapter.receive(json!({"type":"message_end","message":{"role":"toolResult","toolCallId":"call","toolName":"bash","content":[{"type":"text","text":"error[E0425]"}],"isError":true,"details":{"exitCode":101,"wallTimeMs":1520.5}}})).unwrap();
        assert!(matches!(&repeated.events[0],
            Event::Item(Item { content: ItemContent::Command { command, .. }, .. }) if command == "cargo check"));
    }

    #[test]
    fn an_argument_free_update_cannot_erase_the_command_a_call_started_with() {
        let mut adapter = Omp::default();
        adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"}})).unwrap();
        let progressed = adapter.receive(json!({"type":"tool_execution_update","toolCallId":"call","toolName":"bash","partialResult":{"content":[{"type":"text","text":"Checking cagents"}]}})).unwrap();
        assert!(matches!(&progressed.events[0],
            Event::Item(Item { content: ItemContent::Command { command, working_directory, status: ToolStatus::Running, output, .. }, .. })
            if command == "cargo check" && working_directory == "/repo" && output == "Checking cagents"));
        let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","result":{"content":[{"type":"text","text":"Finished"}],"details":{"exitCode":0}}})).unwrap();
        assert!(matches!(&finished.events[0],
            Event::Item(Item { content: ItemContent::Command { command, working_directory, status: ToolStatus::Succeeded, .. }, .. })
            if command == "cargo check" && working_directory == "/repo"));
    }

    /// A shell command's output is shown without the escapes it wrote for a
    /// terminal, while it runs and when it ends; a file that was read is not
    /// a terminal's output and is shown as it is.
    #[test]
    fn shell_output_loses_its_terminal_escapes_and_a_read_file_does_not() {
        let mut adapter = Omp::default();
        let output = |step: &Step| match &step.events[0] {
            Event::Item(Item {
                content: ItemContent::Command { output, .. },
                ..
            }) => output.clone(),
            other => panic!("{other:?}"),
        };
        adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"}})).unwrap();
        let progressed = adapter.receive(json!({"type":"tool_execution_update","toolCallId":"call","toolName":"bash","partialResult":{"content":[{"type":"text","text":"\u{1b}[32m    Checking\u{1b}[0m a\n 1/2\r 2/2"}]}})).unwrap();
        assert_eq!(output(&progressed), "    Checking a\n 2/2");
        let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","result":{"content":[{"type":"text","text":"\u{1b}[1;31merror\u{1b}[0m: failed\n"}],"details":{"exitCode":101}}})).unwrap();
        assert_eq!(output(&finished), "error: failed\n");
        adapter.receive(json!({"type":"tool_execution_start","toolCallId":"read","toolName":"read","args":{"path":"palette.txt"}})).unwrap();
        let read = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"read","toolName":"read","result":{"content":[{"type":"text","text":"red = \u{1b}[31m\n"}]}})).unwrap();
        assert_eq!(output(&read), "red = \u{1b}[31m\n");
    }

    #[test]
    fn a_long_session_stops_carrying_the_commands_of_its_oldest_calls() {
        let mut adapter = Omp::default();
        for index in 0..=MAX_CALLS {
            adapter.receive(json!({"type":"tool_execution_start","toolCallId":format!("call-{index}"),"toolName":"bash","args":{"command":format!("echo {index}"),"cwd":"/repo"}})).unwrap();
        }
        let evicted = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call-0","toolName":"bash","result":{"content":[{"type":"text","text":"0"}],"details":{"exitCode":0}}})).unwrap();
        assert!(matches!(&evicted.events[0],
            Event::Item(Item { content: ItemContent::Tool { name, .. }, .. }) if name == "bash"));
        let newest = adapter.receive(json!({"type":"tool_execution_end","toolCallId":format!("call-{MAX_CALLS}"),"toolName":"bash","result":{"content":[{"type":"text","text":"done"}],"details":{"exitCode":0}}})).unwrap();
        assert!(matches!(&newest.events[0],
            Event::Item(Item { content: ItemContent::Command { command, .. }, .. })
            if command == &format!("echo {MAX_CALLS}")));
    }

    #[test]
    fn a_moved_file_reports_the_path_it_came_from_rather_than_an_edit() {
        let adapter = Omp::default();
        let content = adapter.result(
            "call",
            "edit",
            "Renamed src/old.rs".into(),
            &json!({"path":"src/new.rs","sourcePath":"src/old.rs","op":"update","diff":"@@ -1 +1 @@\n-old\n+new"}),
            ToolStatus::Succeeded,
        );
        let ItemContent::Changes { changes, .. } = content else {
            panic!("changes")
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "src/new.rs");
        assert_eq!(
            changes[0].kind,
            ChangeKind::Renamed {
                from: "src/old.rs".into()
            }
        );
        assert_eq!(changes[0].diff, "@@ -1 +1 @@\n-old\n+new");
    }

    /// An `omp` whose settings name `mode`, as `omp config get` reports
    /// them, or none at all when `mode` is empty; its `OMP_PROFILE` names
    /// the mode its profile's settings give.
    fn omp_with_settings(directory: &std::path::Path, mode: &str) -> String {
        let omp = directory.join(format!("omp-{mode}"));
        let script = format!(
            "#!/bin/sh\n\
             [ \"$*\" = 'config get tools.approvalMode --json' ] || exit 2\n\
             [ -n '{mode}' ] || exit 1\n\
             printf '{{\"key\":\"tools.approvalMode\",\"value\":\"%s\"}}' \"${{OMP_PROFILE:-{mode}}}\"\n"
        );
        // A parallel test's fork can hold this process's writer open while
        // the script runs, which fails with ETXTBSY; a short-lived shell owns
        // the only one.
        let installed = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"[ -e "$1" ] || { umask 022; printf '%s' "$2" > "$1" && chmod 755 "$1"; }"#,
                "install",
            ])
            .arg(&omp)
            .arg(script)
            .status()
            .unwrap();
        assert!(installed.success());
        omp.to_string_lossy().into_owned()
    }

    fn omp_launch(program: String, arguments: &[&str], session_id: Option<&str>) -> Launch {
        use crate::{agent::Provider, model::LaunchRecipe};
        Launch {
            provider: Provider::Omp,
            recipe: LaunchRecipe {
                unset_environment: ["OMP_PROFILE".to_owned()].into(),
                program,
                arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                working_directory: "/".into(),
                environment: Default::default(),
            },
            session_id: session_id.map(str::to_owned),
            draft_model: None,
        }
    }

    /// The exact launch a live installation persisted for a native OMP card:
    /// a session directory, no other options, and a UUIDv7 conversation. The
    /// rebuild has to carry that conversation into the resumed argv, because a
    /// restore after a daemon restart has nothing else to put the card back on
    /// the transcript it was showing. It names the approval mode its settings
    /// give it, too.
    #[test]
    fn the_persisted_native_recipe_rebuilds_into_an_exact_resume() {
        const CONVERSATION: &str = "01a0ab66-21d6-7065-9fe5-95f302b669e1";
        let directory = tempfile::tempdir().unwrap();
        let launch = omp_launch(
            omp_with_settings(directory.path(), "write"),
            &["--session-dir", "/home/user/.omp/agent/sessions/native"],
            Some(CONVERSATION),
        );
        let (spec, _) = create(&launch).expect("the persisted native recipe is resumable");
        assert_eq!(
            spec.arguments,
            [
                "--session-dir",
                "/home/user/.omp/agent/sessions/native",
                "--approval-mode",
                "write",
                "--mode",
                "rpc-ui",
                "--resume",
                CONVERSATION,
            ]
        );
    }

    /// A native conversation works in the approval mode its command line
    /// names, or else the one its settings give it when it starts, which it
    /// then names for the session; so its ceiling is its own, and editing
    /// the settings while it runs changes neither.
    #[test]
    fn a_native_session_confirms_the_approval_mode_it_holds() {
        let directory = tempfile::tempdir().unwrap();
        let confirmed = |settings: &str, arguments: &[&str]| {
            let program = omp_with_settings(directory.path(), settings);
            let (spec, mut adapter) = create(&omp_launch(program, arguments, None)).unwrap();
            let mode = adapter
                .initialize()
                .unwrap()
                .events
                .into_iter()
                .find_map(|event| match event {
                    Event::PermissionMode(mode) => Some(mode),
                    _ => None,
                })
                .flatten();
            (mode, spec.arguments)
        };
        let named = |settings: &str, arguments: &[&str]| confirmed(settings, arguments).0;
        assert_eq!(
            named("yolo", &["--approval-mode", "write"]).as_deref(),
            Some("write")
        );
        assert_eq!(
            named(
                "yolo",
                &["--approval-mode=yolo", "--approval-mode", "always-ask"]
            )
            .as_deref(),
            Some("always-ask")
        );
        // It approves every tool, whatever the mode says.
        assert_eq!(
            named(
                "always-ask",
                &["--approval-mode", "always-ask", "--auto-approve"]
            )
            .as_deref(),
            Some("yolo")
        );
        // A value that names no mode of Oh My Pi's confirms none.
        assert_eq!(named("yolo", &["--approval-mode", "--model"]), None);
        // Without one, the settings' mode is named for the session.
        let (mode, arguments) = confirmed("yolo", &["--model", "fixture/model"]);
        assert_eq!(mode.as_deref(), Some("yolo"));
        assert_eq!(
            arguments,
            [
                "--model",
                "fixture/model",
                "--approval-mode",
                "yolo",
                "--mode",
                "rpc-ui"
            ]
        );
        // A flag's value is not a flag.
        assert_eq!(
            named("always-ask", &["--append-system-prompt", "--auto-approve"]).as_deref(),
            Some("always-ask")
        );
        // The settings of the profile it names.
        assert_eq!(
            named("always-ask", &["--profile", "write"]).as_deref(),
            Some("write")
        );
        // Unreadable settings name nothing, and it confirms nothing.
        let (mode, arguments) = confirmed("", &[]);
        assert_eq!(mode, None);
        assert_eq!(arguments, ["--mode", "rpc-ui"]);
    }
}
