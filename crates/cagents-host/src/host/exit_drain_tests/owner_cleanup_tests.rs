use super::*;
use crate::{
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    terminal::TerminalHandle,
    terminal_ipc::{ShutdownState, TerminalCloseResult},
};
use std::sync::atomic::AtomicBool;

pub(super) static EARLY_UNWINDS: AtomicUsize = AtomicUsize::new(0);
static SPAWN_FAILURES: AtomicUsize = AtomicUsize::new(0);
static ATTEMPT_STARTS: Mutex<Option<Vec<Instant>>> = Mutex::new(None);
static UNWIND_AFTER_TERMINAL_REQUEST: AtomicBool = AtomicBool::new(false);
static SAW_TERMINAL_SHUTDOWN_REQUEST: AtomicBool = AtomicBool::new(false);
static SAW_RETIREMENT_WAKE: AtomicBool = AtomicBool::new(false);
static NEXT_WORKER: Mutex<Option<PausedWorker>> = Mutex::new(None);

struct PausedWorker {
    arrived: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

fn pause_next_worker() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (arrived, observed) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    *NEXT_WORKER.lock().unwrap() = Some(PausedWorker {
        arrived,
        resume: release,
    });
    (observed, resume)
}

pub(in crate::host) fn observe_owner_cleanup_spawn() -> io::Result<()> {
    if let Some(starts) = ATTEMPT_STARTS.lock().unwrap().as_mut() {
        starts.push(Instant::now());
    }
    if SPAWN_FAILURES
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    }
    Ok(())
}

pub(in crate::host) fn observe_retirement_wake() {
    SAW_RETIREMENT_WAKE.store(true, Ordering::Relaxed);
}

pub(in crate::host) fn unwind_before_owner_cleanup() {
    if EARLY_UNWINDS
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        panic!("fixture owner cleanup unwound before sending a result");
    }
    let paused = NEXT_WORKER.lock().unwrap().take();
    if let Some(paused) = paused {
        paused.arrived.send(()).unwrap();
        paused.resume.recv_timeout(EVENTUALLY).unwrap();
    }
}

pub(in crate::host) fn unwind_after_terminal_shutdown_requested(handle: &TerminalHandle) {
    if UNWIND_AFTER_TERMINAL_REQUEST.swap(false, Ordering::Relaxed) {
        SAW_TERMINAL_SHUTDOWN_REQUEST
            .store(handle.shutdown_requested_for_test(), Ordering::Relaxed);
        panic!("fixture owner cleanup unwound after requesting terminal shutdown");
    }
}

fn spawn_terminal(
    root: &Path,
    host: &SharedHost,
    rpc: &mut Rpc,
) -> (TerminalId, OriginalPin, OriginalPin) {
    let source = session(root);
    assert!(matches!(
        rpc.request(ClientRequest::Spawn {
            session: source.clone(),
            options: TerminalSpawnOptions::default(),
        })
        .unwrap(),
        ServerResponse::Spawned { terminal } if terminal.session.id == source.id
    ));
    let owner = host.lock().unwrap().terminals[&source.id]
        .handle
        .holder_identity()
        .unwrap()
        .clone();
    (
        source.id,
        OriginalPin::new(owner.root.pid as u32),
        OriginalPin::new(owner.holder.pid as u32),
    )
}

#[test]
fn owner_cleanup_retries_after_requesting_terminal_shutdown() {
    const NAME: &str = "host::exit_drain_tests::owner_cleanup_tests::owner_cleanup_retries_after_requesting_terminal_shutdown";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    UNWIND_AFTER_TERMINAL_REQUEST.store(true, Ordering::Relaxed);
    assert_exit_after_retry(&root);
    assert!(SAW_TERMINAL_SHUTDOWN_REQUEST.load(Ordering::Relaxed));
}

pub(super) fn assert_exit_after_retry(root: &Path) {
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let mut rpc = Rpc::connect(&paths.socket);
    let (_, mut root_pin, mut holder_pin) = spawn_terminal(root, &host, &mut rpc);
    assert_eq!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    );
    // Keep the connection open and send no further request or test wake.
    assert_eq!(
        completed.recv_timeout(EVENTUALLY).unwrap().unwrap_err(),
        "cagents daemon I/O failed: Ordinary owner cleanup stopped"
    );
    running.join().unwrap();
    root_pin.prove_reaped();
    holder_pin.prove_reaped();
    assert!(!paths.socket.exists());
}

#[test]
fn checked_close_restarts_exhausted_cleanup() {
    exhausted_cleanup_recovers(
        concat!(module_path!(), "::checked_close_restarts_exhausted_cleanup"),
        Recovery::CheckedClose,
    );
}

#[test]
fn terminal_close_command_restarts_exhausted_cleanup() {
    exhausted_cleanup_recovers(
        concat!(
            module_path!(),
            "::terminal_close_command_restarts_exhausted_cleanup"
        ),
        Recovery::TerminalClose,
    );
}

#[test]
fn daemon_stop_retries_exhausted_spawns() {
    exhausted_cleanup_recovers(
        concat!(module_path!(), "::daemon_stop_retries_exhausted_spawns"),
        Recovery::Stop,
    );
}

