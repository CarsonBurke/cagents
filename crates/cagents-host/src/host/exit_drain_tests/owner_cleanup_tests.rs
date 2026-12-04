use super::*;
use crate::{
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
    wait_for(|| host.lock().unwrap().shutdown_state() == failed);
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
    let (arrived, observed) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    *NEXT_WORKER.lock().unwrap() = Some(PausedWorker {
        arrived,
        resume: release,
    });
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
