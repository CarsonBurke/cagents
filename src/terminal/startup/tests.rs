use super::*;

use crate::{
    terminal::ipc::{
        ClientEnvelope, ClientRequest, FrameError, OLDEST_PROTOCOL, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    },
    test_fixture::terminal::{accept_connection, proof},
};

#[test]
fn existing_only_readiness_reports_transport_loss_for_devices() {
    let errors = || {
        [
            ControlError::Connect(io::ErrorKind::ConnectionRefused.into()),
            ControlError::ConnectionClosed,
            ControlError::Frame(FrameError::Io(io::ErrorKind::ConnectionReset.into())),
            ControlError::ReplyTimeout {
                timeout: Duration::from_secs(30),
                error: FrameError::Io(io::ErrorKind::TimedOut.into()),
            },
            ControlError::Frame(FrameError::Io(io::ErrorKind::TimedOut.into())),
        ]
    };
    for error in errors() {
        let expected = error.to_string();
        let actual = existing_daemon_error(error, true);
        assert!(
            matches!(actual, HostedTerminalStartError::Connect(_)),
            "{actual:?}"
        );
        assert_eq!(actual.to_string(), expected);
    }
    for error in errors() {
        let actual = existing_daemon_error(error, false);
        assert!(
            matches!(actual, HostedTerminalStartError::HostProtocol(_)),
            "{actual:?}"
        );
    }
}

#[test]
fn existing_only_device_readiness_preserves_handshake_refusals() {
    for error in [
        ControlError::IncompleteProof,
        ControlError::ProofMismatch,
        ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            message: "The fixture refused this scope".into(),
            retryable: false,
        },
        ControlError::RequestIdMismatch {
            expected: 1,
            actual: None,
        },
    ] {
        let expected = error.to_string();
        let actual = existing_daemon_error(error, true);
        assert!(
            matches!(actual, HostedTerminalStartError::HostProtocol(error) if error.to_string() == expected),
            "{expected}"
        );
    }
    assert!(matches!(
        existing_daemon_error(ControlError::UnsupportedVersion { actual: 1 }, true),
        HostedTerminalStartError::HostIncompatible { actual: 1 }
    ));
}

#[test]
fn startup_waits_for_six_second_restoration_before_accepting_listener() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let timeout = Duration::from_secs(35);
    assert!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(6), None)
            .unwrap()
            .is_none()
    );
    let _listener = crate::descriptor::bind(&socket).unwrap();
    assert!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(6), None)
            .unwrap()
            .is_some()
    );
}

#[test]
fn startup_backlog_pressure_uses_the_remaining_readiness_budget() {
    use std::os::fd::AsRawFd;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    // SAFETY: the fixture owns this listening descriptor.
    assert_eq!(
        unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
        0
    );
    let _pending = UnixStream::connect(&socket).unwrap();
    let (finished, wait) = crossbeam_channel::bounded::<()>(0);
    let server = thread::spawn(move || {
        // Release an accidentally blocking connect if the deadline regresses.
        let _ = wait.recv_timeout(Duration::from_secs(3));
        drop(listener);
    });

    let timeout = Duration::from_secs(30);
    let started = Instant::now();
    let result = daemon_startup_ready(&socket, timeout, timeout - Duration::from_millis(50), None);
    let elapsed = started.elapsed();
    drop(finished);
    server.join().unwrap();
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));
    assert!(elapsed < Duration::from_secs(2));
}

#[test]
fn existing_daemon_can_dial_during_the_restore_allowance() {
    use std::os::fd::AsRawFd;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    // SAFETY: the fixture owns this listening descriptor.
    assert_eq!(
        unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
        0
    );
    let _pending = UnixStream::connect(&socket).unwrap();
    let server = thread::spawn(move || {
        drop(accept_connection(&listener));
        answer_ready_hello(&mut accept_connection(&listener));
    });

    // Even with the ordinary dial budget spent, the restoring daemon can
    // drain its queue and prove readiness within the startup allowance.
    let started = Instant::now() - DAEMON_READY_TIMEOUT;
    let client = connect_existing_daemon(&socket, started).unwrap().unwrap();
    assert_eq!(client.proof(), &proof("restored"));
    server.join().unwrap();
}

fn hold_startup_lease(socket: &Path) -> crate::daemon::HostLease {
    use std::os::unix::fs::OpenOptionsExt;

    let paths = crate::daemon::RuntimePaths {
        directory: socket.parent().unwrap().to_owned(),
        socket: socket.to_owned(),
        lock: socket.with_file_name("cagentsd.lock"),
    };
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&paths.lock)
        .unwrap();
    // Match the daemon's explicit unlock: a concurrent fork can still own
    // a copy of the descriptor after this thread drops its copy.
    crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap()
}

#[test]
fn update_fence_interrupts_ordinary_readiness_but_preserves_admission_and_serving_daemon() {
    const CHILD: &str = "CAGENTS_TEST_UPDATE_READINESS";
    if std::env::var_os(CHILD).is_some() {
        use std::os::unix::process::ExitStatusExt;

        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let socket = runtime
            .join(crate::instance::runtime_subdirectory())
            .join(crate::terminal_ipc::SOCKET_FILE_NAME);
        std::fs::create_dir(socket.parent().unwrap()).unwrap();
        let update = crate::instance::UiUpdateGuard::acquire().unwrap();
        let _worker_lease = hold_startup_lease(&socket);
        let started = Instant::now();
        let error =
            ensure_daemon_ready_at(&socket, crate::notifications::Application::Cagents, None)
                .unwrap_err();
        assert!(matches!(
            error,
            HostedTerminalStartError::UpdateInProgress(_)
        ));
        assert!(crate::instance::is_update_in_progress(&error));
        assert!(matches!(
            connect_existing_daemon(&socket, Instant::now() - DAEMON_READY_TIMEOUT),
            Err(HostedTerminalStartError::UpdateInProgress(_))
        ));
        // This is an already-dispatched launch: a failed child plus the
        // update worker's lease must not look like a restoring daemon.
        let result = start_daemon_at(
            &socket,
            Duration::from_secs(125),
            Path::new("fixture-daemon"),
            false,
            reserve_daemon_reaper,
            |_| Command::new("false").spawn(),
        );
        assert!(matches!(
            result,
            Err(HostedTerminalStartError::UpdateInProgress(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(2));

        for compatible in [true, false] {
            let listener = crate::descriptor::bind(&socket).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert!(matches!(request.request, ClientRequest::Connect { .. }));
                let proof = proof("serving-during-review");
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: if compatible {
                            PROTOCOL_VERSION
                        } else {
                            PROTOCOL_VERSION + 1
                        },
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof,
                                resumed: vec![],
                            },
                        },
                    },
                )
                .unwrap();
            });
            let result =
                ensure_daemon_ready_at(&socket, crate::notifications::Application::Cagents, None);
            if compatible {
                result.unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(HostedTerminalStartError::HostIncompatible { .. })
                ));
            }
            server.join().unwrap();
            std::fs::remove_file(&socket).unwrap();
        }
        drop(update);
        let _admission = crate::instance::AdmissionFence::acquire().unwrap();
        assert!(
            daemon_startup_ready(
                &socket,
                Duration::from_secs(125),
                Duration::from_secs(60),
                Some(ExitStatus::from_raw(1 << 8)),
            )
            .unwrap()
            .is_none(),
            "a declared concurrent admission still owns its restoration allowance"
        );

        let listener = crate::descriptor::bind(&socket).unwrap();
        let (finished, wait) = crossbeam_channel::bounded::<()>(0);
        let server = thread::spawn(move || {
            let mut stream = accept_connection(&listener);
            let _: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(6));
        });
        let now = Instant::now();
        let started = now - (crate::upgrade::handoff::STARTUP_BASE - Duration::from_secs(1));
        let result = connect_existing_daemon(&socket, started);
        let elapsed = now.elapsed();
        drop(finished);
        server.join().unwrap();
        assert!(matches!(
            result,
            Err(HostedTerminalStartError::HostProtocol(
                crate::control::ControlError::ReplyTimeout { .. }
            ))
        ));
        assert!(elapsed < Duration::from_secs(3));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .env(CHILD, "1");
    if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An update's listener that hasn't answered is the update in progress;
