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

pub(super) fn reopens(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatReopens { chat } = payload::<ChatReopens>(frame)?;
    // It changes nothing until this connection's own close, which is admitted
    // then, so it doesn't wait for other work here.
    host.client_standing().reopens(client_id, chat);
    reply::<ChatReopens>(frame, proof, (), Vec::new())
}

pub(super) fn limit_waits(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    entered: Instant,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<LimitWaits>(frame)?;
    let mut waited = false;
    let waits = loop {
        {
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
            match crate::host::agent_execution::continuation::plan(host, &request) {
                Ok(waits) => break waits,
                // Stopping a single chat is admitted before services start so a
                // cut-off run can stop at once; a usage-limit wait still needs
                // the courier, so release control and wait for startup to open.
                Err(error)
                    if !waited
                        && error.code == ProtocolErrorCode::TerminalUnavailable
                        && error.message == crate::terminal_ipc::DAEMON_TAKING_OVER => {}
                Err(error) => return Err(error),
            }
        }
        waited = true;
        host.lifecycle().taking_up().wait_for_until(
            host,
            Needs::Everything,
            entered + crate::host::taking_up::FOR_ALL,
        )?;
    };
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

pub(super) fn waiting_work(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::chat::waiting_work::Request;
    let ChatWaitingWork(request) = payload::<ChatWaitingWork>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Dropping what waits is a person's window's, as settling what stopped
    // agents left is.
    let admitted_as = match request {
        Request::Read(_) => ClientRequest::ReadNotifications,
        Request::Remove { .. } => ClientRequest::AcknowledgeNotification {
            id: uuid::Uuid::nil(),
        },
    };
    admit_shared_request(host, client_id, &admitted_as)?;
    let waiting = match request {
        Request::Read(chat) => crate::host::chat_activity::waiting_work(host, client_id, chat),
        Request::Remove { chat, id } => {
            crate::host::chat_activity::remove_waiting_work(host, client_id, chat, id)
        }
    }?;
    reply::<ChatWaitingWork>(frame, proof, ChatWaitingWorkReply(waiting), Vec::new())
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
    let became = host.services().chat_deliveries().map_or(
        crate::chat::sent::Became::Unknown,
        |deliveries| {
            // One who names no turn may ask about an earlier run of this
            // service, which could have taken the message.
            deliveries.became(question.key, question.service == host.run())
        },
    );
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

/// Read as the window that readers of the chat share is.
pub(super) fn own_window(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatOwnWindow(ask) = payload::<ChatOwnWindow>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatRead {
                chat_id: ask.chat,
                after_generation: ask.after,
            },
        )?;
    }
    let window = crate::host::chat::own_window(host, client_id, &ask)?;
    reply::<ChatOwnWindow>(frame, proof, window, Vec::new())
}

/// Attaches to an existing chat with subagent transcripts stripped to compact
/// summaries so the initial reply stays small.
pub(super) fn attach_lean(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatAttachLean {
        session,
        open_history,
    } = payload::<ChatAttachLean>(frame)?;
    let (response, extras) = if open_history {
        let admission = ClientRequest::ChatStart {
            session: session.clone(),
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
        (
            crate::host::chat::open_saved_history(host, client_id, session)?,
            Vec::new(),
        )
    } else {
        let request = ClientRequest::ChatAttach { session };
        ensure_request_open(host, &request)?;
        ensure_startup_recovery_request(host, &request)?;
        let gate = control_gate(host);
        let mut shared = Some(gate.shared());
        ensure_request_open(host, &request)?;
        ensure_startup_recovery_request(host, &request)?;
        admit_shared_request(host, client_id, &request)?;
        let response = crate::host::chat::process_admitted(host, client_id, request, &mut shared)?;
        let extras = super::super::dispatch::chat_attachment_extras(host, &response);
        (response, extras)
    };
    let ServerResponse::ChatAttached {
        session,
        mut snapshot,
    } = response
    else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "lean attach request returned an unexpected reply",
            false,
        ));
    };
    let edges: Vec<(Option<String>, Option<String>)> = snapshot
        .subagents
        .iter()
        .map(|agent| {
            (
                agent.items.first().map(|item| item.id.clone()),
                agent.items.last().map(|item| item.id.clone()),
            )
        })
        .collect();
    let (subagents, sections, _) =
        crate::chat::lean::strip_snapshot(session.launch.provider, &mut snapshot, None);
    let seeded = subagents
        .iter()
        .cloned()
        .zip(edges)
        .map(|(summary, (first, last))| (summary, first, last))
        .collect();
    crate::host::chat::seed_lean_cache(host, session.id, &snapshot, seeded);
    reply::<ChatAttachLean>(
        frame,
        proof,
        ChatAttachLeanReply {
            session,
            snapshot,
            subagents,
            sections,
        },
        extras,
    )
}

