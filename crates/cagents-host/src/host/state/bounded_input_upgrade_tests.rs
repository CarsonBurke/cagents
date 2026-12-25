//! Real HOST admission and stable-input-cut regressions. Private children retain
//! opaque inherited delegation. Only the private HOST fixture client is exercised; no provider runs.
use super::*;
use crate::{
    daemon::holder_registry::Record,
    host::fixture_test,
    model::{HostIncarnation, HostSessionId},
    process::CommandSpec,
    terminal::PasteOrigin,
    terminal_ipc::{ClientRequest, ServerResponse, TerminalCloseResult},
    upgrade::handoff::{Phase, Store},
};

const FIXTURE: &str = "CAGENTS_INPUT_UPGRADE_FIXTURE";
const FIXTURE_TEST: &str = "CAGENTS_INPUT_UPGRADE_TEST";
const FIXTURE_SCOPE: &str = "CAGENTS_INPUT_UPGRADE_SCOPE";

fn isolated(name: &str) -> bool {
    if let Some(root) = std::env::var_os(FIXTURE) {
        assert_eq!(std::env::var(FIXTURE_TEST).as_deref(), Ok(name));
        let expected = match std::env::var(FIXTURE_SCOPE).as_deref() {
            Ok("present") => true,
            Ok("absent") => false,
            _ => panic!("missing inherited authority presence receipt"),
        };
        assert_eq!(
            crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default(),
            expected
        );
        assert_eq!(
            std::env::current_dir().unwrap(),
            PathBuf::from(root).canonicalize().unwrap()
        );
        return false;
    }
    let directory = fixture_test::root("ic-", &std::env::temp_dir());
    let root = directory.path().to_owned();
    let _evidence = crate::test_fixture::KeptOnFailure::new(directory);
    crate::secure_file::prepare_private_directory(&root.join("tmp")).unwrap();
    let selector = format!("host::state::bounded_input_upgrade_tests::{name}");
    let command = fixture_test::exact(
        CommandSpec::new(std::env::current_exe().unwrap()),
        &selector,
    );
    let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
    let command = fixture_test::private_paths(command, &root, &root.join("run"))
        .cwd(&root)
        .env(FIXTURE, &root)
        .env(FIXTURE_TEST, name)
        .env(
            FIXTURE_SCOPE,
            if crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default()
            {
                "present"
            } else {
                "absent"
            },
        )
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .timeout(Duration::from_secs(120));
    let output = fixture_test::run_logged(&command, &root, "test.stdout", "test.stderr");
    if !output.passed() {
        eprintln!("private HOST input child evidence: {}", root.display());
    }
    output.assert_passed(&command);
    true
}

// Capabilities are opened for recorded original processes, then their complete
// process epochs are rechecked. Normal success disarms only after actual exit.
struct OriginalProcesses {
    pins: Vec<crate::daemon::PinnedProcess>,
    armed: bool,
}
impl OriginalProcesses {
    fn pin(record: &Record) -> Self {
        let mut pins = Self {
            pins: Vec::new(),
            armed: true,
        };
        for process in [&record.root, &record.holder] {
            pins.pins.push(
                u32::try_from(process.pid)
                    .ok()
                    .and_then(|pid| crate::daemon::PinnedProcess::open(pid).ok())
                    .expect("cannot pin original fixture process"),
            );
            assert!(
                process.is_current(),
                "fixture epoch changed during capability capture"
            );
        }
        pins
    }
    fn settle(&mut self) {
        crate::test_timing::eventually("the original root and holder's exit", || {
            self.pins.iter().all(|pin| pin.exited().unwrap())
        });
        self.armed = false;
    }