/// any other failure is reported as it was.
#[test]
fn an_unanswered_update_listener_reports_the_update_in_progress() {
    let timed_out = updating_listener_error(HostedTerminalStartError::HostProtocol(
        crate::control::ControlError::ReplyTimeout {
            timeout: Duration::from_secs(5),
            error: crate::terminal::ipc::FrameError::Io(io::ErrorKind::WouldBlock.into()),
        },
    ));
    assert!(matches!(
        timed_out,
        HostedTerminalStartError::UpdateInProgress(_)
    ));
    assert!(crate::instance::is_update_in_progress(&timed_out));
    assert!(matches!(
        updating_listener_error(HostedTerminalStartError::HostProtocol(
            crate::control::ControlError::ConnectionClosed
        )),
        HostedTerminalStartError::HostProtocol(crate::control::ControlError::ConnectionClosed)
    ));
    assert!(matches!(
        updating_listener_error(HostedTerminalStartError::HostIncompatible { actual: 1 }),
        HostedTerminalStartError::HostIncompatible { actual: 1 }
    ));
}

/// A serving daemon that takes the connection and never answers it is
/// reported unresponsive, so the window offers its restart; one that
/// answers clears that.
#[cfg(feature = "ui")]
#[test]
fn an_unanswered_readiness_handshake_reports_the_daemon_unresponsive() {
    const CHILD: &str = "CAGENTS_TEST_UNANSWERED_READINESS";
    if std::env::var_os(CHILD).is_some() {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let socket = runtime
            .join(crate::instance::runtime_subdirectory())
            .join(crate::terminal_ipc::SOCKET_FILE_NAME);
        std::fs::create_dir(socket.parent().unwrap()).unwrap();
        let listener = crate::descriptor::bind(&socket).unwrap();
        for answer in [false, true] {
            let server = thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    if !answer {
                        // Held, as a hung daemon holds it, until the
                        // client gives up.
                        let _ = read_frame::<ClientEnvelope>(&mut stream);
                        return;
                    }
                    let proof = proof("answering");
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Connected {
                                    proof,
                                    resumed: vec![],
                                },
                            },
                        },
                    )
                    .unwrap();
                });
                let result = verify_startup_stream(
                    &socket,
                    UnixStream::connect(&socket).unwrap(),
                    crate::control::ControlClient::from_stream,
                );
                assert_eq!(result.is_ok(), answer, "{result:?}");
                server.join()
            });
            server.unwrap();
            let health = crate::daemon_health::current();
            if answer {
                assert_eq!(health, crate::daemon_health::State::Responsive);
            } else {
                assert!(
                    matches!(health, crate::daemon_health::State::Unresponsive { .. }),
                    "{health:?}"
                );
            }
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .env(CHILD, "1");
    if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn reaper_allocation_failure_prevents_daemon_launch() {
    let error = start_daemon_at(
        Path::new("fixture-daemon.sock"),
        Duration::from_secs(2),
        Path::new("fixture-daemon"),
        true,
        || Err(io::Error::from_raw_os_error(libc::EAGAIN)),
        |_| panic!("daemon launch requires a reaper"),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "This computer is too busy to start Cagents' background service. Close some programs, then try again. (could not start a thread to supervise cagentsd: {})",
            io::Error::from_raw_os_error(libc::EAGAIN)
        )
    );
    assert!(matches!(
        error,
        HostedTerminalStartError::ReaperThread(source) if source.raw_os_error() == Some(libc::EAGAIN)
    ));
}

/// A first start on a busy disk took 30 seconds and was reported as failed
/// while the daemon went on starting.
#[test]
fn a_launched_daemon_has_longer_than_an_update_that_can_go_back() {
    assert_eq!(
        launched_daemon_timeout(STARTUP_BASE, false),
        LAUNCHED_DAEMON_TIMEOUT
    );
    assert_eq!(launched_daemon_timeout(STARTUP_BASE, true), STARTUP_BASE);
    let restoring = LAUNCHED_DAEMON_TIMEOUT * 2;
    for updating in [false, true] {
        assert_eq!(launched_daemon_timeout(restoring, updating), restoring);
    }
}

#[test]
fn failed_launch_releases_unused_reaper() {
    let (sender, receiver) = mpsc::sync_channel(1);
    let result = start_daemon_at(
        Path::new("fixture-daemon.sock"),
        Duration::from_secs(2),
        Path::new("fixture-daemon"),
        false,
        || Ok(sender),
        |_| Err(io::Error::from(io::ErrorKind::NotFound)),
    );
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::LaunchHost { source, .. })
            if source.kind() == io::ErrorKind::NotFound
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

fn reap_handed_off_child(receiver: &mpsc::Receiver<Child>) -> u32 {
    let mut child = receiver
        .try_recv()
        .expect("startup did not hand off its child");
    let pid = child.id();
    child.wait().unwrap();
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    pid
}

fn launch_child_waiting_for_stdin() -> io::Result<Child> {
    Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
}

#[test]
fn panic_during_startup_hands_off_the_child() {
    let child = launch_child_waiting_for_stdin().unwrap();
    let pid = child.id();
    let (reaper, receiver) = mpsc::sync_channel(1);
    let result = std::panic::catch_unwind(move || {
        let _startup_child = DaemonStartupChild {
            child: Some(child),
            reaper,
        };
        panic!("injected startup panic");
    });
    assert_eq!(reap_handed_off_child(&receiver), pid);
    assert!(result.is_err());
}

#[test]
fn unavailable_scope_launcher_falls_back_once() {
    for spawn_error in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let mut attempts = Vec::new();
        let mut listener = None;
        let mut last_launched = None;
        // Detect an extra handoff without blocking startup before the assertion.
        let (sender, receiver) = mpsc::sync_channel(2);
        start_daemon_at(
            &socket,
            Duration::from_secs(2),
            Path::new("fixture-daemon"),
            true,
            || Ok(sender),
            |scoped| {
                attempts.push(scoped);
                if scoped && spawn_error {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
                if !scoped {
                    listener = Some(crate::descriptor::bind(&socket).unwrap());
                }
                let child = Command::new("false").spawn()?;
                last_launched = Some(child.id());
                Ok(child)
            },
        )
        .unwrap();
        assert_eq!(Some(reap_handed_off_child(&receiver)), last_launched);
        assert_eq!(attempts, [true, false]);
    }
}

#[test]
fn failed_scope_and_direct_launch_stop_after_one_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut attempts = Vec::new();
    let mut last_launched = None;
    let (sender, receiver) = mpsc::sync_channel(2);
    let result = start_daemon_at(
        &socket,
        Duration::from_secs(2),
        Path::new("fixture-daemon"),
        true,
        || Ok(sender),
        |scoped| {
            attempts.push(scoped);
            let child = Command::new("false").spawn()?;
            last_launched = Some(child.id());
            Ok(child)
        },
    );
    assert_eq!(Some(reap_handed_off_child(&receiver)), last_launched);
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::HostExited { .. })
    ));
    assert_eq!(attempts, [true, false]);
}

