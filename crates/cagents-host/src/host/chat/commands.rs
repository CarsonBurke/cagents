//! Host chat command execution, resume preparation, queue pagination, and actor update processing.

use super::*;
use crate::host::{
    automations::prompts::{person_writes, tells},
    torture_fault, unfinished,
};

mod attachment;
mod starting;
mod terminal_handoff;

pub(super) fn require_current_read_attachment(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    handle: &Handle,
    changed: &str,
) -> Result<(), ProtocolError> {
    host.chat_presentation()
        .require_current_read_attachment(client, chat_id, handle, changed)
}

pub(super) fn reads_chat_cache(command: &chat::Command) -> bool {
    command.queries_file_changes() || matches!(command, chat::Command::ReadTextCopy { .. })
}

/// Closes the process of `chat_id`, which `client` is attached to, `for_good`
/// or for it to be resumed.
pub(super) fn close_attached(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    for_good: bool,
) -> Result<ServerResponse, ProtocolError> {
    let target = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        attached(&state, client, chat_id).and_then(|record| CloseTarget::capture(&state, record))
    }?;
    // A window closes it at the person's word.
    target.decide_close_cause(chat::StopCause::Person);
    if for_good {
        close_for_good(host, target)
    } else {
        close_captured(host, target)
    }
}

/// Finds text in the conversation of a chat `client` has attached and shown.
pub(in crate::host) fn find(
    host: &SharedHost,
    client: ClientId,
    request: &chat::find::Request,
) -> Result<Option<chat::find::Found>, ProtocolError> {
    if host.lifecycle().shutting_down() {
        return Err(unavailable("Daemon is shutting down"));
    }
    let (handle, _) = host
        .chat_presentation()
        .command_target(client, request.chat, true)?;
    let found = handle.find(request).map_err(read_failure)?;
    require_current_read_attachment(
        host,
        client,
        request.chat,
        &handle,
        chat::failure::cache_read::ATTACHMENT_CHANGED,
    )?;
    Ok(found)
}

/// A message its provider was given and has yet to answer. Nothing is held
/// for it: other requests, such as Stop, run meanwhile.
pub(in crate::host) struct Unanswered {
    answer: chat::runtime::Unanswered,
    tried: bool,
    /// Where the message writes to the chat, to lift a Stop once accepted.
    wrote: Option<(SharedHost, ClientId, TerminalId, unfinished::Stops)>,
}

impl Unanswered {
    /// Waits for the provider's answer, and gives the reply it makes.
    pub(in crate::host) fn settle(self) -> Result<ServerResponse, ProtocolError> {
        // It was given only once every earlier sending under its key was
        // refused, or is that sending, so its refusal is of them all.
        match self.answer.settle() {
            Ok(()) => {
                if let Some((host, client, chat_id, stops)) = self.wrote {
                    host.held_followups().sent(chat_id, client);
                    unfinished::wrote(&host, chat_id, unfinished::Who::Person, stops);
                }
                torture_fault::hit_if(
                    self.tried,
                    torture_fault::CHAT_DELIVER_AFTER_SETTLE_BEFORE_REPLY,
                );
                Ok(ServerResponse::Accepted)
            }
            Err(rejection) => Err(command_failure(rejection, true, true)),
        }
    }

    /// The reply where nothing can wait for the provider's answer.
    pub(in crate::host) fn unknown() -> ProtocolError {
        unavailable(chat::failure::delivery::LOST_DELIVERY_OUTCOME)
    }
}

/// Runs `command` in the chat `chat_id`, once under `delivery` where it has
/// one, and waits for its outcome.
pub(super) fn chat_command(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    command: crate::chat::Command,
    delivery: Option<crate::chat::DeliveryKey>,
    shared: Option<Shared<'_>>,
) -> Result<ServerResponse, ProtocolError> {
    match begin_chat_command(host, client, chat_id, command, delivery, shared)? {
        Begun::Done(response) => Ok(response),
        Begun::Unanswered(unanswered) => unanswered.settle(),
    }
}

/// What a chat request came to.
// Never stored: its caller unpacks it at once, so boxing would only add an
// allocation.
#[allow(clippy::large_enum_variant)]
pub(in crate::host) enum Begun {
    Done(ServerResponse),
    Unanswered(Unanswered),
}

impl From<ServerResponse> for Begun {
    fn from(response: ServerResponse) -> Self {
        Self::Done(response)
    }
}

