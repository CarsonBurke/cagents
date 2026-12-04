//! Direct GUI/library-style public request, without CLI policy setup. Only
//! private synthetic framed peers run; no Host permission or daemon-start proof.
use super::{Operation, Reply, request};
use crate::{
    agent_execution::Authority,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    },
};
use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStringExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Command, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const ROLE: &str = "CAGENTS_TEST_DEVICE_NO_START_ENTRY_ROLE";
const POLICY: &str = "CAGENTS_TEST_DEVICE_NO_START_ENTRY_POLICY";
const ROOT: &str = "CAGENTS_TEST_DEVICE_NO_START_ENTRY_ROOT";
const TOKEN: &str = "synthetic-device-entry-original-scope";
const REFUSAL: &str = "Private device peer refused the original scope";
fn root() -> PathBuf {
    PathBuf::from(std::env::var_os(ROOT).unwrap())
}
fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("device-entry-fixture"),
        boot_id: BootId::new("device-entry-boot"),
        host_incarnation: HostIncarnation::new("device-entry-incarnation"),
    }
}
fn response(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
    write_frame(
        peer,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request.request_id),
            proof: proof(),
            message,
        },
    )
    .unwrap();
}
fn accepted(peer: &mut UnixStream, request: &ClientEnvelope) {
    response(
        peer,
        request,
        ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
    );
}
fn home() -> Reply {
    Reply::Home {
        path: "/synthetic-selected-device/home".into(),
        shell: "/bin/sh".into(),
        environment: Default::default(),
    }
}
struct Peer(Option<JoinHandle<(UnixListener, usize)>>);
impl Peer {
    fn new(authority: Authority) -> Self {
        let socket = crate::terminal_ipc::daemon_socket_path().unwrap();
        assert!(socket.starts_with(root()));
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = crate::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(Some(thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut readiness = 0;
            let (mut peer, auth) = loop {
                let mut peer = loop {
                    match crate::descriptor::accept(&listener) {
                        Ok((peer, _)) => break peer,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "public device entry did not connect"
                            );
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("private device entry listener: {error}"),
                    }
                };
                peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                peer.set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(hello.request, ClientRequest::Connect { .. }));
                assert!(hello.proof.is_none());
                response(
                    &mut peer,
                    &hello,
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof(),
                            resumed: vec![],
                        },
                    },
                );
                if let Some(auth) = read_frame::<ClientEnvelope>(&mut peer).unwrap() {
                    break (peer, auth);
                }
                // A connection that only handshakes is a separate readiness
                // probe. Diagnose it only after real authentication/business.
                readiness += 1;
                assert!(readiness <= 1, "no repeated readiness or fallback");
            };
            assert_eq!(auth.proof.as_ref(), Some(&proof()));
            assert!(
                matches!(&auth.request, ClientRequest::Authenticate { authority: actual } if actual == &authority),
                "public request retains the exact original User or scoped authority"
            );
            // Synthetic acceptance only permits reaching the real operation;
            // the fixture issues no Host capability or real mutation permission.
            accepted(&mut peer, &auth);
            let business: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(business.proof.as_ref(), Some(&proof()));
            assert_eq!(
                business.request,
                ClientRequest::DeviceOperation {
                    operation: Operation::Home
                }
            );
            if authority.token().is_some() {
                response(
                    &mut peer,
                    &business,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::PermissionDenied,
                        REFUSAL,
                        false,
                    )),
                );
            } else {
                response(
                    &mut peer,
                    &business,
                    ServerMessage::Response {
                        response: ServerResponse::DeviceOperation { reply: home() },
                    },
                );
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no retry, additional operation, reauthentication or User fallback"
            );
            (listener, readiness)
        })))
    }
    fn finished(mut self) -> usize {
        let (listener, readiness) = self.0.take().unwrap().join().unwrap();
        assert!(
            matches!(crate::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        readiness
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}
fn exercise(role: &str, policy: &str) {
    assert!(!crate::device::is_remote());
    let expected = match role {
        "user" => Authority::default(),
        "present" => Authority::session(TOKEN.into()),
        "empty" | "non-unicode" => Authority::session(String::new()),
        _ => unreachable!(),
    };
    assert_eq!(Authority::from_environment(), expected);
    // This fresh exact-selector child never calls run_from or StartPolicy.
    // NO_START's raw atomic therefore remains its static false construction
    // value by source invariant. Do not query daemon_autostart_disabled here:
    // its public policy may itself include the inherited environment after fix.
    let peer = Peer::new(expected.clone());
    let result = request(Operation::Home);
    if expected.token().is_some() {
        assert!(result.unwrap_err().contains(REFUSAL));
    } else {
        assert_eq!(result.unwrap(), home());
    }
    assert_eq!(
        peer.finished(),
        0,
        "readiness hands its connection to the request rather than handshaking twice"
    );
    // Real public authentication/business already completed before this oracle.
    // No resolver counters or the private request_as seam replace this entry.
    // On the wire, a readiness handshake is the request's own, so the path is
    // told apart with the daemon gone: only readiness would start one, and an
    // update's launch fence turns that start into its refusal before any
    // daemon binary is looked for.
    let _update = crate::instance::UiUpdateGuard::acquire().unwrap();
    let absent = request(Operation::Home).unwrap_err();
    let inherited_no_start = matches!(policy, "1" | "TRUE" | "yes");
    assert_eq!(
        absent
            == crate::terminal::HostedTerminalStartError::UpdateInProgress(
                crate::instance::UpdateInProgress
            )
            .to_string(),
        expected.token().is_none() && !inherited_no_start,
        "direct entry must honor inherited no-start without CLI setup: {absent}"
    );
}
fn child(selector: &str, role: &str, policy: &str) {
    let private = tempfile::Builder::new()
        .prefix("dv-entry-")
        .tempdir()
        .unwrap();
    let base = private.path().canonicalize().unwrap();
    for leaf in [
        "home", "runtime", "config", "data", "cache", "state", "tmp", "bin",
    ] {
        let path = base.join(leaf);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let stdout = base.join("stdout");
    let stderr = base.join("stderr");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env_clear()
        .args(["--exact", selector, "--nocapture", "--test-threads=1"])
        .current_dir(&base)
        .env(ROLE, role)
        .env(POLICY, policy)
        .env(ROOT, &base)
        .env("HOME", base.join("home"))
        .env("PATH", base.join("bin"))
        .env("XDG_RUNTIME_DIR", base.join("runtime"))
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_DATA_HOME", base.join("data"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("TMPDIR", base.join("tmp"))
        .env("TMP", base.join("tmp"))
        .env("TEMP", base.join("tmp"))
        .stdin(Stdio::null())
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap());
    if policy != "absent" {
        command.env("CAGENTS_NO_START", policy);
    }
    if role != "user" {
        command.env(
            crate::agent_execution::AUTHORITY_ENV,
            match role {
                "present" => OsString::from(TOKEN),
                "empty" => OsString::new(),
                "non-unicode" => OsString::from_vec(vec![0xff]),
                _ => unreachable!(),
            },
        );
    }
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                self.0.kill().unwrap();
            }
            self.0.wait().unwrap();
        }
    }
    let mut process = OwnedChild(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(35);
    let status = loop {
        for path in [&stdout, &stderr] {
            assert!(fs::metadata(path).unwrap().len() <= 1024 * 1024);
        }
        if let Some(status) = process.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "private device entry child exceeded bound"
        );
        thread::sleep(Duration::from_millis(5));
    };
    for path in [&stdout, &stderr] {
        assert!(fs::metadata(path).unwrap().len() <= 1024 * 1024);
    }
    let stdout = fs::read_to_string(stdout).unwrap();
    let stderr = fs::read_to_string(stderr).unwrap();
    assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN));
    assert!(status.success(), "{role}/{policy}: {stdout}\n{stderr}");
    assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
}
#[test]
fn public_device_request_honors_inherited_no_start_without_cli_policy_setup() {
    if let Some(role) = std::env::var_os(ROLE) {
        exercise(role.to_str().unwrap(), &std::env::var(POLICY).unwrap());
        return;
    }
    let selector = thread::current().name().unwrap().to_owned();
    for policy in ["absent", "1", "TRUE", "yes", "0", "false", "invalid"] {
        child(&selector, "user", policy);
    }
    for role in ["present", "empty", "non-unicode"] {
        child(&selector, role, "TRUE");
    }
}

