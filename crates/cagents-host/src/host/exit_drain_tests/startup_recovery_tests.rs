//! Combined startup-custody/ordinary-exit controls. The original holder is
//! created in a separate, naturally exiting fixture process, so its adopter
//! has no local reaper credit that could mask the final startup-progress wake.
use super::*;
use crate::{agent_execution::HostedSession, daemon::holder_registry::Record};
use serde::{Deserialize, Serialize};

const ORIGIN: &str = "CAGENTS_STARTUP_EXIT_ORIGIN_COUNT";

#[derive(Serialize, Deserialize)]
struct Original {
    session: TerminalSession,
    owner: Record,
}

fn registry_path() -> PathBuf {
    crate::instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("workspace-model.sqlite3")
}

fn replace_authority_source(
    connection: &rusqlite::Connection,
    terminal: TerminalId,
    expected: &str,
    replacement: &str,
) {
    assert_eq!(
        connection
            .execute(
                "UPDATE agent_authorities SET source=?3 WHERE session_id=?1 AND source=?2",
                rusqlite::params![terminal.to_string(), expected, replacement],
            )
            .unwrap(),
        1,
        "the exact saved authority must still exist"
    );
}

struct AuthoritySchemaFault {
    connection: rusqlite::Connection,
    published_sql: String,
    rows: Vec<(String, String, String)>,
}

impl AuthoritySchemaFault {
    fn rows(connection: &rusqlite::Connection) -> Vec<(String, String, String)> {
        let mut statement = connection
            .prepare("SELECT token,session_id,source FROM agent_authorities ORDER BY token")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn inject() -> Self {
        let connection = rusqlite::Connection::open(registry_path()).unwrap();
        let published_sql = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='agent_authorities'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let rows = Self::rows(&connection);
        connection
            .execute_batch("ALTER TABLE agent_authorities RENAME TO unavailable_agent_authorities")
            .unwrap();
        Self {
            connection,
            published_sql,
            rows,
        }
    }

    fn restore(&self, host: &SharedHost) {
        let transaction = self.connection.unchecked_transaction().unwrap();
        transaction.execute_batch(&self.published_sql).unwrap();
        transaction
            .execute_batch(
                "INSERT INTO agent_authorities(token,session_id,source)
                 SELECT token,session_id,source FROM unavailable_agent_authorities;
                 DROP TABLE unavailable_agent_authorities;",
            )
            .unwrap();
        transaction.commit().unwrap();
        let restored_sql: String = self
            .connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='agent_authorities'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored_sql, self.published_sql);
        // Compare the actual fixture rows without printing their opaque tokens.
        assert!(Self::rows(&self.connection) == self.rows);
        // Real published-schema admission must succeed; no private connection
        // or fake ownership acknowledgement is installed in HostState.
        host.lock()
            .unwrap()
            .install_model(model::Registry::open().unwrap());
    }
}

fn unknown_pin_close_retains_original(
    rpc: &mut Rpc,
    host: &SharedHost,
    original: &Original,
    handle: &crate::terminal::TerminalHandle,
) {
    let failure = rpc
        .request(ClientRequest::CloseTerminalChecked {
            terminal_id: original.session.id,
            allow_active: true,
        })
        .unwrap_err();
    assert_eq!(failure.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(
        failure
            .message
            .contains("Saved terminal ownership was unknown before close")
    );
    assert!(
        host.lock().unwrap().terminals[&original.session.id]
            .handle
            .same_worker(handle)
    );
    assert!(original.owner.root.is_current() && original.owner.holder.is_current());
}

#[derive(Clone, Copy)]
enum OriginLaunch {
    Python,
    ReservedShell,
    ProviderLogin,
    /// Claude Code, in the mode that its settings name.
    Claude,
}

/// Has the settings of the fixture's Claude account name `mode`.
fn claude_starts_in(mode: &str) {
    let account = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".claude");
    fs::create_dir_all(&account).unwrap();
    let settings = serde_json::json!({"permissions": {"defaultMode": mode}});
    fs::write(account.join("settings.json"), settings.to_string()).unwrap();
}

