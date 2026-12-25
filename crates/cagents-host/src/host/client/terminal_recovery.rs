//! Device retry runs where the terminal holds its process and recovery lease.
use std::{collections::HashMap, os::unix::net::UnixStream, path::Path, time::Duration};

use crate::{
    daemon::{RecoveryLease, RuntimePaths, holder_registry::Kind},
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

fn held_agent_reconnect_targets(host: &SharedHost, source: &TerminalSession) -> Vec<TerminalId> {
    let state = host.lock().unwrap_or_else(|error| error.into_inner());
    let mut targets = vec![source.id];
    for id in state.recovery_lineage_sibling_ids(source) {
        if id != source.id && state.awaiting_console(id).is_some() {
            targets.push(id);
        }
    }
    targets
}

fn inspect_host_recovery(
    host: &SharedHost,
    client: ClientId,
    source: &TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    proc_root: &Path,
    holder: impl Fn(TerminalId, Kind) -> Result<Option<i32>, String>,
) -> Result<(RecoveryPlan, HashMap<TerminalId, uuid::Uuid>), String> {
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
    let plan = recovery::inspect(
        source,
        explicit_retry,
        socket,
        &mut inventory,
        proc_root,
        &holder,
    )?;
    if matches!(plan, RecoveryPlan::Relaunch { .. }) {
        let extra_siblings: Vec<(TerminalId, Option<&'static TerminalDescriptor>)> = {
            let state = host.lock().unwrap_or_else(|error| error.into_inner());
            state
                .recovery_lineage_sibling_ids(source)
                .into_iter()
                .filter(|id| !inventory.workers.contains_key(id))
                .map(|id| (id, None))
                .collect()
        };
        if !extra_siblings.is_empty() {
            recovery::check_holders(&extra_siblings, &holder)?;
        }
    }
    Ok((plan, inventory.workers))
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
        for held_id in held_agent_reconnect_targets(host, source) {
            crate::host::chat::reconnect_held_agent(host, held_id)?;
        }
    }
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
    let (plan, workers) = inspect_host_recovery(
        host,
        client,
        source,
        explicit_retry,
        &paths.socket,
        proc_root,
        crate::close_proof::holder_of_kind,
    )
    .map_err(unavailable)?;
    let reply = match plan {
        RecoveryPlan::Attach {
            session, completed, ..
        } => {
            let worker = workers[&session.id];
            Some(TerminalRecoveryAttachment {
                session: *session,
                worker,
                completed,
                started_here: false,
            })
        }
        // A verified same-boot cleanup receipt proves this terminal already
        // closed. Do not relaunch it automatically; return `Ok(None)` just like
        // a read-only inspection so the caller offers relaunch instead of
        // failing or resurrecting it.
        // (`request.open.is_none()` evaluates with `explicit_retry = true` and
        // already returns `Ok(None)` via `Relaunch`, so `AlreadyClosed` only
        // arrives for an automatic open with `open.explicit_retry == false`.)
        RecoveryPlan::AlreadyClosed { .. } => return Ok(None),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::state::{HeldAgent, HostLock},
        model::{HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity},
        terminal::{RenderStreamFixture, TerminalEvent},
    };
    use std::{
        fs::{File, OpenOptions},
        os::{
            fd::AsRawFd,
            unix::{fs::OpenOptionsExt, net::UnixListener},
        },
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    fn proof(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(incarnation),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn shell_session(dir: &Path, owner: &HostSessionProof) -> TerminalSession {
        TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: LaunchRecipe::shell(dir.to_owned()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: owner.host_session_id.clone(),
                boot_id: owner.boot_id.clone(),
                host_incarnation: owner.host_incarnation.clone(),
            },
        }
    }

    fn lease_and_socket(dir: &Path, owner: &HostSessionProof) -> (File, UnixListener, PathBuf) {
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("cagentsd.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        serde_json::to_writer(
            &lock,
            &serde_json::json!({
                "pid": std::process::id(),
                "proof": owner,
            }),
        )
        .unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        (lock, listener, socket)
    }

    #[test]
    fn host_holder_checks_include_recovery_origin_and_forward_successor_siblings() {
        let dir = crate::fixture_tempdir().unwrap();
        let proc_root = crate::fixture_tempdir().unwrap();
        let proof_1 = proof("host-1");
        let proof_2 = proof("host-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        // Case 1: Listed recovery-origin sibling R1 (completed without exit
        // status) while R2 retries on proof_2.
        let saved = shell_session(dir.path(), &proof_1);
        let r1 =
            recovery::replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None);
        let r1_id = r1.id;
        let mut r2 =
            recovery::replacement_session(&r1, TerminalId::new(), saved.launch.clone(), None);
        r2.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: proof_1.host_session_id,
            boot_id: proof_1.boot_id,
            host_incarnation: proof_1.host_incarnation,
        };

        let mut state = HostState::new(proof_2.clone());
        let _client = state.register_client(1);
        let r1_worker = RenderStreamFixture::new(|_| {});
        state
            .finish_spawn(1, r1, r1_worker.handle.clone(), false)
            .unwrap();
        r1_worker.complete();
        let host = Arc::new(HostLock::new(state));

        let checked = Mutex::new(Vec::new());
        let err = inspect_host_recovery(
            &host,
            1,
            &r2,
            true,
            &socket,
            proc_root.path(),
            |terminal, kind| {
                checked.lock().unwrap().push((terminal, kind));
                Ok((terminal == r1_id && kind == Kind::Terminal).then_some(4242))
            },
        )
        .err()
        .expect("live Terminal holder for recovery-origin sibling must refuse relaunch");
        assert!(err.contains("PID 4242"), "{err}");
        assert!(
            checked
                .into_inner()
                .unwrap()
                .contains(&(r1_id, Kind::Terminal))
        );

        // Case 2: Unlisted in-flight predecessor-only forward successor
        // (`recovery_origin == None`, `predecessor == Some(saved.id)`) in
        // `spawning_terminals` is checked via host sibling holder checks.
        let mut state = HostState::new(proof_2.clone());
        let _client = state.register_client(1);
        let mut spawning_r1 =
            recovery::replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None);
        spawning_r1.recovery_origin = None;
        let spawning_r1_id = spawning_r1.id;
        state.reserve_spawn_of(&spawning_r1).unwrap();
        let host = Arc::new(HostLock::new(state));

        let err = inspect_host_recovery(
            &host,
            1,
            &saved,
            true,
            &socket,
            proc_root.path(),
            |terminal, kind| {
                Ok((terminal == spawning_r1_id && kind == Kind::Terminal).then_some(5151))
            },
        )
        .err()
        .expect("holder for in-flight forward successor must refuse relaunch");
        assert!(err.contains("PID 5151"), "{err}");

        // Case 3: Held-agent siblings — both one with `recovery_origin` and one
        // whose retained terminal IS the root (`terminal.id == saved.id`,
        // `recovery_origin == None`, `held_id != saved.id`) — are returned as
        // reconnect targets and checked for live Native holders.
        let mut state = HostState::new(proof_2.clone());
        let _client = state.register_client(1);
        let held_sibling =
            recovery::replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None);
        let held_sibling_id = held_sibling.id;
        let root_held_id = TerminalId::new();
        let conversation = crate::chat::Session {
            proof: Some(proof_2.clone()),
            terminal: Some(Box::new(held_sibling)),
            ..crate::chat::fresh_session(
                crate::agent::Provider::Claude,
                held_sibling_id,
                dir.path().to_owned(),
                &crate::account::Account::system(crate::agent::Provider::Claude),
            )
            .unwrap()
        };
        let root_conversation = crate::chat::Session {
            proof: Some(proof_2),
            terminal: Some(Box::new(saved.clone())),
            ..crate::chat::fresh_session(
                crate::agent::Provider::Claude,
                root_held_id,
                dir.path().to_owned(),
                &crate::account::Account::system(crate::agent::Provider::Claude),
            )
            .unwrap()
        };
        for (id, chat) in [
            (held_sibling_id, conversation),
            (root_held_id, root_conversation),
        ] {
            state.hold_agent(
                id,
                HeldAgent {
                    agent: None,
                    title: None,
                    reason: "console unavailable".into(),
                    helper: crate::daemon::holder_registry::Process {
                        pid: i32::MAX - 1,
                        start: 1,
                    },
                    sources: vec![chat],
                    runs: None,
                },
            );
        }
        let host = Arc::new(HostLock::new(state));

        let targets = held_agent_reconnect_targets(&host, &saved);
        assert!(targets.contains(&saved.id), "{targets:?}");
        assert!(targets.contains(&held_sibling_id), "{targets:?}");
        assert!(targets.contains(&root_held_id), "{targets:?}");

        for (target_id, pid) in [(held_sibling_id, 6161), (root_held_id, 7171)] {
            let err = inspect_host_recovery(
                &host,
                1,
                &saved,
                true,
                &socket,
                proc_root.path(),
                |terminal, kind| Ok((terminal == target_id && kind == Kind::Native).then_some(pid)),
            )
            .err()
            .expect("live Native holder for held-agent sibling must refuse relaunch");
            assert!(err.contains(&format!("PID {pid}")), "{err}");
        }
    }

    #[test]
    fn host_inspect_attaches_completed_forward_descendant_and_live_fresh_agent() {
        let dir = crate::fixture_tempdir().unwrap();
        let proc_root = crate::fixture_tempdir().unwrap();
        let proof_1 = proof("host-1");
        let proof_2 = proof("host-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        // Completed forward descendant created under proof_1 attaches as
        // completed under proof_2 rather than relaunching a second copy.
        let mut saved = shell_session(dir.path(), &proof_1);
        saved.launch.arguments = vec!["-c".into(), "echo once".into()];
        let r1 = recovery::replacement_session(
            &saved,
            recovery::recovery_terminal_id(saved.id, &proof_1),
            saved.launch.clone(),
            None,
        );
        let r1_id = r1.id;
        let mut state = HostState::new(proof_2.clone());
        let _client = state.register_client(1);
        let r1_worker = RenderStreamFixture::new(|_| {});
        let expected_instance = r1_worker.handle.execution_instance();
        state
            .finish_spawn(1, r1, r1_worker.handle.clone(), false)
            .unwrap();
        r1_worker.complete_with(TerminalEvent::Completed {
            exit_code: 0,
            signal: None,
            intentional: false,
        });
        let host = Arc::new(HostLock::new(state));

        for explicit_retry in [false, true] {
            let (plan, workers) = inspect_host_recovery(
                &host,
                1,
                &saved,
                explicit_retry,
                &socket,
                proc_root.path(),
                |_, _| Ok(None),
            )
            .unwrap();
            match plan {
                RecoveryPlan::Attach {
                    session,
                    host: owner,
                    completed,
                } => {
                    assert!(completed);
                    assert_eq!(session.id, r1_id);
                    assert_eq!(owner, proof_2);
                    assert_eq!(workers[&session.id], expected_instance);
                }
                other => panic!("expected completed Attach, got {other:?}"),
            }
        }

        // Live predecessor-linked fresh agent CLI attaches cleanly instead of
        // being rejected as an unconfirmed provider.
        let mut agent_saved = shell_session(dir.path(), &proof_1);
        agent_saved.launch.program = "claude".into();
        let mut picker_recipe = agent_saved.launch.clone();
        picker_recipe.arguments = vec!["--resume".into()];
        let agent_r1 = recovery::replacement_session(
            &agent_saved,
            recovery::recovery_terminal_id(agent_saved.id, &proof_1),
            picker_recipe,
            None,
        );
        let agent_r1_id = agent_r1.id;
        let mut state = HostState::new(proof_2);
        let _client = state.register_client(1);
        let agent_worker = RenderStreamFixture::new(|_| {});
        let agent_instance = agent_worker.handle.execution_instance();
        state
            .finish_spawn(1, agent_r1, agent_worker.handle, false)
            .unwrap();
        let host = Arc::new(HostLock::new(state));

        let (plan, workers) = inspect_host_recovery(
            &host,
            1,
            &agent_saved,
            true,
            &socket,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .unwrap();
        assert!(matches!(
            plan,
            RecoveryPlan::Attach {
                session,
                completed: false,
                ..
            } if session.id == agent_r1_id && workers[&session.id] == agent_instance
        ));
    }

    #[test]
    fn host_inspect_marks_verified_closed_receipt_already_closed_until_explicit_retry() {
        let dir = crate::fixture_tempdir().unwrap();
        let proc_root = crate::fixture_tempdir().unwrap();
        let proof_1 = proof("host-1");
        let proof_2 = proof("host-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        let saved = shell_session(dir.path(), &proof_1);
        let holders = dir.path().join("holders");
        crate::secure_file::prepare_private_directory(&holders).unwrap();
        let current = crate::terminal::holder::Process::read(std::process::id() as i32).unwrap();
        let dead = crate::terminal::holder::Process {
            pid: current.pid,
            start: current.start.wrapping_add(1),
        };
        let record = crate::terminal::holder::Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof_1.boot_id,
            terminal: saved.id,
            holder: dead.clone(),
            root: dead,
        };
        let recovery = crate::terminal::holder::Recovery {
            source: saved.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: crate::terminal::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
        };
        crate::terminal::holder::cleanup::publish_in(&holders, &record, &recovery).unwrap();

        let mut state = HostState::new(proof_2.clone());
        let _client = state.register_client(1);
        let host = Arc::new(HostLock::new(state));

        let (plan, _) = inspect_host_recovery(
            &host,
            1,
            &saved,
            false,
            &socket,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .unwrap();
        assert!(matches!(plan, RecoveryPlan::AlreadyClosed { host } if host == proof_2));

        let (plan, _) =
            inspect_host_recovery(&host, 1, &saved, true, &socket, proc_root.path(), |_, _| {
                Ok(None)
            })
            .unwrap();
        assert!(matches!(plan, RecoveryPlan::Relaunch { host, .. } if host == proof_2));
    }
}
