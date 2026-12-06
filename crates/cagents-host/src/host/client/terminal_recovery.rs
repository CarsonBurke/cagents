//! Device retry runs where the terminal holds its process and recovery lease.
use std::{collections::HashMap, os::unix::net::UnixStream, path::Path, time::Duration};

use crate::{
    daemon::{RecoveryLease, RuntimePaths},
    device_service::{Reply, TerminalRecoveryAttachment, TerminalRecoveryRequest},
    model::{HostSessionProof, TerminalId, TerminalSession},
    terminal::{
        ipc::{ClientRequest, ProtocolError, ProtocolErrorCode, TerminalDescriptor},
        recovery::{self, Inventory, RecoveryPlan},
    },
    workspace_model::views::CapturedTerminalSource,
};

use super::{WireFailure, ensure_request_open, ensure_startup_recovery_request, request_abandoned};
use crate::host::{agent_execution::terminals, state::{ClientId, HostState, SharedHost}};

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
        let state = self.host.lock().unwrap_or_else(|error| error.into_inner());
        recovery::admitted(state.startup_state())
    }
}

fn unavailable(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
}

pub(super) fn answer(
    host: &SharedHost,
    client: ClientId,
    request: &TerminalRecoveryRequest,
    stream: Option<&UnixStream>,
) -> Result<Reply, WireFailure> {
    let source = &request.source;
    recovery::require_live_proof(source).map_err(unavailable)?;
    let paths = RuntimePaths::discover().map_err(|error| {
        unavailable(format!("Cannot locate the device's terminal service: {error}"))
    })?;
    // The same lock an on-device window and Close use. Keep it through the
    // normal daemon replay admission and worker publication, not the reply.
    let _lease = RecoveryLease::acquire(&paths.socket, Duration::from_secs(5))
        .map_err(|error| unavailable(format!("Cannot serialize terminal recovery: {error}")))?;
    let proof = host.lock().unwrap_or_else(|error| error.into_inner()).proof().clone();
    let mut inventory = RecoveryInventory {
        host,
        client,
        proof,
        workers: HashMap::new(),
    };
    // Inspection still needs a ready inventory before it can report absence.
    // It can evaluate what an explicit replay would do without starting one.
    let explicit_retry = request.open.as_ref().is_none_or(|open| open.explicit_retry);
    let plan = recovery::inspect(
        source,
        explicit_retry,
        &paths.socket,
        &mut inventory,
        Path::new("/proc"),
        crate::close_proof::holder_of_kind,
    )
    .map_err(unavailable)?;
    let reply = match plan {
        RecoveryPlan::Attach { session, completed, .. } => {
            let worker = inventory.workers[&session.id];
            Some(TerminalRecoveryAttachment {
                session: *session,
                worker,
                completed,
                started_here: false,
            })
        }
        RecoveryPlan::Relaunch { id, recipe, host: owner } => {
            let Some(open) = request.open.as_ref() else {
                return Ok(Reply::TerminalRecovery(None));
            };
            let transcript = source.transcript_path.as_ref().and_then(|_| {
                crate::instance::project_dirs().map(|dirs| {
                    dirs.data_dir().join("transcripts").join(format!("{id}.log"))
                })
            });
            let replacement = recovery::replacement_session(source, id, recipe, transcript);
            let spawn = match open.capture.as_ref() {
                Some(capture) => {
                    validate_capture(source, capture)?;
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
            if stream.is_some_and(|stream| request_abandoned(stream, true)) {
                return Err(WireFailure::Abandoned);
            }
            if super::current_proof(host) != owner {
                return Err(unavailable("The device daemon changed during recovery").into());
            }
            let (terminal, worker) = crate::host::state::spawn_recovered_terminal(host, client, spawn)?;
            HostState::announce_created(host, client, terminal.session.id);
            Some(TerminalRecoveryAttachment {
                session: terminal.session,
                worker,
                completed: false,
                started_here: true,
            })
        }
    };
    Ok(Reply::TerminalRecovery(reply.map(Box::new)))
}

fn validate_capture(
    source: &TerminalSession,
    capture: &CapturedTerminalSource,
) -> Result<(), ProtocolError> {
    if matches!(&capture.before.kind, crate::model::CardKind::Terminal(saved) if saved == source) {
        Ok(())
    } else {
        Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The shared pane's captured terminal differs from the terminal being recovered",
            false,
        ))
    }
}
