//! Real CLI/framed-private-peer controls; no daemon or provider is launched.
use super::*;
use cagents::{agent_execution::AUTHORITY_ENV, model::TerminalId};
use cagents::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, TerminalDescriptor, daemon_socket_path,
        read_frame, write_frame,
    },
    work::{Column, Item, ItemKey, RemovalPlan, Removed, Request, Response},
    worktree_content::{Inspection, Verdict},
};
use std::{
    ffi::OsString,
    fs::{self, File},
    os::unix::{
        ffi::OsStringExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

const ROLE: &str = "CAGENTS_TEST_AUTHORITY_ENVIRONMENT_ROLE";
// This is inert and accepted ONLY by the private fake peer below.
const FAKE_AUTHORITY: &str = "d261c6ec-12f5-4ba6-a5bc-1277849491a3";

#[test]
fn present_authority_never_downgrades_terminal_or_work_cli_to_user() {
    let selector = thread::current().name().unwrap().to_owned();
    let Some(role) = std::env::var_os(ROLE) else {
        for role in ["non-unicode", "empty", "utf8", "full", "user"] {
            let private = tempfile::Builder::new().prefix("ae-").tempdir().unwrap();
            for leaf in ["home", "runtime", "config", "data", "cache"] {
                let path = private.path().join(leaf);
                fs::create_dir(&path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let stdout = private.path().join("stdout");
            let stderr = private.path().join("stderr");
            let mut command = Command::new(std::env::current_exe().unwrap());
            // Fixed fixture environments exist only in these self-exec fake-
            // peer children. Never inspect/copy/clear the parent's capability.
            command
                .env_clear()
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .current_dir(private.path())
                .env(ROLE, role)
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", private.path().join("home"))
                .env("XDG_RUNTIME_DIR", private.path().join("runtime"))
                .env("XDG_CONFIG_HOME", private.path().join("config"))
                .env("XDG_DATA_HOME", private.path().join("data"))
                .env("XDG_CACHE_HOME", private.path().join("cache"))
                .stdin(Stdio::null())
                .stdout(File::create(&stdout).unwrap())
                .stderr(File::create(&stderr).unwrap());
            match role {
                "non-unicode" => {
                    command.env(AUTHORITY_ENV, OsString::from_vec(vec![0xff]));
                }
                "empty" => {
                    command.env(AUTHORITY_ENV, "");
                }
                "utf8" | "full" => {
                    command.env(AUTHORITY_ENV, FAKE_AUTHORITY);
                }
                "user" => {}
                _ => unreachable!(),
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("private authority fixture timed out: {role}");
                }
                thread::sleep(Duration::from_millis(5));
            };
            assert!(fs::metadata(&stdout).unwrap().len() <= 1024 * 1024);
            assert!(fs::metadata(&stderr).unwrap().len() <= 1024 * 1024);
            let stdout = fs::read_to_string(stdout).unwrap();
            let stderr = fs::read_to_string(stderr).unwrap();
            assert!(status.success(), "{role}: {stdout}\n{stderr}");
            assert!(stdout.contains(&format!("test {selector} ...")));
            assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
            assert!(!stdout.contains(FAKE_AUTHORITY));
            assert!(!stderr.contains(FAKE_AUTHORITY));
            let errors = stderr
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect::<Vec<_>>();
            assert_eq!(
                errors.len(),
                match role {
                    "user" | "full" => 0,
                    "utf8" => 5,
                    _ => 8,
                }
            );
            assert!(errors.iter().all(|error| error["ok"] == false
                && error["error"]["details"]["code"] == "permission_denied"));
        }
        return;
    };
    let role = role.to_str().unwrap().to_owned();
    let socket = daemon_socket_path().unwrap();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = cagents::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("fixture-host"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-incarnation"),
    };
    let root = std::env::current_dir().unwrap();
    let peer_role = role.clone();
    let server = thread::spawn(move || {
        let mut authenticated = 0;
        let mut operations = 0;
        let mut reads = 0;
        // An agent that may change only its own sessions hears so before a
        // removal or restore is prepared, so it asks for nothing more.
        let others: &[&str] = if permits_work(&peer_role) {
            &["plan", "remove"]
        } else {
            &["plan", "landed", "restore"]
        };
        for &operation in ["spawn", "write", "close", "pin", "unpin"]
            .iter()
            .chain(others)
        {
            // Every caller, User --no-start included, makes its request on the
            // connection that first reached the daemon (#3951), once a scoped
            // terminal or service context named itself on it.
            let mut stream = accept(&listener);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(connect.version, PROTOCOL_VERSION);
            assert_eq!(connect.request_id, 1);
            assert_eq!(connect.proof, None);
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            respond(
                &mut stream,
                &proof,
                1,
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            );
            let mut next = 2;
            let mut request = receive(&mut stream, &proof, &mut next);
            if peer_role != "user" {
                let ClientRequest::Authenticate { authority } = &request.request else {
                    panic!("mutation skipped authentication");
                };
                authenticated += 1;
                assert_eq!(
                    authority.token(),
                    Some(if matches!(peer_role.as_str(), "utf8" | "full") {
                        FAKE_AUTHORITY
                    } else {
                        ""
                    })
                );
                if !matches!(peer_role.as_str(), "utf8" | "full") {
                    refuse(&mut stream, &proof, request.request_id);
                    assert!(
                        read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none(),
                        "invalid authority proceeded to mutation"
                    );
                    continue;
                }
                respond(
                    &mut stream,
                    &proof,
                    request.request_id,
                    ServerResponse::Accepted,
                );
                request = receive(&mut stream, &proof, &mut next);
                if matches!(operation, "plan" | "landed" | "restore") {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ChatCapacityInspect
                    ));
                    if peer_role == "utf8" {
                        refuse(&mut stream, &proof, request.request_id);
                        assert!(
                            read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none(),
                            "a refused agent's removal was prepared"
                        );
                        continue;
                    }
                    respond(&mut stream, &proof, request.request_id, capacity_fixture());
                    request = receive(&mut stream, &proof, &mut next);
                }
            } else {
                assert!(!matches!(
                    request.request,
                    ClientRequest::Authenticate { .. }
                ));
            }
            // A Work command naming no project first reads the open ones, to
            // cover the one containing the current directory; this fixture
            // has none. Removal reuses the scope its plan read.
            if matches!(operation, "pin" | "unpin" | "plan") {
                assert!(matches!(
                    request.request,
                    ClientRequest::ReadWorkspaceMetadata {
                        query: cagents::workspace_model::metadata::Query::Projects
                    }
                ));
                respond(
                    &mut stream,
                    &proof,
                    request.request_id,
                    ServerResponse::WorkspaceMetadata(
                        cagents::workspace_model::metadata::Reply::Projects {
                            identity: uuid::Uuid::nil(),
                            projects: Vec::new(),
                        },
                    ),
                );
                request = receive(&mut stream, &proof, &mut next);
            }
            let attached = if matches!(operation, "write" | "close") {
                let ClientRequest::Attach {
                    terminal_id,
                    after_generation,
                    after_event_sequence,
                } = request.request
                else {
                    panic!("terminal command omitted attachment");
                };
                assert_eq!((after_generation, after_event_sequence), (0, 0));
                let recipe = cagents::model::LaunchRecipe::shell(root.clone()).unwrap();
                respond(
                    &mut stream,
                    &proof,
                    request.request_id,
                    ServerResponse::Attached {
                        terminal: TerminalDescriptor::relaunchable(terminal_id, recipe, None),
                    },
                );
                synchronize(&mut stream, &proof, terminal_id);
                request = receive(&mut stream, &proof, &mut next);
                Some(terminal_id)
            } else {
                None
            };
            let response = match (operation, request.request) {
                ("spawn", ClientRequest::Spawn { session, .. }) => {
                    let mut terminal = TerminalDescriptor::relaunchable(
                        session.id,
                        session.launch.clone(),
                        session.transcript_path.clone(),
                    );
                    terminal.session = session;
                    ServerResponse::Spawned { terminal }
                }
                ("write", ClientRequest::Input { terminal_id, bytes }) => {
                    assert_eq!(Some(terminal_id), attached);
                    assert_eq!(bytes, b"fixture-input");
                    ServerResponse::Accepted
                }
                ("close", ClientRequest::ShutdownTerminal { terminal_id }) => {
                    assert_eq!(Some(terminal_id), attached);
                    ServerResponse::Accepted
                }
                ("pin" | "unpin", ClientRequest::Work(Request::Pin { item, column, .. })) => {
                    assert_eq!(item, "fixture-branch");
                    assert_eq!(
                        column,
                        if operation == "pin" {
                            Some(Column::Active)
                        } else {
                            None
                        }
                    );
                    ServerResponse::Work(Response::Pinned(Box::new(item_fixture(&root))))
                }
                ("plan", ClientRequest::Work(Request::RemovalPlan { item, fetch, .. })) => {
                    assert_eq!(item, "fixture-branch");
                    assert!(!fetch);
                    reads += 1;
                    ServerResponse::Work(Response::RemovalPlan(Box::new(plan_fixture(&root))))
                }
                ("remove", ClientRequest::Work(Request::Remove(removal))) => {
                    assert_eq!(removal.item, "fixture-branch");
                    assert_eq!(removal.token, "fixture-content");
                    ServerResponse::Work(Response::Removed(Box::new(Removed {
                        project: root.clone(),
                        path: root.join("uncreated-worktree"),
                        snapshot: None,
                        deleted_branch: None,
                        branch_error: None,
                    })))
                }
                _ => panic!("unexpected CLI operation"),
            };
            if operation != "plan" {
                operations += 1;
                if peer_role == "utf8" && matches!(operation, "pin" | "unpin") {
                    // The fake actor can use its terminal controls, but cannot
                    // mutate Work. This proves framing/refusal, not a daemon grant.
                    refuse(&mut stream, &proof, request.request_id);
                    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
                    continue;
                }
            }
            let spawned = match &response {
                ServerResponse::Spawned { terminal } => Some(terminal.session.id),
                _ => None,
            };
            respond(&mut stream, &proof, request.request_id, response);
            if let Some(terminal_id) = spawned {
                synchronize(&mut stream, &proof, terminal_id);
            }
            // An accepted Close already retired the subscription; it sends no Detach.
            if let Some(expected) = attached.filter(|_| operation != "close") {
                let detach = receive(&mut stream, &proof, &mut next);
                assert!(
                    matches!(detach.request, ClientRequest::Detach { terminal_id } if terminal_id == expected)
                );
                respond(
                    &mut stream,
                    &proof,
                    detach.request_id,
                    ServerResponse::Detached,
                );
            }
            assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
        }
        let (read, named, done) = match peer_role.as_str() {
            "user" => (1, 0, 6),
            "full" => (1, 7, 6),
            "utf8" => (0, 8, 5),
            _ => (0, 8, 0),
        };
        assert_eq!((reads, authenticated, operations), (read, named, done));
    });
    let id = TerminalId::new().to_string();
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.to_str().unwrap();
    let mut commands = vec![
        vec!["terminal", "spawn", "--cwd", cwd, "--", "/bin/true"],
        vec!["terminal", "write", &id, "fixture-input"],
        vec!["terminal", "close", &id],
        vec!["work", "pin", "fixture-branch", "active"],
        vec!["work", "unpin", "fixture-branch"],
        vec!["work", "rm", "fixture-branch", "--yes"],
    ];
    if !permits_work(&role) {
        commands.push(vec!["work", "rm", "--landed", "--project", cwd, "--yes"]);
        commands.push(vec!["work", "restore", "1-abc"]);
    }
    for command in commands {
        let mut argv = vec!["cagents", "--json", "--no-start"];
        let permitted = permits_work(&role) || (role == "utf8" && command[0] == "terminal");
        argv.extend(command);
        assert_eq!(
            super::run_from(argv),
            if permitted {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        );
    }
    server.join().unwrap();
    let authority = Authority::from_environment();
    assert_eq!(
        format!("{authority:?}"),
        if role == "user" {
            "Authority::User"
        } else {
            "Authority::Session(<redacted>)"
        }
    );
}

/// The saved Linear key opens to an agent on the daemon's word alone: one it
/// refuses, whether by its authority or by its approvals, stays refused.
#[test]
fn only_the_daemon_says_an_agent_has_full_approvals() {
    for (authenticates, permitted) in [(true, true), (true, false), (false, false)] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("fixture-host"),
                boot_id: BootId::new("fixture-boot"),
                host_incarnation: HostIncarnation::new("fixture-incarnation"),
            };
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            respond(
                &mut peer,
                &proof,
                connect.request_id,
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            );
            let mut next = connect.request_id + 1;
            let request = receive(&mut peer, &proof, &mut next);
            let ClientRequest::Authenticate { authority } = &request.request else {
                panic!("the caller must name itself first");
            };
            assert_eq!(authority.token(), Some(FAKE_AUTHORITY));
            if authenticates {
                respond(
                    &mut peer,
                    &proof,
                    request.request_id,
                    ServerResponse::Accepted,
                );
                let request = receive(&mut peer, &proof, &mut next);
                assert!(matches!(
                    request.request,
                    ClientRequest::ChatCapacityInspect
                ));
                if permitted {
                    respond(&mut peer, &proof, request.request_id, capacity_fixture());
                } else {
                    refuse(&mut peer, &proof, request.request_id);
                }
            } else {
                refuse(&mut peer, &proof, request.request_id);
            }
            assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
        });
        let client = ControlClient::from_stream(stream).unwrap();
        assert_eq!(
            has_full_approvals(client, Authority::session(FAKE_AUTHORITY.into())),
            permitted
        );
        server.join().unwrap();
    }
}

