//! Device retry runs where the terminal holds its process and recovery lease.
use std::{collections::HashMap, os::unix::net::UnixStream, path::Path, time::Duration};

use crate::{
    daemon::{RecoveryLease, RuntimePaths},
    model::{HostSessionProof, TerminalId, TerminalSession},
    terminal::{
        ipc::{
            ClientRequest, ProtocolError, ProtocolErrorCode, TerminalDescriptor,
            named::{RecoverTerminal, TerminalRecoveryAttachment},
        },
        recovery::{self, Inventory, RecoveryPlan},
    },
    workspace_model::views::CapturedTerminalSource,
};

use super::{WireFailure, ensure_request_open, ensure_startup_recovery_request, request_abandoned};
use crate::host::{
    agent_execution::terminals,
    state::{ClientId, HostState, SharedHost},
};

struct RecoveryInventory<'a> {
    host: &'a SharedHost,
    client: ClientId,
    proof: HostSessionProof,
    workers: HashMap<TerminalId, uuid::Uuid>,
}

impl Inventory for RecoveryInventory<'_> {
    fn host_proof(&self) -> &HostSessionProof {
        &self.proof
    }

    fn for_source(&mut self, source: &TerminalSession) -> Result<Vec<TerminalDescriptor>, String> {
        let state = self.host.lock().unwrap_or_else(|error| error.into_inner());
        let mut rows = state.list(self.client);
        self.workers.clear();
        for row in &mut rows {
            let instance = state.terminals[&row.session.id].handle.execution_instance();
            self.workers.insert(row.session.id, instance);
            if row.session.id == source.id
                && let Some(lineage) = row.lineage
                && !state
                    .terminal_lineage(lineage.token, source)
                    .map_err(|error| error.message)?
                    .apply(row, source)
            {
                return Err("The terminal's saved lineage changed during recovery".into());
            }
        }
        Ok(rows)
    }

    fn require_ready(&mut self) -> Result<(), String> {
        recovery::admitted(self.host.startup_state())
    }
}

fn unavailable(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
}

pub(super) fn answer(
    host: &SharedHost,
    client: ClientId,
    request: &RecoverTerminal,
    stream: &UnixStream,
) -> Result<Option<Box<TerminalRecoveryAttachment>>, WireFailure> {
    let source = &request.source;
    let source_proof = recovery::require_live_proof(source).map_err(unavailable)?;
    {
        let gate = super::control_gate(host);
        let _shared = gate.shared();
        super::ensure_control_open(host)?;
        terminals::admit_user(host, client)?;
    }
    let paths = RuntimePaths::discover().map_err(|error| {
        unavailable(format!(
            "Cannot locate the device's terminal service: {error}"
        ))
    })?;
    // The same lock an on-device window and Close use. Keep it through the
    // normal daemon replay admission and worker publication, not the reply.
    let _lease = RecoveryLease::acquire(&paths.socket, Duration::from_secs(5))
        .map_err(|error| unavailable(format!("Cannot serialize terminal recovery: {error}")))?;
    if request_abandoned(stream, true) {
        return Err(WireFailure::Abandoned);
    }
    // Opening the pane of a held agent is what tries its console again, before
    // the inventory can offer what is left of the one it lost. A window that
    // asks only what became of the terminal leaves the agent held.
    if request.open.is_some() {
        let gate = super::control_gate(host);
        // Held through the console's start, as for any other.
        let _shared = gate.shared();
        super::ensure_control_open(host)?;
        crate::host::chat::reconnect_held_agent(host, source.id)?;
    }
    let proof = host
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .proof()
        .clone();
    let mut inventory = RecoveryInventory {
        host,
        client,
        proof,
        workers: HashMap::new(),
    };
    // Inspection still needs a ready inventory before it can report absence.
    // It can evaluate what an explicit replay would do without starting one.
    let explicit_retry = request.open.as_ref().is_none_or(|open| open.explicit_retry);
    let proc_root = Path::new("/proc");
    #[cfg(test)]
    let test_proc_root = host
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .terminal_recovery_proc_root
        .clone();
    #[cfg(test)]
    let proc_root = test_proc_root.as_deref().unwrap_or(proc_root);
    let plan = recovery::inspect(
        source,
        explicit_retry,
        &paths.socket,
        &mut inventory,
        proc_root,
        crate::close_proof::holder_of_kind,
    )
    .map_err(unavailable)?;
    let reply = match plan {
        RecoveryPlan::Attach {
            session, completed, ..
        } => {
            let worker = inventory.workers[&session.id];
            Some(TerminalRecoveryAttachment {
                session: *session,
                worker,
                completed,
                started_here: false,
            })
        }
        // `request.open.is_none()` intentionally evaluates with
        // `explicit_retry = true` (so `inspect` still checks `require_ready()`
        // and reports absence via `Relaunch` -> `Ok(None)`), so `AlreadyClosed`
        // only arrives for an automatic open (`open.explicit_retry == false`).
        RecoveryPlan::AlreadyClosed { .. } => {
            return Err(unavailable(recovery::TERMINAL_ALREADY_CLOSED).into());
        }
        RecoveryPlan::Relaunch {
            id,
            recipe,
            host: owner,
        } => {
            let Some(open) = request.open.as_ref() else {
                return Ok(None);
            };
            // Replay is a new process on this device. An older descriptor
            // may have no archive even though the new worker can record one.
            let transcript = if crate::terminal::records_output(&recipe) {
                crate::terminal::transcript_path(id)
            } else {
                None
            };
            let replacement = recovery::replacement_session(source, id, recipe, transcript);
            let spawn = match open.capture.as_ref() {
                Some(capture) => {
                    validate_capture(source, &source_proof, capture)?;
                    ClientRequest::SpawnTerminalRetry {
                        capture: capture.clone(),
                        session: replacement,
                        options: open.options.clone(),
                    }
                }
                None => ClientRequest::Spawn {
                    session: replacement,
                    options: open.options.clone(),
                },
            };
            let gate = super::control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &spawn)?;
            ensure_startup_recovery_request(host, &spawn)?;
            terminals::admit(host, client, &spawn)?;
            crate::host::account_lifecycle::admit(host, &spawn)?;
            crate::host::worktree_removal::admit(host, &spawn)?;
            if request_abandoned(stream, true) {
                return Err(WireFailure::Abandoned);
            }
            if super::current_proof(host) != owner {
                return Err(unavailable("The device daemon changed during recovery").into());
            }
            let (terminal, worker) =
                crate::host::state::spawn_recovered_terminal(host, client, spawn)?;
            HostState::announce_created(host, client, terminal.session.id);
            Some(TerminalRecoveryAttachment {
                session: terminal.session,
                worker,
                completed: false,
                started_here: true,
            })
        }
    };
    Ok(reply.map(Box::new))
}

fn validate_capture(
    source: &TerminalSession,
    source_proof: &HostSessionProof,
    capture: &CapturedTerminalSource,
) -> Result<(), ProtocolError> {
    if let crate::model::CardKind::Terminal(saved) = &capture.before.kind
        && saved.continuity.can_resume_live(source_proof)
    {
        // The registry keeps a detached descriptor while the attached window
        // sees the same terminal as live. The proof and every other field
        // still identify the exact source of this recovery.
        let attached = TerminalSession {
            continuity: source.continuity.clone(),
            ..saved.clone()
        };
        if &attached == source {
            return Ok(());
        }
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        "The shared pane's captured terminal differs from the terminal being recovered",
        false,
    ))
}
