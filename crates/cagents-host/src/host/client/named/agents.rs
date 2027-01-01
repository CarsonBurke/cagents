//! Agents' sessions, names, schedules and settings.

use super::*;
use crate::host::agent_execution::{Started, Unnamed};

pub(super) fn remove_name(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let target = payload::<RemoveAgentName>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the person's own rename of the same pane or channel.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Rename {
            target: match target {
                RemoveAgentName::Pane(id) => crate::workspace_model::RenameTarget::Pane(Some(id)),
                RemoveAgentName::Channel(id) => {
                    crate::workspace_model::RenameTarget::Channel(Some(id))
                }
            },
            name: String::new(),
        },
    )?;
    let removed = crate::host::workspace::remove_agent_name(host, client_id, target)?;
    crate::daemon::wake();
    reply::<RemoveAgentName>(frame, proof, removed, Vec::new())
}

pub(super) fn chat_children(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatChildren>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline listing of the caller's own agents is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: request.authority.clone(),
            operation: crate::agent_execution::Operation::List,
        },
    )?;
    let children = crate::host::chat_activity::children(
        host,
        &request.authority,
        request.chat,
        request.limit,
    )?;
    reply::<ChatChildren>(frame, proof, children, Vec::new())
}

/// Starts a new agent on the defaults the person set for new chats, wherever
/// the request leaves something out.
pub(super) fn start(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let StartAgent { authority, request } = payload::<StartAgent>(frame)?;
    let started = start_new(
        host,
        client_id,
        stream,
        authority,
        &request,
        &[],
        Unnamed::Chosen,
    )?;
    reply::<StartAgent>(
        frame,
        proof,
        StartAgentReply {
            accepted: started.accepted,
            replaced: started.replaced,
        },
        Vec::new(),
    )
}

/// Starts a new agent whose first message carries images and files.
pub(super) fn start_attached(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let StartAttached {
        authority,
        request,
        attachments,
    } = payload::<StartAttached>(frame)?;
    let started = start_new(
        host,
        client_id,
        stream,
        authority,
        &request,
        &attachments,
        Unnamed::Provider,
    )?;
    reply::<StartAttached>(
        frame,
        proof,
        StartAttachedReply {
            accepted: started.accepted,
        },
        Vec::new(),
    )
}

fn start_new(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    mut authority: crate::agent_execution::Authority,
    request: &crate::agent_execution::Submit,
    attachments: &[crate::chat::Attachment],
    unnamed: Unnamed,
) -> Result<Started, ProtocolError> {
    // Tells the person typing in a shell from the agent whose terminal it
    // is, whose own mode bounds what it starts.
    if authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        authority.presented_by(presenter);
    }
    let crate::agent_execution::Destination::New(spec) = &request.destination else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Only a new agent can be started this way",
            false,
        ));
    };
    // Admitted as `Submit` is, and again after a usage read.
    let baseline = ClientRequest::Agent {
        authority: authority.clone(),
        operation: crate::agent_execution::Operation::Submit(request.clone()),
    };
    let gate = control_gate(host);
    let mut shared = Some(gate.shared());
    admit_shared_request(host, client_id, &baseline)?;
    own_admission::spawn_agent(
        host,
        client_id,
        &gate,
        &mut shared,
        &baseline,
        &authority,
        request,
        attachments,
        spec,
        unnamed,
        Some(stream),
    )
    .map_err(WireFailure::reply)
}

pub(super) fn schedule(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AgentSchedule { authority, request } = payload::<AgentSchedule>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline listing of the caller's own agents is;
    // the service then requires the caller's own live native chat.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::List,
        },
    )?;
    let outcome = crate::host::schedules::request(host, &authority, request)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<AgentSchedule>(frame, proof, outcome, Vec::new())
}

pub(super) fn settings(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AgentSettings {
        authority,
        agent,
        settings,
    } = payload::<AgentSettings>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline control of an owned agent is: like an
    // interrupt it reaches the agent's conversation, which may be a
    // retained one.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::Control {
                agent,
                command: crate::agent_execution::Control::Interrupt {
                    including_subagents: false,
                },
            },
        },
    )?;
    let applied =
        crate::host::agent_execution::settings::change(host, &authority, agent, settings)?;
    reply::<AgentSettings>(frame, proof, applied, Vec::new())
}

pub(super) fn interrupt(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let InterruptAgent {
        mut authority,
        agent,
        including_subagents,
    } = payload::<InterruptAgent>(frame)?;
    // Tells the person typing in a shell, or an agent run in another's
    // terminal, from the session whose terminal it is.
    if let Some(presenter) = host.client_standing().presenter(client_id) {
        authority.presented_by(presenter);
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline interrupt is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::Control {
                agent,
                command: crate::agent_execution::Control::Interrupt {
                    including_subagents,
                },
            },
        },
    )?;
    let interrupted =
        crate::host::agent_execution::interrupt(host, &authority, agent, including_subagents)
            .map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
    reply::<InterruptAgent>(frame, proof, interrupted, Vec::new())
}