/// As [`chat_command`], but returns a message its provider answers later as
/// soon as the provider has it.
pub(super) fn begin_chat_command(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    command: crate::chat::Command,
    delivery: Option<crate::chat::DeliveryKey>,
    shared: Option<Shared<'_>>,
) -> Result<Begun, ProtocolError> {
    let reads_cache = reads_chat_cache(&command);
    let gives_work = command.gives_work();
    let stops = unfinished::stops(host);
    let delivery = delivery.filter(|_| gives_work);
    if host.lifecycle().shutting_down() {
        return Err(ProtocolError::daemon_shutdown_committed());
    }
    let (handle, provider) =
        host.chat_presentation()
            .command_target(client, chat_id, reads_cache)?;
    if provider == crate::agent::Provider::Antigravity
        && matches!(command, chat::Command::Branch { .. })
    {
        super::super::agent_execution::sandbox::stays_with_copy(host, chat_id)?;
    }
    let only_asks = command.only_asks(provider);
    // Whether the person says something with it. Send now does, though the
    // messages it hurries were given earlier: a Stop holds those back.
    let writes = gives_work && !only_asks && !matches!(command, chat::Command::Compact)
        || matches!(command, chat::Command::SendQueuedNow);
    if matches!(command, chat::Command::Interrupt) {
        // This runs on its connection's thread, so it waits for the disk once:
        // `stopping` follows whatever happens in between.
        super::super::agent_execution::continuation::interrupting(host, chat_id);
    }
    if matches!(
        command,
        chat::Command::SetModel { .. } | chat::Command::SetPermissionMode { .. }
    ) && super::super::agent_execution::continuation::arriving(host, chat_id)
    {
        return Err(unavailable(
            super::super::agent_execution::continuation::SETTINGS_ON_THE_WAY,
        ));
    }
    let deliveries = delivery.and_then(|_| host.services().chat_deliveries());
    let registry = delivery.and_then(|_| host.services().execution_registry());
    let awaits_prompt_receipt = command.awaits_prompt_receipt(provider);
    // The daemon keeps the schedules native chats set through it: a stop
    // takes effect here at once, whatever the agent is doing, and only the
    // daemon shows a conversation its schedule or runs it.
    match &command {
        chat::Command::Answer {
            request_id, action, ..
        } if super::super::sandbox_approvals::SandboxApprovals::is_sandbox_request_id(
            request_id,
        ) =>
        {
            host.services()
                .sandbox_approvals()
                .answer_by_id(chat_id, request_id, action)?;
            super::super::sandbox_approvals::notify_chat_changed(host, chat_id, None);
            return Ok(Begun::Done(ServerResponse::Accepted));
        }
        chat::Command::StopScheduled(stop) => {
            if !handle.stops_schedule() {
                return Err(error(chat::SCHEDULE_UNOWNED));
            }
            super::super::schedules::stop(host, chat_id, stop).map_err(unavailable)?;
            return Ok(Begun::Done(ServerResponse::Accepted));
        }
        chat::Command::RunMissed(run) => {
            if !handle.stops_schedule() {
                return Err(error(chat::SCHEDULE_UNOWNED));
            }
            // What it missed runs only once the person resumed the agent.
            if handle.is_completed() {
                return Err(error(super::super::schedules::EXITED));
            }
            super::super::schedules::run_missed(host, chat_id, run).map_err(unavailable)?;
            return Ok(Begun::Done(ServerResponse::Accepted));
        }
        chat::Command::ShowSchedule(_) | chat::Command::RunScheduled { .. } => {
            return Err(error(
                "Only cagents shows and runs a conversation's schedule",
            ));
        }
        _ => {}
    }
    if reads_cache {
        // These reads leave daemon custody unchanged, like a transcript read.
        drop(shared);
        // Text copies also read in the background to lay out long messages,
        // so only the Files changed reads a person starts take the marker.
        #[cfg(feature = "development")]
        if !matches!(command, chat::Command::ReadTextCopy { .. })
            && let Some(reason) = super::super::client::refuse_chat_cache_read()
        {
            return Err(error(reason));
        }
        let response = match &command {
            chat::Command::ReadTextCopy { source, offset } => {
                let page = handle.text_copy(source, *offset).map_err(unavailable)?;
                ServerResponse::ChatTextCopy { chat_id, page }
            }
            _ => match handle.file_query(&command).map_err(read_failure)? {
                chat::FileChangeReply::Files(summary) => {
                    ServerResponse::ChatFileChanges { chat_id, summary }
                }
                chat::FileChangeReply::Patches(page) => {
                    ServerResponse::ChatFileChangePatches { chat_id, page }
                }
            },
        };
        require_current_read_attachment(
            host,
            client,
            chat_id,
            &handle,
            chat::failure::cache_read::ATTACHMENT_CHANGED,
        )?;
        return Ok(Begun::Done(response));
    }
    let parked_before_input = std::cell::Cell::new(false);
    // Whether this request tried to give its work, rather than being answered
    // from what became of its delivery key before.
    let tried = std::cell::Cell::new(false);
    use super::super::agent_execution::{
        admit_answer, admit_chat_input, admit_chat_question, admit_turn_input, answer_widens,
    };
    // Send now hands over messages that wait, and begins a turn with them
    // where none runs.
    let sends_now = matches!(command, chat::Command::SendQueuedNow);
    let admit = match &command {
        _ if only_asks => admit_chat_question,
        chat::Command::Answer {
            request_id, action, ..
        } if handle
            .requests()
            .iter()
            .any(|request| request.id == *request_id && !answer_widens(request, action)) =>
        {
            admit_answer
        }
        // It leaves Codex less to do, whichever permission mode the chat has.
        chat::Command::Prompt { text, .. } | chat::Command::Slash { command: text }
            if provider == Provider::Codex && chat::rests_codex_goal(text) =>
        {
            admit_answer
        }
        chat::Command::Answer { .. }
        | chat::Command::SendQueuedNow
        | chat::Command::Prompt {
            mode: chat::PromptMode::Steer,
            ..
        } => admit_turn_input,
        _ => admit_chat_input,
    };
    let begin = || {
        tried.set(true);
        let admitted = admit(host, chat_id, &handle);
        admitted.inspect_err(|error| {
            parked_before_input.set(matches!(
                error,
                chat::runtime::Rejection::Refused(reason) if reason == chat::failure::PARKED_BEFORE_INPUT
            ));
        })
    };
    let set_model = match &command {
        chat::Command::SetModel { model, reasoning } => Some((model.clone(), reasoning.clone())),
        _ => None,
    };
    let set_mode = match &command {
        chat::Command::SetPermissionMode { mode } => Some(mode.clone()),
        _ => None,
    };
    let choosing = set_mode
        .as_ref()
        .map(|mode| super::super::agent_execution::continuation::choosing_mode(host, chat_id, mode))
        .transpose()
        .map_err(unavailable)?;
    let interrupts = matches!(command, chat::Command::Interrupt);
    if !only_asks {
        person_writes(host, client, chat_id, &command);
    }
    let outcome = if interrupts {
        super::super::unfinished::stopping(host, Some(chat_id), &handle, || {
            handle.try_command(command)
        })
    } else if let Some(key) = delivery {
        use chat::failure::delivery::DELIVERY_NOT_SENT;
        let deliveries = deliveries.ok_or_else(|| unavailable(DELIVERY_NOT_SENT))?;
        // Explicit resume can allocate a new chat ID for the same lineage.
        // Look it up outside the host lock, just like the ledger writes.
        let lineage = match registry {
            Some(registry) => registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session_lineage(chat_id),
            // Preserve the delivery key's canonical lineage across reopen.
            // Falling back to the pane ID would replay previously sent input.
            #[cfg(target_os = "linux")]
            None if input_has_deferred_authority(
                &host.lock().unwrap_or_else(|p| p.into_inner()),
                client,
                chat_id,
            ) =>
            {
                super::super::model::Registry::read_reopening_workspace(|registry| {
                    registry.session_lineage(chat_id)
                })
            }
            None => return Err(unavailable(DELIVERY_NOT_SENT)),
        }
        .map_err(|error| {
            tracing::error!(%chat_id, %error, "cannot read the message delivery lineage");
            unavailable(DELIVERY_NOT_SENT)
        })?
        .map_or(chat_id, |lineage| lineage.0);
        let aside = awaits_prompt_receipt;
        match handle.deliver(&deliveries, lineage, command, key, aside, || {
            begin().map(|work| {
                torture_fault::hit(torture_fault::CHAT_DELIVER_AFTER_RESERVE_BEFORE_ENQUEUE);
                move |accepted| work.finish(accepted)
            })
        }) {
            chat::runtime::Delivery::Unanswered(unanswered) if aside => {
                let wrote = writes.then(|| (Arc::clone(host), client, chat_id, stops));
                return Ok(Begun::Unanswered(Unanswered {
                    answer: unanswered,
                    tried: tried.get(),
                    wrote,
                }));
            }
            delivery => delivery.settle(),
        }
    } else if gives_work || sends_now {
        begin().and_then(|work| {
            let result = handle.try_command(command);
            work.finish(!matches!(
                &result,
                Err(chat::runtime::Rejection::Refused(_))
            ));
            result
        })
    } else if let chat::Command::SetPermissionMode { mode } = command {
        // Agents and other devices' agents don't get here; see `Access`.
        handle.choose_mode(mode)
    } else {
        handle.try_command(command)
    };
    let refused = matches!(&outcome, Err(chat::runtime::Rejection::Refused(_)));
    if refused && let Some(choosing) = choosing {
        choosing.refused(host);
    }
    outcome.map_err(|error| {
        // A key is tried again only once every earlier sending under it was
        // refused, so one tried and refused now has delivered nothing.
        let undelivered = parked_before_input.get() || (delivery.is_some() && tried.get());
        command_failure(
            error,
            undelivered,
            awaits_prompt_receipt || delivery.is_some(),
        )
    })?;
    if writes {
        host.held_followups().sent(chat_id, client);
        unfinished::wrote(host, chat_id, unfinished::Who::Person, stops);
    }
    if let Some(mode) = set_mode {
        super::super::agent_execution::continuation::mode_chosen(host, chat_id, &handle, mode);
    }
    if let Some((model, reasoning)) = set_model {
        super::super::agent_execution::settings::sync_session_model_settings(
            host, chat_id, model, reasoning,
        );
    }
    torture_fault::hit_if(
        delivery.is_some() && tried.get(),
        torture_fault::CHAT_DELIVER_AFTER_SETTLE_BEFORE_REPLY,
    );
    Ok(Begun::Done(ServerResponse::Accepted))
}