fn origin_body(root: &Path, count: usize, launch: OriginLaunch) {
    assert!((1..=2).contains(&count));
    let paths = RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("startup-exit-origin"),
        host_incarnation: HostIncarnation::new("original"),
        boot_id: daemon::read_boot_id().unwrap(),
    };
    let lease = HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.register_client(0);
    state.install_model(model::Registry::open().unwrap());
    let host = Arc::new(state::HostLock::new(state));
    let mut originals = Vec::new();
    let mut handles = Vec::new();
    for index in 0..count {
        let directory = root.join(format!("original-{index}"));
        fs::create_dir(&directory).unwrap();
        let mut source = session(&directory);
        // One actual process, no shell descendants or provider invocation.
        let program = "import pathlib,time\nwith open('launches','a') as f: f.write('launch\\n')\nprint('ORIGINAL_READY',flush=True)\nwhile not pathlib.Path('release').exists(): time.sleep(.005)";
        let write_script = |name: &str| {
            use std::os::unix::fs::PermissionsExt;
            let executable = directory.join(name);
            fs::write(&executable, format!("#!/usr/bin/python3 -u\n{program}\n")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            executable.to_str().unwrap().to_owned()
        };
        let reserved_id = || {
            super::super::agent_execution::registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .reserve_terminal_ids()
                .unwrap()[0]
        };
        match launch {
            OriginLaunch::ReservedShell => {
                source.id = reserved_id();
                source.launch.program = write_script("shell");
                source.launch.arguments.clear();
            }
            OriginLaunch::Claude => {
                claude_starts_in("plan");
                source.id = reserved_id();
                source.launch.program = write_script("claude");
                source.launch.arguments.clear();
            }
            OriginLaunch::ProviderLogin => {
                source.launch.program = write_script("claude");
                source.launch.arguments = vec!["auth".into(), "login".into(), "--claudeai".into()];
            }
            OriginLaunch::Python => {
                source.launch.program = "/usr/bin/python3".into();
                source.launch.arguments = vec!["-u".into(), "-c".into(), program.into()];
            }
        }
        source.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: source.launch.clone(),
            last_exit: None,
        };
        state::spawn_terminal(&host, 0, source.clone(), TerminalSpawnOptions::default()).unwrap();
        let (handle, issued) = {
            let state = host.lock().unwrap();
            (
                state.terminals[&source.id].handle.clone(),
                state.descriptor(0, source.id).unwrap().session,
            )
        };
        wait_for(|| directory.join("launches").exists());
        let owner = handle.holder_identity().unwrap().clone();
        let holders = crate::terminal::holder::directory().unwrap();
        handle
            .carry(crate::terminal::holder::socket(&holders, source.id))
            .unwrap();
        assert!(owner.root.is_current() && owner.holder.is_current());
        originals.push(Original {
            session: issued,
            owner,
        });
        handles.push(handle);
    }
    // These are actual issued sessions and actual holder records, not synthetic
    // adoption/cleanup receipts. Parent pins both original epochs before exit.
    // Publish by rename: the parent polls for the name and must never read a
    // created but not yet written file.
    fs::write(
        root.join("origin.json.tmp"),
        serde_json::to_vec(&originals).unwrap(),
    )
    .unwrap();
    fs::rename(root.join("origin.json.tmp"), root.join("origin.json")).unwrap();
    wait_for(|| root.join("origin-exit").exists());
    drop(lease);
    // Carry has already completed its real detach. Natural fixture-process
    // exit leaves its genuine original holders available for orphan recovery.
    drop(handles);
}

fn assert_waitable_child_signal() {
    // A handler could add an unrelated Host poll wake, and NOCLDWAIT would
    // discard the status this fixture must actually reap. Observe, never reset.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) },
        0
    );
    assert_eq!(action.sa_sigaction, libc::SIG_DFL);
    assert_eq!(action.sa_flags & libc::SA_NOCLDWAIT, 0);
}

fn foreign_originals(
    root: &Path,
    name: &str,
    count: usize,
) -> (Vec<Original>, Vec<(OriginalPin, OriginalPin)>) {
    // This function runs only in the exact private_runtime self-child. Become
    // the reaper of this fixture's orphaned holder before its separate origin
    // exits; namespace init is not obligated to wait within our test deadline.
    // This creates no child_reaper reservation or caller-local cleanup credit.
    assert!(std::env::var_os(ROOT).is_some());
    assert_waitable_child_signal();
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let stdout = root.join("origin.stdout");
    let stderr = root.join("origin.stderr");
    let mut command = Command::new(std::env::current_exe().unwrap());
    // The already isolated caller's HOME/authority/private paths are inherited
    // unchanged. private_runtime verifies the same public presence boolean in
    // this additional same-function origin child before any fixture body.
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(ORIGIN, count.to_string())
        .stdin(Stdio::null())
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap());
    let mut origin = TestChild(command.spawn().unwrap());
    wait_for(|| root.join("origin.json").exists());
    let originals: Vec<Original> =
        serde_json::from_slice(&fs::read(root.join("origin.json")).unwrap()).unwrap();
    assert_eq!(originals.len(), count);
    let pins = originals
        .iter()
        .map(|original| {
            assert_eq!(original.owner.terminal, original.session.id);
            let root = OriginalPin::new(original.owner.root.pid as u32);
            let holder = OriginalPin::new(original.owner.holder.pid as u32);
            assert_eq!(root.process, original.owner.root);
            assert_eq!(holder.process, original.owner.holder);
            (root, holder)
        })
        .collect();
    fs::write(root.join("origin-exit"), b"exit naturally").unwrap();
    wait_for(|| origin.0.try_wait().unwrap().is_some());
    let status = origin.0.wait().unwrap();
    let out = fs::read_to_string(&stdout).unwrap();
    let err = fs::read_to_string(&stderr).unwrap();
    assert!(
        status.success(),
        "actual origin failed: {status}\n{out}\n{err}"
    );
    assert!(out.contains(&format!("test {name} ... ok")));
    assert!(out.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"));
    for original in &originals {
        assert_eq!(
            Process::read(original.owner.holder.pid).unwrap(),
            original.owner.holder
        );
        let stat = fs::read_to_string(format!("/proc/{}/stat", original.owner.holder.pid)).unwrap();
        let mut fields = stat.rsplit_once(')').unwrap().1.split_whitespace();
        assert_eq!(
            fields.nth(1).unwrap().parse::<u32>().unwrap(),
            std::process::id(),
            "the isolated fixture must own its orphaned holder's final wait"
        );
    }
    assert!(
        !child_reaper::has_outstanding_ownership(),
        "foreign original is not a caller-local reaper credit"
    );
    (originals, pins)
}

fn same_original(host: &SharedHost, original: &Original) -> crate::terminal::TerminalHandle {
    let handle = host.lock().unwrap().terminals[&original.session.id]
        .handle
        .clone();
    wait_for(|| handle.holder_identity().is_some());
    assert_eq!(handle.holder_identity(), Some(&original.owner));
    assert!(original.owner.root.is_current() && original.owner.holder.is_current());
    assert_eq!(
        fs::read_to_string(original.session.launch.working_directory.join("launches")).unwrap(),
        "launch\n",
        "successor must not execute the recipe again"
    );
    handle
}