#[test]
fn scoped_launch_failure_does_not_replace_a_restoring_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let _lease = hold_startup_lease(&socket);
    let mut attempts = Vec::new();
    let mut last_launched = None;
    let (sender, receiver) = mpsc::sync_channel(1);
    let result = start_daemon_at(
        &socket,
        Duration::from_millis(75),
        Path::new("fixture-daemon"),
        true,
        || Ok(sender),
        |scoped| {
            attempts.push(scoped);
            let child = Command::new("false").spawn()?;
            last_launched = Some(child.id());
            Ok(child)
        },
    );
    assert_eq!(Some(reap_handed_off_child(&receiver)), last_launched);
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));
    assert_eq!(attempts, [true]);
}

#[test]
fn a_start_during_the_last_moments_of_a_stop_launches_again() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    // The previous daemon has closed its listener and still holds the lease.
    let mut ending = Some(hold_startup_lease(&socket));
    let mut attempts = Vec::new();
    let mut listener = None;
    let (sender, receiver) = mpsc::sync_channel(1);
    let result = start_daemon_at(
        &socket,
        Duration::from_secs(5),
        Path::new("fixture-daemon"),
        true,
        || Ok(sender),
        |scoped| {
            attempts.push(scoped);
            if ending.take().is_none() {
                listener = Some(crate::descriptor::bind(&socket).unwrap());
                return Command::new("true").spawn();
            }
            Command::new("false").spawn()
        },
    );
    result.unwrap();
    reap_handed_off_child(&receiver);
    // Still in its own scope: the scope launcher was not what failed.
    assert_eq!(attempts, [true, true]);
}

/// One that is launched while another holds the lease could only exit.
#[test]
fn a_daemon_that_holds_the_lease_without_answering_is_waited_for() {
    let long = Duration::from_secs(10);
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let lease = hold_startup_lease(&socket);
    assert!(matches!(
        outwait_lease_holder(&socket, Duration::from_millis(50)),
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));

    // It was starting.
    let binding = socket.clone();
    let starting = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let listener = crate::descriptor::bind(&binding).unwrap();
        answer_ready_hello(&mut accept_connection(&listener));
    });
    let client = outwait_lease_holder(&socket, long).unwrap().unwrap();
    assert_eq!(client.proof(), &proof("restored"));
    starting.join().unwrap();
    std::fs::remove_file(&socket).unwrap();

    // It was ending.
    let ending = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        drop(lease);
    });
    assert!(outwait_lease_holder(&socket, long).unwrap().is_none());
    ending.join().unwrap();
}

#[test]
fn a_daemon_that_fails_after_the_last_one_ended_is_launched_again_only_once() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut ending = Some(hold_startup_lease(&socket));
    let mut attempts = 0;
    let (sender, receiver) = mpsc::sync_channel(1);
    let result = start_daemon_at(
        &socket,
        Duration::from_secs(5),
        Path::new("fixture-daemon"),
        false,
        || Ok(sender),
        |_| {
            attempts += 1;
            ending.take();
            Command::new("false").spawn()
        },
    );
    reap_handed_off_child(&receiver);
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::HostExited { .. })
    ));
    assert_eq!(attempts, 2);
}

#[test]
fn an_explicit_start_waits_for_a_stopping_daemon_and_says_when_it_cannot() {
    let start = |timeout, found: Vec<Reached>| {
        let mut found = found.into_iter();
        start_past_stopping_daemon(timeout, Duration::from_millis(1), || {
            Ok(found.next().expect("asked again after an answer"))
        })
    };
    let socket = PathBuf::from("daemon.sock");
    let serving = |shutdown| Reached::Serving(socket.clone(), shutdown);
    let long = Duration::from_secs(60);

    assert_eq!(
        start(
            long,
            vec![
                serving(Some(ShutdownState::Draining)),
                Reached::Ended,
                serving(Some(ShutdownState::Running)),
            ],
        )
        .unwrap(),
        socket
    );
    // An older daemon does not say whether it is stopping.
    assert_eq!(start(long, vec![serving(None)]).unwrap(), socket);
    assert!(matches!(
        start(
            long,
            vec![serving(Some(ShutdownState::CleanupFailed {
                failed_attempts: 3
            }))],
        ),
        Err(HostedTerminalStartError::StopBlocked)
    ));
    assert!(matches!(
        start(Duration::ZERO, vec![serving(Some(ShutdownState::Draining))]),
        Err(HostedTerminalStartError::StillStopping)
    ));
}

#[test]
fn readiness_timeout_hands_off_a_running_child() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let (sender, receiver) = mpsc::sync_channel(1);
    let mut launched = None;
    let result = start_daemon_at(
        &socket,
        Duration::ZERO,
        Path::new("fixture-daemon"),
        false,
        || Ok(sender),
        |_| {
            let child = launch_child_waiting_for_stdin()?;
            launched = Some(child.id());
            Ok(child)
        },
    );
    assert_eq!(Some(reap_handed_off_child(&receiver)), launched);
    assert!(matches!(
        result,
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));
}

#[test]
fn existing_daemon_is_preserved_before_launch_selection() {
    for version in [PROTOCOL_VERSION, OLDEST_PROTOCOL - 1] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let mut stream = accept_connection(&listener);
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let proof = proof("existing");
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
        });
        let result =
            ensure_daemon_ready_at(&socket, crate::notifications::Application::Cagents, None);
        if version == PROTOCOL_VERSION {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(HostedTerminalStartError::HostIncompatible {
                actual
            }) if actual == version)
            );
        }
        server.join().unwrap();
    }
}

#[test]
fn a_daemon_that_ends_as_it_is_reached_is_not_there_to_join() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let ending = thread::spawn(move || {
        // Its connections close before its listener does, as a killed
        // process's descriptors do in any order.
        for _ in 0..2 {
            drop(accept_connection(&listener));
        }
    });
    let found = connect_remaining_daemon(&socket);
    ending.join().unwrap();
    assert!(matches!(found, Ok(None)), "{found:?}");
}

#[test]
fn a_daemon_that_never_answers_a_connection_is_still_reported() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    thread::spawn(move || {
        loop {
            drop(accept_connection(&listener));
        }
    });
    let started = Instant::now();
    let found = connect_remaining_daemon(&socket);
    assert!(
        matches!(&found, Err(HostedTerminalStartError::HostProtocol(error))
            if error.is_connection_closed()),
        "{found:?}"
    );
    assert!(started.elapsed() >= DAEMON_LEAVING_TIMEOUT);
}

