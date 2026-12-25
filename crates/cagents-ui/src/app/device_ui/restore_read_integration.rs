use super::{LOST_READ_RETRY_BUDGET, read_device_project};
use cagents::{
    agent_execution::Authority,
    device::test_support::ExistingOnlyDevice,
    device_service::{Navigation, NavigationWorktree, Operation, Reply},
    instance::{WindowRestorePolicy, initialize_window_restore_policy, window_restore_policy},
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
    repository::CancellationToken,
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, daemon_socket_path, read_frame, write_frame,
    },
};
use std::{
    io::Read,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(5);

fn readable(socket: &impl AsFd) {
    let mut descriptor = libc::pollfd {
        fd: socket.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll borrows one live descriptor for the duration of this call.
    let ready = unsafe { libc::poll(&mut descriptor, 1, WAIT.as_millis() as _) };
    assert_eq!(ready, 1, "the fixture peer did not reach the socket");
    assert_ne!(descriptor.revents & libc::POLLIN, 0);
}

fn accept(listener: &UnixListener) -> UnixStream {
    readable(listener);
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    stream
}

fn reply(
    peer: &mut UnixStream,
    request_id: u64,
    host: &HostSessionProof,
    response: ServerResponse,
) {
    write_frame(
        peer,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: host.clone(),
            message: ServerMessage::Response { response },
        },
    )
    .unwrap();
}

fn answer_project(peer: &mut UnixStream, navigation: Navigation) {
    let host = HostSessionProof {
        host_session_id: HostSessionId::new("fixture-restore"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-host"),
    };
    let receive = |peer: &mut UnixStream, proof| {
        let frame: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(frame.proof, proof);
        frame
    };
    let hello = receive(peer, None);
    assert_eq!(
        hello.request,
        ClientRequest::Connect {
            expected_host: None,
            resume: vec![]
        }
    );
    reply(
        peer,
        hello.request_id,
        &host,
        ServerResponse::Connected {
            proof: host.clone(),
            resumed: vec![],
        },
    );
    let auth = receive(peer, Some(host.clone()));
    assert_eq!(
        auth.request,
        ClientRequest::Authenticate {
            authority: Authority::default()
        }
    );
    reply(peer, auth.request_id, &host, ServerResponse::Accepted);
    let read = receive(peer, Some(host.clone()));
    assert_eq!(
        read.request,
        ClientRequest::DeviceOperation {
            operation: Operation::ProjectNavigation {
                repository: navigation.repository.clone(),
                kind: ProjectKind::Git
            },
        }
    );
    reply(
        peer,
        read.request_id,
        &host,
        ServerResponse::DeviceOperation {
            reply: Reply::ProjectNavigation(navigation),
        },
    );
}

fn run_child(test: &str, marker: &str) {
    const DEADLINE: Duration = Duration::from_secs(15);
    const OUTPUT_LIMIT: usize = 4096;
    let root = cagents::test_fixture::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .current_dir(root.path())
        .env_clear()
        .env(marker, root.path())
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + DEADLINE;
    // This one child has private socket endpoints and no helpers to inherit
    // its pipes. Defer reading until exit so the host clock also bounds a
    // regressed child that blocks in its IPC call or fills an output pipe.
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                break true;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("could not wait for the project-read fixture: {error}");
            }
        }
    };
    let output = child.wait_with_output().unwrap();
    assert!(
        !timed_out && output.status.success(),
        "project-read fixture failed within {DEADLINE:?} (timed out: {timed_out}, {}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(OUTPUT_LIMIT)]),
        String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(OUTPUT_LIMIT)]),
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[test]
fn existing_only_project_read_retries_one_reset_handshake() {
    const CHILD: &str = "CAGENTS_TEST_RESTORE_PROJECT_READ";
    const TEST: &str = "app::device_ui::restore_read_integration::existing_only_project_read_retries_one_reset_handshake";
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        run_child(TEST, CHILD);
        return;
    };

    // The bridge uses its no-start slot, but the request must use readiness
    // rather than the explicit no-start request path.
    assert!(!cagents::control::daemon_autostart_disabled());
    initialize_window_restore_policy(WindowRestorePolicy::ExistingOnly).unwrap();
    let (_device, listener) = ExistingOnlyDevice::select(&root).unwrap();
    assert_eq!(
        listener.local_addr().unwrap().as_pathname(),
        Some(daemon_socket_path().unwrap().as_path())
    );
    let repository = PathBuf::from("/fixture/repository");
    let navigation = Navigation {
        repository: repository.clone(),
        worktrees: vec![NavigationWorktree {
            path: repository.clone(),
            branch: Some("main".into()),
            ..Default::default()
        }],
    };
    let expected = navigation.clone();
    let server = thread::spawn(move || {
        let first = accept(&listener);
        readable(&first);
        // Leaving Connect unread gives the client the same reset as a bridge
        // that drops a stream before relaying the daemon's hello.
        drop(first);
        let mut peer = accept(&listener);
        answer_project(&mut peer, navigation);
        (listener, peer)
    });

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(read_device_project(
            repository,
            ProjectKind::Git,
            None,
            Vec::new(),
            LOST_READ_RETRY_BUDGET,
            &CancellationToken::new(),
        ));
    let peer = server.join();
    if peer.is_err()
        && let Err(error) = &result
    {
        eprintln!("project read returned {error}");
    }
    let (listener, peer) = peer.expect("the project-read fixture peer failed");
    assert_eq!(result.unwrap(), expected);
    // Asked nothing more, and kept for the next read.
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        (&peer).read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(window_restore_policy(), WindowRestorePolicy::ExistingOnly);
}