#[test]
fn sigterm_retries_exhausted_cleanup() {
    exhausted_cleanup_recovers(
        concat!(module_path!(), "::sigterm_retries_exhausted_cleanup"),
        Recovery::Signal,
    );
}

#[test]
fn terminal_retirement_wakes_exhausted_cleanup() {
    exhausted_cleanup_recovers(
        concat!(
            module_path!(),
            "::terminal_retirement_wakes_exhausted_cleanup"
        ),
        Recovery::Retirement,
    );
}

#[test]
fn exhausted_cleanup_retries_after_cooldown() {
    exhausted_cleanup_recovers(
        concat!(module_path!(), "::exhausted_cleanup_retries_after_cooldown"),
        Recovery::Cooldown,
    );
}

#[test]
fn cli_can_check_and_close_a_terminal_during_shutdown() {
    use crate::host::{fixture_test, user_fixture};

    const OWNER: &str = "CAGENTS_TEST_DRAIN_CLI_OWNER";
    const TERMINAL: &str = "draining-terminal";
    let helper = std::env::var_os(fixture_test::MATCHED_HELPER)
        .expect("run the host test through the build gate");
    let cli = PathBuf::from(&helper).with_file_name("cagents");
    if let Ok(owner) = std::env::var(OWNER) {
        let admission = fixture_test::synthetic_user_admission(owner.parse().unwrap(), &cli);
        let paths = RuntimePaths::discover().unwrap();
        let (host, completed, running) = run_host_with_admission(admission);
        let mut rpc = Rpc::connect(&paths.socket);
        let (terminal_id, mut root_pin, mut holder_pin) =
            spawn_terminal(&std::env::current_dir().unwrap(), &host, &mut rpc);
        let (observed, resume) = pause_next_worker();
        assert_eq!(
            rpc.request(ClientRequest::Shutdown).unwrap(),
            ServerResponse::ShutdownAccepted
        );
        // Hold the first attempt before it closes the terminal. Neither the
        // cooldown nor a race with the worker can supply CLI close success.
        observed.recv_timeout(EVENTUALLY).unwrap();
        fs::write("terminal.tmp", terminal_id.to_string()).unwrap();
        fs::rename("terminal.tmp", TERMINAL).unwrap();
        assert_eq!(io::stdin().read_line(&mut String::new()).unwrap(), 0);
        let closed_during_drain = !host.lock().unwrap().terminals.contains_key(&terminal_id);
        resume.send(()).unwrap();
        completed.recv_timeout(EVENTUALLY).unwrap().unwrap();
        running.join().unwrap();
        root_pin.prove_reaped();
        holder_pin.prove_reaped();
        assert!(closed_during_drain, "the CLI did not retire the terminal");
        return;
    }
    if !user_fixture::enter_with_env([(fixture_test::MATCHED_HELPER, helper)]) {
        return;
    }

    let mut daemon = TestChild(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(OWNER, std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        assert!(daemon.0.try_wait().unwrap().is_none());
        Path::new(TERMINAL).exists()
    });
    let terminal_id = fs::read_to_string(TERMINAL).unwrap();
    let run_cli = |args: &[&str], timeout_secs| {
        SystemProcessExecutor.execute(
            &CommandSpec::new(&cli)
                .args(args.iter().copied())
                .timeout(Duration::from_secs(timeout_secs))
                .output_limits(64 * 1024, 64 * 1024),
            &CancellationToken::new(),
        )
    };
    let status = run_cli(&["--json", "daemon", "status"], 10);
    let stop = run_cli(&["daemon", "stop"], 10);
    let close = run_cli(&["--json", "terminal", "close", &terminal_id], 30);
    drop(daemon.0.stdin.take());
    wait_for(|| daemon.0.try_wait().unwrap().is_some());

    let status = status.unwrap();
    assert!(status.success, "{status:?}");
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["data"]["shutdown"]["state"], "draining");
    let stop = stop.unwrap();
    assert_eq!(stop.exit_code, Some(1), "{stop:?}");
    let stderr = String::from_utf8(stop.stderr).unwrap();
    assert!(
        stderr.contains("The background service is stopping. It's waiting for its chats and terminals to close. Run `cagents daemon status` to check progress."),
        "{stderr}"
    );
    let close = close.unwrap();
    assert!(close.success, "{close:?}");
    let close: serde_json::Value = serde_json::from_slice(&close.stdout).unwrap();
    assert_eq!(close["data"]["closed"], true);
    assert_eq!(close["data"]["terminal_id"], terminal_id);
    assert!(daemon.0.wait().unwrap().success());
}

#[derive(Clone, Copy)]
enum Recovery {
    CheckedClose,
    TerminalClose,
    Stop,
    Signal,
    Retirement,
    Cooldown,
}