fn carry_back_to_holder(
    host: &SharedHost,
    id: TerminalId,
    handle: &crate::terminal::TerminalHandle,
) {
    let holders = crate::terminal::holder::directory().unwrap();
    // Carry marks this worker complete. Keep it attached until we remove its
    // record so listener maintenance cannot reserve it for retirement in between.
    host.lock().unwrap().attach(0, id).unwrap();
    handle
        .carry(crate::terminal::holder::socket(&holders, id))
        .unwrap();
    let (_record, retirement) = host
        .lock()
        .unwrap()
        .retire_terminal_if_current(id, handle)
        .expect("the carried worker must still be installed");
    assert!(
        retirement.is_none(),
        "carry setup raced automatic retirement"
    );
}

fn inspect_and_refuse_mutation(rpc: &mut Rpc, original: &Original, root: &Path) {
    let id = original.session.id;
    assert!(matches!(rpc.request(ClientRequest::List).unwrap(),
        ServerResponse::Listed { terminals } if terminals.iter().any(|terminal| terminal.session.id == id)));
    assert!(
        matches!(rpc.request(ClientRequest::Attach { terminal_id: id,
        after_generation: 0, after_event_sequence: 0 }).unwrap(),
        ServerResponse::Attached { terminal } if terminal.session.id == id)
    );
    assert!(
        matches!(rpc.request(ClientRequest::Snapshot { terminal_id: id,
        after_generation: 0 }).unwrap(),
        ServerResponse::Snapshot { terminal_id, .. } if terminal_id == id)
    );
    for request in [
        ClientRequest::Spawn {
            session: session(root),
            options: TerminalSpawnOptions::default(),
        },
        ClientRequest::Input {
            terminal_id: id,
            bytes: b"must not execute".to_vec(),
        },
        ClientRequest::Resume {
            terminal_id: id,
            visible: true,
        },
        ClientRequest::Shutdown,
    ] {
        assert_eq!(
            rpc.request(request).unwrap_err().code,
            ProtocolErrorCode::TerminalUnavailable
        );
    }
    assert_eq!(
        rpc.request(ClientRequest::CloseTerminalChecked {
            terminal_id: TerminalId::new(),
            allow_active: true,
        })
        .unwrap_err()
        .code,
        ProtocolErrorCode::PermissionDenied
    );
    assert!(original.owner.root.is_current() && original.owner.holder.is_current());
}

fn stale_close_is_refused(paths: &RuntimePaths, original: &Original) {
    let mut stale = Rpc::connect(&paths.socket);
    let current = stale.proof.clone();
    let mut old = current.clone();
    old.host_incarnation = HostIncarnation::new("wrong-original-incarnation");
    let id = stale.next;
    write_frame(
        &mut stale.stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: id,
            proof: Some(old),
            request: ClientRequest::CloseTerminalChecked {
                terminal_id: original.session.id,
                allow_active: true,
            },
        },
    )
    .unwrap();
    loop {
        let envelope: ServerEnvelope = read_frame(&mut stale.stream).unwrap().unwrap();
        assert_eq!(envelope.proof, current);
        if envelope.request_id != Some(id) {
            continue;
        }
        assert!(matches!(envelope.message, ServerMessage::Error(error)
            if error.code == ProtocolErrorCode::ProofMismatch));
        break;
    }
    assert!(original.owner.root.is_current() && original.owner.holder.is_current());
}

fn prove_foreign_reaped(pin: &mut OriginalPin) {
    assert_waitable_child_signal();
    // The original root is normally reaped by its holder. The holder becomes
    // this isolated fixture's child when the foreign origin exits. Consume only
    // that captured original's status, never an arbitrary child or reused PID.
    wait_for(|| {
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PIDFD,
                pin.pidfd.as_raw_fd() as libc::id_t,
                &mut status,
                libc::WEXITED | libc::WNOHANG,
            )
        };
        if result == 0 {
            let observed = unsafe { status.si_pid() };
            assert!(observed == 0 || observed == pin.process.pid);
        } else {
            let error = io::Error::last_os_error();
            assert!(
                error.raw_os_error() == Some(libc::ECHILD)
                    || error.kind() == io::ErrorKind::Interrupted,
                "exact foreign original wait failed: {error}"
            );
        }
        match Process::read(pin.process.pid) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Ok(current) => current != pin.process,
            Err(error) => panic!("original reaping could not be observed: {error}"),
        }
    });
    pin.prove_reaped();
}

fn prove_reply_admission_closed(host: &SharedHost) {
    let mut state = host.lock().unwrap();
    let count = state.terminals.len();
    assert_eq!(
        state.begin_custody_reply(u64::MAX).unwrap_err().code,
        ProtocolErrorCode::TerminalUnavailable,
        "sealed exit must refuse a new reply obligation before any handler effects"
    );
    assert_eq!(state.terminals.len(), count);
}

fn prove_released(paths: &RuntimePaths) {
    assert!(!paths.socket.exists());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths.lock)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "actual HostLease must have returned its kernel lock"
    );
}