/// How a command's failure reads to the window that gave it. `undelivered`
/// says that a refusal is of everything sent under the command's key, which
/// lets the window return the message to its composer. `message` says that
/// the command gave one, whose unknown outcome is said in words the window
/// knows: taken for a refusal, the message would be sent twice.
pub(super) fn command_failure(
    rejection: chat::runtime::Rejection,
    undelivered: bool,
    message: bool,
) -> ProtocolError {
    use chat::runtime::Rejection;
    match rejection {
        Rejection::Refused(reason) if undelivered => {
            error_with(ProtocolErrorCode::NotAdmitted, reason)
        }
        Rejection::Unacknowledged(reason)
            if message
                && !chat::failure::DeliveryOutcome::parse(&reason)
                    .is_some_and(|outcome| outcome.unknown) =>
        {
            unavailable(chat::failure::delivery::LOST_DELIVERY_OUTCOME)
        }
        rejection => unavailable(String::from(rejection)),
    }
}

/// The person's answer to the request `token` names, given outside the
/// conversation: completed as the desktop completes one and handed to the
/// conversation's actor, which takes it only while that exact request is
/// still pending.
pub(in crate::host) fn answer_pending(
    host: &SharedHost,
    authority: &crate::agent_execution::Authority,
    chat_id: TerminalId,
    token: &str,
    action: String,
    answers: Vec<chat::Answer>,
    expires_at_ms: u64,
) -> Result<(), ProtocolError> {
    if authority.token().is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "Only the person can answer from outside a conversation, not an agent",
            false,
        ));
    }
    let stops = unfinished::stops(host);
    let gone = || {
        pending_refusal(chat::runtime::Rejection::Refused(
            chat::REVIEW_SUPERSEDED.into(),
        ))
    };
    if let Some(now_ms) = crate::chat::now_ms()
        && now_ms > expires_at_ms
    {
        return Err(gone());
    }
    if host
        .services()
        .sandbox_approvals()
        .try_answer_by_token(chat_id, token, &action)?
        .is_some()
    {
        super::super::sandbox_approvals::notify_chat_changed(host, chat_id, None);
        return Ok(());
    }
    let handle = host.chat_presentation().handle(chat_id).ok_or_else(gone)?;
    let expected = handle
        .requests()
        .into_iter()
        .find(|request| request.token() == token)
        .ok_or_else(gone)?;
    // Refused here as well as by the conversation, so that a refused answer
    // never wakes a stopped one, and so that a retained helper that predates
    // reading its answers plainly takes none.
    let lasting = !expected.answers_alone(&action);
    let plain = handle.plain_answer(&expected.id, &action).is_some();
    let widens = chat::plan_approval_mode(&action).is_some();
    let answer = expected
        .complete_answer(action, answers)
        .map_err(|error| error_with(ProtocolErrorCode::InvalidRequest, error.to_string()))?;
    if lasting {
        return Err(pending_refusal(chat::runtime::Rejection::Refused(
            chat::ANSWER_LASTING.into(),
        )));
    }
    if !plain {
        return Err(pending_refusal(chat::runtime::Rejection::Refused(
            chat::ANSWER_NOT_PLAIN.into(),
        )));
    }
    if tells(&answer) {
        host.services().written().note(host, chat_id);
    }
    let pending = chat::PendingAnswer {
        expected,
        answer,
        expires_at_ms,
    };
    if widens {
        super::super::agent_execution::note_answer(host, chat_id).map_err(|error| {
            ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, error, true)
        })?;
    }
    super::super::agent_execution::submit_answer(host, chat_id, &handle, widens, || {
        handle.answer_pending(pending)
    })
    .map_err(pending_refusal)?;
    unfinished::wrote(host, chat_id, unfinished::Who::Person, stops);
    Ok(())
}

/// How a conversation's refusal of an answer given outside it reads to the
/// sender: a request no longer pending as read is gone, a lasting or wider
/// permission, or an action that neither allows nor refuses the request, is
/// not admitted, and an answer not given is retryable
/// `TerminalUnavailable`. One the conversation took without confirming is
/// `TerminalUnavailable` that is not retryable: it may have been given.
pub(super) fn pending_refusal(rejection: chat::runtime::Rejection) -> ProtocolError {
    use chat::runtime::Rejection;
    match rejection {
        Rejection::Refused(reason) if reason == chat::REVIEW_SUPERSEDED => ProtocolError::new(
            ProtocolErrorCode::TerminalNotFound,
            chat::REVIEW_SUPERSEDED,
            false,
        ),
        Rejection::Refused(reason)
            if reason == chat::ANSWER_LASTING || reason == chat::ANSWER_NOT_PLAIN =>
        {
            error_with(ProtocolErrorCode::NotAdmitted, reason)
        }
        Rejection::Refused(reason) => retryable_unavailable(reason),
        Rejection::Unacknowledged(_) => unavailable(chat::ANSWER_UNCONFIRMED),
    }
}

pub(super) fn error_with(code: ProtocolErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(code, message, false)
}

