//! Saved, unfinished and waiting chats.

use super::*;

pub(super) fn unfinished(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::chat::unfinished::Request;
    let ChatUnfinished(request) = payload::<ChatUnfinished>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Read as the window's notifications are, and settled as the
    // person acknowledging one.
    admit_shared_request(
        host,
        client_id,
        &match request {
            Request::Read => ClientRequest::ReadNotifications,
            Request::Settle(_) => ClientRequest::AcknowledgeNotification {
                id: uuid::Uuid::nil(),
            },
        },
    )?;
    let answer = host
        .services()
        .unfinished()
        .map(|unfinished| unfinished.serve(host, request))
        .unwrap_or_default();
    reply::<ChatUnfinished>(frame, proof, ChatUnfinishedReply(answer), Vec::new())
}

pub(super) fn settle(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatSettle(seen) = payload::<ChatSettle>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // As the person acknowledging a notification.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::AcknowledgeNotification {
            id: uuid::Uuid::nil(),
        },
    )?;
    let answer = host
        .services()
        .unfinished()
        .map(|unfinished| unfinished.settle(host, &seen))
        .unwrap_or_default();
    reply::<ChatSettle>(frame, proof, ChatUnfinishedReply(answer), Vec::new())
}

pub(super) fn limit_waits(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<LimitWaits>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Read as the window's notifications are, and decided as the person
    // acknowledging one.
    admit_shared_request(
        host,
        client_id,
        &match request.change {
            None => ClientRequest::ReadNotifications,
            Some(_) => ClientRequest::AcknowledgeNotification {
                id: uuid::Uuid::nil(),
            },
        },
    )?;
    let waits = crate::host::agent_execution::continuation::plan(host, &request)?;
    reply::<LimitWaits>(frame, proof, waits, Vec::new())
}

pub(super) fn continue_on(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatContinueOn>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        // Admitted as the message to go on that it sends for the person.
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatCommand {
                chat_id: request.chat,
                command: crate::chat::Command::Prompt {
                    text: crate::chat::CONTINUE_ON_ACCOUNT.into(),
                    attachments: Vec::new(),
                    mode: crate::chat::PromptMode::Send,
                },
            },
        )?;
    }
    // The move takes seconds and is admitted on its own where it changes
    // anything, so nothing else waits for it.
    let continued = crate::host::agent_execution::continuation::continue_on(
        host,
        client_id,
        request.chat,
        &request.account,
    )
    .map_err(|message| ProtocolError::new(ProtocolErrorCode::NotAdmitted, message, true))?;
    reply::<ChatContinueOn>(frame, proof, continued, Vec::new())
}

pub(super) fn latest(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatLatest(request) = payload::<ChatLatest>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // The words of every chat, which only what may read the window's
    // notifications of them may read.
    admit_shared_request(host, client_id, &ClientRequest::ReadNotifications)?;
    let answer = host
        .services()
        .unfinished()
        .map(|record| record.latest_since(request));
    reply::<ChatLatest>(frame, proof, ChatLatestReply(answer), Vec::new())
}

pub(super) fn running_commands(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatRunningCommands = payload::<ChatRunningCommands>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // The commands a stopped chat ran are read the same way.
    admit_shared_request(host, client_id, &ClientRequest::ReadNotifications)?;
    let running = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .running_commands();
    reply::<ChatRunningCommands>(frame, proof, ChatRunningCommandsReply(running), Vec::new())
}

pub(super) fn sent(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatSent(question) = payload::<ChatSent>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // The answer can close the key, so it is for the person's windows, which
    // send messages under keys.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::AcknowledgeNotification { id: question.key },
    )?;
    let became = host
        .services()
        .chat_deliveries()
        .map_or(crate::chat::sent::Became::Unknown, |deliveries| {
            deliveries.became(question.key, question.service == *proof)
        });
    reply::<ChatSent>(frame, proof, ChatSentReply(became), Vec::new())
}

/// Read as a copy of the conversation's text is: only by a client that has
/// the chat attached and shown.
pub(super) fn find(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatFind(request) = payload::<ChatFind>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatRead {
                chat_id: request.chat,
                after_generation: None,
            },
        )?;
    }
    let found = crate::host::chat::find(host, client_id, &request)?;
    reply::<ChatFind>(frame, proof, ChatFindReply(found), Vec::new())
}

pub(super) fn stop(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatStop { chat, seen } = payload::<ChatStop>(frame)?;
    // Admitted as the plain command is: it only says what it was for.
    let request = ClientRequest::ChatCommand {
        chat_id: chat,
        command: crate::chat::Command::Interrupt,
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(host, client_id, &request)?;
    let late = crate::host::chat::stop_seen(host, client_id, chat, seen)?;
    reply::<ChatStop>(frame, proof, ChatStopReply { late }, Vec::new())
}

pub(super) fn open_history(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = frame.decode_payload::<ChatOpenHistory>().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid saved-history request payload",
            false,
        )
    })?;
    // Use ordinary chat-start admission to reserve the allocation and
    // check its scope. The request itself can only open a reader.
    let admission = ClientRequest::ChatStart {
        session: request.session.clone(),
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    };
    ensure_request_open(host, &admission)?;
    ensure_startup_recovery_request(host, &admission)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    ensure_request_open(host, &admission)?;
    ensure_startup_recovery_request(host, &admission)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &admission)?;
    crate::host::account_lifecycle::ensure_idle(host)?;
    crate::host::worktree_removal::admit(host, &admission)?;
    let response = crate::host::chat::open_saved_history(host, client_id, request.session)?;
    let ServerResponse::ChatAttached { session, snapshot } = response else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "saved-history request returned an unexpected reply",
            false,
        ));
    };
    reply::<ChatOpenHistory>(
        frame,
        proof,
        ChatOpenHistoryReply { session, snapshot },
        Vec::new(),
    )
}

pub(super) fn resolve_existing(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ResolveExistingChat { source } = payload::<ResolveExistingChat>(frame)?;
    let admission = ClientRequest::ResolveUpgradeChat {
        source: source.clone(),
    };
    ensure_request_open(host, &admission)?;
    ensure_startup_recovery_request(host, &admission)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(host, client_id, &admission)?;
    let session =
        crate::host::chat::upgrade_resolution::resolve_existing(host, client_id, &source)?;
    reply::<ResolveExistingChat>(frame, proof, session, Vec::new())
}

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let answer = payload::<ChatAnswerPending>(frame)?;
    let answered = answer_pending(host, client_id, answer);
    // Taking an answer can let a conversation's retention go, as any
    // baseline chat request can.
    crate::daemon::wake();
    answered?;
    reply::<ChatAnswerPending>(frame, proof, ChatAnswerPendingReply, Vec::new())
}

pub(super) fn pending_requests(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatPendingRequests>(frame)?;
    let requests = mobile_members(host, client_id, stream, request.authority)?
        .into_iter()
        .filter_map(|member| {
            let id = member.session.id;
            member
                .request
                .map(|request| PendingRequestLine::new(id, request))
        })
        .collect();
    reply::<ChatPendingRequests>(
        frame,
        proof,
        ChatPendingRequestsReply { requests },
        Vec::new(),
    )
}
