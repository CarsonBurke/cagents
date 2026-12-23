//! Host chat command execution, resume preparation, queue pagination, and actor update processing.

use super::*;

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

/// A message its provider was given and has yet to answer. Nothing is held
/// for it: other requests, such as Stop, run meanwhile.
pub(in crate::host) struct Unanswered(chat::runtime::Unanswered);

impl Unanswered {
    /// Waits for the provider's answer, and gives the reply it makes.
    pub(in crate::host) fn settle(self) -> Result<ServerResponse, ProtocolError> {
        // It was given only once every earlier sending under its key was
        // refused, or is that sending, so its refusal is of them all.
        self.0
            .settle()
            .map(|()| ServerResponse::Accepted)
            .map_err(|rejection| command_failure(rejection, true, true))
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
    let delivery = delivery.filter(|_| gives_work);
    if host.lifecycle().shutting_down() {
        return Err(unavailable("Daemon is shutting down"));
    }
    let (handle, provider) =
        host.chat_presentation()
            .command_target(client, chat_id, reads_cache)?;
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
    let begin = || {
        tried.set(true);
        super::super::agent_execution::admit_chat_input(host, chat_id, &handle).inspect_err(|error| {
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
    let interrupts = matches!(command, chat::Command::Interrupt);
    let outcome = if interrupts {
        super::super::unfinished::stopping(host, Some(chat_id), || handle.try_command(command))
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
            begin().map(|work| move |accepted| work.finish(accepted))
        }) {
            chat::runtime::Delivery::Unanswered(unanswered) if aside => {
                return Ok(Begun::Unanswered(Unanswered(unanswered)));
            }
            delivery => delivery.settle(),
        }
    } else if gives_work {
        begin().and_then(|work| {
            let result = handle.try_command(command);
            work.finish(!matches!(
                &result,
                Err(chat::runtime::Rejection::Refused(_))
            ));
            result
        })
    } else {
        handle.try_command(command)
    };
    outcome.map_err(|error| {
        // A key is tried again only once every earlier sending under it was
        // refused, so one tried and refused now has delivered nothing.
        let undelivered = parked_before_input.get() || (delivery.is_some() && tried.get());
        command_failure(error, undelivered, awaits_prompt_receipt)
    })?;
    if let Some((model, reasoning)) = set_model {
        super::super::agent_execution::settings::sync_session_model_settings(
            host, chat_id, model, reasoning,
        );
    }
    Ok(Begun::Done(ServerResponse::Accepted))
}

/// How a command's failure reads to the window that gave it. `undelivered`
/// says that a refusal is of everything sent under the command's key, which
/// lets the window return the message to its composer.
pub(super) fn command_failure(
    rejection: chat::runtime::Rejection,
    undelivered: bool,
    awaits_prompt_receipt: bool,
) -> ProtocolError {
    use chat::runtime::Rejection;
    match rejection {
        Rejection::Refused(reason) if undelivered => {
            error_with(ProtocolErrorCode::NotAdmitted, reason)
        }
        Rejection::Unacknowledged(_) if awaits_prompt_receipt => {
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
    let pending = chat::PendingAnswer {
        expected,
        answer,
        expires_at_ms,
    };
    super::super::agent_execution::submit_work(Some(host), chat_id, &handle, || {
        handle.answer_pending(pending)
    })
    .map_err(pending_refusal)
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
    if hosted_retry {
        // The alias authorizes attachment or exact failed-start cleanup.
        // It never creates a successor from an unacknowledged launch.
        return Ok(source);
    }
    // A card still attached to an actor whose provider exited under
    // this daemon resumes the same way as one a daemon stop ended:
    // the exited actor is retired as a stop first, so the checks
    // below find its verified retirement rather than a present owner.
    retained_actor::finish_exited_attachment_for_start(host, &source).map_err(setup_error)?;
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
    // Classify retained Claude execution before generic discovery:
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
        *queue = if unconfirmed
            && ended
                .proof
                .as_ref()
                .is_some_and(|saved| saved.boot_id == proof.boot_id)
        {
            // Failure to read optional input must not block the independently
            // proved start of a conversation that Claude never confirmed.
            retained_actor::unconfirmed_exited_queue(host, &ended, &proof)
                .unwrap_or_else(|error| {
                    tracing::debug!(session = %ended.id, %error, "could not replay the final queued messages");
                    None
                })
        } else {
            retirement.final_queue(&ended)
        };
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
                        true
                    }
                    Err(()) => false,
                }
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
    let messages = handle.exited_recovery_queue()?;
    Some(chat::ExitedQueue {
        messages,
        confirmed_session: handle.confirmed_session_id(),
        account_scope: handle
            .launch_account_scope()
            .ok()
            .map(crate::account::scope::LaunchAccountScope::queue_fingerprint),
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
    let Some(queue) = capture_exited_queue(handle).filter(|queue| !queue.messages.is_empty())
    else {
        return Ok(());
    };
    let bytes = queue_transfer::encode(&queue)?;
    let identity =
        chat::exited_queue_fingerprint(queue.messages.iter().map(|message| message.id.as_str()));
    archive.retain(original.clone(), current, execution, identity, &bytes)
}

pub(super) fn completed_queue_owner(
    record: &Record,
    source: &Session,
    execution: Option<uuid::Uuid>,
) -> bool {
    record.stream().completed_queue_owner(source, execution)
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
        host.chat_presentation().completed_queue_owner(source, None)
    } else {
        None
    };
    let resident = verified.filter(|(instance, handle)| {
        !archive.returned(*instance)
            && handle.exited_recovery_queue().is_some_and(|queue| {
                chat::exited_queue_fingerprint(queue.iter().map(|message| message.id.as_str()))
                    == identity
            })
    });
    if let Some((instance, handle)) = resident {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.get(&source.id).is_some_and(|record| {
            completed_queue_owner(record, source, Some(instance))
                && record.handle().same_attachment(&handle)
        }) {
            // Order the resident mark with removal. The durable receipt is
            // unlinked outside HostState and serialized with publication.
            archive.mark_returned(instance);
        }
    }
    // A predecessor's acknowledgement is still idempotent after its exact
    // receipt has already been unlinked. It can never mark a resident owner.
    archive.commit(source, identity)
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
    // History names an exact descriptor without an execution. A replacement
    // may already own the pane ID, but the prior archived receipt still needs
    // to be returned before that ID can archive another receipt.
    let archived = if execution.is_none() || owner.is_none() {
        match archive.read(source, execution)? {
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
        }
    } else {
        None
    };
    let (bytes, used_resident) = if let Some(bytes) = archived {
        (Some(bytes), None)
    } else if let Some((instance, handle)) = &owner
        && !archive.returned(*instance)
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
        |instance| archive.returned(instance),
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
    let expects_parked = upgrade_resolution::expects_parked_prepare(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        client,
        &source,
    );
    if client != super::super::agent_execution::EXECUTION_CLIENT
        && let Some(session) = codex_reconnect::reopen_parked(host, &source, pane, false)?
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
    if expects_parked {
        return Err(retryable_unavailable(
            "The paused Codex conversation changed before it could reopen. Try connecting again.",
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
        } => {
            if with_queue {
                return prepare_resume_with_queue(host, client, source, Some(&origin));
            }
            let session = prepare_client_resume(host, client, source, Some(&origin))?;
            Ok(ServerResponse::ChatResumePrepared { session })
        }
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
        } => {
            // A window and the next managed prompt can target the same
            // parked Codex actor. The managed path already takes this gate.
            let start = if source.launch.provider == Provider::Codex
                && client != super::super::agent_execution::EXECUTION_CLIENT
            {
                codex_reconnect::binding(host, source.id)?
                    .map(|(_, agent)| super::super::agent_execution::start_gate(host, agent.id))
            } else {
                None
            };
            let _start = start
                .as_ref()
                .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
            resume_direct(
                host,
                client,
                source,
                execution_environment,
                (client != super::super::agent_execution::EXECUTION_CLIENT)
                    .then_some(&Origin::User),
                None,
            )
        }
        ClientRequest::ChatPreview { session, source } => preview(host, session, source),
        ClientRequest::ChatCandidates { session, source } => candidates(host, session, source),
        ClientRequest::ChatStartSelected {
            session,
            source,
            token,
        } => {
            validate_proof(Some(&source), host.proof())?;
            // Consume the preview only for its own token: a mismatched
            // request must leave the pending selection intact for the client
            // that owns it.
            let selection = host
                .chat_bindings()
                .take_matching(session.id, &token)
                .ok_or_else(|| {
                    error("This selection has no matching preview; preview the conversation again")
                })?;
            start(
                host,
                client,
                client_session(host, session),
                Some(source),
                false,
                Some(selection),
                Default::default(),
            )
        }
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
        } => {
            let session = normalize_start_session(host, session)?;
            let id = session.id;
            let response = start(
                host,
                client,
                session,
                source,
                terminate_source,
                None,
                execution_environment,
            )?;
            // A resumed conversation keeps the agent its stopped predecessor
            // bound: its row, pane and channel move to the running successor.
            // The provider already runs, so a refusal leaves the agent with
            // the ended process (still closable) rather than failing the start.
            if let Some(started) = host.chat_presentation().session(id) {
                super::super::agent_execution::follow_restart(host, &started);
            }
            Ok(response)
        }
        ClientRequest::ChatAttach { session } => {
            if let Some(response) = upgrade_resolution::attach(host, client, &session)? {
                return Ok(response);
            }
            native_recovery::reconnect_held_agent(host, session.id)?;
            validate_proof(session.proof.as_ref(), host.proof())?;
            if host.chat_presentation().is_close_only(session.id) {
                retained_actor::recover_cleanup_attachment_for_start(host, &session)
                    .map_err(setup_error)?;
            }
            let missing = !host.chat_presentation().contains(session.id) && {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                !state.chats.contains_key(&session.id)
                    && !state.chat_handoffs.contains_key(&session.id)
            };
            if missing && !floor_history::recover_attachment(host, &session).map_err(unavailable)? {
                if let Some(response) =
                    capacity::restore_automation_history(host, client, &session)?
                {
                    return Ok(response);
                }
                return capacity::restore_saved_history(host, client, session);
            }
            // A live actor remains attachable after account removal. A stopped
            // actor cannot resume with that home, so expose the same recovery
            // choice without creating a replacement process.
            let stopped_launch = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_proof(session.proof.as_ref(), state.proof())?;
                if state.chat_spawning.contains_key(&session.id) {
                    return Err(retryable_unavailable(
                        "Native chat ownership is changing; retry its normal attach after the transition finishes",
                    ));
                }
                state
                    .chats
                    .get(&session.id)
                    .filter(|record| record.handle().is_completed())
                    .map(|record| record.session().launch.clone())
            };
            if let Some(launch) = stopped_launch {
                check_launch_account(&launch)?;
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            validate_proof(session.proof.as_ref(), state.proof())?;
            if state.chat_spawning.contains_key(&session.id) {
                return Err(retryable_unavailable(
                    "Native chat ownership is changing; retry its normal attach after the transition finishes",
                ));
            }
            if let Some(receipt) = state.chat_handoffs.get_mut(&session.id) {
                receipt.validate_source(&session)?;
                receipt.subscribers.entry(client).or_insert(false);
                return Ok(ServerResponse::ChatAttached {
                    session: receipt.source.clone(),
                    snapshot: receipt.snapshot(),
                });
            }
            let record = state.chats.get_mut(&session.id).ok_or_else(|| {
                unavailable("Exact native chat not found; no replacement process was spawned")
            })?;
            let actual_id = record.handle().session_id();
            if record.session().launch.provider != session.launch.provider
                || record.session().launch.recipe != session.launch.recipe
                || (session.launch.session_id.is_some() && session.launch.session_id != actual_id)
            {
                return Err(error(
                    "Native chat recovery identity does not match the hosted conversation",
                ));
            }
            let attachment = record.subscribe(client);
            state.sync_claude_settings_watch(session.id);
            drop(state);
            let response =
                current_session_snapshot(host, attachment.0, attachment.1, attachment.2)?;
            if let ServerResponse::ChatAttached {
                session: attached, ..
            } = &response
            {
                announce_exited_queues_after_attach(host, client, &session, attached, attachment.2);
            }
            Ok(response)
        }
        ClientRequest::ChatDetach { chat_id } => {
            if let Some(result) = host.chat_presentation().detach_attached(client, chat_id) {
                let outcome = result?;
                host.services()
                    .sandbox_approvals()
                    .detach_client(client, chat_id);
                if outcome.recheck_history_readers {
                    host.recheck_history_readers();
                }
                if !outcome.has_subscribers {
                    host.claude_settings().unwatch(chat_id);
                }
                // A message waiting behind what this window held may go now.
                if host.held_followups().set_held(chat_id, client, false) {
                    super::super::agent_execution::mailbox::wake(host);
                }
                return Ok(ServerResponse::Detached);
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                receipt.require_attached(client)?;
                receipt.detach(client);
                return Ok(ServerResponse::Detached);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            if record.detach(client) {
                state.recheck_history_readers();
            }
            state
                .services
                .sandbox_approvals()
                .detach_client(client, chat_id);
            state.sync_claude_settings_watch(chat_id);
            let released = state.held_followups.set_held(chat_id, client, false);
            drop(state);
            // A message waiting behind what this window held may go now.
            if released {
                super::super::agent_execution::mailbox::wake(host);
            }
            Ok(ServerResponse::Detached)
        }
        ClientRequest::ChatCommand { chat_id, command } => {
            chat_command(host, client, chat_id, command, None, None)
        }
        ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery,
        } => chat_command(host, client, chat_id, command, Some(delivery), None),
        ClientRequest::ChatAcknowledge { chat_id, epoch } => {
            // An attached terminal can explicitly acknowledge its conversation.
            // Output rearm during reconnect uses a separate request.
            if host
                .presentation()
                .attached_terminal_exists(client, chat_id)
            {
                super::super::notifications::acknowledge_predecessors(host, chat_id);
                return Ok(ServerResponse::Accepted);
            }
            if let Some(result) = host.chat_presentation().acknowledge(client, chat_id, epoch) {
                if result? {
                    super::super::notifications::acknowledge_predecessors(host, chat_id);
                }
                return Ok(ServerResponse::Accepted);
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
                receipt.require_attached(client)?;
                return Ok(ServerResponse::Accepted);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            let acknowledged = record.stream().acknowledge(client, epoch)?;
            drop(state);
            if acknowledged {
                super::super::notifications::acknowledge_predecessors(host, chat_id);
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatVisibility { chat_id, visible } => {
            if let Some(result) = host
                .chat_presentation()
                .set_visibility(client, chat_id, visible)
            {
                result?;
                if visible {
                    changed(&Arc::downgrade(host), chat_id, Update::Presentation);
                }
                return Ok(ServerResponse::Accepted);
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                receipt.require_attached(client)?;
                receipt.subscribers.insert(client, visible);
                return Ok(ServerResponse::Accepted);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            record.stream().set_visibility(client, visible)?;
            drop(state);
            if visible {
                changed(&Arc::downgrade(host), chat_id, Update::Presentation);
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatHoldsFollowups { chat_id, held } => {
            if let Some(result) = host.chat_presentation().require_attached(client, chat_id) {
                result?;
            } else {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
                    receipt.require_attached(client)?;
                    return Ok(ServerResponse::Accepted);
                }
                attached_mut(&mut state, client, chat_id)?;
            }
            let changed = host.held_followups().set_held(chat_id, client, held);
            // A message waiting behind them may go now.
            if changed && !held {
                super::super::agent_execution::mailbox::wake(host);
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatRead {
            chat_id,
            after_generation,
        } => read_presentation(host, client, chat_id, after_generation, None)?
            .decode()
            .map_err(unavailable),
        ClientRequest::ChatReturnTerminal { chat_id } => {
            super::super::account_lifecycle::ensure_idle(host)?;
            let (owners, closing) = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.shutting_down() {
                    return Err(unavailable("Daemon is shutting down"));
                }
                if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                    receipt.require_attached(client)?;
                    receipt.reissue(Instant::now());
                    return Ok(ServerResponse::ChatTerminal {
                        chat_id,
                        session: receipt.terminal.clone(),
                        snapshot: receipt.snapshot(),
                    });
                }
                if state.chat_handoffs.len() >= 1024 {
                    return Err(unavailable(
                        "Too many unacknowledged terminal handoffs; save existing replacements before converting another chat",
                    ));
                }
                let record = attached(&state, client, chat_id)?;
                if state
                    .direct_chat_resumes
                    .get(&chat_id)
                    .is_some_and(|resume| {
                        resume.permission_mode.is_some()
                            && resume.execution
                                == ResumeExecution::Stopped(record.execution_instance())
                    })
                {
                    return Err(terminal_handoff_source_closed(
                        record.session().launch.provider,
                    ));
                }
                let owners = paired_close::Owners::capture(&state, record)?;
                let closing =
                    capacity::Reservation::closing(host, &mut state, &owners.target.source)?;
                (owners, closing)
            };
            let handle = owners.target.handle.clone();
            let mut session = owners.target.source.clone();
            owners.require_current(host, &closing)?;
            session.launch.session_id = handle.confirmed_session_id();
            let snapshot = handle.snapshot(None).ok_or_else(|| {
                unavailable("Exact native snapshot is unavailable; no replacement was started")
            })?;
            let recipe = session
                .launch
                .terminal_recipe_with_permission_mode(snapshot.permission_mode.as_deref())
                .map_err(unavailable)?;
            let execution_environment = handle.execution_environment();
            let permissions_checked =
                check_antigravity_terminal_permissions(&recipe, &execution_environment)
                    .map_err(unavailable)?;
            if session.launch.provider == Provider::Codex
                && (session.terminal.is_some()
                    || session
                        .launch
                        .recipe
                        .arguments
                        .iter()
                        .any(|arg| arg == "--remote" || arg.starts_with("--remote=")))
            {
                return codex_terminal_view(host, client, owners, &closing, session, recipe, true);
            }
            if session.launch.provider == Provider::Codex && session.terminal.is_some() {
                return Err(error(
                    "A shared Codex source must be reattached, not replaced",
                ));
            }
            // Keep the admitted directory through teardown and pass it to
            // the terminal holder that will start the replacement provider.
            let registry = super::super::agent_execution::registry(host).ok();
            let (pane, directory) = if let Some(registry) = &registry {
                let pane = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chat_handoff_pane(chat_id)
                    .ok()
                    .flatten();
                let directory = super::super::agent_execution::working_directory::for_launch(
                    registry,
                    session.id,
                    &recipe.working_directory,
                )
                .map_err(unavailable)?
                .map(|opened| (registry.clone(), opened));
                (pane, directory)
            } else {
                (None, None)
            };
            let terminal_id = crate::model::TerminalId::new();
            let mut terminal = crate::model::TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: terminal_id,
                launch: recipe.clone(),
                continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                resume_hint: None,
                transcript_path: session
                    .terminal
                    .as_ref()
                    .and_then(|source| source.transcript_path.clone()),
            };
            // Retain the actor and its execution-only environment until spawn
            // succeeds, so a failed replacement can be retried without falling
            // back to the daemon's credentials or losing the exact identity.
            {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                if handle.confirmed_session_id() != session.launch.session_id {
                    return Err(unavailable(
                        "Provider identity changed before shutdown; retry the exact terminal handoff",
                    ));
                }
                let record = state
                    .chats
                    .get_mut(&chat_id)
                    .expect("validated exact attachment");
                record.set_returning_terminal(true);
                record.completion_observed = false;
                state.inventory_changed();
            }
            // Closing interrupts active work and waits for confirmed teardown.
            // Never start a second writer before teardown has been proved.
            let detached = super::super::agent_execution::detached_work_on_close(host, chat_id);
            owners.close(host, &closing, Some(detached))?;
            let snapshot = handle.snapshot(None).ok_or_else(|| {
                unavailable(
                    "Exact native final snapshot is unavailable; retirement remains unconfirmed",
                )
            })?;
            if snapshot.session_id != session.launch.session_id {
                return Err(unavailable(
                    "Provider identity changed during shutdown; retry the exact terminal handoff",
                ));
            }
            super::super::agent_execution::stopped(host, &session).map_err(unavailable)?;
            // Autonomous policy changes can arrive while the native writer
            // shuts down. The final confirmed snapshot wins over launch flags.
            let recipe = match session
                .launch
                .terminal_recipe_with_permission_mode(snapshot.permission_mode.as_deref())
                .and_then(|recipe| {
                    if !permissions_checked {
                        check_antigravity_terminal_permissions(&recipe, &execution_environment)?;
                    }
                    Ok(recipe)
                }) {
                Ok(recipe) => recipe,
                Err(reason) => {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    owners.require_locked(&state, &closing)?;
                    let record = state.chats.get_mut(&chat_id).expect("checked actor");
                    record.set_returning_terminal(false);
                    let resume = snapshot
                        .permission_mode
                        .as_ref()
                        .filter(|mode| {
                            ((session.launch.provider == Provider::Muse
                                && mode.as_str() == "dontAsk")
                                || (session.launch.provider == Provider::Antigravity
                                    && Provider::Antigravity
                                        .permission_modes()
                                        .contains(&mode.as_str())))
                                && session.launch.session_id.is_some()
                                && record.handle().is_completed()
                                && record.handle().actor_identity().is_none()
                                && record.handle().launch_account_scope().is_ok()
                        })
                        .map(|mode| DirectResume {
                            source: record.current_session(),
                            execution: ResumeExecution::Stopped(owners.target.instance),
                            permission_mode: Some(mode.clone()),
                            login_refusal: false,
                            parked_settings: None,
                            pane: None,
                        });
                    let can_resume = resume.is_some();
                    if let Some(resume) = resume {
                        state.direct_chat_resumes.insert(chat_id, resume);
                    }
                    state.inventory_changed();
                    drop(state);
                    changed_owned(
                        &Arc::downgrade(host),
                        chat_id,
                        owners.target.instance,
                        Update::Observed {
                            generation: snapshot.generation,
                        },
                    );
                    return Err(if can_resume {
                        terminal_handoff_source_closed(session.launch.provider)
                    } else {
                        unavailable(format!("{reason} The chat stopped during the switch."))
                    });
                }
            };
            if directory.is_some() && recipe.working_directory != terminal.launch.working_directory
            {
                return Err(unavailable(
                    "The terminal resume directory changed during handoff; retry the exact handoff",
                ));
            }
            terminal.launch = recipe.clone();
            terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            };
            {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                state.recovery_independence.extend(chat_id, terminal_id);
                // The terminal resumes this chat's conversation under its
                // claim, which refuses any other's (see
                // `reserve_spawn_for_view_reserved`).
                state.handoff_terminals.insert(terminal_id, chat_id);
            }
            struct HandingOff<'a>(&'a SharedHost, TerminalId);
            impl Drop for HandingOff<'_> {
                fn drop(&mut self) {
                    self.0
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .handoff_terminals
                        .remove(&self.1);
                }
            }
            let _handing_off = HandingOff(host, terminal_id);
            // Teardown is proved, so the terminal takes over the chat's lineage
            // and whatever agents it started, unless another of its sessions runs.
            // Its pane sees it starting until its spawn below is resident.
            owners.require_current(host, &closing)?;
            let _succession = if let Some(registry) = &registry {
                let succession = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .succeed(
                        terminal_id,
                        chat_id,
                        session
                            .terminal
                            .as_ref()
                            .and_then(|terminal| terminal.recovery_origin),
                        |members| {
                            host.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .any_other_live(members, chat_id)
                        },
                    )
                    .map_err(unavailable)?;
                Some(succession)
            } else {
                None
            };
            owners.require_current(host, &closing)?;
            let (descriptor, replacement_worker) = super::super::state::spawn_handoff_terminal(
                host,
                client,
                terminal,
                crate::terminal_ipc::TerminalSpawnOptions {
                    initially_visible: false,
                    ..Default::default()
                },
                execution_environment,
                directory,
            )?;
            let publication = (|| {
                // The agent's handoff is written under the host lock.
                let mut store = registry
                    .as_deref()
                    .map(super::super::model::Registry::lock_for_host_writes);
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                if !state.terminals.get(&terminal_id).is_some_and(|current| {
                    current.handle.same_worker(&replacement_worker)
                        && matches_paired_terminal(
                            &current.session,
                            &descriptor.session,
                            state.proof(),
                        )
                }) {
                    return Err(unavailable(
                        "The replacement terminal changed before handoff publication",
                    ));
                }
                let managed_changed = if let Some(store) = &mut store {
                    store
                        .handoff_agent_session(
                            &HostedSession::Chat(session.clone()),
                            &HostedSession::Terminal(descriptor.session.clone()),
                        )
                        .map_err(unavailable)?
                } else {
                    false
                };
                let old_pair = owners.remove_pair(&mut state, &closing)?;
                let record = state
                    .remove_chat(chat_id)
                    .expect("validated exact attachment");
                let receipt = TerminalHandoff {
                    pane,
                    ..TerminalHandoff::new(
                        session,
                        descriptor.session.clone(),
                        snapshot.generation,
                        std::mem::take(&mut record.stream().subscribers),
                        Instant::now() + ACKNOWLEDGEMENT_GRACE,
                    )
                };
                state
                    .terminals
                    .get_mut(&terminal_id)
                    .expect("validated replacement")
                    .chat_handoff = receipt.terminal_origin();
                state.chat_handoffs.insert(chat_id, receipt);
                state.inventory_changed();
                Ok((record, old_pair, managed_changed))
            })();
            match publication {
                Ok((record, old_pair, managed_changed)) => {
                    drop((record, old_pair));
                    if let Some(registry) = &registry
                        && managed_changed
                    {
                        super::super::agent_execution::announce(host, registry);
                    }
                }
                Err(error) => {
                    // Retire only the worker returned by this spawn. A reused
                    // terminal ID cannot authorize removing its replacement.
                    let proof = host.proof().clone();
                    if replacement_worker.holder_identity().is_some() {
                        replacement_worker
                            .close_with_receipt(&descriptor.session, &proof)
                            .map_err(|cleanup| {
                                unavailable(format!(
                                    "{} Replacement cleanup is unconfirmed: {cleanup}",
                                    error.message
                                ))
                            })?;
                    } else {
                        replacement_worker.shutdown().map_err(|cleanup| {
                            unavailable(format!(
                                "{} Replacement cleanup is unconfirmed: {cleanup}",
                                error.message
                            ))
                        })?;
                    }
                    let orphan = {
                        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                        if state.terminals.get(&terminal_id).is_some_and(|current| {
                            current.handle.same_worker(&replacement_worker)
                                && matches_paired_terminal(
                                    &current.session,
                                    &descriptor.session,
                                    state.proof(),
                                )
                        }) {
                            state.retire_terminal(terminal_id)
                        } else {
                            None
                        }
                    };
                    drop(orphan);
                    return Err(error);
                }
            }
            Ok(ServerResponse::ChatTerminal {
                chat_id,
                session: descriptor.session,
                snapshot,
            })
        }
        ClientRequest::VerifyChatTerminalHandoff {
            card,
            source,
            terminal,
        } => {
            let verified = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                let origin = Some((card, source));
                let matches = |actual: &crate::model::TerminalSession| {
                    matches_paired_terminal(actual, &terminal, state.proof())
                };
                state
                    .terminals
                    .get(&terminal.id)
                    .is_some_and(|replacement| {
                        replacement.chat_handoff == origin && matches(&replacement.session)
                    })
                    || state.chat_handoffs.get(&source).is_some_and(|receipt| {
                        receipt.terminal_origin() == origin && matches(&receipt.terminal)
                    })
            };
            if verified
                && super::super::agent_execution::registry(host)
                    .map_err(unavailable)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pane_still_matches_chat_handoff(card, source, terminal.id)
                    .map_err(unavailable)?
            {
                Ok(ServerResponse::Accepted)
            } else {
                Err(unavailable(
                    "No retained handoff matches this pane and terminal replacement",
                ))
            }
        }
        ClientRequest::ChatCommitTerminal { terminal_id } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // The authenticated envelope pins this receipt to the saved host.
            // Terminal retirement cannot invalidate a durable commit or its retry.
            // The GUI must flush replacement of all of its source references first.
            let source_id = state
                .chat_handoffs
                .iter()
                .find_map(|(&id, receipt)| (receipt.terminal.id == terminal_id).then_some(id));
            if let Some(source_id) = source_id {
                state.chat_handoffs.remove(&source_id);
                state.inventory_changed();
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatClose { chat_id } => {
            let target = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                CloseTarget::capture(&state, attached(&state, client, chat_id)?)?
            };
            let closed = close_captured(host, target)?;
            // What the reader closes for good takes its schedule with it.
            super::super::schedules::closed(host, chat_id);
            Ok(closed)
        }
        _ => Err(error("Not a native chat request")),
    }
}