#[test]
fn existing_listener_handshake_waits_out_restoration_with_and_without_checkpoint() {
    use std::io::Write;
    const CHILD: &str = "CAGENTS_TEST_EXISTING_DAEMON_RESTORE";
    const TEST: &str = "terminal::startup::tests::existing_listener_handshake_waits_out_restoration_with_and_without_checkpoint";
    let Ok(checkpoint) = std::env::var(CHILD) else {
        struct FixtureChild {
            checkpoint: &'static str,
            child: Option<std::process::Child>,
            _root: tempfile::TempDir,
        }
        impl Drop for FixtureChild {
            fn drop(&mut self) {
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let mut children = Vec::new();
        for checkpoint in [
            "absent",
            "damaged",
            "consumed",
            "selected-reconnects",
            "cold-deadline",
        ] {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join("tmp")).unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .env_clear()
                .env(CHILD, checkpoint)
                .env("HOME", root.path().join("home"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("TMPDIR", root.path().join("tmp"))
                .env("PATH", "/usr/bin:/bin")
                .args(["--exact", TEST, "--nocapture"]);
            if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
                command.env(crate::agent_execution::AUTHORITY_ENV, authority);
            }
            children.push(FixtureChild {
                checkpoint,
                child: Some(command.spawn().unwrap()),
                _root: root,
            });
        }
        let mut failures = Vec::new();
        for fixture in &mut children {
            let status = fixture.child.take().unwrap().wait().unwrap();
            if !status.success() {
                failures.push(format!("{} ({status})", fixture.checkpoint));
            }
        }
        assert!(
            failures.is_empty(),
            "checkpoint fixture(s) failed: {}",
            failures.join(", ")
        );
        return;
    };
    let upgrade = crate::instance::project_dirs()
        .unwrap()
        .data_local_dir()
        .join("daemon-upgrade");
    let checkpoint_path = upgrade.join("daemon-upgrade.json");
    let contents: &[u8] = match checkpoint.as_str() {
        "absent" | "selected-reconnects" | "cold-deadline" => b"",
        "damaged" => b"damaged checkpoint",
        "consumed" => br#"{"version":1,"terminals":[],"chats":[{}]}"#,
        _ => unreachable!("unknown checkpoint fixture"),
    };
    if !contents.is_empty() {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(&upgrade).unwrap();
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&checkpoint_path)
            .unwrap()
            .write_all(contents)
            .unwrap();
    }
    // The reply is split across the ordinary handshake budget, lowered
    // here so the start of the reply has to survive the extension.
    let _budget = crate::control::ordinary_budget::quick();
    let restore = crate::control::ordinary_budget::QUICK + Duration::from_millis(600);
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let consume = (checkpoint == "consumed").then(|| checkpoint_path.clone());
    let server = thread::spawn(move || {
        let mut stream = accept_connection(&listener);
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        if let Some(path) = consume {
            std::fs::remove_file(path).unwrap();
        }
        let proof = proof("restored-existing");
        let mut reply = Vec::new();
        write_frame(
            &mut reply,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        stream.write_all(&reply[..6]).unwrap();
        thread::sleep(restore);
        let _ = stream.write_all(&reply[6..]);
    });
    let result = if matches!(
        checkpoint.as_str(),
        "consumed" | "selected-reconnects" | "cold-deadline"
    ) {
        // Spend the base budget before the fixture starts. After the
        // ordinary hello times out, let the checkpoint, actual listener,
        // or captured cold deadline supply the rest of the wait.
        let started = Instant::now() - STARTUP_BASE;
        let (deadline_floor, reconnects) = match checkpoint.as_str() {
            "selected-reconnects" => (started + STARTUP_BASE, 3),
            "cold-deadline" => (started + STARTUP_BASE + Duration::from_secs(5), 0),
            _ => (started, 0),
        };
        verify_startup_stream(&socket, UnixStream::connect(&socket).unwrap(), |stream| {
            startup_hello_with_allowance(
                stream,
                started,
                deadline_floor,
                StartupInventory::capture().ok(),
                || crate::upgrade::handoff::selected_reconnect_allowance(reconnects),
            )
        })
    } else {
        ensure_daemon_ready_at(&socket, crate::notifications::Application::Cagents, None)
    };
    server.join().unwrap();
    result.unwrap();
    match checkpoint.as_str() {
        "absent" | "selected-reconnects" | "cold-deadline" => assert!(
            !upgrade.exists(),
            "budget estimation must not create upgrade storage"
        ),
        "damaged" => assert_eq!(std::fs::read(checkpoint_path).unwrap(), contents),
        "consumed" => assert!(!checkpoint_path.exists()),
        _ => unreachable!("unknown checkpoint fixture"),
    }
}

/// A fixture daemon whose listener is bound at launch and serves only
/// after `restore`, as `listener_before_restore` does.
fn restoring_daemon(
    socket: &Path,
    restore: Duration,
) -> impl FnMut(bool) -> io::Result<Child> + use<> {
    let socket = socket.to_owned();
    move |_scoped| {
        let listener = crate::descriptor::bind(&socket).unwrap();
        thread::spawn(move || {
            thread::sleep(restore);
            answer_ready_hello(&mut accept_connection(&listener));
        });
        Command::new("true").spawn()
    }
}

fn answer_ready_hello(stream: &mut UnixStream) {
    let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
    let proof = proof("restored");
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request.request_id),
            proof: proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();
}

#[cfg(not(any(feature = "host", feature = "ui")))]
#[test]
fn selected_daemon_hello_keeps_the_admitted_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let owner = crate::pinned_process::PinnedProcess::open(std::process::id()).unwrap();
    let _budget = crate::control::ordinary_budget::quick();
    let restore = crate::control::ordinary_budget::QUICK + Duration::from_millis(200);
    let server = thread::spawn(move || {
        let mut stream = accept_connection(&listener);
        thread::sleep(restore);
        answer_ready_hello(&mut stream);
    });
    let now = Instant::now();
    let client = join_selected_daemon(
        &socket,
        &owner,
        now - STARTUP_BASE,
        now + Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(client.proof(), &proof("restored"));
    server.join().unwrap();
}

#[test]
fn launched_daemon_handshake_waits_out_restoration_beyond_five_seconds() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    // The #2400 rehearsal restored 34 sessions in 5.48 s; the CLI's ordinary
    // handshake gave up at 5 s while the startup allowance was far larger.
    // This one test keeps the production budget, so it also fails a
    // handshake bounded by any fixed five seconds, not only by the
    // ordinary budget that the existing-listener test lowers.
    let started = Instant::now();
    start_and_verify_daemon_at(
        &socket,
        Duration::from_secs(30),
        Path::new("fixture-daemon"),
        false,
        restoring_daemon(&socket, Duration::from_millis(5_600)),
    )
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(5_600));
}

/// Readiness hands over the connection whose handshake proved it, so
/// a caller's next request reaches the daemon without a second accept
/// and handshake (#3127).
#[test]
fn readiness_returns_the_connection_its_handshake_proved() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let (served_tx, served_rx) = std::sync::mpsc::channel();
    let path = socket.clone();
    let mut client = start_and_verify_daemon_at(
        &socket,
        Duration::from_secs(5),
        Path::new("fixture-daemon"),
        false,
        move |_scoped| {
            let listener = crate::descriptor::bind(&path).unwrap();
            let served_tx = served_tx.clone();
            thread::spawn(move || {
                let proof = proof("ready");
                let mut handshakes = 0;
                // Readiness probes connect and close; each connection
                // that sends a request is served until it lists.
                loop {
                    let mut stream = accept_connection(&listener);
                    while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut stream) {
                        let response = match request.request {
                            ClientRequest::Connect { .. } => {
                                handshakes += 1;
                                ServerResponse::Connected {
                                    proof: proof.clone(),
                                    resumed: Vec::new(),
                                }
                            }
                            ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            },
                            request => panic!("unexpected request {request:?}"),
                        };
                        let listed = matches!(response, ServerResponse::ListedPage { .. });
                        write_frame(
                            &mut stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request.request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                        if listed {
                            served_tx.send(handshakes).unwrap();
                            return;
                        }
                    }
                }
            });
            Command::new("true").spawn()
        },
    )
    .unwrap();
    assert_eq!(client.proof(), &proof("ready"));
    assert!(client.list().unwrap().is_empty());
    assert_eq!(
        served_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        1,
        "the request after readiness must not need another handshake"
    );
}