// The viewer normally has permission to start the selected daemon. A Close
// proof must ask through the existing-only bridge, including on an old SSH
// bridge that falls back from multiplexed to per-connection transport.
#[cfg(feature = "ui")]
#[test]
fn terminal_close_proof_never_starts_the_selected_daemon() {
    let Some(_) = std::env::var_os(ROLE) else {
        let selector = thread::current().name().unwrap().to_owned();
        child(&selector, "user", "absent");
        return;
    };
    use crate::{
        close_proof::CloseProofRequest,
        model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
        workspace_model::removal::TerminalCleanupAuthority,
    };
    assert!(!crate::control::daemon_autostart_disabled());
    let configuration = crate::device::configuration_path().unwrap();
    fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    fs::write(
        configuration,
        r#"{"devices":[{"name":"fixture","host":"fixture.invalid","executable":"/fixture/cagents"}]}"#,
    )
    .unwrap();
    let ssh = root().join("bin/ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
for argument do
    remote="$argument"
done
printf '%s\n' "$remote" >> "$CAGENTS_TEST_DEVICE_NO_START_ENTRY_ROOT/ssh-commands"
case "$remote" in
    *--multiplex)
        printf "error: unexpected argument '--multiplex' found\n" >&2
        exit 2
        ;;
esac
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    crate::device::select(Some("fixture")).unwrap();
    let cleanup = crate::device::Cleanup;
    let refusal = super::prove_terminal_gone(CloseProofRequest {
        session: TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe::shell(root()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        },
        leave: Vec::new(),
        authority: TerminalCleanupAuthority::Local,
    })
    .unwrap_err();
    drop(cleanup);
    assert!(refusal.contains("the pane was kept"), "{refusal}");
    let commands = fs::read_to_string(root().join("ssh-commands")).unwrap();
    let mut commands = commands.lines();
    assert!(
        commands.next().is_some_and(|command| {
            command.ends_with("'/fixture/cagents' --no-start daemon bridge --multiplex")
        }),
        "the multiplexed probe must start with existing-only admission"
    );
    assert_eq!(
        commands.next(),
        Some("'/fixture/cagents' --no-start daemon bridge")
    );
    assert_eq!(commands.next(), None);
}