#[test]
fn startup_recovery_and_exit_pending_keep_exact_close_available_until_foreign_owner_retires() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::startup_recovery_and_exit_pending_keep_exact_close_available_until_foreign_owner_retires";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 1);
    let original = &originals[0];
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let adopted = same_original(&host, original);
    // Adopt the same original again with its publication refused, so what
    // became of it is unknown and it is held.
    carry_back_to_holder(&host, original.session.id, &adopted);
    let fault = AuthoritySchemaFault::inject();
    state::restore_orphaned_holders(&host).unwrap();
    let handle = same_original(&host, original);
    assert!(host.lock().unwrap().startup_blocks_shutdown());
    assert!(
        host.lock()
            .unwrap()
            .original_hold(original.session.id)
            .is_some()
    );
    let OrdinaryExit::Draining(drain) = begin_ordinary_exit(&host, false) else {
        panic!("ordinary fixture must enter cleanup");
    };
    daemon::wake();
    wait_for(|| host.lock().unwrap().ordinary_exit_cleanup_pending());
    assert!(
        drain.try_seal_absence(),
        "foreign adoption has no local spawn ticket"
    );
    assert!(
        completed.try_recv().is_err(),
        "empty core is not startup absence"
    );
    assert_lease_held(&paths);
    let mut rpc = Rpc::connect(&paths.socket);
    inspect_and_refuse_mutation(&mut rpc, original, &root);
    stale_close_is_refused(&paths, original);
    unknown_pin_close_retains_original(&mut rpc, &host, original, &handle);
    fault.restore(&host);
    assert!(
        host.lock().unwrap().terminals[&original.session.id]
            .handle
            .same_worker(&handle)
    );
    assert!(completed.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(matches!(rpc.request(ClientRequest::CloseTerminalChecked {
        terminal_id: original.session.id, allow_active: true,
    }).unwrap(), ServerResponse::TerminalCloseChecked {
        terminal_id, outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
    } if terminal_id == original.session.id));
    // Keep this exact correlated-Close connection open through real Host.run
    // completion: neither client EOF nor a reaper ticket can supply its wake.
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    assert!(handle.worker_joined_for_test());
    prove_foreign_reaped(&mut pins[0].0);
    prove_foreign_reaped(&mut pins[0].1);
    assert!(!host.lock().unwrap().startup_blocks_shutdown());
    prove_released(&paths);
    prove_reply_admission_closed(&host);
    drop(rpc);
}

#[test]
fn reserved_terminal_keeps_its_same_boot_holder_and_capability() {
    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = private_runtime(&name) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::ReservedShell);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, &name, 1);
    let original = &originals[0];
    let id = original.session.id;
    let authority = model::Registry::open()
        .unwrap()
        .retained_agent_authority(id)
        .unwrap();
    assert!(authority != Default::default());
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    same_original(&host, original);
    let (_, caller) = super::super::agent_execution::caller(&host, &authority).unwrap();
    assert_eq!(caller, Some(id));
    close_and_shut_down(&paths, id, &mut pins[0], &completed, running);
}

/// Closes the one terminal of a daemon that took it over, then ends the daemon.
fn close_and_shut_down(
    paths: &RuntimePaths,
    id: TerminalId,
    (root, holder): &mut (OriginalPin, OriginalPin),
    completed: &mpsc::Receiver<Result<(), String>>,
    running: JoinHandle<()>,
) {
    let mut rpc = Rpc::connect(&paths.socket);
    assert!(matches!(
        rpc.request(ClientRequest::Attach {
            terminal_id: id,
            after_generation: 0,
            after_event_sequence: 0,
        })
        .unwrap(),
        ServerResponse::Attached { terminal } if terminal.session.id == id
    ));
    assert!(matches!(
        rpc.request(ClientRequest::CloseTerminalChecked {
            terminal_id: id,
            allow_active: true
        })
        .unwrap(),
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    prove_foreign_reaped(root);
    prove_foreign_reaped(holder);
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    prove_released(paths);
}

/// The settings that named a terminal's mode are its agent's to edit. The
/// daemon that takes the terminal over holds it to what they said at its start.
#[test]
fn a_terminal_taken_over_is_held_to_the_mode_it_started_in() {
    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = private_runtime(&name) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Claude);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, &name, 1);
    let original = &originals[0];
    let id = original.session.id;
    claude_starts_in("bypassPermissions");
    let authority = model::Registry::open()
        .unwrap()
        .retained_agent_authority(id)
        .unwrap();
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    same_original(&host, original);
    let ceiling = super::super::agent_execution::caller_ceiling(&host, &authority)
        .unwrap()
        .expect("a terminal's agent has a ceiling");
    assert_eq!(
        ceiling.tier(),
        crate::agent_execution::permission::Tier::ReadOnly
    );
    close_and_shut_down(&paths, id, &mut pins[0], &completed, running);
}