pub(super) fn resume_registry(
    host: &SharedHost,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<super::super::agent_execution::SharedRegistry, ProtocolError> {
    if origin.is_some() {
        super::super::workspace::writer(host)
    } else {
        super::super::agent_execution::registry(host).map_err(retryable_unavailable)
    }
}

pub(super) fn matches_resume_origin(
    origin: &crate::terminal_ipc::PaneResumeOrigin,
    source: &Session,
) -> bool {
    crate::workspace_model::views::same_source_kind(
        &crate::model::CardKind::Chat(origin.source.clone()),
        &crate::model::CardKind::Chat(source.clone()),
    )
}

/// A named Claude retry may discover its issued proof and continuity in the
/// daemon before the window heard the original start acknowledge them.
pub(super) fn matches_pane_retry_owner(
    host: &SharedHost,
    origin: &crate::terminal_ipc::PaneResumeOrigin,
    hosted: &Session,
) -> bool {
    let requested = &origin.source;
    if !chat::runtime::supports_retained_json_lines(requested.launch.provider)
        || requested.launch.session_id.is_none()
        || requested.terminal.is_some()
        || requested.owned_codex_listener.is_some()
        || requested.native_continuity != chat::NativeContinuity::ReconnectOnly
    {
        return false;
    }
    let state = host.lock().unwrap_or_else(|poison| poison.into_inner());
    if hosted.proof.as_ref() != Some(state.proof())
        || requested
            .proof
            .as_ref()
            .is_some_and(|proof| proof != state.proof())
    {
        return false;
    }
    let mut original = hosted.clone();
    original.proof.clone_from(&requested.proof);
    original.native_continuity = chat::NativeContinuity::ReconnectOnly;
    if !matches_resume_origin(origin, &original) {
        return false;
    }
    if let Some(record) = state.chats.get(&hosted.id) {
        return record.current_session() == *hosted
            && (record.handle().owns_work()
                || state
                    .native_actor_startups
                    .get(&hosted.id)
                    .is_some_and(|pending| {
                        matches_resume_origin(origin, &pending.requested)
                            && pending
                                .failed_close
                                .as_ref()
                                .is_some_and(|target| target.matches(record))
                    }));
    }
    state.chat_spawning.get(&hosted.id) == Some(&original)
        && !state.chat_releases.contains(&hosted.id)
        && state.historical_chat_retirements.get(&hosted.id) != Some(&original)
}

pub(super) fn prepare_resume(
    host: &SharedHost,
    source: Session,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
    queue: Option<&mut Option<chat::ExitedQueue>>,
    require_open: bool,
) -> Result<Session, ProtocolError> {
    let (chat, provider) = (source.id, source.launch.provider);
    prepare_resume_source(host, source, origin, queue, require_open).inspect_err(|refusal| {
        // Its words can name a folder or an account; its code can't. An
        // unproven owner was logged with its reason where that was found.
        if !matches!(
            refusal.code,
            ProtocolErrorCode::UnprovenChatOwner | ProtocolErrorCode::UntraceableChatOwner
        ) {
            tracing::warn!(
                name: "chat_resume_refused",
                %chat,
                ?provider,
                code = ?refusal.code,
                retryable = refusal.retryable,
                "a chat's agent was not started again"
            );
        }
    })
}

/// Refuses a chat whose last process, which left no record, may still run.
/// Some conversations can only be proved free on a later boot.
fn unproven_owner(source: &Session, left: &unrecorded::Left) -> ProtocolError {
    let running = match left {
        unrecorded::Left::Process { pid, .. } => Some(pid),
        _ => None,
    };
    tracing::warn!(
        name: "chat_owner_unproven_no_record",
        chat = %source.id,
        provider = ?source.launch.provider,
        running = ?running,
        "a chat's agent was not started again: no record says how its last process ended"
    );
    let found = match left {
        unrecorded::Left::Process { pid, name } => chat::Unproven::Process { pid: *pid, name },
        unrecorded::Left::Unread => chat::Unproven::Unread,
        unrecorded::Left::Nothing | unrecorded::Left::Untraceable => chat::Unproven::Untraceable,
    };
    owner_refusal(source.launch.provider, found)
}

/// Both an absent record and one without an end can leave the same uncertainty.
pub(super) fn owner_refusal(provider: Provider, found: chat::Unproven<'_>) -> ProtocolError {
    let code = match found {
        chat::Unproven::Untraceable => ProtocolErrorCode::UntraceableChatOwner,
        chat::Unproven::Process { .. } | chat::Unproven::Unread => {
            ProtocolErrorCode::UnprovenChatOwner
        }
    };
    ProtocolError::new(code, chat::unproven_owner_refusal(provider, found), false)
}

fn prepare_resume_source(
    host: &SharedHost,
    source: Session,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
    queue: Option<&mut Option<chat::ExitedQueue>>,
    require_open: bool,
) -> Result<Session, ProtocolError> {
    if let Some(origin) = origin {
        let registry = resume_registry(host, Some(origin))?;
        let mut store = registry.lock().unwrap_or_else(|poison| poison.into_inner());
        if require_open {
            store.require_open_pane_resume_origin(origin)
        } else {
            store.require_pane_resume_origin(origin)
        }
        .map_err(retryable_unavailable)?;
    }
    pane_start::reject_stale_prepared_resume(host, source.id)?;
    if !require_open && let Some(session) = floor_history::prepare_resume(host, &source, origin)? {
        return Ok(session);
    }
    let hosted_retry = match origin {
        Some(origin) if !matches_resume_origin(origin, &source) => {
            if queue.is_some() || !matches_pane_retry_owner(host, origin, &source) {
                return Err(error("The pane does not own this conversation"));
            }
            true
        }
        _ => false,
    };
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let unnamed = source.has_unnamed_retained_actor();
    if !source.has_valid_native_continuity() || (source.launch.session_id.is_none() && !unnamed) {
        return Err(error("Saved conversation has invalid continuity evidence"));
    }
    if let Some(session) =
        retained_actor::prepare_failed_start_for_start(host, &source).map_err(setup_error)?
    {
        return Ok(session);
    }
    if let Some(session) = capacity::prepare_saved_history(host, &source)? {
        return Ok(session);
    }
    retained_actor::release_ended_startups(host, &source, false).map_err(retryable_unavailable)?;
    retained_actor::forget_lost_startups(host, &source);
    if hosted_retry {
        // The alias authorizes attachment or exact failed-start cleanup.
        // It never creates a successor from an unacknowledged launch.
        return Ok(source);
    }
    // Startup may have given up on an exited helper that retired since. Its
    // receipt is committed first, or the checks below find none.
    retained_actor::finish_retired_cleanup(host, source.id).map_err(retryable_unavailable)?;
    // A card still attached to an actor whose provider exited under
    // this daemon resumes the same way as one a daemon stop ended:
    // the exited actor is retired as a stop first, so the checks
    // below find its verified retirement rather than a present owner.
    retained_actor::finish_exited_attachment_for_resume(host, &source).map_err(setup_error)?;
    // An unnamed pane resumes the conversation its ended actors
    // confirmed, through the same checks as a named one; when they
    // confirmed none, every actor's end is already proved and the
    // pane starts a conversation in place.
    let ended = source.clone();
    let mut source = source;
    let mut unconfirmed = false;
    if unnamed {
        match retained_resume::unnamed_conversation_for_start(host, &source).map_err(setup_error)? {
            Some(conversation) => source.launch.session_id = Some(conversation),
            None => unconfirmed = true,
        }
    }
    // Classify execution in a helper before generic discovery:
    // an exited helper may still await its original parent's wait.
    // Errors/unproved exit never fall back to treating it as live.
    let retirement = if unconfirmed {
        retained_resume::ResumeRetirement::Abandoned
    } else if retained_resume::uses_retained_resume(&source) {
        retained_resume::inspect_resume_retirement_for_start(host, &source).map_err(setup_error)?
    } else {
        retained_resume::ResumeRetirement::Unclassified
    };
    // A helper whose daemon exited between closing its provider and
    // retiring it finishes that exit here, then classifies as retired.
    let retirement = if !retirement.is_classified()
        && retained_actor::finish_interrupted_exit_of_for_start(host, &ended)
            .map_err(setup_error)?
    {
        retained_resume::inspect_resume_retirement_for_start(host, &source).map_err(setup_error)?
    } else {
        retirement
    };
    if let Some(queue) = queue {
        let left = if unconfirmed
            && ended
                .proof
                .as_ref()
                .is_some_and(|saved| saved.boot_id == proof.boot_id)
        {
            // Failure to read optional input must not block the independently
            // proved start of a conversation that was never confirmed.
            retained_actor::unconfirmed_exited_queue(host, &ended, &proof)
                .unwrap_or_else(|error| {
                    tracing::debug!(session = %ended.id, %error, "could not replay the final queued messages");
                    None
                })
        } else {
            retirement.final_queue(&ended)
        };
        // The conversation's receipt can hold other messages than its last
        // helper did, such as those a move could not hand over.
        *queue = left.and_then(|left| host.exited_queue_archive().without_archived(&ended, left));
    }
    // An orphaned Codex holder whose app-server already exited cannot be
    // restored. Release it (retaining its close receipt) so `has_native_owner`
    // clears and resume proceeds from disk instead of looping forever.
    if !retirement.is_classified() {
        native_recovery::release_exited_codex_owner_for_start(host, &ended).map_err(setup_error)?;
    }
    // A present owner must be restored, not replaced. Missing evidence
    // is never proof of a completed close; a runtime record left by a
    // proved retired or abandoned actor is not a present owner.
    if !retirement.is_classified() && has_native_owner(&ended)? {
        return Ok(ended);
    }
    if source.launch.provider == Provider::Codex {
        let parked = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&source.id)
            .filter(|record| record.handle().provider_parked())
            .map(|record| record.handle());
        if let Some(handle) = parked {
            require_reproducible_codex_account(&source, &handle)?;
        }
    }
    if prepare_shared_codex_join(host, &source)? {
        return Ok(source);
    }
    // A kernel boot change proves every process from the saved boot
    // is gone. Unlike missing runtime files within the same boot, it
    // authorizes an exact disk resume without its ephemeral receipt.
    let previous_boot = source.launch.provider != Provider::Codex
        && source
            .proof
            .as_ref()
            .is_some_and(|previous| previous.is_complete() && previous.boot_id != proof.boot_id);
    let unstarted = if previous_boot || unconfirmed {
        None
    } else {
        retained_resume::unstarted_for_start(host, &source).map_err(setup_error)?
    };
    // An unrecorded successor has no agent to take over, but the pane it
    // came from still needs to fence the later Start request.
    if unstarted == Some(retained_resume::Unstarted::Unrecorded) {
        if require_open {
            return Err(retryable_unavailable(
                "The pane's parked conversation changed before it could reopen",
            ));
        }
        let mut session = source;
        session.id = TerminalId::new();
        let registry = resume_registry(host, origin)?;
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepare_unrecorded_chat_successor(session.id, &ended, origin, |members| {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .any_other_live(members, ended.id)
            })
            .map_err(retryable_unavailable)?;
        super::super::agent_execution::continuation::goes_on_as(host, &ended, &session);
        return Ok(session);
    }
    let closed =
        if previous_boot || unconfirmed || unstarted == Some(retained_resume::Unstarted::InLineage)
        {
            true
        } else if retained_resume::uses_retained_resume(&source) {
            retained_resume::prepare_resume_verified_for_start(host, &source, retirement.verified())
                .map_err(setup_error)?
        } else {
            // An owner lost without its receipt was closed all the same,
            // proved while no start or close can take its allocation.
            chat::native_holder::closed_source(&source, &proof)
                .map_err(retryable_unavailable)?
                .is_some_and(|(_, paired_closed)| paired_closed)
                || match reserve_unhosted_allocation(host, &source, None) {
                    Ok(_fence) => {
                        require_ended_codex_execution(host, &source, &proof.boot_id).map_err(
                            |failure| {
                                ProtocolError::new(
                                    ProtocolErrorCode::TerminalUnavailable,
                                    failure.to_string(),
                                    source.launch.provider == Provider::Codex,
                                )
                            },
                        )?;
                        // A card can miss that its conversation had a helper.
                        if chat::runtime::supports_retained_json_lines(source.launch.provider) {
                            retained_resume::require_owners_ended(host, &source)
                                .map_err(setup_error)?;
                        }
                        true
                    }
                    Err(()) => false,
                }
        };
    // No record ties an ended process to the conversation, so what still runs
    // decides.
    let closed = closed
        || if retained_resume::uses_retained_resume(&source) {
            match unrecorded::left_of(host, &source).map_err(setup_error)? {
                unrecorded::Left::Nothing => {
                    tracing::info!(
                        name: "chat_owner_gone_without_record",
                        chat = %source.id,
                        provider = ?source.launch.provider,
                        "nothing is left of a chat's last agent, which no record ties to the conversation"
                    );
                    true
                }
                left => return Err(unproven_owner(&source, &left)),
            }
        } else {
            false
        };
    if !closed {
        return Err(retryable_unavailable(
            "The old provider owner has no confirmed close receipt. Restore its original pane and close it before reopening; no replacement was started.",
        ));
    }
    // A changed boot proves the old owner is gone, not that the
    // recorded launch still selects the account home it ran under.
    if previous_boot && retained_resume::uses_retained_resume(&source) {
        retained_resume::ensure_prior_boot_account_for_start(host, &source).map_err(setup_error)?;
    }
    // The old process is proved ended, as after a daemon stop: its
    // authority and unfinished runs end and its agent stays open, so
    // the successor's start can take the agent over.
    super::super::agent_execution::stopped(host, &ended).map_err(retryable_unavailable)?;
    let mut session = source;
    session.reset_owned_codex_listener();
    session.id = TerminalId::new();
    session.proof = None;
    session.terminal = None;
    // The old owner's close is proved, so the reopened conversation
    // takes over its lineage, unless another of its sessions runs. The
    // client starts it in a later request, which refuses it if its pane
    // has moved on (`pane_start::validate_known_allocation`).
    match resume_registry(host, origin) {
        Ok(registry) => {
            let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
            let live = |members: &[TerminalId]| {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .any_other_live(members, ended.id)
            };
            if let Some(origin) = origin.filter(|_| require_open) {
                store.prepare_open_pane_chat_successor(session.id, &ended, origin, live)
            } else {
                store.prepare_chat_successor(session.id, &ended, origin, live)
            }
            .map_err(retryable_unavailable)?;
        }
        Err(error) if origin.is_some() => return Err(error),
        Err(_) => {}
    }
    super::super::agent_execution::continuation::goes_on_as(host, &ended, &session);
    Ok(session)
}