fn exhausted_cleanup_recovers(name: &str, recovery: Recovery) {
    let (_, name) = name.split_once("::").unwrap();
    let Some(root) = private_runtime(name) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let mut rpc = Rpc::connect(&paths.socket);
    let (terminal_id, mut root_pin, mut holder_pin) = spawn_terminal(&root, &host, &mut rpc);
    let handle = host.lock().unwrap().terminals[&terminal_id].handle.clone();
    if matches!(recovery, Recovery::Retirement) {
        // Leave completed output attached so ordinary retention doesn't claim
        // it until this fixture stages the retirement reservation.
        assert_eq!(
            rpc.request(ClientRequest::Input {
                terminal_id,
                bytes: vec![4]
            })
            .unwrap(),
            ServerResponse::Accepted
        );
        wait_for(|| handle.is_completed());
    }
    if matches!(recovery, Recovery::Stop) {
        SPAWN_FAILURES.store(3, Ordering::Relaxed);
    } else {
        EARLY_UNWINDS.store(3, Ordering::Relaxed);
    }
    *ATTEMPT_STARTS.lock().unwrap() = Some(Vec::new());
    assert_eq!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    );

    let failed = ShutdownState::CleanupFailed { failed_attempts: 3 };
    wait_for(|| host.shutdown_state() == failed);
    assert_lease_held(&paths);
    if !matches!(recovery, Recovery::Retirement) {
        assert!(root_pin.process.is_current() && holder_pin.process.is_current());
    }
    {
        let starts = ATTEMPT_STARTS.lock().unwrap();
        let starts = starts.as_ref().unwrap();
        assert_eq!(starts.len(), 3);
        assert!(starts[1] - starts[0] >= Duration::from_millis(100));
        assert!(starts[2] - starts[1] >= Duration::from_millis(400));
    }

    let mut fresh = Rpc::connect(&paths.socket);
    assert!(matches!(
        fresh.request(ClientRequest::DaemonStatus).unwrap(),
        ServerResponse::DaemonStatus(status) if status.shutdown == Some(failed)
    ));
    let (observed, resume) = pause_next_worker();
    match recovery {
        Recovery::CheckedClose | Recovery::TerminalClose => {
            assert!(matches!(
                fresh.request(ClientRequest::Attach {
                    terminal_id,
                    after_generation: 0,
                    after_event_sequence: 0,
                }).unwrap(),
                ServerResponse::Attached { terminal } if terminal.session.id == terminal_id
            ));
            if matches!(recovery, Recovery::CheckedClose) {
                assert!(matches!(
                    fresh
                        .request(ClientRequest::CloseTerminalChecked {
                            terminal_id,
                            allow_active: true,
                        })
                        .unwrap(),
                    ServerResponse::TerminalCloseChecked {
                        outcome: TerminalCloseResult::Closed,
                        ..
                    }
                ));
            } else {
                assert_eq!(
                    fresh
                        .request(ClientRequest::ShutdownTerminal { terminal_id })
                        .unwrap(),
                    ServerResponse::Accepted
                );
            }
        }
        Recovery::Stop => {
            assert!(matches!(
                fresh
                    .request(ClientRequest::ShutdownV1 {
                        version: crate::terminal_ipc::SHUTDOWN_VERSION,
                        operation: crate::terminal_ipc::ShutdownOperation::Stop {
                            require_empty: false,
                            expected_generation: None,
                        },
                    })
                    .unwrap(),
                ServerResponse::ShutdownOutcome(
                    crate::terminal_ipc::ShutdownOutcome::Accepted { .. }
                )
            ));
        }
        Recovery::Signal => {
            // run_host installed the real handler in this isolated process.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        }
        Recovery::Retirement => {
            // Only a terminal that no window shows is retired.
            assert_eq!(
                rpc.request(ClientRequest::Detach { terminal_id }).unwrap(),
                ServerResponse::Detached
            );
            host.lock()
                .unwrap()
                .terminal_retirements
                .insert(terminal_id, state::Retirement::submitting(handle.clone()));
            handle.begin_completed_retirement().unwrap();
            daemon::wake();
        }
        Recovery::Cooldown => {}
    }
    observed.recv_timeout(EVENTUALLY).unwrap();
    let starts = ATTEMPT_STARTS.lock().unwrap().take().unwrap();
    assert_eq!(starts.len(), 4);
    let retry_delay = starts[3] - starts[2];
    if matches!(recovery, Recovery::Cooldown) {
        assert!(retry_delay >= OwnerCleanupRetries::COOLDOWN);
    } else {
        assert!(
            retry_delay < OwnerCleanupRetries::COOLDOWN,
            "the trigger did not start a retry before the cooldown ({retry_delay:?})"
        );
    }
    if matches!(recovery, Recovery::Retirement) {
        assert!(SAW_RETIREMENT_WAKE.load(Ordering::Relaxed));
        assert!(!host.lock().unwrap().terminals.contains_key(&terminal_id));
    }
    assert!(matches!(
        fresh.request(ClientRequest::DaemonStatus).unwrap(),
        ServerResponse::DaemonStatus(status) if status.shutdown == Some(ShutdownState::Draining)
    ));
    resume.send(()).unwrap();
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_err());
    running.join().unwrap();
    root_pin.prove_reaped();
    holder_pin.prove_reaped();
    assert!(!paths.socket.exists());
}