#[test]
fn final_foreign_worker_completion_wakes_exit_after_other_recovery_owner_checked_close() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::final_foreign_worker_completion_wakes_exit_after_other_recovery_owner_checked_close";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 2);
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let active = same_original(&host, &originals[0]);
    let before_recovery = same_original(&host, &originals[1]);
    // Detach this same actor through the real carry protocol, then exercise a
    // second actual orphan restoration with the registry connection now broken.
    // All setup/adoption finishes BEFORE ordinary exit closes new admission.
    carry_back_to_holder(&host, originals[1].session.id, &before_recovery);
    let fault = AuthoritySchemaFault::inject();
    state::restore_orphaned_holders(&host).unwrap();
    // One failed original is held alone. A restore that fails as a whole holds
    // every original, so each one still running keeps the daemon.
    host.lock()
        .unwrap()
        .retain_startup_recovery("fixture: the restore failed as a whole".into());
    let retained = same_original(&host, &originals[1]);
    assert!(host.lock().unwrap().startup_blocks_shutdown());
    let OrdinaryExit::Draining(drain) = begin_ordinary_exit(&host, false) else {
        panic!("ordinary fixture must enter cleanup");
    };
    daemon::wake();
    assert!(
        drain.try_seal_absence(),
        "both original holders belong to the foreign origin"
    );
    assert!(completed.try_recv().is_err());
    assert_lease_held(&paths);
    let mut rpc = Rpc::connect(&paths.socket);
    inspect_and_refuse_mutation(&mut rpc, &originals[1], &root);
    stale_close_is_refused(&paths, &originals[1]);
    unknown_pin_close_retains_original(&mut rpc, &host, &originals[1], &retained);
    fault.restore(&host);
    assert!(matches!(rpc.request(ClientRequest::CloseTerminalChecked {
        terminal_id: originals[1].session.id, allow_active: true,
    }).unwrap(), ServerResponse::TerminalCloseChecked {
        terminal_id, outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
    } if terminal_id == originals[1].session.id));
    assert!(retained.worker_joined_for_test());
    prove_foreign_reaped(&mut pins[1].0);
    prove_foreign_reaped(&mut pins[1].1);
    assert!(
        host.lock().unwrap().startup_blocks_shutdown(),
        "the other exact owner still runs"
    );
    assert!(completed.recv_timeout(Duration::from_millis(50)).is_err());
    assert_lease_held(&paths);
    assert!(
        host.lock().unwrap().terminals[&originals[0].session.id]
            .handle
            .same_worker(&active)
    );
    // No Stop, Close, client disconnect or new recipe execution for A. Its
    // actual child exits naturally, publishing Completed on its existing worker.
    fs::write(
        originals[0]
            .session
            .launch
            .working_directory
            .join("release"),
        b"exit naturally",
    )
    .unwrap();
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    assert!(active.worker_joined_for_test());
    prove_foreign_reaped(&mut pins[0].0);
    prove_foreign_reaped(&mut pins[0].1);
    assert!(!host.lock().unwrap().startup_blocks_shutdown());
    prove_released(&paths);
    prove_reply_admission_closed(&host);
    drop(rpc);
    drop(before_recovery);
}

#[test]
fn completed_failed_startup_metadata_waits_for_exact_host_close_before_retirement() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::completed_failed_startup_metadata_waits_for_exact_host_close_before_retirement";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    // SAFETY: configure only this exact isolated child before its HOST threads.
    // The foreign-origin child and opaque authority remain inherited unchanged.
    unsafe {
        std::env::set_var("CAGENTS_EXITED_TERMINAL_RETENTION_SECS", "0");
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 1);
    let original = &originals[0];
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let first = same_original(&host, original);
    carry_back_to_holder(&host, original.session.id, &first);
    let holders = crate::terminal::holder::directory().unwrap();
    let current_proof = host.lock().unwrap().proof().clone();
    let (authenticated, _) = crate::terminal::inspect_holder(
        &crate::terminal::holder::socket(&holders, original.session.id),
        &original.owner,
        &current_proof,
    )
    .unwrap();
    host.lock().unwrap().test_fail_startup_commit = Some(original.session.id);
    state::restore_orphaned_holders(&host).unwrap();
    assert!(
        host.lock()
            .unwrap()
            .original_hold(original.session.id)
            .is_some_and(|reason| reason.contains("startup is unconfirmed"))
    );
    let retained = same_original(&host, original);
    assert!(!retained.same_worker(&first));
    assert!(retained.startup_unresolved());
    assert!(host.lock().unwrap().startup_blocks_shutdown());
    let retained_source = host.lock().unwrap().terminals[&original.session.id]
        .session
        .clone();
    assert_eq!(retained_source.id, authenticated.source.id);
    assert_eq!(retained_source.launch, authenticated.source.launch);
    assert_eq!(
        retained_source.continuity.live_proof(),
        authenticated.source.continuity.live_proof()
    );
    assert!(retained_source.continuity.live_proof().is_some());

    // Exercise the real physical-worker/Host-metadata boundary: this existing
    // exact-owner API closes the failed-startup worker, while its independently
    // installed Host custody has not received its final metadata completion.
    // This is NOT a claim that retained startup naturally publishes Completed;
    // the normal RPC also has a separate explicit-retirement ticket fence.
    assert_eq!(
        retained.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    wait_for(|| retained.is_completed());
    prove_foreign_reaped(&mut pins[0].0);
    prove_foreign_reaped(&mut pins[0].1);
    // The real receipt admits only the captured issued source. A descriptor
    // without proof or with a different proof cannot authorize its retirement.
    assert!(
        crate::terminal::holder::cleanup::confirmed(
            &retained_source,
            &original.owner,
            &current_proof,
        )
        .unwrap()
    );
    let mut proofless = retained_source.clone();
    proofless.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: proofless.launch.clone(),
        last_exit: None,
    };
    assert!(
        crate::terminal::holder::cleanup::confirmed(&proofless, &original.owner, &current_proof,)
            .is_err()
    );
    let mut wrong_source = retained_source.clone();
    wrong_source.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: "unissued-startup-source".into(),
        boot_id: current_proof.boot_id.clone(),
        host_incarnation: current_proof.host_incarnation.clone(),
    };
    assert!(
        !crate::terminal::holder::cleanup::confirmed(
            &wrong_source,
            &original.owner,
            &current_proof,
        )
        .unwrap()
    );
    let registry = {
        let mut state = host.lock().unwrap();
        assert!(!state.recovery_owns_work());
        assert!(state.startup_custody_contains(original.session.id));
        assert!(state.startup_blocks_shutdown());
        assert!(state.terminal_retirements.is_empty());
        state.detach(0, original.session.id).unwrap();
        assert!(!state.descriptor(0, original.session.id).unwrap().attached);
        state.services.execution_registry().unwrap()
    };
    assert!(
        registry
            .lock()
            .unwrap()
            .pinned_terminals(&std::collections::BTreeSet::from([original.session.id]))
            .unwrap()
            .is_empty()
    );
    let mut lifecycle = crate::host::lifecycle::Lifecycle::new();
    // Observe several actual maintenance passes, including after completion.
    // Without the startup-custody guard, zero retention submits/removes this
    // result despite the outstanding independently installed custody slot.
    for _ in 0..3 {
        lifecycle.maintain(&host, false);
        let state = host.lock().unwrap();
        assert!(state.startup_blocks_shutdown());
        assert!(!state.recovery_owns_work());
        assert!(state.terminal_retirements.is_empty());
        assert!(
            state.terminals[&original.session.id]
                .handle
                .same_worker(&retained)
        );
    }
    assert!(completed.try_recv().is_err());
    assert_lease_held(&paths);

    let mut rpc = Rpc::connect(&paths.socket);
    assert!(matches!(rpc.request(ClientRequest::Attach {
            terminal_id: original.session.id, after_generation: 0, after_event_sequence: 0,
        }).unwrap(), ServerResponse::Attached { terminal } if terminal.session.id == original.session.id));
    assert!(matches!(rpc.request(ClientRequest::CloseTerminalChecked {
        terminal_id: original.session.id, allow_active: true,
    }).unwrap(), ServerResponse::TerminalCloseChecked {
        terminal_id, outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
    } if terminal_id == original.session.id));
    {
        let state = host.lock().unwrap();
        assert!(!state.startup_blocks_shutdown());
        assert!(!state.terminals.contains_key(&original.session.id));
        assert!(state.terminal_retirements.is_empty());
    }
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    assert_eq!(
        fs::read_to_string(original.session.launch.working_directory.join("launches")).unwrap(),
        "launch\n",
        "no replacement process was launched"
    );
    prove_released(&paths);
    prove_reply_admission_closed(&host);
    drop(rpc);
    drop(first);
}