/// Whether the fake peer lets `role` change the Work board, as the daemon
/// lets the person and an agent with Full approvals.
fn permits_work(role: &str) -> bool {
    matches!(role, "user" | "full")
}

fn capacity_fixture() -> ServerResponse {
    ServerResponse::ChatCapacity {
        capacity: cagents::terminal::ipc::ChatCapacity {
            used: 0,
            resident: 0,
            spawning: 0,
            limit: 1,
            residents: Vec::new(),
            omitted_residents: 0,
        },
        persistence_warning: None,
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    let mut target = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(listener),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut target, 1, 5000) }, 1);
    let (stream, _) = cagents::descriptor::accept(listener).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
}
fn receive(stream: &mut UnixStream, proof: &HostSessionProof, next: &mut u64) -> ClientEnvelope {
    let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
    assert_eq!(request.version, PROTOCOL_VERSION);
    assert_eq!(request.proof, Some(proof.clone()));
    assert_eq!(request.request_id, *next);
    *next += 1;
    request
}
fn synchronize(stream: &mut UnixStream, proof: &HostSessionProof, terminal_id: TerminalId) {
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: proof.clone(),
            message: ServerMessage::Synchronized {
                terminal_id,
                generation: 0,
                event_sequence: 0,
            },
        },
    )
    .unwrap();
}