/// Reads a visible chat using section-versioned deltas and lazy subagent
/// transcripts.
pub(super) fn read_lean(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let ChatReadLean(ask) = payload::<ChatReadLean>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatRead {
                chat_id: ask.chat_id,
                after_generation: ask.after_generation,
            },
        )?;
    }
    let answer = crate::host::chat::read_lean(host, client_id, &ask)?;
    reply::<ChatReadLean>(frame, proof, answer, Vec::new())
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

/// Stops one task an agent left running, or says whether that can be done.
/// The provider's answer is waited for on a thread of its own, as a message's
/// is: Stop, an approval and the transcript share this connection.
pub(super) fn stop_task(
    host: &SharedHost,
    client_id: ClientId,
    delivery: &Arc<DeliveryQueue>,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(), ProtocolError> {
    use crate::chat::{TaskStop, runtime::Rejection};
    let ChatTaskStop { chat, item } = payload::<ChatTaskStop>(frame)?;
    let handle = {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatCommand {
                chat_id: chat,
                command: crate::chat::Command::StopSubagent {
                    id: item.clone().unwrap_or_default(),
                },
            },
        )?;
        crate::host::chat::stops_tasks(host, client_id, chat)?
    };
    let answer = {
        let (delivery, proof) = (Arc::clone(delivery), proof.clone());
        let (version, request_id) = (frame.version, frame.request_id);
        move |answer| match NamedEnvelope::new(
            version,
            request_id,
            proof.clone(),
            ChatTaskStop::CAPABILITY,
            answer,
        ) {
            // A connection that closed meanwhile hears nothing.
            Ok(reply) => {
                let _ = delivery.push(crate::host::delivery::Outbound::named(reply));
            }
            Err(error) => tracing::warn!(%error, "cannot say how stopping a command went"),
        }
    };
    let (handle, item) = match (handle, item) {
        (handle, None) => {
            answer(ChatTaskStopReply::Able(handle.is_some()));
            return Ok(());
        }
        (None, Some(_)) => {
            answer(ChatTaskStopReply::Stop(TaskStop::Refused(
                "This agent can't stop one command".into(),
            )));
            return Ok(());
        }
        (Some(handle), Some(item)) => (handle, item),
    };
    std::thread::Builder::new()
        .name(format!("cagentsd-stop-{client_id}"))
        .spawn(move || {
            answer(ChatTaskStopReply::Stop(match handle.stop_task(item) {
                Ok(()) => TaskStop::Taken,
                Err(Rejection::Refused(reason)) => TaskStop::Refused(reason),
                Err(Rejection::Unacknowledged(_)) => TaskStop::Unanswered,
            }));
        })
        .map(|_| ())
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), true))
}

/// How long proof that a stopped provider is gone is waited for.
const STOP_PROOF: Duration = Duration::from_secs(30);

/// Says whether a chat whose provider stopped by itself can start again where
/// it stopped, once that is known. It is waited for on a thread of its own, as
/// in [`stop_task`].
pub(super) fn resumes_after_stop(
    host: &SharedHost,
    client_id: ClientId,
    delivery: &Arc<DeliveryQueue>,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(), ProtocolError> {
    let ChatResumesAfterStop { chat } = payload::<ChatResumesAfterStop>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        // Read as the chat itself is.
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatCommand {
                chat_id: chat,
                command: crate::chat::Command::Refresh,
            },
        )?;
        crate::host::chat::require_attached(host, client_id, chat)?;
    }
    let (host, delivery, proof) = (Arc::clone(host), Arc::clone(delivery), proof.clone());
    let (version, request_id) = (frame.version, frame.request_id);
    std::thread::Builder::new()
        .name(format!("cagentsd-stopped-{client_id}"))
        .spawn(move || {
            let deadline = Instant::now() + STOP_PROOF;
            let resumes = loop {
                match crate::host::chat::resumes_after_stop(&host, chat) {
                    Some(resumes) => break resumes,
                    None if Instant::now() >= deadline || host.shutting_down() => break false,
                    None => std::thread::sleep(Duration::from_millis(250)),
                }
            };
            match NamedEnvelope::new(
                version,
                request_id,
                proof,
                ChatResumesAfterStop::CAPABILITY,
                ChatResumesAfterStopReply { resumes },
            ) {
                // A connection that closed meanwhile hears nothing.
                Ok(reply) => {
                    let _ = delivery.push(crate::host::delivery::Outbound::named(reply));
                }
                Err(error) => tracing::warn!(%error, "cannot say whether a stopped chat resumes"),
            }
        })
        .map(|_| ())
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), true))
}