pub(in crate::host) fn prepare_ordinary_pane_resume(
    host: &SharedHost,
    source: Session,
    pane: &crate::terminal_ipc::PaneResumeOrigin,
) -> Result<Session, ProtocolError> {
    prepare_resume(host, source, Some(pane), None, true)
}

pub(super) fn prepare_resume_with_queue(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<ServerResponse, ProtocolError> {
    let id = source.id;
    let mut queued = None;
    let prepared = prepare_resume(host, source, origin, Some(&mut queued), false);
    let bytes = queued.as_ref().map(queue_transfer::encode).transpose()?;
    let transfers = host.exited_queue_transfers();
    transfers.remove(client);
    let queued = bytes
        .map(|bytes| transfers.begin(client, id, bytes, Instant::now()))
        .transpose()?;
    Ok(ServerResponse::ChatResumePreparedWithQueue {
        source: id,
        queued,
        prepared,
    })
}

pub(super) fn queue_recipient_scope(
    host: &SharedHost,
    session: &Session,
) -> Result<Option<[u8; 32]>, ProtocolError> {
    validate_proof(session.proof.as_ref(), host.proof())?;
    Ok(host.chat_presentation().queue_recipient_scope(session))
}

pub(super) fn capture_exited_queue(handle: &Handle) -> Option<chat::ExitedQueue> {
    Some(exited_queue(handle, handle.exited_recovery_queue()?))
}

fn exited_queue(handle: &Handle, messages: Vec<chat::QueuedMessage>) -> chat::ExitedQueue {
    chat::ExitedQueue {
        messages,
        confirmed_session: handle.confirmed_session_id(),
        account_scope: handle
            .launch_account_scope()
            .ok()
            .map(crate::account::scope::LaunchAccountScope::queue_fingerprint),
    }
}

/// Saves what a crashed Codex still had queued before its next server takes
/// it out of Codex's own queue, for the next window that shows the chat to put
/// in its draft. Unless this succeeds, that server must not start.
pub(super) fn archive_crashed_queue(
    host: &SharedHost,
    stopped: &CloseTarget,
    current: Session,
) -> Result<(), ProtocolError> {
    let queue = exited_queue(&stopped.handle, stopped.handle.stopped_queue());
    if queue.messages.is_empty() {
        return Ok(());
    }
    host.exited_queue_archive()
        .retain_after_earlier(stopped.source.clone(), current, stopped.instance, queue)
        .map_err(|mut failure| {
            failure.message = format!(
                "The queued messages could not be saved, so nothing was started and they stay queued: {}",
                failure.message
            );
            failure
        })
}

pub(super) fn archive_completed_queue(
    host: &SharedHost,
    original: &Session,
    current: Session,
    execution: uuid::Uuid,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    if handle.actor_identity().is_some() || handle.is_read_only_history() {
        return Ok(());
    }
    let archive = host.exited_queue_archive();
    if archive.returned(execution) {
        return Ok(());
    }
    if archive.is_held_for_move(execution) && archive.has_execution_receipt(execution) {
        return Ok(());
    }
    let Some(queue) = capture_exited_queue(handle).filter(|queue| !queue.messages.is_empty())
    else {
        return Ok(());
    };
    // An earlier receipt of the conversation, such as what a move could not
    // hand over, holds other messages and must not keep these from being saved.
    archive.retain_after_earlier(original.clone(), current, execution, queue)
}

/// Saves what a provider ended holding before its exit is announced, so a
/// daemon crash cannot lose it before a window has it. A refused write leaves
/// it in memory, where closing the chat saves it again. A daemon shutting down
/// ends its own providers, and hands on what they held as it always has.
pub(super) fn save_ended_queue(
    host: &SharedHost,
    original: &Session,
    current: Session,
    execution: uuid::Uuid,
    handle: &Handle,
) {
    if host.shutting_down() {
        return;
    }
    if let Err(error) = archive_completed_queue(host, original, current, execution, handle) {
        tracing::warn!(
            error = %error.message,
            chat = %original.id,
            "queued messages of an ended agent are only in memory"
        );
    }
}

pub(super) fn completed_queue_source(
    source: &Session,
    current: &HostSessionProof,
) -> Result<Option<ProtocolError>, ProtocolError> {
    match validate_proof(source.proof.as_ref(), current) {
        Ok(()) => Ok(None),
        Err(mismatch)
            if source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && proof.boot_id == current.boot_id) =>
        {
            // A predecessor can name only the exact descriptor in a receipt.
            Ok(Some(mismatch))
        }
        Err(mismatch) => Err(mismatch),
    }
}