/// Leaves a message as `Deliver` does, once however often its sender asks.
pub(super) fn send_once(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let handed = leave_once(host, client_id, stream, payload::<SendOnce>(frame)?, false)?
        .map_err(agent_acceptance_refusal)?;
    reply::<SendOnce>(frame, proof, Recorded(handed), Vec::new())
}

/// [`send_once`], but where the message would wake a session at a cost worth
/// asking its sender about, which it answers with instead.
pub(super) fn send_asking(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{agent_execution::AcceptanceError, terminal_ipc::named::SendAskingReply};
    let SendAsking(request) = payload::<SendAsking>(frame)?;
    let answer = match leave_once(host, client_id, stream, request, true)? {
        Ok(handed) => SendAskingReply::Handed(Box::new(Recorded(handed))),
        Err(AcceptanceError::WakesCold { session, cost }) => {
            SendAskingReply::Asks { session, cost }
        }
        Err(error) => return Err(agent_acceptance_refusal(error)),
    };
    reply::<SendAsking>(frame, proof, answer, Vec::new())
}

/// Leaves a message once. `asks` is whether its sender is asked first where
/// it would wake a cold session.
fn leave_once(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    SendOnce {
        mut authority,
        id,
        outgoing,
    }: SendOnce,
    asks: bool,
) -> Result<
    Result<crate::agent_execution::mailbox::Handed, crate::agent_execution::AcceptanceError>,
    ProtocolError,
> {
    use crate::agent_execution::mailbox::Handed;
    use crate::host::agent_execution::mailbox;
    // Messages of cagents' own have IDs made from what they tell, which a
    // sender could otherwise take first to keep one from being left.
    if id.as_uuid().get_version_num() != 4 {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "A message's ID must be a random UUID",
            false,
        ));
    }
    // Tells the person typing in a shell from the agent whose terminal it
    // is, who send as different senders.
    if let Some(presenter) = host.client_standing().presenter(client_id) {
        authority.presented_by(presenter);
    }
    let gate = control_gate(host);
    let shared = gate.shared();
    // Admitted as the baseline send is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::Deliver(outgoing.clone()),
        },
    )?;
    let back = mailbox::device_reply(host, &authority, &outgoing, Some(id))
        .map_err(agent_acceptance_refusal)?;
    Ok(match back {
        Some(reply) => Ok(Handed {
            delivery: own_admission::carry_to_device(
                host,
                &gate,
                Some(shared),
                reply,
                Some(stream),
            )
            .map_err(WireFailure::reply)?,
            agent: None,
        }),
        None if asks => mailbox::hand_asking(host, &authority, id, outgoing),
        None => mailbox::hand_once(host, &authority, id, outgoing),
    })
}

pub(super) fn lost(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AgentsLost { mut authority } = payload::<AgentsLost>(frame)?;
    // Tells the person typing in a shell, or an agent run in another's
    // terminal, from the session whose terminal it is.
    if let Some(presenter) = host.client_standing().presenter(client_id) {
        authority.presented_by(presenter);
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline listing of the caller's own agents is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::List,
        },
    )?;
    let lost = crate::host::agent_execution::losses(host, &authority)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<AgentsLost>(frame, proof, AgentsLostReply(lost), Vec::new())
}

pub(super) fn standings(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        agent::standing::Standing,
        agent_execution::{Operation, directory::Scope},
    };
    let AgentStandings { authority } = payload::<AgentStandings>(frame)?;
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
    let standings = crate::host::agent_execution::standings(host);
    let waits = |standing: Standing| standing == Standing::Approval;
    let mut requests = if standings.iter().any(|(_, standing)| waits(*standing)) {
        crate::host::agent_execution::undecided_requests(host)
    } else {
        Default::default()
    };
    let standings = standings
        .into_iter()
        .map(|(session, standing)| AgentStanding {
            session,
            standing: standing.name().into(),
            saved_request: requests.remove(&session).filter(|_| waits(standing)),
        })
        .collect();
    reply::<AgentStandings>(frame, proof, AgentStandingsReply(standings), Vec::new())
}

pub(super) fn list_sessions(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let listing = session_listing(host, client_id, payload::<SessionListing>(frame)?)?;
    reply::<SessionListing>(frame, proof, Recorded(listing), Vec::new())
}

pub(super) fn list_sessions_v2(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let SessionListingV2(request) = payload(frame)?;
    let listing = session_listing(host, client_id, request)?;
    reply::<SessionListingV2>(frame, proof, Recorded(listing), Vec::new())
}

fn session_listing(
    host: &SharedHost,
    client_id: ClientId,
    SessionListing {
        authority,
        listed,
        answerers,
    }: SessionListing,
) -> Result<crate::agent_execution::directory::ListingWithAnswerers, ProtocolError> {
    use crate::agent_execution::{Operation, directory::Listed};
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline read of the same sessions is.
    let operation = match &listed {
        Listed::Scope(scope) => Operation::SessionsWithPlacement(scope.clone()),
        Listed::Channel(channel) => Operation::Members(*channel),
    };
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation,
        },
    )?;
    crate::host::agent_execution::session_listing(host, &authority, listed, answerers)
        // Refused as the baseline read's sentence is.
        .map_err(|error| super::super::agent_acceptance_refusal(error.into()))
}