/// Starts a conversation from before one of the reader's messages, or says
/// whether that can be done. Whichever message it is, `mode_to_copy` first
/// settles which permission mode the new one has. That and making it can take
/// a minute, so it is waited for on a thread of its own, as in [`stop_task`].
pub(super) fn branch_before(
    host: &SharedHost,
    client_id: ClientId,
    delivery: &Arc<DeliveryQueue>,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(), ProtocolError> {
    use crate::{
        chat::{BranchedBefore, runtime::Rejection},
        host::agent_execution::continuation,
    };
    let ChatBranchBefore { chat, ask } = payload::<ChatBranchBefore>(frame)?;
    let handle = {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::ChatCommand {
                chat_id: chat,
                command: match &ask {
                    BranchAsk::Able => crate::chat::Command::ListBranches,
                    BranchAsk::Before(place) => crate::chat::Command::Branch {
                        id: Some(place.item.clone()),
                    },
                    BranchAsk::First => crate::chat::Command::Branch { id: None },
                },
            },
        )?;
        crate::host::chat::branches_before(host, client_id, chat)?
    };
    let answer = {
        let (delivery, proof) = (Arc::clone(delivery), proof.clone());
        let (version, request_id) = (frame.version, frame.request_id);
        move |answer| match NamedEnvelope::new(
            version,
            request_id,
            proof.clone(),
            ChatBranchBefore::CAPABILITY,
            answer,
        ) {
            // A connection that closed meanwhile hears nothing.
            Ok(reply) => {
                let _ = delivery.push(crate::host::delivery::Outbound::named(reply));
            }
            Err(error) => tracing::warn!(%error, "cannot say how starting a chat went"),
        }
    };
    let place = match ask {
        BranchAsk::Able => {
            answer(ChatBranchBeforeReply::Able(handle.is_some()));
            return Ok(());
        }
        BranchAsk::Before(place) => Some(place),
        BranchAsk::First => None,
    };
    let Some(handle) = handle else {
        answer(ChatBranchBeforeReply::Branched(BranchedBefore::Refused(
            crate::chat::BRANCHES_ELSEWHERE.into(),
        )));
        return Ok(());
    };
    let host = Arc::clone(host);
    std::thread::Builder::new()
        .name(format!("cagentsd-branch-{client_id}"))
        .spawn(move || {
            let outcome = match place {
                None => continuation::mode_to_begin_in(&host, chat, &handle)
                    .map_or_else(BranchedBefore::Refused, BranchedBefore::New),
                Some(place) => match continuation::mode_to_copy(&host, chat, &handle) {
                    Err(reason) => BranchedBefore::Refused(reason),
                    Ok(_) => match handle.branch_before(place.item, place.name) {
                        Ok(()) => copy_made(&host, chat, &handle),
                        Err(Rejection::Refused(reason)) => BranchedBefore::Refused(reason),
                        Err(Rejection::Unacknowledged(_)) => BranchedBefore::Unanswered,
                    },
                },
            };
            answer(ChatBranchBeforeReply::Branched(outcome));
        })
        .map(|_| ())
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), true))
}