#[test]
fn repeated_orphan_adoption_preserves_provider_terminal_authority() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::repeated_orphan_adoption_preserves_provider_terminal_authority";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::ProviderLogin);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 1);
    let original = &originals[0];
    assert!(
        crate::model::agent_recovery::observed_hint_from_launch(&original.session.launch).is_some(),
        "provider login launch must produce a launch-derived resume_hint"
    );
    let paths = RuntimePaths::discover().unwrap();

    // First successor adopts the orphan, writing DetachedSameBoot +
    // observed_hint_from_launch into agent_authorities while the holder keeps
    // DetachedSameBoot + resume_hint: None.
    let first_proof = HostSessionProof {
        host_session_id: HostSessionId::new("startup-exit-first"),
        host_incarnation: HostIncarnation::new("first-successor"),
        boot_id: daemon::read_boot_id().unwrap(),
    };
    {
        let first_lease = HostLease::acquire(&paths, &first_proof).unwrap();
        let mut first_state = HostState::new(first_proof.clone());
        first_state.enable_holder_recovery();
        first_state.register_client(0);
        first_state.install_model(model::Registry::open().unwrap());
        let first_host = Arc::new(state::HostLock::new(first_state));
        state::restore_orphaned_holders(&first_host).unwrap();
        assert_eq!(first_host.lock().unwrap().startup_recovery(), None);
        let first_handle = same_original(&first_host, original);
        {
            let registry = super::super::agent_execution::registry(&first_host).unwrap();
            let stored = registry
                .lock()
                .unwrap()
                .retained_agent_authority_source(original.session.id)
                .unwrap();
            assert!(matches!(
                stored,
                Some(HostedSession::Terminal(ref session))
                    if session.continuity.live_proof().as_ref() == Some(&first_proof)
                        && matches!(session.continuity, TerminalContinuity::DetachedSameBoot { .. })
                        && session.resume_hint.is_some()
            ));
        }
        carry_back_to_holder(&first_host, original.session.id, &first_handle);
        drop(first_handle);
        drop(first_host);
        drop(first_lease);
    }

    // Second successor runs full host::run and adopts the same orphan again; it
    // must succeed instead of entering StartupState::Retained on the
    // DetachedSameBoot + resume_hint row.
    let (second_host, second_completed, second_running) = run_host();
    assert_eq!(second_host.lock().unwrap().startup_recovery(), None);
    let second_proof = second_host.lock().unwrap().proof().clone();
    assert_ne!(second_proof.host_incarnation, first_proof.host_incarnation);
    let second_handle = same_original(&second_host, original);
    {
        let registry = super::super::agent_execution::registry(&second_host).unwrap();
        let stored = registry
            .lock()
            .unwrap()
            .retained_agent_authority_source(original.session.id)
            .unwrap();
        assert!(matches!(
            stored,
            Some(HostedSession::Terminal(ref session))
                if session.continuity.live_proof().as_ref() == Some(&second_proof)
        ));
    }

    let mut rpc = Rpc::connect(&paths.socket);
    assert!(matches!(
        rpc.request(ClientRequest::Attach {
            terminal_id: original.session.id,
            after_generation: 0,
            after_event_sequence: 0,
        })
        .unwrap(),
        ServerResponse::Attached { terminal } if terminal.session.id == original.session.id
    ));
    assert!(matches!(
        rpc.request(ClientRequest::CloseTerminalChecked {
            terminal_id: original.session.id,
            allow_active: true,
        })
        .unwrap(),
        ServerResponse::TerminalCloseChecked {
            terminal_id,
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
        } if terminal_id == original.session.id
    ));
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(second_completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    second_running.join().unwrap();
    assert!(second_handle.worker_joined_for_test());
    prove_foreign_reaped(&mut pins[0].0);
    prove_foreign_reaped(&mut pins[0].1);
}