#[test]
fn launched_daemon_that_dies_while_restoring_fails_without_its_allowance() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let path = socket.clone();
    let started = Instant::now();
    let result = start_and_verify_daemon_at(
        &socket,
        Duration::from_secs(60),
        Path::new("fixture-daemon"),
        false,
        move |_scoped| {
            let listener = crate::descriptor::bind(&path).unwrap();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                drop(listener);
            });
            Command::new("true").spawn()
        },
    );
    assert!(
        matches!(result, Err(HostedTerminalStartError::HostProtocol(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_daemon_that_leaves_what_a_newer_version_saved_is_named_for_it() {
    use std::os::unix::process::ExitStatusExt;

    let named = |code: i32| {
        name_newer_store(HostedTerminalStartError::HostExited {
            path: "daemon.sock".into(),
            status: ExitStatus::from_raw(code << 8),
        })
    };
    let newer = named(crate::daemon::NEWER_STORE_EXIT.into());
    assert!(
        matches!(newer, HostedTerminalStartError::NewerStore),
        "{newer:?}"
    );
    let kept = name_interrupted_update(name_full_disk(newer, || true), || {
        panic!("an update was looked for beside a newer store")
    });
    assert!(matches!(kept, HostedTerminalStartError::NewerStore));
    assert!(matches!(
        named(1),
        HostedTerminalStartError::HostExited { .. }
    ));
}

/// An installation with one folder per version, each with its programs and,
/// since versions say so, the oldest and the newest protocol they speak.
fn installation(versions: &[(&str, Option<(u16, u16)>)]) -> (tempfile::TempDir, PathBuf) {
    use std::{fs, os::unix::fs::PermissionsExt};

    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    fs::write(root.join(".cagents-install-root"), "cagents install root\n").unwrap();
    fs::create_dir(root.join("versions")).unwrap();
    for folder in [root.clone(), root.join("versions")] {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for (version, protocol) in versions {
        let tree = root.join("versions").join(version);
        fs::create_dir_all(tree.join("bin")).unwrap();
        for program in ["cagents", "cagentsd"] {
            fs::write(tree.join("bin").join(program), program).unwrap();
        }
        if let Some((oldest, protocol)) = protocol {
            let hash = "0".repeat(64);
            let piece = serde_json::json!({"offset": 0, "size": 1, "sha256": hash});
            let files = ["bin/cagents", "bin/cagentsd"].map(|path| {
                serde_json::json!({"path": path, "mode": 0o755, "size": 8, "sha256": hash,
                    "part": "base", "piece": piece})
            });
            let list = serde_json::json!({"schema": 1, "product": "cagents", "version": version,
                "target": "x86_64-unknown-linux-gnu", "source_commit": "0123abc",
                "protocol": protocol, "oldest_protocol": oldest, "files": files,
                "pieces": {"name": "cagents.pieces", "size": 1, "sha256": hash}});
            let path = tree.join(crate::install::LIST_NAME);
            fs::write(path, serde_json::to_vec(&list).unwrap()).unwrap();
        }
    }
    (folder, root)
}

/// The installer holds the same fence the first time and over a version that
/// works, which it goes back to.
#[test]
fn only_an_installation_with_another_version_can_go_back() {
    use std::os::unix::fs::symlink;

    let ours = crate::terminal_ipc::PROTOCOL_VERSION;
    let (_folder, root) = installation(&[
        ("0.2.20", Some((ours, ours))),
        ("0.2.21", Some((ours, ours))),
    ]);
    let new = root.join("versions/0.2.21/bin/cagents");
    symlink("versions/0.2.21", root.join("current")).unwrap();
    assert!(!has_a_way_back(&new));
    symlink("versions/0.2.20", root.join("previous")).unwrap();
    assert!(has_a_way_back(&new));
    // Tried before it is selected.
    std::fs::remove_file(root.join("previous")).unwrap();
    std::fs::remove_file(root.join("current")).unwrap();
    symlink("versions/0.2.20", root.join("current")).unwrap();
    assert!(has_a_way_back(&new));
}

#[test]
fn an_installation_starts_its_selected_version_whichever_one_asks() {
    use std::{fs, os::unix::fs::symlink};

    let ours = crate::terminal_ipc::PROTOCOL_VERSION;
    // The last one is newer and goes on answering programs of this version.
    let (_folder, root) = installation(&[
        ("0.2.20", Some((ours, ours))),
        ("0.2.21", Some((ours, ours))),
        ("0.2.22", Some((ours, ours + 1))),
    ]);
    let daemon = |version: &str| root.join("versions").join(version).join("bin/cagentsd");
    let window = root.join("versions/0.2.20/bin/cagents");
    // Nothing is selected, so all that is left is the program that asks.
    assert_eq!(startable_daemons(&window).unwrap(), [daemon("0.2.20")]);

    symlink("versions/0.2.22", root.join("current")).unwrap();
    assert_eq!(
        startable_daemons(&window).unwrap(),
        [daemon("0.2.22"), daemon("0.2.20")]
    );
    symlink("versions/0.2.21", root.join("previous")).unwrap();
    assert_eq!(
        startable_daemons(&window).unwrap(),
        [daemon("0.2.22"), daemon("0.2.21"), daemon("0.2.20")]
    );
    // A power cut left the selected one's file empty.
    fs::write(daemon("0.2.22"), "").unwrap();
    let without_it = [daemon("0.2.21"), daemon("0.2.20")];
    assert_eq!(startable_daemons(&window).unwrap(), without_it);
    // A selected version that has gone leaves the one before it.
    fs::remove_dir_all(root.join("versions/0.2.22")).unwrap();
    assert_eq!(startable_daemons(&window).unwrap(), without_it);
}

#[test]
fn a_window_does_not_start_a_version_it_cannot_share_a_daemon_with() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    let ours = crate::terminal_ipc::PROTOCOL_VERSION;
    let too_old = crate::terminal_ipc::OLDEST_PROTOCOL - 1;
    let (_folder, root) = installation(&[
        ("0.2.18", Some((too_old, too_old))),
        ("0.2.19", None),
        ("0.2.20", Some((ours, ours))),
        ("0.2.21", Some((ours + 1, ours + 1))),
        ("0.2.22", Some((ours, ours))),
    ]);
    let program =
        |version: &str, name: &str| root.join("versions").join(version).join("bin").join(name);
    let select = |link: &str, version: &str| {
        let link = root.join(link);
        let _ = fs::remove_file(&link);
        symlink(format!("versions/{version}"), link).unwrap();
    };
    let window = program("0.2.20", "cagents");

    // The update that was installed beside this window doesn't speak its
    // protocol any more, or is from before versions said which. Or the person
    // went back to one that is too old for this window.
    for selected in ["0.2.21", "0.2.19", "0.2.18"] {
        select("current", selected);
        select("previous", "0.2.22");
        assert_eq!(
            startable_daemons(&window).unwrap(),
            [program("0.2.20", "cagentsd")]
        );
    }
    // Nor does it fall back on one.
    select("current", "0.2.22");
    select("previous", "0.2.21");
    let selected_first = [program("0.2.22", "cagentsd"), program("0.2.20", "cagentsd")];
    assert_eq!(startable_daemons(&window).unwrap(), selected_first);
    // A version that waits for the older windows to close is not theirs yet,
    // although it speaks as they do.
    let marker = root.join("versions/0.2.22/.deferred-owner.json");
    let staged = |shares: bool| {
        let said = serde_json::json!({"version": 1, "owner_version": "0.2.20",
            "daemon_compatible": shares, "candidate_protocol": ours});
        fs::write(&marker, serde_json::to_vec(&said).unwrap()).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
    };
    staged(false);
    assert_eq!(
        startable_daemons(&window).unwrap(),
        [program("0.2.20", "cagentsd")]
    );
    staged(true);
    assert_eq!(startable_daemons(&window).unwrap(), selected_first);
    fs::remove_file(&marker).unwrap();
    // A version always understands itself, even one that doesn't say.
    select("current", "0.2.19");
    select("previous", "0.2.22");
    assert_eq!(
        startable_daemons(&program("0.2.19", "cagents")).unwrap(),
        [program("0.2.19", "cagentsd"), program("0.2.22", "cagentsd")]
    );
}

#[test]
fn a_program_outside_an_installation_starts_the_daemon_beside_it() {
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("cagents");
    std::fs::write(&program, "").unwrap();
    assert!(matches!(
        startable_daemons(&program),
        Err(HostedTerminalStartError::HostBinaryMissing(_))
    ));
    let beside = folder.path().join("cagentsd");
    std::fs::write(&beside, "").unwrap();
    assert_eq!(startable_daemons(&program).unwrap(), [beside]);
}

#[test]
fn the_version_before_starts_only_if_the_selected_one_cannot_run() {
    use std::os::unix::process::ExitStatusExt;

    let daemons = [PathBuf::from("selected"), PathBuf::from("before")];
    let started = |first: fn() -> HostedTerminalStartError| {
        let mut tried = Vec::new();
        let result = start_first_that_runs(&daemons, |daemon| {
            tried.push(daemon.to_owned());
            if tried.len() == 1 {
                Err(first())
            } else {
                Ok(())
            }
        });
        assert_eq!(result.is_ok(), tried.len() == 2, "{result:?}");
        tried.len()
    };
    fn exited(status: i32) -> HostedTerminalStartError {
        HostedTerminalStartError::HostExited {
            path: "daemon.sock".into(),
            status: ExitStatus::from_raw(status),
        }
    }

    // A library is missing, or it was built for another processor.
    assert_eq!(started(|| exited(127 << 8)), 2);
    assert_eq!(started(|| exited(libc::SIGILL)), 2);
    assert_eq!(
        started(|| HostedTerminalStartError::LaunchHost {
            path: "selected".into(),
            source: io::Error::from_raw_os_error(libc::ENOEXEC),
        }),
        2
    );
    // It ran and says no, somebody ended it, or there is no room for another
    // process just now.
    assert_eq!(started(|| exited(1 << 8)), 1);
    assert_eq!(
        started(|| exited(i32::from(crate::daemon::NEWER_STORE_EXIT) << 8)),
        1
    );
    assert_eq!(started(|| exited(libc::SIGKILL)), 1);
    assert_eq!(
        started(|| HostedTerminalStartError::LaunchHost {
            path: "selected".into(),
            source: io::Error::from_raw_os_error(libc::EAGAIN),
        }),
        1
    );
}

#[test]
fn fallback_launch_names_the_broken_current_only_when_starting_previous() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("install");
    std::fs::create_dir_all(prefix.join("versions")).unwrap();
    for private in [&prefix, &prefix.join("versions")] {
        std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    let install = crate::install::Install::at(&prefix).unwrap();
    let make_tree = |version: &str| {
        let bin = prefix.join("versions").join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for program in ["cagents", "cagentsd"] {
            let path = bin.join(program);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        install.tree(version).unwrap()
    };
    let old = make_tree("0.2.20");
    let new = make_tree("0.2.21");
    let lock = install.lock().unwrap();
    install.select(&lock, &old).unwrap();
    install.keep(&lock, &new).unwrap();
    drop(lock);

    let cli = old.program("cagents");
    let old_daemon = old.program("cagentsd");
    let new_daemon = new.program("cagentsd");

    // Starting `current` itself never marks anything replaced.
    assert_eq!(replaced_current_for(&cli, &new_daemon, false, None), None);
    // Starting `previous` without `current` failing never marks anything replaced.
    assert_eq!(replaced_current_for(&cli, &old_daemon, false, None), None);
    // Starting `previous` after `current` failed to run names `current`.
    assert_eq!(
        replaced_current_for(&cli, &old_daemon, true, None).as_deref(),
        Some("0.2.21")
    );
    // Inherited marker from `start.sh` names `current` when it matches.
    assert_eq!(
        replaced_current_for(&cli, &old_daemon, false, Some("0.2.21")).as_deref(),
        Some("0.2.21")
    );
    assert_eq!(
        replaced_current_for(&cli, &old_daemon, false, Some("0.2.19")),
        None
    );
    // An empty (0-byte) `current/bin/cagentsd` marks `current` replaced.
    std::fs::write(&new_daemon, "").unwrap();
    assert_eq!(
        replaced_current_for(&cli, &old_daemon, false, None).as_deref(),
        Some("0.2.21")
    );
}

#[test]
fn a_daemon_that_needs_a_newer_version_is_not_started_again_without_a_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut attempts = Vec::new();
    let result = start_daemon_at(
        &directory.path().join("daemon.sock"),
        Duration::from_secs(20),
        Path::new("fixture-daemon"),
        true,
        reserve_daemon_reaper,
        |scoped| {
            attempts.push(scoped);
            Command::new("sh")
                .args(["-c", &format!("exit {}", crate::daemon::NEWER_STORE_EXIT)])
                .spawn()
        },
    );
    assert!(
        matches!(result, Err(HostedTerminalStartError::HostExited { .. })),
        "{result:?}"
    );
    assert_eq!(attempts, [true]);
}

#[test]
fn a_daemon_that_needs_a_newer_version_is_left_alone_for_a_while() {
    let pause = NewerStorePause(Mutex::new(None));
    let start = Instant::now();
    let failed = pause.launch(start, || {
        Err::<(), _>(HostedTerminalStartError::StillStopping)
    });
    assert!(matches!(
        failed,
        Err(HostedTerminalStartError::StillStopping)
    ));
    let newer = pause.launch(start, || Err::<(), _>(HostedTerminalStartError::NewerStore));
    assert!(matches!(newer, Err(HostedTerminalStartError::NewerStore)));
    let ended = pause.0.lock().unwrap().unwrap();
    let left = pause.launch(ended + Duration::from_secs(2), || -> Result<(), _> {
        panic!("another daemon was started")
    });
    assert!(matches!(left, Err(HostedTerminalStartError::NewerStore)));
    pause.launch(ended + NEWER_STORE_PAUSE, || Ok(())).unwrap();
    pause.allow();
    pause
        .launch(ended + Duration::from_secs(2), || Ok(()))
        .expect("a person asked");
}

/// Chats that come back together make one start between them, however often
/// each asks again. A daemon that appears meanwhile is used at once, and a
/// person's request allows one more start.
#[test]
fn chats_that_come_back_share_one_start_of_the_daemon() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let shared = RestoreStart::new();
    let (runs, starts) = (AtomicBool::new(false), AtomicUsize::new(0));
    let ask = || {
        shared.connect(
            || Ok(runs.load(Ordering::SeqCst).then_some(())),
            || {
                starts.fetch_add(1, Ordering::SeqCst);
                Err(HostedTerminalStartError::HostStartup("fixture".into()))
            },
        )
    };
    for _ in 0..3 {
        thread::scope(|scope| {
            for chat in [(); 6].map(|()| scope.spawn(ask)) {
                assert!(matches!(
                    *chat.join().unwrap().unwrap_err(),
                    HostedTerminalStartError::HostStartup(_)
                ));
            }
        });
    }
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    shared.allow();
    ask().unwrap_err();
    ask().unwrap_err();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    runs.store(true, Ordering::SeqCst);
    ask().unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

/// One that starts the daemon does so for those that waited meanwhile.
#[test]
fn chats_that_wait_for_the_daemon_connect_once_it_started() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let shared = RestoreStart::new();
    let (runs, starts) = (AtomicBool::new(false), AtomicUsize::new(0));
    thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                let running = || Ok(runs.load(Ordering::SeqCst).then_some(()));
                shared
                    .connect(running, || {
                        // As the start itself does, once it is its turn.
                        if running()?.is_none() {
                            starts.fetch_add(1, Ordering::SeqCst);
                            runs.store(true, Ordering::SeqCst);
                        }
                        Ok(())
                    })
                    .unwrap();
            });
        }
    });
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}