fn retry_fixture() -> (super::TerminalRetryRequest, super::TerminalRetryResult) {
    use crate::{
        device_service::{TerminalRetryRequest, TerminalRetryResult},
        model::{
            CardId, CardKind, ChannelId, LaunchRecipe, TerminalContinuity, TerminalId,
            TerminalSession,
        },
        workspace_model::views::{CapturedTerminalSource, Pane, Scope},
    };

    let launch = LaunchRecipe::shell("/fixture/project".into()).unwrap();
    let source_id = TerminalId::new();
    let source = TerminalSession {
        id: source_id,
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let replacement = TerminalSession {
        id: TerminalId::new(),
        recovery_origin: Some(source_id),
        predecessor: Some(source_id),
        ..source.clone()
    };
    let request = TerminalRetryRequest {
        capture: CapturedTerminalSource {
            registry: uuid::Uuid::new_v4(),
            repository: "/fixture/project".into(),
            scope: Scope::Channel(ChannelId::new()),
            view_revision: 1,
            model_sequence: 2,
            before: Box::new(Pane {
                id: CardId::new(),
                title: "Saved terminal".into(),
                user_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: CardKind::Terminal(source),
                scope: None,
            }),
        },
        operation: uuid::Uuid::new_v4(),
        options: Default::default(),
    };
    (
        request,
        TerminalRetryResult {
            session: replacement,
            worker: uuid::Uuid::new_v4(),
        },
    )
}

#[test]
fn terminal_retry_wire_preserves_the_capture_operation_and_worker() {
    let (request, result) = retry_fixture();
    let operation = Operation::RetryTerminal(Box::new(request));
    let encoded = postcard::to_allocvec(&operation).unwrap();
    assert_eq!(encoded[0], 26);
    assert_eq!(
        postcard::from_bytes::<Operation>(&encoded).unwrap(),
        operation
    );
    let reply = Reply::TerminalRetried(Box::new(result));
    let encoded = postcard::to_allocvec(&reply).unwrap();
    assert_eq!(encoded[0], 22);
    assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
}

#[cfg(feature = "ui")]
#[test]
fn terminal_retry_recovers_its_reply_through_an_existing_only_device_bridge() {
    let Some(_) = std::env::var_os(ROLE) else {
        let selector = thread::current().name().unwrap().to_owned();
        child(&selector, "user", "absent");
        return;
    };

    assert!(!crate::control::daemon_autostart_disabled());
    let configuration = crate::device::configuration_path().unwrap();
    fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    fs::write(
        configuration,
        r#"{"devices":[{"name":"fixture","host":"fixture.invalid","executable":"/fixture/cagents"}]}"#,
    )
    .unwrap();
    let ssh = root().join("bin/ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
for argument do remote="$argument"; done
printf '%s\n' "$remote" >> "$CAGENTS_TEST_DEVICE_NO_START_ENTRY_ROOT/ssh-commands"
case "$remote" in
    "'/fixture/cagents' --no-start daemon bridge --multiplex")
        echo "error: unexpected argument '--multiplex' found" >&2
        exit 2 ;;
    "'/fixture/cagents' --no-start daemon bridge") ;;
    *) exit 1 ;;
