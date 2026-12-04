use super::*;
use crate::{
    terminal::TerminalHandle,
    terminal_ipc::{ShutdownState, TerminalCloseResult},
};
use std::sync::atomic::AtomicBool;

pub(super) static EARLY_UNWINDS: AtomicUsize = AtomicUsize::new(0);
static UNWIND_AFTER_TERMINAL_REQUEST: AtomicBool = AtomicBool::new(false);
static SAW_TERMINAL_SHUTDOWN_REQUEST: AtomicBool = AtomicBool::new(false);

pub(in crate::host) fn unwind_before_owner_cleanup() {
    if EARLY_UNWINDS
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        panic!("fixture owner cleanup unwound before sending a result");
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
fn exhausted_cleanup_is_visible_and_preserves_checked_close() {
    const NAME: &str = "host::exit_drain_tests::owner_cleanup_tests::exhausted_cleanup_is_visible_and_preserves_checked_close";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, _running) = run_host();
    let mut rpc = Rpc::connect(&paths.socket);
    let (terminal_id, mut root_pin, mut holder_pin) = spawn_terminal(&root, &host, &mut rpc);
    EARLY_UNWINDS.store(4, Ordering::Relaxed);
    assert_eq!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    );

    let failed = ShutdownState::CleanupFailed { failed_attempts: 3 };
    wait_for(|| host.lock().unwrap().shutdown_state() == failed);
    assert_lease_held(&paths);
    assert!(root_pin.process.is_current() && holder_pin.process.is_current());

    let mut fresh = Rpc::connect(&paths.socket);
    assert!(matches!(
        fresh.request(ClientRequest::DaemonStatus).unwrap(),
        ServerResponse::DaemonStatus(status) if status.shutdown == Some(failed)
    ));
    assert!(matches!(
        fresh.request(ClientRequest::Attach {
            terminal_id,
            after_generation: 0,
            after_event_sequence: 0,
        }).unwrap(),
        ServerResponse::Attached { terminal } if terminal.session.id == terminal_id
    ));
    assert!(matches!(
        fresh
            .request(ClientRequest::CloseTerminalChecked {
                terminal_id,
                allow_active: true
            })
            .unwrap(),
        ServerResponse::TerminalCloseChecked {
            outcome: TerminalCloseResult::Closed,
            ..
        }
    ));
    wait_for(|| !root_pin.process.is_current() && !holder_pin.process.is_current());
    root_pin.prove_reaped();
    holder_pin.prove_reaped();
    assert!(matches!(
        fresh.request(ClientRequest::DaemonStatus).unwrap(),
        ServerResponse::DaemonStatus(status) if status.shutdown == Some(failed)
    ));
    assert_eq!(EARLY_UNWINDS.load(Ordering::Relaxed), 1);
    assert!(matches!(
        completed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert_lease_held(&paths);
    // The private test process owns the host thread and exits after proving
    // both originals gone. No live owner is left for hangup on process exit.
}