pub(super) fn find_in_transcript(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::agent_execution::{Operation, transcript::Query};
    let FindInTranscript { authority, wanted } = payload::<FindInTranscript>(frame)?;
    let refused = |error: String| super::super::agent_acceptance_refusal(error.into());
    let conversation = {
        let gate = control_gate(host);
        let _shared = gate.shared();
        // Admitted as the baseline read of the same conversation is.
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Agent {
                authority: authority.clone(),
                operation: Operation::Transcript(Query {
                    session: wanted.session.clone(),
                    before: wanted.before.clone(),
                    limit: wanted.limit,
                    tools: wanted.tools,
                    full: wanted.full,
                }),
            },
        )?;
        crate::host::agent_execution::locate_transcript(host, &authority, &wanted.session)
            .map_err(refused)?
    };
    // The file is read without the gate, which can take seconds.
    let found = conversation.find(host, &wanted).map_err(refused)?;
    reply::<FindInTranscript>(frame, proof, Recorded(found), Vec::new())
}

pub(super) fn hook_activity(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<
    (
        NamedEnvelope,
        Vec<ServerMessage>,
        Option<crate::host::model::ConversationClaim>,
    ),
    ProtocolError,
> {
    use crate::agent_execution::{Operation, mailbox::Hook};
    let request = payload::<TerminalHookActivity>(frame)?;
    let hook = Hook {
        provider: crate::agent::Provider::Antigravity,
        take_until_ms: request.take.then_some(request.deadline_ms),
    };
    let baseline = ClientRequest::Agent {
        authority: request.authority.clone(),
        operation: Operation::Hook(hook.clone()),
    };
    let gate = control_gate(host);
    let _shared = gate.try_shared().ok_or_else(control_gate::busy)?;
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &baseline)?;
    crate::host::account_lifecycle::admit(host, &baseline)?;
    crate::host::worktree_removal::admit(host, &baseline)?;
    let peer = host.client_standing().peer_pid(client_id);
    let delivery = crate::host::agent_execution::mailbox::take_for_hook(
        host,
        &request.authority,
        hook,
        peer,
        Some((request.deadline_ms, request.working)),
    )
    .map_err(|error| {
        ProtocolError::new(ProtocolErrorCode::NotAdmitted, error.to_string(), false)
    })?;
    match reply::<TerminalHookActivity>(frame, proof, delivery.text, Vec::new()) {
        Ok((envelope, extras)) => Ok((envelope, extras, delivery.claim)),
        Err(error) => {
            if let Some(claim) = delivery.claim {
                crate::host::agent_execution::mailbox::settle_hook_claim(
                    host,
                    claim,
                    crate::host::model::ClaimOutcome::ReturnPending,
                );
            }
            Err(error)
        }
    }
}

pub(super) fn mobile_sessions(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    payload::<MobileSessions>(frame)?;
    let members = mobile_members(host, client_id, stream, Default::default())?;
    listed_in_one_frame::<MobileSessions, _>(frame, proof, members)
}

pub(super) fn mobile_sessions_v2(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    payload::<MobileSessionsV2>(frame)?;
    let members = mobile_members(host, client_id, stream, Default::default())?;
    listed_in_one_frame::<MobileSessionsV2, _>(frame, proof, members)
}

/// Lists `members` in one frame, or `None` when they don't fit in one.
fn listed_in_one_frame<R, const PROTOCOL: u16>(
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    members: Vec<crate::agent_execution::directory::Member>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError>
where
    R: Operation<Reply = Recorded<Option<Vec<MobileSession>>, PROTOCOL>>,
{
    let sessions: R::Reply = Recorded(Some(members.into_iter().map(Into::into).collect()));
    // Check the body before the named envelope allocates its encoded
    // payload. Check the full frame again to include its headers.
    if !postcard::experimental::serialized_size(&sessions).is_ok_and(|size| size <= MAX_FRAME_BYTES)
    {
        return reply::<R>(frame, proof, Recorded(None), Vec::new());
    }
    let combined = reply::<R>(frame, proof, sessions, Vec::new())?;
    if postcard::experimental::serialized_size(&combined.0.wire())
        .is_ok_and(|size| size <= MAX_FRAME_BYTES)
    {
        Ok(combined)
    } else {
        reply::<R>(frame, proof, Recorded(None), Vec::new())
    }
}

pub(super) fn show_artifact_page(
    host: &SharedHost,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ArtifactShow>(frame)?;
    let shown = show_artifact(host, request)?;
    reply::<ArtifactShow>(frame, proof, shown, Vec::new())
}

pub(super) fn slots(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AgentSlots { mut authority } = payload::<AgentSlots>(frame)?;
    if authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        authority.presented_by(presenter);
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::List,
        },
    )?;
    let occupancy = crate::host::agent_execution::slot_occupancy(host, &authority)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<AgentSlots>(frame, proof, AgentSlotsReply(occupancy), Vec::new())
}