    fn confirm_closed(&mut self) {
        assert!(
            self.pins.iter().all(|pin| pin.exited().unwrap()),
            "a successful public Close proves exit of the original root and holder"
        );
        self.armed = false;
    }
}
impl Drop for OriginalProcesses {
    fn drop(&mut self) {
        if self.armed {
            for pin in &self.pins {
                if !pin.exited().unwrap_or(true) {
                    // Failure-only cleanup for the original pinned fixture.
                    let _ = pin.signal(libc::SIGCONT);
                    let _ = pin.signal(libc::SIGKILL);
                }
            }
        }
    }
}
fn proof(name: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(name),
        host_incarnation: HostIncarnation::new("original"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    }
}
fn host(proof: HostSessionProof) -> SharedHost {
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.register_client(0);
    Arc::new(HostLock::new(state))
}
fn source(root: &std::path::Path, script: &str) -> TerminalSession {
    let recipe = crate::model::LaunchRecipe {
        program: "/usr/bin/python3".into(),
        arguments: vec!["-u".into(), "-c".into(), script.into()],
        working_directory: root.to_owned(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    }
}
fn spawn(host: &SharedHost, source: &TerminalSession) -> TerminalHandle {
    spawn_terminal(host, 0, source.clone(), TerminalSpawnOptions::default()).unwrap();
    host.lock().unwrap().attach(0, source.id).unwrap();
    host.lock().unwrap().terminals[&source.id].handle.clone()
}
#[track_caller]
fn wait_file(path: &std::path::Path) {
    crate::test_timing::eventually(&format!("child marker {}", path.display()), || {
        path.exists()
    });
}
/// Waits for the child's output to reach the parsed grid. Startup and
/// parsing are not what these tests bound, so a loaded host only waits longer.
#[track_caller]
fn wait_text(handle: &TerminalHandle, expected: &str) {
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    loop {
        let snapshot = handle.snapshot();
        handle.acknowledge_redraw(snapshot.generation);
        let text = snapshot
            .lines
            .iter()
            .map(|line| {
                line.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "missing actual parsed child output {expected:?}: {text}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}
// Exact query is emitted only after a private file gate. The child itself
// records emission and consumes the real PTY reply; no synthetic event/frame.
const QUERY_CHILD: &str = r#"
import os, pathlib, time, tty
tty.setraw(0)
with open('launches', 'a') as f: f.write('launch\n')
os.write(1, b'STABLE_INPUT_READY\x1b[H')
while not pathlib.Path('query-gate').exists(): time.sleep(.005)
os.write(1, b'\x1b[6n')
pathlib.Path('query-emitted').write_bytes(b'emitted')
reply = bytearray()
while not reply.endswith(b'R'):
    reply.extend(os.read(0, 64))
pathlib.Path('reply-received.tmp').write_bytes(reply)
os.replace('reply-received.tmp', 'reply-received')
os.write(1, b'REPLY_CONSUMED')
while True: time.sleep(1)
"#;

#[test]
fn host_paste_reports_retryable_queue_full_without_losing_interrupt_or_child_output() {
    if isolated("host_paste_reports_retryable_queue_full_without_losing_interrupt_or_child_output")
    {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = proof("input-queue-full");
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = host(proof);
    let source = source(
        &root,
        r#"
import os, pathlib, signal, time, tty
tty.setraw(0)
def stop(sig, frame):
    os.write(1, b'HOST_INTERRUPTED')
    raise SystemExit(0)
signal.signal(signal.SIGINT, stop)
# ISIG is needed for the actual raw Input([3]) priority interrupt.
import termios
attrs=termios.tcgetattr(0); attrs[3] |= termios.ISIG; termios.tcsetattr(0, termios.TCSANOW, attrs)
os.write(1, b'HOST_READY\r\n')
while True:
    if pathlib.Path('output-gate').exists(): os.write(1, b'HOST_POST_PASTE_OUTPUT\r\n')
    time.sleep(.05)
"#,
    );
    let handle = spawn(&host, &source);
    let owner = handle.holder_identity().unwrap().clone();
    let mut roots = OriginalProcesses::pin(&owner);
    wait_text(&handle, "HOST_READY");
    let mut accepted = 0;
    let mut full = 0;
    for _ in 0..3 {
        match super::super::client::process_request(
            &host,
            0,
            ClientRequest::Paste {
                terminal_id: source.id,
                text: "x".repeat(1024 * 1024),
                origin: PasteOrigin::Clipboard,
            },
        ) {
            Ok((ServerResponse::Accepted, events, close)) => {
                assert!(events.is_empty());
                assert!(!close);
                accepted += 1;
            }
            Err(error) => {
                assert_eq!(error.code, ProtocolErrorCode::QueueFull);
                assert!(error.retryable);
                assert_eq!(error.message, "the terminal command queue is full");
                full += 1;
            }
            Ok(other) => panic!("unexpected actual HOST paste response: {other:?}"),
        }
    }
    assert!(accepted >= 1, "reject-all is not backpressure");
    assert!(
        full >= 1,
        "actual HOST must expose Full rather than silently accept/drop"
    );
    fs::write(root.join("output-gate"), b"emit").unwrap();
    wait_text(&handle, "HOST_POST_PASTE_OUTPUT");
    let (reply, _, _) = super::super::client::process_request(
        &host,
        0,
        ClientRequest::Input {
            terminal_id: source.id,
            bytes: vec![3],
        },
    )
    .unwrap();
    assert!(matches!(reply, ServerResponse::Accepted));
    wait_text(&handle, "HOST_INTERRUPTED");
    handle.shutdown().unwrap();
    assert!(handle.worker_joined_for_test());
    roots.settle();
}

#[test]
fn exact_input_guard_rollback_restarts_reader_and_old_token_cannot_cancel_new_cut() {
    if isolated("exact_input_guard_rollback_restarts_reader_and_old_token_cannot_cancel_new_cut") {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = proof("input-guard-rollback");
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = host(proof);
    let source = source(&root, QUERY_CHILD);
    let handle = spawn(&host, &source);
    let owner = handle.holder_identity().unwrap().clone();
    let mut roots = OriginalProcesses::pin(&owner);
    wait_text(&handle, "STABLE_INPUT_READY");
    let first = PreparedTerminalInput::prepare(handle.clone()).unwrap();
    let old_token = first.token.clone();
    drop(first); // Guard waits for actual reader restart acknowledgement.
    let second = PreparedTerminalInput::prepare(handle.clone()).unwrap();
    assert!(!Arc::ptr_eq(&old_token, &second.token));
    handle.cancel_input_handoff(&old_token);
    fs::write(root.join("query-gate"), b"query").unwrap();
    wait_file(&root.join("query-emitted"));
    // Query cannot be consumed during this still-active cut. Observe the
    // entire finite interval, rather than infer success from input rejection.
    let until = Instant::now() + Duration::from_millis(100);
    while Instant::now() < until {
        assert!(second.token.load(Ordering::Acquire));
        assert!(matches!(
            second.resumed.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        assert!(!root.join("reply-received").exists());
        thread::sleep(Duration::from_millis(5));
    }
    drop(second);
    wait_file(&root.join("reply-received"));
    assert_eq!(fs::read(root.join("reply-received")).unwrap(), b"\x1b[1;1R");
    wait_text(&handle, "REPLY_CONSUMED");
    assert_eq!(handle.close_checked(true), TerminalCloseResult::Closed);
    roots.settle();
}

#[test]
fn late_child_reply_survives_committed_carry_and_final_save_failures_without_recipe_restart() {
    if isolated(
        "late_child_reply_survives_committed_carry_and_final_save_failures_without_recipe_restart",
    ) {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let mut proof = proof("input-upgrade-custody");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    for (index, fault) in ["carry", "save", "none"].into_iter().enumerate() {
        let case = root.join(format!("case-{index}"));
        fs::create_dir(&case).unwrap();
        let original = host(proof.clone());
        let source = source(&case, QUERY_CHILD);
        let handle = spawn(&original, &source);
        let owner = handle.holder_identity().unwrap().clone();
        let mut roots = OriginalProcesses::pin(&owner);
        wait_text(&handle, "STABLE_INPUT_READY");
        let checkpoint = Store::discover().unwrap().path.parent().unwrap().to_owned();
        let holders = holder_directory().unwrap();
        let capability = || {
            original
                .lock()
                .unwrap()
                .shutdown_preflight(Instant::now())
                .unwrap()
                .capability
        };
        // This early filesystem refusal happens before any reader cut.
        let occupied = case.join("occupied-holder-directory");
        fs::write(&occupied, b"occupied").unwrap();
        let refusal = prepare_upgrade_with_carry_policy(
            &original,
            capability(),
            false,
            Some(&occupied),
            true,
            || Store::open(&checkpoint),
        )
        .unwrap_err();
        assert!(refusal.message.contains("not committed"));
        assert!(!original.lock().unwrap().shutting_down());
        assert!(owner.root.is_current());
        // Discovery is reached only AFTER the real carried reader is cut.
        // Its injected failure must drop the host-owned exact guard and wait
        // for rollback; a fresh cut then proves admission was actually reopened.
        let mut reached_after_cut = false;
        let refusal = prepare_upgrade_with_carry_policy(
            &original,
            capability(),
            false,
            Some(&holders),
            true,
            || {
                reached_after_cut = true;
                Err("injected checkpoint discovery failure after reader cut".into())
            },
        )
        .unwrap_err();
        assert!(reached_after_cut);
        assert!(
            refusal
                .message
                .contains("injected checkpoint discovery failure after reader cut")
        );
        assert!(!original.lock().unwrap().shutting_down());
        assert!(!original.lock().unwrap().has_committed_upgrade());
        let rollback_probe = PreparedTerminalInput::prepare(handle.clone()).unwrap();
        drop(rollback_probe);
        assert!(owner.root.is_current());
        assert!(owner.holder.is_current());
        prepare_upgrade_with_carry_policy(
            &original,
            capability(),
            false,
            Some(&holders),
            true,
            || Store::open(&checkpoint),
        )
        .unwrap();
        {
            let state = original.lock().unwrap();
            let cuts = &state.upgrade.as_ref().unwrap().prepared_input;
            assert_eq!(cuts.len(), 1);
            assert!(cuts[0].token.load(Ordering::Acquire));
        }
        let store = Store::open(&checkpoint).unwrap();
        let prepared = store.load().unwrap().unwrap();
        assert!(prepared.terminals.is_empty());
        assert_eq!(prepared.carried.len(), 1);
        assert!(prepared.preserve_carried);
        let encoded: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(encoded["version"], 4);
        fs::write(case.join("query-gate"), b"query").unwrap();
        wait_file(&case.join("query-emitted"));
        assert!(
            !case.join("reply-received").exists(),
            "post-cut query was consumed by old reader"
        );
        if fault == "carry" {
            original.lock().unwrap().upgrade.as_mut().unwrap().holders =
                Some(case.join("wrong-holder-directory"));
        } else if fault == "save" {
            fs::rename(&store.path, checkpoint.join("prepared-backup.json")).unwrap();
            fs::create_dir(&store.path).unwrap();
        }
        let (ordinary, _) = original.lock().unwrap().graceful_shutdown();
        let outcome = super::super::finish_chat_shutdown(&original);
        assert_eq!(outcome.is_err(), fault != "none", "{outcome:?}");
        // Exercise the ordinary outer shutdown tail after the actual preserve
        // path, including its committed failure cases; it must not kill owner.
        for terminal in ordinary {
            let _ = terminal.shutdown();
        }
        assert!(owner.root.is_current(), "{fault}: continuing root lost");
        assert!(owner.holder.is_current());
        if fault == "save" {
            let retained: crate::upgrade::handoff::Checkpoint =
                serde_json::from_slice(&fs::read(checkpoint.join("prepared-backup.json")).unwrap())
                    .unwrap();
            assert!(retained.terminals.is_empty());
            assert!(retained.preserve_carried);
            fs::remove_dir(&store.path).unwrap();
            fs::rename(checkpoint.join("prepared-backup.json"), &store.path).unwrap();
        } else {
            let retained = store.load().unwrap().unwrap();
            assert!(retained.terminals.is_empty());
            assert_eq!(
                retained.phase,
                if fault == "none" {
                    Phase::Ready
                } else {
                    Phase::Prepared
                }
            );
        }
        drop(original);
        drop(lease.take());
        proof.host_incarnation = HostIncarnation::new(format!("successor-{index}"));
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let mut next = HostState::new(proof.clone());
        next.enable_holder_recovery();
        next.install_model(
            crate::host::model::Registry::at(&case.join("registry.sqlite3")).unwrap(),
        );
        let successor = Arc::new(HostLock::new(next));
        restore_upgrade(&successor).unwrap();
        restore_orphaned_holders(&successor).unwrap();
        let adopted = successor.lock().unwrap().terminals[&source.id]
            .handle
            .clone();
        assert_eq!(adopted.holder_identity(), Some(&owner));
        wait_file(&case.join("reply-received"));
        // Without Linux's crash history, an unplanned adoption writes its
        // lost-output notice on line 1 (with `\r\n`), leaving the cursor on row 2.
        let expected_reply: &[u8] = if fault != "none" && !cfg!(target_os = "linux") {
            b"\x1b[2;1R"
        } else {
            b"\x1b[1;1R"
        };
        assert_eq!(
            fs::read(case.join("reply-received")).unwrap(),
            expected_reply
        );
        // Restoration detaches its internal subscriber and keeps parsing while
        // hidden. Reattach and reveal through HOST before asking for a rendered
        // grid; reading the cached snapshot alone does not request a capture.
        assert!(!successor.presentation().attached(0, source.id));
        let (response, _, _) = super::super::client::process_request(
            &successor,
            0,
            ClientRequest::Attach {
                terminal_id: source.id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
        assert!(matches!(response, ServerResponse::Attached { terminal }
                if terminal.session.id == source.id && terminal.session.launch == source.launch));
        let (response, _, _) = super::super::client::process_request(
            &successor,
            0,
            ClientRequest::SetVisibility {
                terminal_id: source.id,
                visibility: crate::terminal_ipc::TerminalVisibility::Visible,
            },
        )
        .unwrap();
        assert!(matches!(response, ServerResponse::Accepted));
        wait_text(&adopted, "REPLY_CONSUMED");
        assert_eq!(
            fs::read_to_string(case.join("launches")).unwrap(),
            "launch\n",
            "recipe executed twice"
        );
        assert_eq!(adopted.close_checked(true), TerminalCloseResult::Closed);
        roots.settle();
        // A later missing owner is never permission to execute the recipe.
        store.save(&prepared).unwrap();
        let missing = Arc::new(HostLock::new(HostState::new(proof.clone())));
        let refusal = restore_upgrade(&missing).unwrap_err();
        assert!(refusal.contains("no recipe restart was authorized"));
        assert!(missing.lock().unwrap().terminals.is_empty());
        assert_eq!(
            fs::read_to_string(case.join("launches")).unwrap(),
            "launch\n"
        );
        store.remove().unwrap();
    }
}

/// Admission reads only what the request is, never this capability.
fn prepare_request(proof: &HostSessionProof) -> ClientRequest {
    ClientRequest::PrepareUpgrade {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: proof.clone(),
            token: String::new(),
            inventory_generation: 0,
            live_terminals: 0,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: 0,
        },
        relaunch_agents: false,
    }
}

#[test]
fn restore_keeps_partial_originals_and_raw_prefix_reachable_after_commit_or_store_failure() {
    const NAME: &str =
        "restore_keeps_partial_originals_and_raw_prefix_reachable_after_commit_or_store_failure";
    if isolated(NAME) {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    for (index, fault) in ["commit", "store", "none"].into_iter().enumerate() {
        let case = root.join(format!("startup-{index}"));
        fs::create_dir(&case).unwrap();
        let mut proof = proof(&format!("retained-startup-{index}"));
        let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let original = host(proof.clone());
        let mut sources = Vec::new();
        for number in 0..2 {
            let cwd = case.join(format!("original-{number}"));
            fs::create_dir(&cwd).unwrap();
            let session = source(&cwd, QUERY_CHILD);
            let handle = spawn(&original, &session);
            wait_text(&handle, "STABLE_INPUT_READY");
            sources.push((session, handle));
        }
        // The checkpoint uses this exact ID order; the second failure cannot
        // accidentally become a first-owner failure on a random UUID order.
        sources.sort_by_key(|(session, _)| session.id);
        let owners = sources
            .iter()
            .map(|(_, handle)| handle.holder_identity().unwrap().clone())
            .collect::<Vec<_>>();
        let mut roots = owners
            .iter()
            .map(OriginalProcesses::pin)
            .collect::<Vec<_>>();
        let checkpoint_directory = Store::discover().unwrap().path.parent().unwrap().to_owned();
        let holders = holder_directory().unwrap();
        let capability = original
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        prepare_upgrade_with_carry_policy(
            &original,
            capability,
            false,
            Some(&holders),
            true,
            || Store::open(&checkpoint_directory),
        )
        .unwrap();
        let store = Store::open(&checkpoint_directory).unwrap();
        for (source, _) in &sources {
            fs::write(source.launch.working_directory.join("query-gate"), b"emit").unwrap();
            wait_file(&source.launch.working_directory.join("query-emitted"));
            assert!(
                !source
                    .launch
                    .working_directory
                    .join("reply-received")
                    .exists()
            );
        }
        let (old_handles, _) = original.lock().unwrap().graceful_shutdown();
        super::super::finish_chat_shutdown(&original).unwrap();
        for handle in old_handles {
            handle.shutdown().unwrap();
        }
        assert_eq!(store.load().unwrap().unwrap().phase, Phase::Ready);
        drop(original);
        drop(lease.take());
        proof.host_incarnation = HostIncarnation::new(format!("retained-successor-{index}"));
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let successor = host(proof.clone());
        {
            let mut state = successor.lock().unwrap();
            state.install_model(
                crate::host::model::Registry::at(&case.join("registry.sqlite3")).unwrap(),
            );
            if fault == "commit" {
                state.test_fail_startup_commit = Some(sources[1].0.id);
            }
            if fault == "store" {
                state.test_checkpoint_failure_at = Some((sources[1].0.id, store.path.clone()));
            }
        }
        let result = restore_upgrade(&successor);
        // Only a restore that cannot finish fails; one original whose commit is
        // unknown is held by itself.
        assert_eq!(result.is_err(), fault == "store", "{fault}: {result:?}");
        let handles = {
            let state = successor.lock().unwrap();
            assert_eq!(
                state.terminals.len(),
                2,
                "both actual originals require independently retained parent records"
            );
            sources
                .iter()
                .map(|(source, _)| state.terminals[&source.id].handle.clone())
                .collect::<Vec<_>>()
        };
        for ((source, handle), owner) in sources
            .iter()
            .map(|(source, _)| source)
            .zip(handles.iter())
            .zip(owners.iter())
        {
            assert_eq!(handle.holder_identity(), Some(owner));
            assert!(owner.root.is_current());
            assert!(owner.holder.is_current());
            assert_eq!(
                fs::read_to_string(source.launch.working_directory.join("launches")).unwrap(),
                "launch\n"
            );
        }
        if fault == "commit" {
            assert!(!handles[0].startup_unresolved());
            assert!(handles[1].startup_unresolved());
            let (_, pending, cleanup) = handles[1].retained_startup_state_for_test();
            assert!(pending && !cleanup);
            assert_eq!(handles[1].retained_startup_bytes_for_test(), b"\x1b[6n");
            assert!(
                !sources[1]
                    .0
                    .launch
                    .working_directory
                    .join("reply-received")
                    .exists()
            );
        }
        for (position, (source, _)) in sources.iter().enumerate() {
            if fault == "commit" && position == 1 {
                continue;
            }
            wait_file(&source.launch.working_directory.join("reply-received"));
            assert_eq!(
                fs::read(source.launch.working_directory.join("reply-received")).unwrap(),
                b"\x1b[1;1R"
            );
        }
        if fault == "commit" {
            use super::super::recovery_admission::admit;
            {
                let state = successor.lock().unwrap();
                assert_eq!(state.startup_recovery(), None);
                assert_eq!(state.original_hold(sources[0].0.id), None);
                assert!(state.original_hold(sources[1].0.id).is_some());
            }
            assert_eq!(
                successor.startup_state(),
                crate::terminal_ipc::StartupState::Ready
            );
            assert!(store.load().unwrap().is_none(), "the update is finished");
            let input = |terminal_id| ClientRequest::Input {
                terminal_id,
                bytes: b"typed".to_vec(),
            };
            admit(&successor, &input(sources[0].0.id)).unwrap();
            for request in [
                input(sources[1].0.id),
                ClientRequest::Spawn {
                    session: sources[1].0.clone(),
                    options: TerminalSpawnOptions::default(),
                },
                ClientRequest::Shutdown,
                prepare_request(&proof),
            ] {
                let refusal = admit(&successor, &request).unwrap_err();
                assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
                assert!(!refusal.retryable);
                assert!(
                    refusal.message.contains(&sources[1].0.id.to_string()),
                    "{refusal:?}"
                );
            }
            successor.lock().unwrap().request_shutdown();
            assert!(!successor.lock().unwrap().is_shutting_down());
            assert!(successor.lock().unwrap().graceful_shutdown().0.is_empty());
            assert!(owners.iter().all(|owner| owner.root.is_current()));
            assert_eq!(handles[1].retained_startup_bytes_for_test(), b"\x1b[6n");
        }
        if fault == "store" {
            assert_eq!(
                successor
                    .lock()
                    .unwrap()
                    .retained_startup_checkpoint
                    .as_ref()
                    .unwrap()
                    .phase,
                Phase::Restoring
            );
            let (response, _, _) =
                super::super::client::process_request(&successor, 0, ClientRequest::List).unwrap();
            let ServerResponse::Listed { terminals } = response else {
                panic!("existing List must remain reachable");
            };
            assert_eq!(terminals.len(), 2);
            for request in [
                ClientRequest::Input {
                    terminal_id: sources[0].0.id,
                    bytes: b"not admitted".to_vec(),
                },
                ClientRequest::Resume {
                    terminal_id: sources[1].0.id,
                    visible: true,
                },
                ClientRequest::Shutdown,
                // A fresh, independent terminal is admitted during a retained
                // recovery (#3111); one reusing an original's identity is not.
                ClientRequest::Spawn {
                    session: sources[0].0.clone(),
                    options: TerminalSpawnOptions::default(),
                },
            ] {
                let error =
                    super::super::client::process_request(&successor, 0, request).unwrap_err();
                assert_eq!(error.code, ProtocolErrorCode::StartupRecoveryHeld);
                assert!(error.message.contains("Startup recovery"));
            }
            successor.lock().unwrap().request_shutdown();
            assert!(!successor.lock().unwrap().is_shutting_down());
            assert!(successor.lock().unwrap().graceful_shutdown().0.is_empty());
            assert!(owners.iter().all(|owner| owner.root.is_current()));
            assert!(
                store.load().is_err(),
                "real checkpoint path failure must be observable"
            );
            let preserved: crate::upgrade::handoff::Checkpoint = serde_json::from_slice(
                &fs::read(store.path.with_extension("before-failure.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(preserved.phase, Phase::Restoring);
            assert_eq!(preserved.carried.len(), 2);
        }
        // Existing public checked Close, not ordinary Stop or a new recovery
        // wire operation, deliberately authorizes each original destruction.
        for (((source, _), handle), original) in sources.iter().zip(&handles).zip(&mut roots) {
            // Successful lineage restoration detaches execution client zero.
            // Reattach through the real public route before its checked Close;
            // the unresolved original is already attached and stays parked.
            if !successor.presentation().attached(0, source.id) {
                let (response, _, _) = super::super::client::process_request(
                    &successor,
                    0,
                    ClientRequest::Attach {
                        terminal_id: source.id,
                        after_generation: 0,
                        after_event_sequence: 0,
                    },
                )
                .unwrap();
                assert!(
                    matches!(response, ServerResponse::Attached { terminal } if terminal.session.id == source.id)
                );
            }
            let (response, _, _) = super::super::client::process_request(
                &successor,
                0,
                ClientRequest::CloseTerminalChecked {
                    terminal_id: source.id,
                    allow_active: true,
                },
            )
            .unwrap();
            assert!(matches!(
                response,
                ServerResponse::TerminalCloseChecked {
                    outcome: TerminalCloseResult::Closed,
                    ..
                }
            ));
            assert!(handle.worker_joined_for_test());
            original.confirm_closed();
        }
        for owner in &owners {
            assert!(
                !crate::daemon::holder_registry::retirement_pending(owner).unwrap(),
                "exact original holder discovery must be retired after proved Close"
            );
        }
        assert!(!successor.lock().unwrap().recovery_owns_work());
        if fault == "commit" {
            // Its Close ends the hold: this daemon can be updated again.
            assert!(!successor.lifecycle().holds_originals());
            super::super::recovery_admission::admit(&successor, &prepare_request(&proof)).unwrap();
        }
        successor.lock().unwrap().request_shutdown();
        assert!(successor.lock().unwrap().is_shutting_down());
        if fault == "store" {
            fs::remove_dir(&store.path).unwrap();
            fs::rename(
                store.path.with_extension("before-failure.json"),
                &store.path,
            )
            .unwrap();
            store.remove().unwrap();
        }
        drop(successor);
        drop(lease.take());
    }
}

/// Damages the published layout, so every source publication refuses.
/// Returns what [`repair_authorities`] needs.
fn damage_authorities(fault: &rusqlite::Connection) -> String {
    let sql = authorities_sql(fault);
    fault
        .execute_batch("ALTER TABLE agent_authorities RENAME TO unavailable_agent_authorities")
        .unwrap();
    sql
}

fn authorities_sql(fault: &rusqlite::Connection) -> String {
    fault
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='agent_authorities'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn repair_authorities(fault: &mut rusqlite::Connection, authority_sql: &str) {
    // Renaming back quotes the table name in sqlite_schema.
    // Recreate its exact original DDL and preserve every
    // actual row instead; published-layout admission remains
    // strict throughout.
    let repair = fault
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    repair.execute_batch(authority_sql).unwrap();
    repair
        .execute_batch(
            "INSERT INTO agent_authorities(token, session_id, source)
             SELECT token, session_id, source FROM unavailable_agent_authorities",
        )
        .unwrap();
    let rows_preserved: bool = repair
        .query_row(
            "SELECT NOT EXISTS(
                SELECT token, session_id, source FROM unavailable_agent_authorities
                EXCEPT SELECT token, session_id, source FROM agent_authorities
             ) AND (SELECT count(*) FROM agent_authorities) =
                   (SELECT count(*) FROM unavailable_agent_authorities)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        rows_preserved,
        "repair must preserve every actual authority row"
    );
    repair
        .execute_batch("DROP TABLE unavailable_agent_authorities")
        .unwrap();
    repair.commit().unwrap();
    assert_eq!(authorities_sql(fault), authority_sql);
}

/// A Registry failure met by orphan restoration after the holder committed and
/// its reader activated. Each fault is real persisted state, not an injected
/// result or a synthetic source DTO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrphanRegistryFault {
    None,
    /// The published layout is damaged, so the adopted source's publication
    /// refuses before authority restoration runs.
    DamagedLayout,
    /// The layout is intact and publication commits, but this terminal's
    /// stored authority row cannot be read back.
    UnreadableAuthority,
}

#[test]
fn orphan_registry_failure_holds_only_an_unpublished_original_until_explicit_close() {
    const NAME: &str =
        "orphan_registry_failure_holds_only_an_unpublished_original_until_explicit_close";
    if isolated(NAME) {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    for (index, registry_fault) in [
        OrphanRegistryFault::DamagedLayout,
        OrphanRegistryFault::UnreadableAuthority,
        OrphanRegistryFault::None,
    ]
    .into_iter()
    .enumerate()
    {
        let faulted = registry_fault != OrphanRegistryFault::None;
        // A published original is this daemon's whatever becomes of its agent.
        let held = registry_fault == OrphanRegistryFault::DamagedLayout;
        let case = root.join(format!("orphan-registry-{index}"));
        fs::create_dir(&case).unwrap();
        let mut proof = proof(&format!("orphan-registry-{index}"));
        let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let original = host(proof.clone());
        let source = source(&case, QUERY_CHILD);
        let handle = spawn(&original, &source);
        wait_text(&handle, "STABLE_INPUT_READY");
        let owner = handle.holder_identity().unwrap().clone();
        let mut processes = OriginalProcesses::pin(&owner);
        let directory = holder_directory().unwrap();
        let socket = crate::terminal::holder::socket(&directory, source.id);
        handle.carry(socket).unwrap();
        fs::write(case.join("query-gate"), b"emit").unwrap();
        wait_file(&case.join("query-emitted"));
        assert!(!case.join("reply-received").exists());
        drop(lease.take());
        proof.host_incarnation = HostIncarnation::new(format!("orphan-successor-{index}"));
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let successor = host(proof.clone());
        let registry_path = case.join("registry.sqlite3");
        successor
            .lock()
            .unwrap()
            .install_model(crate::host::model::Registry::at(&registry_path).unwrap());
        let mut fault = rusqlite::Connection::open(&registry_path).unwrap();
        let mut authority_sql = String::new();
        match registry_fault {
            OrphanRegistryFault::None => {}
            OrphanRegistryFault::DamagedLayout => authority_sql = damage_authorities(&fault),
            OrphanRegistryFault::UnreadableAuthority => {
                fault
                    .execute(
                        "INSERT INTO agent_authorities(token, session_id, source)
                         VALUES ('orphan-registry-fault', ?1, 'not a hosted session')",
                        [source.id.to_string()],
                    )
                    .unwrap();
            }
        }
        restore_orphaned_holders(&successor).unwrap();
        let adopted = {
            let state = successor.lock().unwrap();
            assert_eq!(state.terminals.len(), 1);
            assert_eq!(state.startup_recovery(), None);
            assert_eq!(state.original_hold(source.id).is_some(), held);
            // Whether publication refused or committed, the kept original
            // resolves by the previous daemon's source.
            let record = &state.terminals[&source.id];
            assert_eq!(
                record.upgrade_sources.last().map(|s| s.id),
                Some(source.id),
                "{registry_fault:?}"
            );
            record.handle.clone()
        };
        assert_eq!(adopted.holder_identity(), Some(&owner));
        assert!(owner.root.is_current() && owner.holder.is_current());
        assert!(
            !adopted.startup_unresolved(),
            "this original's reader already activated successfully before the metadata failure"
        );
        wait_file(&case.join("reply-received"));
        assert_eq!(fs::read(case.join("reply-received")).unwrap(), b"\x1b[1;1R");
        assert_eq!(
            fs::read_to_string(case.join("launches")).unwrap(),
            "launch\n"
        );
        if faulted {
            assert_eq!(
                successor.startup_state(),
                crate::terminal_ipc::StartupState::Ready
            );
            let (response, _, _) =
                super::super::client::process_request(&successor, 0, ClientRequest::List).unwrap();
            assert!(
                matches!(response, ServerResponse::Listed { terminals } if terminals.len() == 1)
            );
            if held {
                for request in [
                    ClientRequest::Input {
                        terminal_id: source.id,
                        bytes: b"must not execute".to_vec(),
                    },
                    ClientRequest::Resume {
                        terminal_id: source.id,
                        visible: true,
                    },
                    ClientRequest::Shutdown,
                ] {
                    let error =
                        super::super::client::process_request(&successor, 0, request).unwrap_err();
                    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
                    assert!(
                        error
                            .message
                            .contains("layout does not match published schema"),
                        "{error:?}"
                    );
                }
                successor.lock().unwrap().request_shutdown();
                assert!(!successor.lock().unwrap().is_shutting_down());
                assert!(successor.lock().unwrap().graceful_shutdown().0.is_empty());
            } else {
                super::super::recovery_admission::admit(
                    &successor,
                    &ClientRequest::Input {
                        terminal_id: source.id,
                        bytes: b"typed".to_vec(),
                    },
                )
                .unwrap();
            }
            assert!(owner.root.is_current() && owner.holder.is_current());
            let error = super::super::client::process_request(
                &successor,
                0,
                ClientRequest::CloseTerminalChecked {
                    terminal_id: source.id,
                    allow_active: true,
                },
            )
            .unwrap_err();
            // Orphan restoration deliberately leaves client 0 detached. Its
            // unowned Close is refused before any saved-layout query or effect.
            assert_eq!(
                error.code,
                ProtocolErrorCode::PermissionDenied,
                "{registry_fault:?}: {error:?}"
            );
            assert!(owner.root.is_current() && owner.holder.is_current());
            assert!(!adopted.worker_joined_for_test());
            match registry_fault {
                OrphanRegistryFault::DamagedLayout => {
                    assert!(
                        crate::host::model::Registry::at(&registry_path).is_err(),
                        "the damaged published layout must remain refused"
                    );
                    repair_authorities(&mut fault, &authority_sql);
                }
                OrphanRegistryFault::UnreadableAuthority => {
                    assert_eq!(
                        fault
                            .execute(
                                "DELETE FROM agent_authorities WHERE token = 'orphan-registry-fault'",
                                [],
                            )
                            .unwrap(),
                        1
                    );
                }
                OrphanRegistryFault::None => unreachable!(),
            }
            // Repairing the query does not retry adoption or clear the hold.
            assert_eq!(
                successor.lock().unwrap().original_hold(source.id).is_some(),
                held
            );
            assert_eq!(adopted.holder_identity(), Some(&owner));
        }
        let (response, _, _) = super::super::client::process_request(
            &successor,
            0,
            ClientRequest::Attach {
                terminal_id: source.id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
        assert!(
            matches!(response, ServerResponse::Attached { terminal } if terminal.session.id == source.id)
        );
        let (response, _, _) = super::super::client::process_request(
            &successor,
            0,
            ClientRequest::CloseTerminalChecked {
                terminal_id: source.id,
                allow_active: true,
            },
        )
        .unwrap();
        assert!(matches!(
            response,
            ServerResponse::TerminalCloseChecked {
                outcome: TerminalCloseResult::Closed,
                ..
            }
        ));
        assert!(adopted.worker_joined_for_test());
        processes.confirm_closed();
        assert!(!crate::daemon::holder_registry::retirement_pending(&owner).unwrap());
        assert!(!successor.lifecycle().holds_originals());
        assert!(!successor.lock().unwrap().recovery_owns_work());
        successor.lock().unwrap().request_shutdown();
        assert!(successor.lock().unwrap().is_shutting_down());
        drop(successor);
        drop(original);
        drop(handle);
        drop(lease.take());
    }
}

/// Its holder keeps an exited terminal's result, so its adoption can fail to
/// publish like a live one's. It has no work left to protect, but it still has
/// to be closed, and startup must not wait for that.
#[test]
fn an_exited_original_whose_publication_fails_is_held_like_a_live_one() {
    const NAME: &str = "an_exited_original_whose_publication_fails_is_held_like_a_live_one";
    if isolated(NAME) {
        return;
    }
    const EXITING_CHILD: &str = r#"
import os, pathlib, time
os.write(1, b'STABLE_INPUT_READY')
while not pathlib.Path('exit-gate').exists(): time.sleep(.005)
"#;
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let mut proof = proof("exited-original");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    let original = host(proof.clone());
    let directory = holder_directory().unwrap();
    // The exited one is met first or last; neither order may stop the other.
    let mut originals = Vec::new();
    for (name, script) in [
        ("exits", EXITING_CHILD),
        ("live", QUERY_CHILD),
        ("exits-too", EXITING_CHILD),
    ] {
        let case = root.join(name);
        fs::create_dir(&case).unwrap();
        let source = source(&case, script);
        let handle = spawn(&original, &source);
        wait_text(&handle, "STABLE_INPUT_READY");
        let owner = handle.holder_identity().unwrap().clone();
        let processes = OriginalProcesses::pin(&owner);
        handle
            .carry(crate::terminal::holder::socket(&directory, source.id))
            .unwrap();
        let exits = script == EXITING_CHILD;
        if exits {
            fs::write(case.join("exit-gate"), b"exit").unwrap();
            crate::test_timing::eventually("the carried program's exit", || {
                !owner.root.is_current()
            });
        }
        originals.push((source.id, owner, processes, exits));
    }
    drop(lease.take());

    proof.host_incarnation = HostIncarnation::new("exited-original-successor");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    let successor = host(proof);
    let registry_path = root.join("registry.sqlite3");
    successor
        .lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&registry_path).unwrap());
    let mut fault = rusqlite::Connection::open(&registry_path).unwrap();
    let authority_sql = damage_authorities(&fault);
    restore_orphaned_holders(&successor).unwrap();
    for (id, owner, _, exits) in &originals {
        let handle = successor.lock().unwrap().terminals[id].handle.clone();
        assert_eq!(handle.holder_identity(), Some(owner));
        if *exits {
            crate::test_timing::eventually("the adopted result", || handle.is_completed());
        }
    }
    {
        let state = successor.lock().unwrap();
        assert_eq!(state.startup_recovery(), None);
        for (id, ..) in &originals {
            assert!(state.original_hold(*id).is_some());
        }
    }
    assert_eq!(
        successor.startup_state(),
        crate::terminal_ipc::StartupState::Ready
    );

    repair_authorities(&mut fault, &authority_sql);
    // As `cagents terminal close` ends each one.
    for (id, owner, processes, _) in &mut originals {
        // A stop waits for the last of them, which has exited, too. Refusing
        // it says how to end the hold and leaves the daemon open for that.
        let refusal = super::super::client::process_request(&successor, 0, ClientRequest::Shutdown)
            .unwrap_err();
        assert!(
            refusal.message.contains("cagents terminal close"),
            "{refusal:?}"
        );
        assert!(!successor.shutting_down());
        for request in [
            ClientRequest::Attach {
                terminal_id: *id,
                after_generation: 0,
                after_event_sequence: 0,
            },
            ClientRequest::ShutdownTerminal { terminal_id: *id },
        ] {
            super::super::client::process_request(&successor, 0, request).unwrap();
        }
        processes.confirm_closed();
        assert!(!crate::daemon::holder_registry::retirement_pending(owner).unwrap());
        assert_eq!(successor.lock().unwrap().original_hold(*id), None);
    }
    assert!(!successor.lifecycle().holds_originals());
    // This process also started the originals, and a stop waits until it has
    // reaped them.
    crate::test_timing::eventually("the stop's acceptance", || {
        super::super::client::process_request(&successor, 0, ClientRequest::Shutdown).is_ok()
    });
    successor.lock().unwrap().request_shutdown();
    assert!(successor.lock().unwrap().is_shutting_down());
    drop(successor);
    drop(original);
    drop(lease.take());
}

// Streams paced output while counting any stop/continue or resize it is
// sent, from when the test starts reviewing an update until it stops.
const STREAM_CHILD: &str = r#"
import fcntl, os, pathlib, signal, time, tty
tty.setraw(0)
fcntl.fcntl(0, fcntl.F_SETFL, fcntl.fcntl(0, fcntl.F_GETFL) | os.O_NONBLOCK)
received = open('received', 'wb', buffering=0)
def take():
    try: received.write(os.read(0, 65536))
    except BlockingIOError: pass
seen = {'cont': 0, 'winch': 0}
def counter(name):
    def count(sig, frame): seen[name] += 1
    return count
signal.signal(signal.SIGCONT, counter('cont'))
signal.signal(signal.SIGWINCH, counter('winch'))
os.write(1, b'STREAM_READY\r\n')
line = 0
while not pathlib.Path('reviewing').exists():
    os.write(1, b'line %06d\r\n' % line); line += 1; time.sleep(.002)
base = dict(seen)
first = line
worst = 0.0
last = time.monotonic()
# Each line drawn as a synchronized update, so reads of the screen wait on
# the terminal for its end, as a handoff would find them.
while not pathlib.Path('reviewed').exists():
    os.write(1, b'\x1b[?2026hline %06d\r\n' % line); line += 1; take(); time.sleep(.002)
    os.write(1, b'\x1b[?2026l')
    now = time.monotonic(); worst = max(worst, now - last); last = now
time.sleep(.05); take()
pathlib.Path('report.tmp').write_text('%d %d %d %d %f' % (
    first, line, seen['cont'] - base['cont'], seen['winch'] - base['winch'], worst))
os.replace('report.tmp', 'report')
os.write(1, b'STREAM_DONE\r\n')
while True: time.sleep(1)
"#;

/// Reviewing an update asks each terminal whether its input has settled.
/// Asking must leave the terminal exactly as it was: its program never
/// stopped, continued or resized, its output recorded byte for byte, the
/// input sent to it meanwhile read byte for byte, every read of its screen
/// answered, and neither held up.
#[test]
fn reviewing_an_update_leaves_a_streaming_terminal_untouched() {
    if isolated("reviewing_an_update_leaves_a_streaming_terminal_untouched") {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = proof("input-settling-review");
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = host(proof);
    let mut source = source(&root, STREAM_CHILD);
    source.transcript_path = Some(root.join("stream.log"));
    let handle = spawn(&host, &source);
    let owner = handle.holder_identity().unwrap().clone();
    let mut roots = OriginalProcesses::pin(&owner);
    // Shown in a window, so its screen is drawn and read as frames.
    let (response, _, _) = super::super::client::process_request(
        &host,
        0,
        ClientRequest::SetVisibility {
            terminal_id: source.id,
            visibility: crate::terminal_ipc::TerminalVisibility::Visible,
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::Accepted));
    wait_text(&handle, "STREAM_READY");
    wait_text(&handle, "line 000010");
    fs::write(root.join("reviewing"), b"").unwrap();
    let reviewing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // The longest the terminal went without taking output from its program
    // while the review looked.
    let watcher = {
        let handle = handle.clone();
        let reviewing = reviewing.clone();
        thread::spawn(move || {
            let mut worst = Duration::ZERO;
            let mut last = (handle.activity().map(|fact| fact.sequence), Instant::now());
            while reviewing.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(2));
                let sequence = handle.activity().map(|fact| fact.sequence);
                let now = Instant::now();
                if sequence != last.0 {
                    worst = worst.max(now - last.1);
                    last = (sequence, now);
                }
            }
            worst.max(last.1.elapsed())
        })
    };
    // Reads of its screen the whole time, as a window scrolled back would
    // make. A handoff fails pending ones; a review must fail none.
    let reader = {
        let handle = handle.clone();
        let reviewing = reviewing.clone();
        thread::spawn(move || {
            let mut reads = 0;
            while reviewing.load(Ordering::Acquire) {
                if let Err(error) = handle.viewport_snapshot(Some(0), Some(4), true) {
                    return Err(format!("screen read {reads} failed: {error}"));
                }
                reads += 1;
            }
            Ok(reads)
        })
    };
    let until = Instant::now() + Duration::from_millis(1500);
    let mut reviews = 0;
    let mut sent = Vec::new();
    while Instant::now() < until {
        let input = format!("typed {reviews:04};").into_bytes();
        let (reply, _, _) = super::super::client::process_request(
            &host,
            0,
            ClientRequest::Input {
                terminal_id: source.id,
                bytes: input.clone(),
            },
        )
        .unwrap();
        assert!(matches!(reply, ServerResponse::Accepted));
        sent.extend(input);
        let impact =
            super::update::inspect(&host, crate::update::impact::Policy::WhenIdle, false).unwrap();
        let row = impact
            .sessions
            .iter()
            .find(|session| session.id == source.id)
            .expect("the review lists the terminal");
        assert_eq!(
            row.disposition,
            crate::update::impact::Disposition::Continues,
            "a terminal whose program reads its input is carried, not waited for: {row:?}"
        );
        reviews += 1;
        thread::sleep(Duration::from_millis(20));
    }
    assert!(reviews >= 10, "the review looked only {reviews} times");
    reviewing.store(false, Ordering::Release);
    let taken = watcher.join().unwrap();
    let reads = reader.join().unwrap().unwrap();
    assert!(reads >= 10, "the screen was read only {reads} times");
    fs::write(root.join("reviewed"), b"").unwrap();
    wait_file(&root.join("report"));
    let report = fs::read_to_string(root.join("report")).unwrap();
    let [first, lines, continued, resized, gap] = report.split(' ').collect::<Vec<_>>()[..] else {
        panic!("unexpected child report {report:?}");
    };
    // A process family frozen for preparation is continued afterwards, and
    // its program sees that continuation.
    assert_eq!(continued, "0", "the review stopped the terminal's program");
    assert_eq!(resized, "0", "the review resized the terminal");
    let gap: f64 = gap.parse().unwrap();
    assert!(
        gap < 0.5,
        "the program was held up for {gap}s during the review"
    );
    wait_text(&handle, "STREAM_DONE");
    assert!(
        fs::read(root.join("received")).unwrap() == sent,
        "the program read different input than it was sent during the review"
    );
    assert!(
        taken < Duration::from_millis(500),
        "the terminal took no output for {taken:?} during the review"
    );
    let mut expected = b"STREAM_READY\r\n".to_vec();
    let first: u32 = first.parse().unwrap();
    for line in 0..lines.parse::<u32>().unwrap() {
        if line < first {
            expected.extend_from_slice(format!("line {line:06}\r\n").as_bytes());
        } else {
            expected
                .extend_from_slice(format!("\x1b[?2026hline {line:06}\r\n\x1b[?2026l").as_bytes());
        }
    }
    expected.extend_from_slice(b"STREAM_DONE\r\n");
    crate::test_timing::eventually("the transcript to record the whole stream", || {
        fs::read(root.join("stream.log"))
            .unwrap()
            .ends_with(b"STREAM_DONE\r\n")
    });
    // The log opens with the terminal's size, which nothing changed.
    let recorded = fs::read(root.join("stream.log")).unwrap();
    let size = recorded.iter().position(|&byte| byte == b'\x07').unwrap();
    assert!(
        recorded[size + 1..] == expected,
        "the terminal's recorded output differs from what its program wrote"
    );
    assert_eq!(handle.close_checked(true), TerminalCloseResult::Closed);
    roots.settle();
}

/// A terminal whose program has not read the input it was sent cannot be
/// checkpointed. The review says the update waits for it, a confirmed
/// update's preparation asks to be tried again rather than refuse, and both
/// go on once the program has read it, with nothing about the terminal
/// changed meanwhile.
#[test]
fn an_update_waits_for_a_terminal_program_to_read_its_input() {
    if isolated("an_update_waits_for_a_terminal_program_to_read_its_input") {
        return;
    }
    use crate::update::impact::{Disposition, Policy, SessionCause};
    let root = std::env::current_dir().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = proof("input-settling-wait");
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = host(proof);
    let source = source(
        &root,
        r#"
import os, pathlib, time, tty
tty.setraw(0)
os.write(1, b'SETTLE_READY\r\n')
while not pathlib.Path('read-gate').exists(): time.sleep(.01)
total = 0
while total < 1048576: total += len(os.read(0, 65536))
os.write(1, b'INPUT_READ %d\r\n' % total)
while True: time.sleep(1)
"#,
    );
    let handle = spawn(&host, &source);
    let owner = handle.holder_identity().unwrap().clone();
    let mut roots = OriginalProcesses::pin(&owner);
    wait_text(&handle, "SETTLE_READY");
    let row = |impact: &crate::update::impact::DaemonImpact| {
        impact
            .sessions
            .iter()
            .find(|session| session.id == source.id)
            .cloned()
            .expect("the review lists the terminal")
    };
    let confirmed = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
    assert_eq!(row(&confirmed).disposition, Disposition::Continues);
    let (reply, _, _) = super::super::client::process_request(
        &host,
        0,
        ClientRequest::Paste {
            terminal_id: source.id,
            text: "x".repeat(1024 * 1024),
            origin: PasteOrigin::Clipboard,
        },
    )
    .unwrap();
    assert!(matches!(reply, ServerResponse::Accepted));
    // Accepted input reaches the terminal through the daemon's input
    // dispatcher, a moment after the reply.
    let waiting = crate::test_timing::wait_for("the review to wait for the pasted input", || {
        let current = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
        (row(&current).disposition == Disposition::WaitsForIdle).then_some(current)
    });
    assert_eq!(row(&waiting).reason, SessionCause::TerminalInputSettling);
    assert!(confirmed.preserves_consent(&waiting) && confirmed.covers(&waiting));
    assert!(waiting.settling_terminal_input() && !waiting.ready());
    let refused = super::super::client::process_request(
        &host,
        0,
        ClientRequest::PrepareConfirmedUpgrade {
            impact: confirmed.clone(),
            relaunch_agents: false,
        },
    )
    .unwrap_err();
    assert!(refused.is_daemon_busy(), "{refused:?}");
    // Input that arrives after that check reaches the terminal's own cut,
    // which refuses it the same way: busy, with the cut rolled back.
    let refused =
        super::prepare_preserving_upgrade(&host, confirmed.capability.clone(), false).unwrap_err();
    assert!(refused.is_daemon_busy(), "{refused:?}");
    // Nothing was prepared: the terminal still takes input and output.
    assert!(!handle.is_completed());
    fs::write(root.join("read-gate"), b"").unwrap();
    wait_text(&handle, "INPUT_READ 1048576");
    crate::test_timing::eventually("the review to stop waiting for the terminal", || {
        let current = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
        row(&current).disposition == Disposition::Continues
            && waiting.covers(&current)
            && confirmed.preserves_consent(&current)
            && current.ready()
    });
    assert_eq!(handle.close_checked(true), TerminalCloseResult::Closed);
    roots.settle();
}