/// What is said of the copy `handle` just made of `chat`. Any window can have
/// changed the chat's permission mode meanwhile, so that is settled again, and
/// the copy opens only in the one that has.
fn copy_made(
    host: &SharedHost,
    chat: TerminalId,
    handle: &crate::chat::runtime::Handle,
) -> crate::chat::BranchedBefore {
    use crate::{chat::BranchedBefore, host::agent_execution::continuation};
    let copy = handle
        .snapshot(None)
        .and_then(|snapshot| snapshot.forked.clone());
    let Some(copy) = copy else {
        return BranchedBefore::Unanswered;
    };
    let settled = continuation::mode_to_copy(host, chat, handle).and_then(|mode| {
        continuation::copy_is_to_have(host, chat, handle, &copy, &mode)?;
        Ok(mode)
    });
    match settled {
        Ok(mode) => BranchedBefore::Made { chat: copy, mode },
        Err(reason) => BranchedBefore::Refused(format!(
            "{reason} The new chat was made meanwhile, and is under Resume chat."
        )),
    }
}

/// How long a conversation may take to finish pausing, or to be resumed by
/// something else, before a request to resume it is refused.
const CHANGING_HANDS: Duration = Duration::from_secs(6);

/// How long a resumed provider may take to start. One that takes longer is
/// still sent what it was resumed for, and answers for itself.
const PROVIDER_START: Duration = Duration::from_secs(45);

const CHAT_POLL: Duration = Duration::from_millis(20);

pub(super) fn hosted(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let HostedChat { chat, resume } = payload::<HostedChat>(frame)?;
    let session = if resume {
        resume_hosted(host, client_id, chat, None)?.session
    } else {
        let gate = control_gate(host);
        let _shared = gate.shared();
        // Read as the list of chats is, which says the same of the others.
        admit_shared_request(host, client_id, &ClientRequest::ChatList)?;
        hosted_session(host, chat)?.0
    };
    reply::<HostedChat>(frame, proof, session, Vec::new())
}

pub(super) fn restart_hosted(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let RestartHostedChat { chat, conversation } = payload::<RestartHostedChat>(frame)?;
    let restarted = resume_hosted(host, client_id, chat, Some(&conversation))?;
    reply::<RestartHostedChat>(frame, proof, restarted, Vec::new())
}

/// The conversation `chat` and its provider, unless that ended for good: no
/// message starts it again, or no pane shows it any more.
fn hosted_session(
    host: &SharedHost,
    chat: TerminalId,
) -> Result<(crate::chat::Session, crate::chat::runtime::Handle), ProtocolError> {
    use crate::host::chat::Availability;
    let goes_on = crate::host::agent_execution::goes_on_from_phone(host, chat)
        .map_err(|message| agent_acceptance_refusal(message.into()))?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state
        .chats
        .get(&chat)
        .filter(|_| goes_on || state.chat_availability(chat) != Availability::Exited)
        .map(|record| (record.current_session(), record.handle()))
        .ok_or_else(|| {
            ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                "The chat has ended",
                false,
            )
        })
}