pub(super) fn commit_completed_queue(
    host: &SharedHost,
    source: &Session,
    queue_ids: Vec<String>,
) -> Result<(), ProtocolError> {
    if queue_ids.is_empty() || queue_ids.len() > chat::QueuedMessage::LIMIT {
        return Err(error("The exact returned queue IDs are required"));
    }
    let identity = chat::exited_queue_fingerprint(queue_ids.iter().map(String::as_str));
    let archive = host.exited_queue_archive();
    let verified = if completed_queue_source(source, host.proof())?.is_none() {
        host.chat_presentation().ended_queue_owner(source, None)
    } else {
        None
    };
    let resident = verified.filter(|(instance, handle)| {
        if archive.returned(*instance) || archive.is_held_for_move(*instance) {
            return false;
        }
        if let Some(archived_identity) = archive.execution_receipt_identity(*instance) {
            return archived_identity == identity;
        }
        handle.exited_recovery_queue().is_some_and(|queue| {
            chat::exited_queue_fingerprint(queue.iter().map(|message| message.id.as_str()))
                == identity
        })
    });
    let execution = resident.as_ref().map(|(instance, _)| *instance);
    if let Some((instance, handle)) = resident {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.get(&source.id).is_some_and(|record| {
            // Reading the handle takes the stream's lock again.
            let owns = record.stream().ended_queue_owner(source, Some(instance));
            owns && record.handle().same_attachment(&handle)
        }) {
            // Order the resident mark with removal. The durable receipt is
            // unlinked outside HostState and serialized with publication.
            archive.mark_returned(instance);
        }
    }
    // A predecessor's acknowledgement is still idempotent after its exact
    // receipt has already been unlinked. It can never mark a resident owner.
    archive.commit(source, execution, identity)
}