/// A holder that answers nothing costs its own terminal the wait, and no other
/// terminal its place. It is adopted once it answers.
#[test]
fn a_silent_holder_leaves_the_other_terminal_adopted() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::a_silent_holder_leaves_the_other_terminal_adopted";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 2);
    let paths = RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("startup-exit-successor"),
        host_incarnation: HostIncarnation::new("successor"),
        boot_id: daemon::read_boot_id().unwrap(),
    };
    let _lease = HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.register_client(0);
    state.install_model(model::Registry::open().unwrap());
    let host = Arc::new(state::HostLock::new(state));

    let silent =
        crate::pinned_process::PinnedProcess::open(originals[0].owner.holder.pid as u32).unwrap();
    assert!(silent.signal(libc::SIGSTOP).unwrap());
    state::restore_orphaned_holders(&host).unwrap();
    assert!(silent.signal(libc::SIGCONT).unwrap());
    {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&originals[0].session.id));
        assert!(state.original_hold(originals[0].session.id).is_none());
        assert_eq!(state.startup_recovery(), None);
    }
    // It isn't lost: whoever asks learns that one is still to come back.
    let left = || host.lifecycle().taking_up().still_left(&host);
    let silent = (
        crate::daemon::holder_registry::Kind::Terminal,
        originals[0].session.id,
    );
    assert_eq!(left(), BTreeSet::from([silent]));
    same_original(&host, &originals[1]);

    // Nor does another original whose own adoption is still under way.
    host.lock()
        .unwrap()
        .await_startup_for_test(TerminalId::new());
    state::restore_orphaned_holders(&host).unwrap();
    assert_eq!(left(), BTreeSet::new());
    for (original, pins) in originals.iter().zip(&mut pins) {
        assert_eq!(
            same_original(&host, original).close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Closed
        );
        prove_foreign_reaped(&mut pins.0);
        prove_foreign_reaped(&mut pins.1);
    }
}

const WORKSPACE: &str = "opening workspace model";
const TERMINALS: &str = "ordinary: restore terminal holders";
const CHATS: &str = "ordinary: restore native holders";

fn attach(rpc: &mut Rpc, original: &Original) -> Result<ServerResponse, ProtocolError> {
    rpc.request(ClientRequest::Attach {
        terminal_id: original.session.id,
        after_generation: 0,
        after_event_sequence: 0,
    })
}

#[track_caller]
fn assert_ask_again(refused: Result<ServerResponse, ProtocolError>) {
    let error = refused.unwrap_err();
    assert_eq!(
        error.code,
        crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable
    );
    assert_eq!(error.message, crate::terminal_ipc::DAEMON_TAKING_OVER);
    assert!(error.retryable);
}

/// Clients are let in before the workspace is open or any session is back. What isn't there yet is
/// never said to be missing, and what is there needs no wait for the rest.
#[test]
fn clients_are_answered_while_sessions_are_taken_up() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::clients_are_answered_while_sessions_are_taken_up";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 2);
    let paths = RuntimePaths::discover().unwrap();
    let before_workspace = pause_start(WORKSPACE);
    let (before_terminals, before_chats) = (pause_start(TERMINALS), pause_start(CHATS));
    let starting = start_host(fixture_admission());
    before_workspace.wait();

    let mut rpc = Rpc::connect(&paths.socket);
    let restoring = |rpc: &mut Rpc| {
        matches!(
            rpc.request(ClientRequest::StartupState).unwrap(),
            ServerResponse::StartupState(crate::terminal_ipc::StartupState::Restoring { .. })
        )
    };
    // Not even the saved workspace is open.
    assert!(restoring(&mut rpc));
    assert_ask_again(attach(&mut rpc, &originals[0]));

    before_workspace.resume();
    before_terminals.wait();
    assert!(restoring(&mut rpc));
    assert_ask_again(attach(&mut rpc, &originals[0]));
    assert_ask_again(rpc.request(ClientRequest::List));

    before_terminals.resume();
    before_chats.wait();
    for original in &originals {
        assert!(matches!(
            attach(&mut rpc, original).unwrap(),
            ServerResponse::Attached { terminal } if terminal.session.id == original.session.id
        ));
    }
    assert!(restoring(&mut rpc));
    // Chats are still to come, and a list can't say which.
    assert_ask_again(rpc.request(ClientRequest::List));

    before_chats.resume();
    let (host, completed, running) = starting.ready();
    let ServerResponse::Listed { terminals } = rpc.request(ClientRequest::List).unwrap() else {
        panic!("a list was asked for");
    };
    assert_eq!(terminals.len(), originals.len());
    assert!(!restoring(&mut rpc));
    let handles = originals
        .iter()
        .map(|original| same_original(&host, original))
        .collect::<Vec<_>>();
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    for (handle, pins) in handles.iter().zip(&mut pins) {
        assert!(handle.worker_joined_for_test());
        prove_foreign_reaped(&mut pins.0);
        prove_foreign_reaped(&mut pins.1);
    }
}