/// Resumes `chat` where the daemon let its provider go while it was idle, as
/// the mailbox does for a message to it, or where its provider ended, and
/// answers once it can be written to. The caller holds no control admission,
/// so nothing waits behind this.
fn resume_hosted(
    host: &SharedHost,
    client_id: ClientId,
    chat: TerminalId,
    restart: Option<&str>,
) -> Result<RestartHostedChatReply, ProtocolError> {
    use crate::host::chat::Availability;
    let refused = |reason: String| ProtocolError::new(ProtocolErrorCode::NotAdmitted, reason, true);
    // A window can have resumed it a moment ago, which left this one behind.
    let chat = crate::host::agent_execution::resumed_as(host, chat)
        .map_err(refused)?
        .unwrap_or(chat);
    let (source, parked) = hosted_session(host, chat)?;
    if let Some(conversation) = restart
        && source.launch.session_id.as_deref() != Some(conversation)
    {
        return Err(refused(
            "This chat's agent now runs another conversation.".into(),
        ));
    }
    let mut note = None;
    // Admitted as a window resuming its own pane.
    let admission = ClientRequest::ChatResumeDirect {
        source,
        execution_environment: Default::default(),
    };
    let until = Instant::now() + CHANGING_HANDS;
    let (resumed, handle) = loop {
        {
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(host, client_id, &admission)?;
            let availability = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .chat_availability(chat);
            match availability {
                Availability::Running => break hosted_session(host, chat)?,
                Availability::Retiring => {}
                // One that is gone may have been resumed meanwhile, which
                // this finds by the provider it had.
                Availability::Parked | Availability::Exited => {
                    if let Some((resumed, _)) =
                        crate::host::agent_execution::reopen_parked(host, chat, &parked)
                            .map_err(refused)?
                    {
                        break hosted_session(host, resumed)?;
                    }
                    if availability == Availability::Exited {
                        // A phone can still see the chat as parked after a window
                        // has woken its provider and the provider has ended again.
                        let Some(conversation) = restart else {
                            return Err(refused("The chat ended. To restart it, allow this phone to start work on the computer.".into()));
                        };
                        let resumed =
                            crate::host::agent_execution::resume_ended(host, chat, conversation)
                                .map_err(refused)?;
                        note = resumed.note;
                        break hosted_session(host, resumed.session)?;
                    }
                }
            }
        }
        if Instant::now() >= until {
            return Err(refused(
                "The chat could not be resumed yet. Try again, or open it on the computer.".into(),
            ));
        }
        thread::sleep(CHAT_POLL);
    };
    let until = Instant::now() + PROVIDER_START;
    while !handle.is_ready() && !handle.is_completed() && Instant::now() < until {
        thread::sleep(CHAT_POLL);
    }
    if handle.is_completed() {
        return Err(refused(
            handle
                .snapshot(None)
                .and_then(|snapshot| snapshot.error)
                .or_else(|| handle.failure())
                .unwrap_or_else(|| "The chat ended as it was resumed".into()),
        ));
    }
    Ok(RestartHostedChatReply {
        session: resumed,
        note,
    })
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

pub(super) fn request_times(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::agent_execution::{Operation, directory::Scope};
    let ChatRequestTimes { authority } = payload::<ChatRequestTimes>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the listing of the same sessions is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority,
            operation: Operation::SessionsWithPlacement(Scope::All),
        },
    )?;
    let times = collect_request_times(host);
    reply::<ChatRequestTimes>(frame, proof, ChatRequestTimesReply(times), Vec::new())
}

fn collect_request_times(host: &SharedHost) -> Vec<ChatRequestTime> {
    let mut times = Vec::new();
    for (chat_id, _provider, _directory, handle, _retiring) in
        host.chat_presentation().hosted_entries()
    {
        for (request_id, asked_at_ms) in handle.request_asked_at_map() {
            times.push(ChatRequestTime {
                chat_id,
                request_id,
                asked_at_ms,
            });
        }
    }
    for (chat_id, request_id, asked_at_ms) in host.services().sandbox_approvals().pending_asked_at()
    {
        times.push(ChatRequestTime {
            chat_id,
            request_id,
            asked_at_ms,
        });
    }
    times.sort_by(|a, b| {
        a.chat_id
            .cmp(&b.chat_id)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    times
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::Lineage;
    use crate::chat::{Request, RequestKind, runtime::Handle};
    use crate::host::sandbox_approvals::{SandboxApprovals, SandboxRequest};
    use std::collections::BTreeMap;

    #[test]
    fn collect_request_times_includes_live_chat_and_sandbox_approvals() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let sandbox_chat = TerminalId::new();
        let request = Request {
            kind: RequestKind::Approval,
            id: "r0123456789abcdef0123456789abcdef".into(),
            title: "Command approval".into(),
            description: "cargo test".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        };
        let handle = Handle::fixture_asking_remote_at(
            vec![request.clone()],
            BTreeMap::from([(request.id.clone(), 1_700_000_000_000)]),
        );
        crate::host::agent_execution::fixture_chat(&host, chat_id, handle);

        let prepared = SandboxApprovals::prepare_prompt(
            &SandboxRequest::BrowserOpen {
                url: "https://example.com".into(),
            },
            "inside Claude's sandbox",
        )
        .unwrap();
        let (sandbox_req_id, _, _) = host.services().sandbox_approvals().begin(
            sandbox_chat,
            Lineage(sandbox_chat),
            prepared,
        );

        let times = collect_request_times(&host);
        assert!(times.contains(&ChatRequestTime {
            chat_id,
            request_id: request.id,
            asked_at_ms: 1_700_000_000_000,
        }));
        let sandbox_entry = times
            .iter()
            .find(|entry| entry.chat_id == sandbox_chat && entry.request_id == sandbox_req_id)
            .expect("sandbox approval timestamp should be collected");
        assert!(sandbox_entry.asked_at_ms > 0);
    }
}