/// Whether or not an update was interrupted: opening without its checkpoint
/// would only meet the full disk again.
#[test]
fn a_daemon_that_ends_on_a_full_disk_is_named_for_it_before_any_update() {
    use std::os::unix::process::ExitStatusExt;

    let exited = || HostedTerminalStartError::HostExited {
        path: "daemon.sock".into(),
        status: ExitStatus::from_raw(1 << 8),
    };
    let closed = || HostedTerminalStartError::HostProtocol(ControlError::ConnectionClosed);
    for ended in [exited(), closed()] {
        let named = name_interrupted_update(name_full_disk(ended, || true), || {
            panic!("an update was looked for on a full disk")
        });
        assert!(
            matches!(named, HostedTerminalStartError::DiskFull),
            "{named:?}"
        );
        assert!(crate::terminal_ipc::says_disk_is_full(&named.to_string()));
    }
    assert!(matches!(
        name_full_disk(exited(), || false),
        HostedTerminalStartError::HostExited { .. }
    ));
    let slow = HostedTerminalStartError::HostReadyTimeout {
        path: "daemon.sock".into(),
        timeout: Duration::from_secs(5),
    };
    assert!(matches!(
        name_full_disk(slow, || true),
        HostedTerminalStartError::HostReadyTimeout { .. }
    ));
}