fn respond(
    stream: &mut UnixStream,
    proof: &HostSessionProof,
    request_id: u64,
    response: ServerResponse,
) {
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof.clone(),
            message: ServerMessage::Response { response },
        },
    )
    .unwrap();
}
fn refuse(stream: &mut UnixStream, proof: &HostSessionProof, request_id: u64) {
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof.clone(),
            message: ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "Fixture caller is not permitted",
                false,
            )),
        },
    )
    .unwrap();
}
fn item_fixture(root: &Path) -> Item {
    Item {
        project: root.to_owned(),
        project_name: "fixture".into(),
        key: ItemKey::Branch("fixture-branch".into()),
        branch: Some("fixture-branch".into()),
        worktree: None,
        head: None,
        comparison: None,
        dirty: None,
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::Active,
        derived: Column::Active,
        pinned: true,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    }
}
fn plan_fixture(root: &Path) -> RemovalPlan {
    RemovalPlan {
        project: root.to_owned(),
        project_name: "fixture".into(),
        item: "fixture-branch".into(),
        inspection: Inspection {
            path: root.join("uncreated-worktree"),
            branch: Some("fixture-branch".into()),
            head: None,
            verdict: Verdict::CommitsKept,
            landed_in: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            untracked_bytes: 0,
            filtered: Vec::new(),
            nested: Vec::new(),
            ignored: Vec::new(),
            ignored_total: 0,
            token: Some("fixture-content".into()),
        },
        merged_pull_request: None,
        blocker: None,
    }
}
