//! One terminal's recovery, attachment and transcript.

use super::*;
use crate::terminal::{
    InputNumber,
    typing::{TypedInput, TypingReply},
};
pub(super) use crate::terminal_ipc::named::EndCodexForChat;
use crate::terminal_ipc::named::{EndCodexForChatReply, TerminalsRunning, TerminalsRunningReply};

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

/// Admitted as closing the terminal is.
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
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::ShutdownTerminal {
            terminal_id: terminal,
        },
    )?;
    // A daemon that is still taking over closes terminals too, but would refuse
    // the chat that Codex ends for.
    crate::host::recovery_admission::admit_target(host, terminal)?;
    let resume_hint = crate::host::chat::end_codex(host, terminal, end_turn)?;
    reply::<EndCodexForChat>(
        frame,
        proof,
        EndCodexForChatReply { resume_hint },
        Vec::new(),
    )
}

/// How long the terminals asked about may take, in all, to say what they run.
const RUNNING_PATIENCE: Duration = Duration::from_secs(2);

/// Of each terminal this client may close, what closing it would stop.
pub(super) fn running(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let TerminalsRunning { terminals } = payload(frame)?;
    let asked: Vec<_> = {
        let gate = control_gate(host);
        let _shared = gate.shared();
        ensure_open(host, None)?;
        let admitted = terminals.into_iter().filter(|&terminal_id| {
            let close = ClientRequest::ShutdownTerminal { terminal_id };
            admit_shared_request(host, client_id, &close).is_ok()
        });
        let admitted: Vec<_> = admitted.collect();
        let state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        admitted
            .into_iter()
            .filter_map(|terminal| {
                let handle = state.terminals.get(&terminal)?.handle.clone();
                Some((terminal, handle))
            })
            .collect()
    };
    let deadline = Instant::now() + RUNNING_PATIENCE;
    // Asking can take a while too, of a terminal that is just ending.
    let asked: Vec<_> = asked
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|(terminal, handle)| Some((terminal, handle.ask_running_programs()?)))
        .collect();
    let running = asked
        .into_iter()
        .filter_map(|(terminal, answer)| {
            let programs = answer(deadline)?;
            Some(crate::terminal::running::Running { terminal, programs })
        })
        .collect();
    reply::<TerminalsRunning>(frame, proof, TerminalsRunningReply(running), Vec::new())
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

/// Meets a writer, or types one of its inputs, which is admitted as the
/// request without a number is.
pub(super) fn typing(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let Typing {
        terminal,
        writer,
        first,
        input,
    } = payload::<Typing>(frame)?;
    let request = match input.as_ref().map(|input| input.input.clone()) {
        // It changes no more than an attachment does.
        None => ClientRequest::TerminalAcknowledge {
            terminal_id: terminal,
            epoch: 0,
        },
        Some(TypedInput::Bytes(bytes)) => ClientRequest::Input {
            terminal_id: terminal,
            bytes,
        },
        Some(TypedInput::Paste { text, origin }) => ClientRequest::Paste {
            terminal_id: terminal,
            text,
            origin,
        },
        Some(TypedInput::Key(input) | TypedInput::HeldKey(input)) => ClientRequest::Key {
            terminal_id: terminal,
            input,
        },
        Some(TypedInput::Mouse(input) | TypedInput::HeldButton(input)) => ClientRequest::Mouse {
            terminal_id: terminal,
            input,
        },
    };
    ensure_request_open(host, &request)?;
    ensure_startup_recovery_request(host, &request)?;
    let gate = control_gate(host);
    let mut shared = Some(gate.terminal_io());
    admit_shared_request_or_ask(host, client_id, &gate, &mut shared, &request, Some(stream))
        .map_err(WireFailure::reply)?;
    let reached = match input {
        None => host
            .presentation()
            .surface_handle(client_id, terminal)?
            .begin_typing(writer, first),
        Some(input) => {
            let (handle, taken) = super::super::dispatch::terminals::type_in(
                host,
                client_id,
                terminal,
                input.input,
                Some(InputNumber {
                    execution: input.execution,
                    writer,
                    number: input.number,
                    after: input.after,
                    first,
                }),
            )?;
            handle
                .typing(writer)
                .map(|reply| TypingReply { taken, ..reply })
        }
    };
    let answer =
        reached.map_err(|error| super::super::dispatch::terminals::refusal(host, error))?;
    reply::<Typing>(frame, proof, answer, Vec::new())
}
