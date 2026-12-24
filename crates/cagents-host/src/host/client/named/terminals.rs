//! One terminal's recovery, attachment and transcript.

use super::*;

pub(super) fn recover(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let recovery = payload::<RecoverTerminal>(frame)?;
    let recovered = super::super::terminal_recovery::answer(host, client_id, &recovery, stream)
        .map_err(WireFailure::reply)?;
    reply::<RecoverTerminal>(frame, proof, recovered, Vec::new())
}

pub(super) fn attach_checked(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let attach = payload::<AttachCheckedTerminal>(frame)?;
    let request = ClientRequest::Attach {
        terminal_id: attach.terminal_id,
        after_generation: attach.after_generation,
        after_event_sequence: attach.after_event_sequence,
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    ensure_request_open(host, &request)?;
    ensure_startup_recovery_request(host, &request)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &request)?;
    crate::host::account_lifecycle::admit(host, &request)?;
    crate::host::worktree_removal::admit(host, &request)?;
    if request_abandoned(stream, true) {
        return Err(WireFailure::Abandoned.reply());
    }
    let (response, extras, _) = attach_terminal_for_replay(
        host,
        client_id,
        attach.terminal_id,
        attach.after_generation,
        attach.after_event_sequence,
        Some(attach.worker),
    )?;
    let ServerResponse::Attached { terminal } = response else {
        unreachable!("checked attachment uses the standard terminal replay")
    };
    reply::<AttachCheckedTerminal>(
        frame,
        proof,
        AttachCheckedTerminalReply {
            terminal,
            worker: attach.worker,
        },
        extras,
    )
}

/// Admitted as closing the terminal is, and only the person's, as every
/// switch of a terminal to chat is.
pub(super) fn end_codex_for_chat(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let EndCodexForChat { terminal, end_turn } = payload(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // A daemon that is stopping still closes terminals, but starts no chat.
    ensure_open(host, None)?;
    crate::host::agent_execution::terminals::admit_person_only(
        host,
        client_id,
        crate::host::agent_execution::terminals::Guardrail::WindowSessions,
    )?;
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::ShutdownTerminal {
            terminal_id: terminal,
        },
    )?;
    let resume_hint = crate::host::chat::end_codex(host, terminal, end_turn)?;
    reply::<EndCodexForChat>(
        frame,
        proof,
        crate::terminal_ipc::named::EndCodexForChatReply { resume_hint },
        Vec::new(),
    )
}

pub(super) fn prepare_transcript(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    pending_transcript: &mut Option<PendingTranscript>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = frame
        .decode_payload::<PrepareTerminalTranscript>()
        .map_err(|_| {
            ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "invalid terminal transcript request payload",
                false,
            )
        })?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    let home = ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::Home,
    };
    ensure_request_open(host, &home)?;
    ensure_startup_recovery_request(host, &home)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &home)?;
    let path = crate::terminal::transcript_path(request.terminal).filter(|path| path.is_absolute());
    if let Some(pane) = request.pending_pane {
        *pending_transcript = path.clone().map(|path| PendingTranscript {
            pane,
            terminal: request.terminal,
            path,
        });
    }
    reply::<PrepareTerminalTranscript>(frame, proof, path, Vec::new())
}