pub(super) fn completed_queue_page(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    execution: Option<uuid::Uuid>,
) -> Result<Option<crate::terminal_ipc::ExitedQueuePage>, ProtocolError> {
    // Capture the finished worker while holding the host's exact ownership
    // and descriptor. A helper receipt may require I/O, so read it outside
    // HostState, then require the same owner before binding its bytes to us.
    let archive = host.exited_queue_archive();
    let mismatch = completed_queue_source(source, host.proof())?;
    let owner = if mismatch.is_none() {
        match host
            .chat_presentation()
            .completed_queue_lookup(source, execution)
        {
            presentation::CompletedQueueLookup::Resident(instance, handle) => {
                Some((instance, handle))
            }
            presentation::CompletedQueueLookup::SameExecutionNotOwner => return Ok(None),
            presentation::CompletedQueueLookup::None => None,
        }
    } else {
        None
    };
    // Always consult the durable archive first: it holds any merged earlier
    // unreturned prompts or trimmed move remainder even when `owner` is still
    // resident in `host.chats`.
    let archived = match archive.read(source, execution)? {
        queue_transfer::ReceiptLookup::Found(bytes) => Some(bytes),
        queue_transfer::ReceiptLookup::MissingExecution => None,
        queue_transfer::ReceiptLookup::MissingSource => {
            let stopped = if execution.is_none() && owner.is_none() {
                crate::upgrade::floor::exited_queue(source)
                    .map_err(retryable_unavailable)?
                    .map(|queue| queue_transfer::encode(&queue))
                    .transpose()?
            } else {
                None
            };
            if stopped.is_none()
                && let Some(mismatch) = &mismatch
            {
                return Err(mismatch.clone());
            }
            stopped
        }
    };
    let (bytes, used_resident) = if let Some(bytes) = archived {
        let same_execution_owner = owner
            .as_ref()
            .filter(|(instance, _)| execution == Some(*instance))
            .map(|(instance, handle)| (*instance, handle));
        (Some(bytes), same_execution_owner)
    } else if let Some((instance, handle)) = &owner
        && !archive.returned(*instance)
        && !archive.is_held_for_move(*instance)
    {
        (
            capture_exited_queue(handle)
                .map(|queue| queue_transfer::encode(&queue))
                .transpose()?,
            Some((*instance, handle)),
        )
    } else {
        (None, None)
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let same_source = host.chat_presentation().verify_completed_queue_source(
        source,
        execution,
        used_resident,
        mismatch.is_some(),
        |instance| archive.returned(instance) || archive.is_held_for_move(instance),
    );
    if host.shutting_down() || !same_source {
        return Err(retryable_unavailable(
            "Native ownership changed while its exact queued input was loading",
        ));
    }
    host.exited_queue_transfers()
        .begin(client, source.id, bytes, Instant::now())
        .map(Some)
}

pub(super) fn retired_queue_attestation_page(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<Option<crate::terminal_ipc::ExitedQueuePage>, ProtocolError> {
    validate_proof(source.proof.as_ref(), host.proof())?;
    if host.chat_presentation().contains(source.id)
        || !source.native_continuity.is_supported_retained_actor()
    {
        return Ok(None);
    }
    let Some(queue) = retained_resume::confirmed_retired_queue(host, source)
        .map_err(|error| retryable_unavailable(error.to_string()))?
    else {
        return Ok(None);
    };
    let bytes = queue_transfer::encode(&queue)?;
    validate_proof(source.proof.as_ref(), host.proof())?;
    if host.shutting_down() || host.chat_presentation().contains(source.id) {
        return Err(retryable_unavailable(
            "Native ownership changed while its retired queue evidence was loading",
        ));
    }
    host.exited_queue_transfers()
        .begin(client, source.id, bytes, Instant::now())
        .map(Some)
}

pub(super) fn prepare_client_resume(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    pane: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<Session, ProtocolError> {
    let expects_stopped = upgrade_resolution::expects_stopped_prepare(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        client,
        &source,
    );
    if client != super::super::agent_execution::EXECUTION_CLIENT
        && let Some(session) = codex_reconnect::reopen_stopped(host, &source, pane, false)?
    {
        // The exact stopped lookup and explicit preparation share a
        // connection. Give its next Attach the ordinary same-epoch path.
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .chat_resolutions
            .remove(&client)
            .is_some_and(|attempt| attempt.is_history())
        {
            state.recheck_history_readers();
        }
        return Ok(session);
    }
    if expects_stopped {
        return Err(retryable_unavailable(
            "The stopped Codex conversation changed before it could reopen. Try connecting again.",
        ));
    }
    prepare_resume(host, source, pane, None, false)
}

pub(super) fn process_inner(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
) -> Result<ServerResponse, ProtocolError> {
    match request {
        ClientRequest::ChatCapacityInspect => Ok(ServerResponse::ChatCapacity {
            capacity: capacity::status(host),
            persistence_warning: None,
        }),
        ClientRequest::ChatCapacitySet { limit } => {
            crate::native_chat_capacity::validate(limit).map_err(error)?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let saved = crate::native_chat_capacity::save(limit).map_err(|failure| {
                unavailable(format!("Cannot persist native chat capacity: {failure}"))
            })?;
            state.native_chat_capacity = limit as usize;
            Ok(ServerResponse::ChatCapacity {
                capacity: capacity::status_from_state(&state),
                persistence_warning: saved.durability_warning,
            })
        }
        ClientRequest::ChatReleaseInspect { chat_id } => Ok(ServerResponse::ChatReleaseInspected {
            inspection: capacity::inspect(host, chat_id)?,
        }),
        ClientRequest::ChatRelease { proof, dry_run } => Ok(ServerResponse::ChatReleased {
            inspection: capacity::release(host, &proof, dry_run)?,
            dry_run,
        }),
        ClientRequest::ChatPrepareResume { source } => {
            let session = prepare_client_resume(host, client, source, None)?;
            Ok(ServerResponse::ChatResumePrepared { session })
        }
        ClientRequest::ChatPrepareResumeWithQueue { source } => {
            prepare_resume_with_queue(host, client, source, None)
        }
        ClientRequest::ChatPreparePaneResume {
            origin,
            source,
            with_queue,
        } => starting::prepare_pane_resume(host, client, origin, source, with_queue),
        ClientRequest::ChatReplaceLocalDraft {
            registry,
            card,
            source,
        } => pane_start::replace_local_draft(host, registry, card, &source)
            .map(ServerResponse::ChatLocalDraftReplaced),
        ClientRequest::ChatCommitExitedQueue { source, queue_ids } => {
            commit_completed_queue(host, &source, queue_ids)?;
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatReadExitedQueue { source, execution } => {
            let queued = completed_queue_page(host, client, &source, execution)?;
            Ok(ServerResponse::ChatExitedQueue {
                source: source.id,
                queued,
            })
        }
        ClientRequest::ChatReadRetiredQueueAttestation { source } => {
            let queued = retired_queue_attestation_page(host, client, &source)?;
            Ok(ServerResponse::ChatExitedQueue {
                source: source.id,
                queued,
            })
        }
        ClientRequest::ChatReadExitedQueuePage {
            source,
            receipt,
            offset,
        } => {
            let page = host.exited_queue_transfers().read(
                client,
                source,
                receipt,
                offset,
                Instant::now(),
            )?;
            Ok(ServerResponse::ChatExitedQueuePage { source, page })
        }
        ClientRequest::ChatQueueRecipientScope { session } => {
            Ok(ServerResponse::ChatQueueRecipientScope {
                source: session.id,
                account_scope: queue_recipient_scope(host, &session)?,
            })
        }
        ClientRequest::ChatRecoverAccount {
            source,
            replacement,
            idle_generation,
            execution_environment,
        } => recover_account(
            host,
            client,
            source,
            replacement,
            // An automatic switch that comes over the wire is given its own
            // admission in `process_wire_request`.
            idle_generation.map(AutomaticSwitch::in_place),
            execution_environment,
        ),
        ClientRequest::ChatResumeDirect {
            source,
            execution_environment,
        } => starting::resume(host, client, source, execution_environment),
        ClientRequest::ChatPreview { session, source } => preview(host, session, source),
        ClientRequest::ChatCandidates { session, source } => candidates(host, session, source),
        ClientRequest::ChatStartSelected {
            session,
            source,
            token,
        } => starting::start_selected(host, client, session, source, token),
        ClientRequest::ChatList => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            Ok(ServerResponse::ChatListed {
                sessions: chat_list_inventory(&state),
            })
        }
        ClientRequest::ChatListPage { receipt, offset } => {
            inventory::read(host, client, receipt, offset)
        }
        ClientRequest::ChatStartInPane {
            pane,
            session,
            execution_environment,
        } => start_with_execution(
            host,
            client,
            client_session(host, session),
            None,
            false,
            None,
            execution_environment,
            None,
            None,
            Some(pane),
        ),
        ClientRequest::ChatStart {
            session,
            source,
            terminate_source,
            execution_environment,
        } => starting::start_chat(
            host,
            client,
            session,
            source,
            terminate_source,
            execution_environment,
        ),
        ClientRequest::ChatAttach { session } => attachment::attach(host, client, session),
        ClientRequest::ChatDetach { chat_id } => attachment::detach(host, client, chat_id),
        ClientRequest::ChatCommand { chat_id, command } => {
            chat_command(host, client, chat_id, command, None, None)
        }
        ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery,
        } => chat_command(host, client, chat_id, command, Some(delivery), None),
        ClientRequest::ChatAcknowledge { chat_id, epoch } => {
            attachment::acknowledge(host, client, chat_id, epoch)
        }
        ClientRequest::ChatVisibility { chat_id, visible } => {
            attachment::set_visibility(host, client, chat_id, visible)
        }
        ClientRequest::ChatHoldsFollowups { chat_id, held } => {
            attachment::hold_followups(host, client, chat_id, held)
        }
        ClientRequest::ChatRead {
            chat_id,
            after_generation,
        } => read_presentation(host, client, chat_id, after_generation, None)?
            .decode()
            .map_err(unavailable),
        ClientRequest::ChatReturnTerminal { chat_id } => {
            terminal_handoff::return_terminal(host, client, chat_id)
        }
        ClientRequest::VerifyChatTerminalHandoff {
            card,
            source,
            terminal,
        } => terminal_handoff::verify(host, card, source, terminal),
        ClientRequest::ChatCommitTerminal { terminal_id } => {
            terminal_handoff::commit(host, terminal_id)
        }
        ClientRequest::ChatClose { chat_id } => {
            // Also where its process has already ended on the way to another
            // account. The move then asks nothing of the next one, and
            // closes it. One that has just arrived is closed there first.
            use super::super::agent_execution::continuation::{self, Elsewhere};
            let elsewhere = continuation::closed_wherever(host, chat_id)?;
            // One that ended before this close left the conversation to its
            // next process. One still there takes the whole of it along.
            let left = host
                .chat_presentation()
                .handle(chat_id)
                .is_none_or(|handle| handle.is_completed() || handle.is_read_only_history());
            // What the reader closes for good takes its schedule with it. An
            // update closes chats for the reader to resume later, and says so,
            // so those keep theirs. One from before it said so can't be told
            // apart from a reader, so what a chat was asked and said stays
            // either way.
            let for_good = !host.client_standing().is_reopening(client, chat_id);
            let closed = match (close_attached(host, client, chat_id, for_good), elsewhere) {
                // It still runs, until the move ends.
                (closed, Elsewhere::ClosesThere) if left || closed.is_err() => {
                    Err(ProtocolError::new(
                        ProtocolErrorCode::DaemonBusy,
                        "This conversation is changing accounts, and closes once it has.",
                        true,
                    ))
                }
                // One that runs here again is closed only by closing it here.
                (Err(_), Elsewhere::Closed) if left => Ok(ServerResponse::ChatClosed {
                    chat_id,
                    snapshot: Default::default(),
                }),
                (closed, _) => closed,
            }?;
            if for_good {
                host.held_followups().closed(chat_id);
                super::super::schedules::closed(host, chat_id);
            }
            Ok(closed)
        }
        _ => Err(error("Not a native chat request")),
    }
}