#[test]
fn a_daemon_that_ends_over_an_interrupted_update_is_named_for_it() {
    use crate::upgrade::handoff::Store;
    use std::os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        process::ExitStatusExt,
    };

    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Store::open(directory.path()).unwrap();
    let exited = || HostedTerminalStartError::HostExited {
        path: "daemon.sock".into(),
        status: ExitStatus::from_raw(1 << 8),
    };
    let closed = || HostedTerminalStartError::HostProtocol(ControlError::ConnectionClosed);
    let slow = || HostedTerminalStartError::HostReadyTimeout {
        path: "daemon.sock".into(),
        timeout: Duration::from_secs(5),
    };
    let named = |error| match name_interrupted_update(error, || update_in_the_way(&store)) {
        HostedTerminalStartError::UpdateInterrupted => Some("interrupted"),
        HostedTerminalStartError::UpdateFromAnotherBoot => Some("another boot's"),
        _ => None,
    };
    assert_eq!(named(exited()), None, "no update was running");
    assert_eq!(named(closed()), None, "no update was running");
    let here = crate::daemon::read_boot_id().unwrap();
    for (boot, phase, expected) in [
        ("boot", "Prepared", Some("another boot's")),
        ("boot", "Ready", Some("another boot's")),
        ("boot", "Restoring", Some("another boot's")),
        (here.as_str(), "Prepared", Some("interrupted")),
        (here.as_str(), "Ready", None),
        (here.as_str(), "Restoring", Some("interrupted")),
    ] {
        let checkpoint = serde_json::json!({
            "version": 5,
            "proof": {"host_session_id": "host", "boot_id": boot, "host_incarnation": "daemon"},
            "phase": phase,
        });
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&store.path)
            .unwrap();
        serde_json::to_writer(&mut file, &checkpoint).unwrap();
        assert_eq!(named(exited()), expected, "{boot} {phase}");
        assert_eq!(named(closed()), expected, "{boot} {phase}");
        assert_eq!(named(slow()), None, "{boot} {phase}");
    }
    std::fs::write(&store.path, "damaged").unwrap();
    assert_eq!(named(exited()), None);
}

fn scope_fixture_lease(root: &Path) -> crate::daemon::lease_handoff::LeaseHandoff {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let paths = crate::daemon::RuntimePaths {
        directory: root.to_owned(),
        socket: root.join("daemon.sock"),
        lock: root.join("cagentsd.lock"),
    };
    let mut lock = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&paths.lock)
        .unwrap();
    write!(lock, "{{\"pid\":{}}}", std::process::id()).unwrap();
    drop(lock);
    crate::daemon::lease_handoff::LeaseHandoff::wait(&paths, std::process::id()).unwrap()
}

#[test]
fn scoped_launch_passes_reserved_lease_through_the_scope_launcher() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("systemd-run");
    // The scope launcher executes locally and preserves inherited fds.
    // This fake checks the selected mode and reproduces that exec contract.
    std::fs::write(&launcher, "#!/bin/sh\n[ \"$1\" = --user ] && [ \"$2\" = --scope ] || exit 7\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let lease = scope_fixture_lease(root.path());
    let mut command = daemon_launch_command(
        Path::new("/bin/sh"),
        crate::notifications::Application::Cagents,
        true,
    );
    command.env("PATH", root.path()).args([
        "-c",
        "test \"$CAGENTS_DAEMON_LEASE_FD\" = 199 && test -e /dev/fd/199",
    ]);
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    lease.inherit(&mut command).unwrap();
    assert!(command.status().unwrap().success());
}

/// A command that runs out of memory beside the daemon must not end it, and
/// systemd before 253 refuses the property, which would leave the daemon
/// without a scope.
#[test]
fn scoped_launch_outlives_a_memory_kill_where_systemd_can_do_that() {
    for (said, version) in [
        ("systemd 262 (262.2-1-arch)\n+PAM +AUDIT", Some(262)),
        ("systemd 252 (252.39-1~deb12u1)", Some(252)),
        ("systemd 253", Some(253)),
        ("systemd-run: unknown", None),
        ("", None),
    ] {
        assert_eq!(systemd_version(said), version, "{said:?}");
    }
    let stated = daemon_launch_command(
        Path::new("/opt/cagents/bin/cagentsd"),
        crate::notifications::Application::Cagents,
        true,
    )
    .get_args()
    .any(|argument| argument == "--property=OOMPolicy=continue");
    assert_eq!(stated, scopes_take_oom_policy());
}

/// systemd before 254 refuses `--expand-environment=no`, which would leave
/// the daemon without a scope, so it is passed only for a path it protects.
#[test]
fn scoped_launch_turns_off_expansion_only_for_a_path_it_would_change() {
    let unexpanded = |binary: &str| {
        daemon_launch_command(
            Path::new(binary),
            crate::notifications::Application::Cagents,
            true,
        )
        .get_args()
        .any(|argument| argument == "--expand-environment=no")
    };
    assert!(!unexpanded("/opt/cagents/bin/cagentsd"));
    assert!(unexpanded("/home/me/$HOME/cagentsd"));
    let with_argument = daemon_command(
        Path::new("/opt/cagents/bin/cagentsd"),
        crate::notifications::Application::Cagents,
        true,
        &["$HOME".as_ref()],
    );
    assert!(
        with_argument
            .get_args()
            .any(|argument| argument == "--expand-environment=no")
    );
}

#[test]
fn a_daemon_does_not_inherit_how_a_window_was_asked_for() {
    for scoped in [false, true] {
        let command = daemon_launch_command(
            Path::new("/opt/cagents/bin/cagentsd"),
            crate::notifications::Application::Cagents,
            scoped,
        );
        assert!(command.get_envs().any(|(name, value)| name
            == crate::instance::UI_LAUNCH_FROM_APP_ENV
            && value.is_none()));
    }
}