/// A holder that didn't answer the start still has its terminal. Whoever wants
/// that hears so rather than that it ended, and gets it once the holder answers.
#[test]
fn a_terminal_left_with_its_holder_comes_back_while_clients_are_served() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::a_terminal_left_with_its_holder_comes_back_while_clients_are_served";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 2);
    let paths = RuntimePaths::discover().unwrap();
    let silent =
        crate::pinned_process::PinnedProcess::open(originals[0].owner.holder.pid as u32).unwrap();
    assert!(silent.signal(libc::SIGSTOP).unwrap());
    let (host, completed, running) = start_host(fixture_admission()).ready();

    let mut rpc = Rpc::connect(&paths.socket);
    assert!(attach(&mut rpc, &originals[1]).is_ok());
    assert_ask_again(attach(&mut rpc, &originals[0]));
    assert_ask_again(rpc.request(ClientRequest::CloseTerminalChecked {
        terminal_id: originals[0].session.id,
        allow_active: true,
    }));
    // Nor may its pane be removed as one whose terminal is gone.
    let absent = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&originals[0].session)
        .unwrap_err();
    assert!(absent.retryable);

    assert!(silent.signal(libc::SIGCONT).unwrap());
    wait_for(|| attach(&mut rpc, &originals[0]).is_ok());
    // It can be attached to before its worker has recorded its holder.
    wait_for(|| {
        let state = host.lock().unwrap();
        let back = state.terminals.get(&originals[0].session.id);
        back.is_some_and(|record| record.handle.holder_identity().is_some())
    });
    let handles = originals
        .iter()
        .map(|original| same_original(&host, original))
        .collect::<Vec<_>>();
    // The daemon may still be settling what came back, and asks to be asked again.
    wait_for(|| match rpc.request(ClientRequest::Shutdown) {
        Ok(ServerResponse::ShutdownAccepted) => true,
        Err(error) if error.retryable => false,
        other => panic!("{other:?}"),
    });
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    for (handle, pins) in handles.iter().zip(&mut pins) {
        assert!(handle.worker_joined_for_test());
        prove_foreign_reaped(&mut pins.0);
        prove_foreign_reaped(&mut pins.1);
    }
}

/// The computer ends the daemon before it took up anything. It exits at once,
/// and the sessions go on in their helpers for the next one.
#[test]
fn a_start_told_to_end_leaves_the_sessions_it_has_not_reached() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::a_start_told_to_end_leaves_the_sessions_it_has_not_reached";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, pins) = foreign_originals(&root, NAME, 2);
    let paths = RuntimePaths::discover().unwrap();
    let before_terminals = pause_start(TERMINALS);
    let starting = start_host(fixture_admission());
    before_terminals.wait();
    // SAFETY: the daemon's own handler takes it, which only stores that it came.
    assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    wait_for(daemon::termination_requested);
    before_terminals.resume();
    let (host, completed, running) = starting.ready();
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    assert!(host.lock().unwrap().terminals.is_empty());
    prove_released(&paths);
    for original in &originals {
        assert!(original.owner.root.is_current() && original.owner.holder.is_current());
    }
    // Dropping the pins ends them.
    drop(pins);
}

/// The failure of #8777: one terminal's agent could not be moved to the new
/// daemon, and every conversation the update carried over was refused for as
/// long as that daemon ran. The terminal is adopted either way.
#[test]
fn an_adopted_terminal_whose_agent_authority_is_refused_holds_nothing() {
    const NAME: &str = "host::exit_drain_tests::startup_recovery_tests::an_adopted_terminal_whose_agent_authority_is_refused_holds_nothing";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    if let Ok(count) = std::env::var(ORIGIN) {
        origin_body(&root, count.parse().unwrap(), OriginLaunch::Python);
        return;
    }
    let (originals, mut pins) = foreign_originals(&root, NAME, 2);
    let original = &originals[0];
    // Make authority restoration fail after adoption by storing an issuing
    // capability from a different holder lineage.
    let connection = rusqlite::Connection::open(registry_path()).unwrap();
    let saved: String = connection
        .query_row(
            "SELECT source FROM agent_authorities WHERE session_id=?1",
            [original.session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let mut unrelated: HostedSession = serde_json::from_str(&saved).unwrap();
    let HostedSession::Terminal(TerminalSession {
        continuity: TerminalContinuity::Live {
            host_incarnation, ..
        },
        ..
    }) = &mut unrelated
    else {
        panic!("the original terminal must have live issuing authority");
    };
    *host_incarnation = HostIncarnation::new("unrelated-authority");
    let unrelated = serde_json::to_string(&unrelated).unwrap();
    replace_authority_source(&connection, original.session.id, &saved, &unrelated);
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let handles = originals
        .iter()
        .map(|original| same_original(&host, original))
        .collect::<Vec<_>>();
    assert_eq!(
        host.startup_state(),
        crate::terminal_ipc::StartupState::Ready
    );
    assert!(!host.lifecycle().holds_originals());
    let stored: String = connection
        .query_row(
            "SELECT source FROM agent_authorities WHERE session_id=?1",
            [original.session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, unrelated, "an unproved authority is left as it was");
    let mut rpc = Rpc::connect(&paths.socket);
    for original in &originals {
        let id = original.session.id;
        assert!(matches!(
            rpc.request(ClientRequest::Attach {
                terminal_id: id,
                after_generation: 0,
                after_event_sequence: 0,
            })
            .unwrap(),
            ServerResponse::Attached { terminal } if terminal.session.id == id
        ));
        rpc.request(ClientRequest::Input {
            terminal_id: id,
            bytes: b"typed".to_vec(),
        })
        .unwrap();
        assert!(matches!(
            rpc.request(ClientRequest::CloseTerminalChecked {
                terminal_id: id,
                allow_active: true,
            })
            .unwrap(),
            ServerResponse::TerminalCloseChecked {
                outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
                ..
            }
        ));
    }
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    for handle in &handles {
        assert!(handle.worker_joined_for_test());
    }
    for pin in &mut pins {
        prove_foreign_reaped(&mut pin.0);
        prove_foreign_reaped(&mut pin.1);
    }
    prove_released(&paths);
}