esac
exec /usr/bin/python3 -I -c '
import os, select, socket, sys
with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(sys.argv[1])
    while True:
        for stream in select.select([0, peer], [], [])[0]:
            if stream == 0:
                data = os.read(0, 65536)
                if not data:
                    sys.exit(0)
                peer.sendall(data)
            else:
                data = peer.recv(65536)
                if not data:
                    sys.exit(0)
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()
' "$CAGENTS_TEST_DEVICE_NO_START_ENTRY_ROOT/retry-peer.sock"
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();

    let (request, result) = retry_fixture();
    let listener = UnixListener::bind(root().join("retry-peer.sock")).unwrap();
    let worker = thread::spawn({
        let request = request.clone();
        let result = result.clone();
        move || {
            for reply in [None, Some(Reply::TerminalRetried(Box::new(result)))] {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(hello.request, ClientRequest::Connect { .. }));
                response(
                    &mut peer,
                    &hello,
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof(),
                            resumed: vec![],
                        },
                    },
                );
                let auth: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert_eq!(
                    auth.request,
                    ClientRequest::Authenticate {
                        authority: Authority::default()
                    }
                );
                accepted(&mut peer, &auth);
                let business: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert_eq!(business.proof.as_ref(), Some(&proof()));
                assert_eq!(
                    business.request,
                    ClientRequest::DeviceOperation {
                        operation: Operation::RetryTerminal(Box::new(request.clone())),
                    }
                );
                if let Some(reply) = reply {
                    response(
                        &mut peer,
                        &business,
                        ServerMessage::Response {
                            response: ServerResponse::DeviceOperation { reply },
                        },
                    );
                }
            }
        }
    });

    crate::device::select(Some("fixture")).unwrap();
    let cleanup = crate::device::Cleanup;
    assert!(
        matches!(super::retry_terminal(request.clone()), Err(message) if message.contains("Choose Retry to check again"))
    );
    let retried = super::retry_terminal(request).unwrap();
    assert_eq!(retried.session, result.session);
    assert_eq!(retried.worker, result.worker);
    assert_eq!(retried.proof, proof());
    assert_eq!(
        retried.socket,
        crate::terminal::existing_daemon_socket_path().unwrap()
    );
    worker.join().unwrap();
    drop(cleanup);
    let commands = fs::read_to_string(root().join("ssh-commands")).unwrap();
    assert_eq!(
        commands
            .lines()
            .filter(|command| command.ends_with("--no-start daemon bridge"))
            .count(),
        2
    );
    assert!(
        commands
            .lines()
            .all(|command| command.contains(" --no-start daemon bridge"))
    );
}