#[test]
fn systemd_scope_preserves_environment_arguments_and_isolates_cgroup() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    use std::io::{Read, Seek};

    if !systemd_user_manager_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("scope-evidence");
    let lease = scope_fixture_lease(directory.path());
    // Regular files avoid waiting for the background holder to close a pipe.
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
    let diagnostic = |file: &mut std::fs::File| {
        const LIMIT: u64 = 4096;
        let mut bytes = Vec::new();
        if file
            .rewind()
            .and_then(|_| file.take(LIMIT + 1).read_to_end(&mut bytes))
            .is_err()
        {
            return "[fixture output could not be read]".to_owned();
        }
        let truncated = bytes.len() as u64 > LIMIT;
        bytes.truncate(LIMIT as usize);
        format!(
            "{}{}",
            String::from_utf8_lossy(&bytes),
            if truncated {
                "\n[truncated after 4096 bytes]"
            } else {
                ""
            }
        )
    };
    // This argument and environment value must survive systemd without
    // manager-side variable expansion or replacement by manager state.
    let script = "test \"$CAGENTS_DAEMON_LEASE_FD\" = 199 && test -e /proc/self/fd/199 || exit 8; sed -n 's/^0:://p' /proc/self/cgroup > \"$1\"; printf '%s\\n%s\\n' \"$2\" \"$CAGENTS_SCOPE_TEST\" >> \"$1\"; sleep 30 & echo $! >> \"$1\"";
    let mut command = daemon_command(
        Path::new("/bin/sh"),
        crate::notifications::Application::Cagents,
        true,
        &[
            "-c".as_ref(),
            script.as_ref(),
            "fixture".as_ref(),
            output.as_os_str(),
            "$HOME".as_ref(),
        ],
    );
    command.env("CAGENTS_SCOPE_TEST", "caller-value");
    command
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap());
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    lease.inherit(&mut command).unwrap();
    let status = command.status().unwrap();
    assert!(
        status.success(),
        "scope launch failed: {status}; fixed fixture stdout prefix: {:?}; stderr prefix: {:?}",
        diagnostic(&mut stdout),
        diagnostic(&mut stderr)
    );
    let evidence = std::fs::read_to_string(output).unwrap();
    // A detached holder must survive a daemon handoff. Scope launchers
    // return when the main process exits and leave its children in place.
    let holder_pid: i32 = evidence.lines().nth(3).unwrap().parse().unwrap();
    let holder_cgroup = std::fs::read_to_string(format!("/proc/{holder_pid}/cgroup"));
    // SAFETY: this PID belongs to the fixture's own background sleep.
    unsafe { libc::kill(holder_pid, libc::SIGTERM) };
    // Hybrid hosts also list v1 controllers (`1:net_cls:/`); membership
    // is the unified hierarchy's `0::` entry, as in process_scope.
    let unified = |cgroup: &str| {
        cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap()
            .to_owned()
    };
    let holder_cgroup = unified(&holder_cgroup.unwrap());
    let caller = unified(&std::fs::read_to_string("/proc/self/cgroup").unwrap());
    let mut lines = evidence.lines();
    let scope = lines.next().unwrap();
    assert_ne!(scope, caller);
    assert!(
        scope.contains("cagentsd-") && scope.ends_with(".scope"),
        "{scope}"
    );
    assert_eq!(lines.next(), Some("$HOME"));
    assert_eq!(lines.next(), Some("caller-value"));
    assert_eq!(holder_cgroup, scope);
}

#[test]
fn exited_launcher_waits_for_winners_sequential_restoration() {
    use std::os::unix::process::ExitStatusExt;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let _lease = hold_startup_lease(&socket);
    let timeout = Duration::from_secs(65);
    let loser = Some(ExitStatus::from_raw(1 << 8));
    // Two providers may each consume thirty seconds. The winner owns the
    // inventory throughout; even incomplete lease metadata is not failure.
    assert!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(30), loser)
            .unwrap()
            .is_none()
    );
    assert!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(60), loser)
            .unwrap()
            .is_none()
    );
    let _listener = crate::descriptor::bind(&socket).unwrap();
    assert!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(61), loser)
            .unwrap()
            .is_some()
    );
}

#[test]
fn exited_startup_fails_without_owner_and_owner_cannot_extend_deadline() {
    use std::os::unix::process::ExitStatusExt;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let timeout = Duration::from_secs(35);
    let exited = Some(ExitStatus::from_raw(1 << 8));
    assert!(matches!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(1), exited),
        Err(HostedTerminalStartError::HostExited { .. })
    ));
    let lease = hold_startup_lease(&socket);
    assert!(matches!(
        daemon_startup_ready(&socket, timeout, timeout, exited),
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));
    drop(lease);
    // A stale lock file must not disguise a failed restoration as a winner.
    assert!(matches!(
        daemon_startup_ready(&socket, timeout, Duration::from_secs(2), exited),
        Err(HostedTerminalStartError::HostExited { .. })
    ));
    assert!(matches!(
        daemon_startup_ready(&socket, DAEMON_READY_TIMEOUT, DAEMON_READY_TIMEOUT, None,),
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ));
}

#[test]
fn startup_lease_release_does_not_wait_for_concurrent_pre_exec() {
    use std::io::{Read, Write};
    use std::os::{fd::AsRawFd, unix::process::ExitStatusExt};

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let lease = hold_startup_lease(&socket);
    let (ready_write, mut ready_read) = UnixStream::pair().unwrap();
    let (gate_read, mut gate_write) = UnixStream::pair().unwrap();
    ready_read
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut command = Command::new("true");
    // SAFETY: the forked child uses only async-signal-safe syscalls and
    // initialized stack buffers until exec. Bound its wait even if the
    // parent test fails before releasing it.
    unsafe {
        command.pre_exec(move || {
            let mut byte = [1_u8];
            loop {
                if libc::write(ready_write.as_raw_fd(), byte.as_ptr().cast(), 1) == 1 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            let mut gate = libc::pollfd {
                fd: gate_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Instant uses the async-signal-safe monotonic clock on Unix.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
                }
                match libc::poll(&mut gate, 1, remaining.as_millis().max(1) as i32) {
                    1 => break,
                    0 => return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
                    _ => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
            }
            loop {
                match libc::read(gate.fd, byte.as_mut_ptr().cast(), 1) {
                    1 => break,
                    0 => return Err(io::Error::from_raw_os_error(libc::EPIPE)),
                    _ => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
            }
            Ok(())
        });
    }
    let child = thread::spawn(move || command.status().unwrap());
    ready_read.read_exact(&mut [0_u8]).unwrap();
    drop(lease);
    // The child still holds the inherited descriptor here. A bare File
    // drop would leave the lease locked and incorrectly keep startup alive.
    let result = daemon_startup_ready(
        &socket,
        Duration::from_secs(35),
        Duration::from_secs(1),
        Some(ExitStatus::from_raw(1 << 8)),
    );
    gate_write.write_all(&[1]).unwrap();
    assert!(child.join().unwrap().success());
    assert!(
        matches!(result, Err(HostedTerminalStartError::HostExited { .. })),
        "{result:?}"
    );
}

#[test]
fn a_refused_update_of_another_boot_says_when_and_how_to_go_on_without_it() {
    let told = HostedTerminalStartError::UpdateFromAnotherBoot.to_string();
    let safe = told
        .find("no other computer that uses this data is running or updating Cagents")
        .unwrap();
    let command = format!(
        "`{} daemon abandon-upgrade --yes`",
        crate::upgrade::this_command()
    );
    let command = told.find(&command).unwrap();
    assert!(safe < command, "{told}");
}
