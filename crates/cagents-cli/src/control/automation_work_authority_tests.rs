//! Public CLI entry over private framed peers. Synthetic credentials establish
//! transport fidelity, not production Host authorization or provider behavior.
use super::*;
use cagents::{
    automations::Request as AutomationRequest,
    candidates::Request as CandidateRequest,
    commands::Request as CommandRequest,
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::ProtocolError,
    work::{Board, Column, Request as WorkRequest, Response as WorkResponse, Scope},
};
use std::{
    cell::Cell,
    fs::{self, File},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt, net::UnixListener},
    thread::JoinHandle,
};

const ROLE: &str = "CAGENTS_TEST_AUTOMATION_WORK_ROLE";
const ROOT: &str = "CAGENTS_TEST_AUTOMATION_WORK_ROOT";
const SSH_MARKER: &str = "CAGENTS_TEST_AUTOMATION_WORK_SSH_MARKER";
const TOKEN: &str = "synthetic-automation-work-original-scope";
const REFUSAL: &str = "Private business request refused";

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("automation-work-fixture"),
        boot_id: BootId::new("automation-work-fixture"),
        host_incarnation: HostIncarnation::new("automation-work-fixture"),
    }
}

fn reply(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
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

fn next(peer: &mut UnixStream) -> ClientEnvelope {
    let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(request.proof.as_ref(), Some(&proof()));
    request
}

#[derive(Debug, Clone, Copy)]
enum Business {
    Proposal,
    Command,
    Pin,
    List,
    CreateCandidate,
}

const BUSINESSES: [Business; 5] = [
    Business::Proposal,
    Business::Command,
    Business::Pin,
    Business::List,
    Business::CreateCandidate,
];

struct Peer(Option<JoinHandle<UnixListener>>);
impl Peer {
    fn new(
        business: Business,
        proposal: uuid::Uuid,
        project: PathBuf,
        authority: Authority,
    ) -> Self {
        let socket = daemon_socket_path().unwrap();
        assert!(socket.starts_with(PathBuf::from(std::env::var_os(ROOT).unwrap())));
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        if socket.exists() {
            fs::remove_file(&socket).unwrap();
        }
        let listener = cagents::descriptor::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(Some(thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut peer = loop {
                match cagents::descriptor::accept(&listener) {
                    Ok((peer, _)) => break peer,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "CLI did not reach its private peer"
                        );
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("private listener: {error}"),
                }
            };
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer.set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let hello = read_frame::<ClientEnvelope>(&mut peer)
                .unwrap()
                .expect("the first connection handshakes");
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            assert!(hello.proof.is_none());
            reply(
                &mut peer,
                &hello,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: vec![],
                    },
                },
            );
            let mut request = read_frame::<ClientEnvelope>(&mut peer)
                .unwrap()
                .expect("the same connection carries the business request");
            assert_eq!(request.proof.as_ref(), Some(&proof()));
            if matches!(business, Business::Pin) && authority.token().is_some() {
                assert!(matches!(&request.request,
                    ClientRequest::Authenticate { authority: actual } if actual == &authority));
                reply(
                    &mut peer,
                    &request,
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                );
                request = next(&mut peer);
            }
            // A listing first reads the open projects, to cover the one
            // containing the current directory; this fixture has none.
            if matches!(business, Business::List) {
                assert!(matches!(
                    &request.request,
                    ClientRequest::ReadWorkspaceMetadata {
                        query: cagents::workspace_model::metadata::Query::Projects
                    }
                ));
                reply(
                    &mut peer,
                    &request,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceMetadata(
                            cagents::workspace_model::metadata::Reply::Projects {
                                identity: uuid::Uuid::nil(),
                                projects: vec![],
                            },
                        ),
                    },
                );
                request = next(&mut peer);
            }
            match business {
                Business::Proposal => assert!(matches!(&request.request,
                    ClientRequest::Automation { authority: actual, operation: AutomationRequest::Proposal { id } }
                        if actual == &authority && *id == proposal)),
                Business::Command => assert!(matches!(&request.request,
                    ClientRequest::Command { authority: actual, operation: CommandRequest::Show { id } }
                        if actual == &authority && *id == proposal)),
                Business::Pin => assert!(matches!(&request.request,
                    ClientRequest::Work(WorkRequest::Pin { scope: Scope::Project(actual), item, column: Some(Column::Active) })
                        if actual == &project && item == "topic")),
                Business::List => assert!(matches!(
                    &request.request,
                    ClientRequest::Work(WorkRequest::Board {
                        scope: Scope::All,
                        fresh: false
                    })
                )),
                Business::CreateCandidate => assert!(matches!(&request.request,
                    ClientRequest::Candidates { authority: actual, request: CandidateRequest::Create { id, title, description, directory: Some(directory), base_branch: Some(base) } }
                        if actual == &authority && *id == proposal && title == "Prepared change" && description == "## What changed" && directory == &project && base == "main")),
            }
            if matches!(business, Business::List) {
                reply(
                    &mut peer,
                    &request,
                    ServerMessage::Response {
                        response: ServerResponse::Work(WorkResponse::Board(Board {
                            generated_at_unix_ms: 1,
                            stale_after_days: 7,
                            projects: vec![],
                            items: vec![],
                            linear_unavailable: None,
                        })),
                    },
                );
            } else {
                reply(
                    &mut peer,
                    &request,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::PermissionDenied,
                        REFUSAL,
                        false,
                    )),
                );
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no extra request, Authenticate on a global read, or User retry"
            );
            listener
        })))
    }

    fn finished(mut self) {
        let listener = self.0.take().unwrap().join().unwrap();
        assert!(
            matches!(cagents::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "no fallback connection after the business reply"
        );
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

fn arguments(business: Business, proposal: uuid::Uuid, project: &Path) -> Vec<OsString> {
    let mut arguments = vec![OsString::from("cagents"), OsString::from("--json")];
    match business {
        Business::Proposal => arguments.extend([
            "automation".into(),
            "proposal".into(),
            proposal.to_string().into(),
        ]),
        Business::Command => {
            arguments.extend(["command".into(), "show".into(), proposal.to_string().into()])
        }
        Business::Pin => arguments.extend([
            "work".into(),
            "pin".into(),
            "topic".into(),
            "active".into(),
            "--project".into(),
            project.as_os_str().to_owned(),
        ]),
        Business::List => arguments.extend(["work".into(), "list".into()]),
        Business::CreateCandidate => arguments.extend([
            "candidates".into(),
            "create".into(),
            "Prepared change".into(),
            "--id".into(),
            proposal.to_string().into(),
            "--description".into(),
            "## What changed".into(),
            "--directory".into(),
            project.as_os_str().to_owned(),
            "--base-branch".into(),
            "main".into(),
        ]),
    }
    arguments
}

fn exercise_local(role: &str) {
    let private = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let project = private.join("project");
    fs::create_dir(&project).unwrap();
    let authority = Authority::from_environment();
    let scoped = authority.token().is_some();
    let no_start = role == "user-no-start";
    let mut routing = Vec::new();
    for business in BUSINESSES {
        let proposal = uuid::Uuid::new_v4();
        let peer = Peer::new(business, proposal, project.clone(), authority.clone());
        let staged = Cell::new(0);
        let mut args = arguments(business, proposal, &project);
        if no_start {
            args.insert(1, "--no-start".into());
        }
        let result = run_from_with_staged_lookup(args, |_, recover| {
            staged.set(staged.get() + 1);
            assert_eq!(recover, !no_start);
            Ok(None)
        });
        assert_eq!(
            result,
            match business {
                Business::List => ExitCode::SUCCESS,
                Business::Proposal
                | Business::Command
                | Business::Pin
                | Business::CreateCandidate => ExitCode::FAILURE,
            }
        );
        peer.finished();
        routing.push((business, staged.get()));
    }
    // Readiness hands its connection to the request, so each route shows in
    // how its command reports the daemon once it is gone.
    for business in BUSINESSES {
        let mut args = arguments(business, uuid::Uuid::new_v4(), &project);
        if no_start {
            args.insert(1, "--no-start".into());
        }
        startup_route::run_absent(args);
    }
    // Drive every business envelope before checking routing, so a routing
    // failure is reported only after each request reached its business peer.
    for (business, staged) in routing {
        assert_eq!(
            staged,
            usize::from(!scoped),
            "{business:?}: scoped services must bypass staged owner lookup/recovery after reaching business dispatch"
        );
    }
}

fn exercise_remote() {
    let private = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let devices = cagents::device::configuration_path().unwrap();
    fs::create_dir_all(devices.parent().unwrap()).unwrap();
    fs::write(devices, br#"{"devices":[{"name":"fixture-remote","host":"scope-fixture.invalid","executable":"cagents"}]}"#).unwrap();
    for (index, business) in BUSINESSES.into_iter().enumerate() {
        let proposal = uuid::Uuid::new_v4();
        let mut args = arguments(business, proposal, &private.join("project"));
        // Device selection is immutable for this process. Later commands use
        // the already selected device rather than failing a second selection.
        if index == 0 {
            args.splice(1..1, ["--device".into(), "fixture-remote".into()]);
        }
        let staged = Cell::new(0);
        let result = run_from_with_staged_lookup(args, |_, _| {
            staged.set(staged.get() + 1);
            Ok(None)
        });
        assert_eq!(result, ExitCode::FAILURE);
        assert!(cagents::device::is_remote());
        assert_eq!(cagents::device::selected().unwrap().name, "fixture-remote");
        assert_eq!(staged.get(), 0);
    }
    let project = private.join("project");
    fs::create_dir(&project).unwrap();
    // The remote project name collides with a checkout in the caller's directory.
    assert_eq!(
        project_argument("project".into()).unwrap(),
        Path::new("project")
    );
    assert_eq!(project_argument(project.clone()).unwrap(), project);
    let remote_checkout = private.join("home/checkout");
    assert_eq!(
        format::location(&remote_checkout, None),
        remote_checkout.display().to_string()
    );
}

#[test]
fn services_keep_captured_scope_before_routing_and_readiness() {
    if let Some(role) = std::env::var_os(ROLE) {
        let role = role.to_str().unwrap();
        if role.starts_with("remote-") {
            exercise_remote();
        } else {
            exercise_local(role);
        }
        return;
    }
    let selector = thread::current().name().unwrap().to_owned();
    for role in [
        "user",
        "user-no-start",
        "present",
        "empty",
        "non-unicode",
        "remote-present",
        "remote-empty",
        "remote-non-unicode",
    ] {
        let private = tempfile::Builder::new().prefix("aw-").tempdir().unwrap();
        let private_root = private.path().canonicalize().unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache", "state", "bin"] {
            let path = private_root.join(leaf);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let marker = private_root.join("ssh-called");
        let ssh = private_root.join("bin/ssh");
        fs::write(&ssh, b"#!/bin/sh\n{ printf '%s\\n' \"$@\"; export -p; } >> \"$CAGENTS_TEST_AUTOMATION_WORK_SSH_MARKER\"\nexit 1\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let stdout = private_root.join("stdout");
        let stderr = private_root.join("stderr");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
            .current_dir(&private_root)
            .env(ROLE, role)
            .env(ROOT, &private_root)
            .env(SSH_MARKER, &marker)
            .env("PATH", private_root.join("bin"))
            .env("HOME", private_root.join("home"))
            .env("XDG_RUNTIME_DIR", private_root.join("runtime"))
            .env("XDG_CONFIG_HOME", private_root.join("config"))
            .env("XDG_DATA_HOME", private_root.join("data"))
            .env("XDG_CACHE_HOME", private_root.join("cache"))
            .env("XDG_STATE_HOME", private_root.join("state"))
            .stdin(Stdio::null())
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap());
        let scope_role = role.strip_prefix("remote-").unwrap_or(role);
        if !scope_role.starts_with("user") {
            command.env(
                cagents::agent_execution::AUTHORITY_ENV,
                match scope_role {
                    "present" => OsString::from(TOKEN),
                    "empty" => OsString::new(),
                    "non-unicode" => OsString::from_vec(vec![0xff]),
                    _ => unreachable!(),
                },
            );
        }
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(35);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("private CLI child exceeded its bound: {role}");
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(fs::metadata(&stdout).unwrap().len() <= 1024 * 1024);
        assert!(fs::metadata(&stderr).unwrap().len() <= 1024 * 1024);
        let stdout = fs::read_to_string(stdout).unwrap();
        let stderr = fs::read_to_string(stderr).unwrap();
        assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN));
        assert!(status.success(), "{role}: {stdout}\n{stderr}");
        assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
        let outputs = stdout
            .lines()
            // The harness may prefix its first captured line with the test
            // name; each CLI result itself remains a single JSON object.
            .filter_map(|line| line.find('{').map(|start| &line[start..]))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        if role.starts_with("remote-") {
            assert!(outputs.is_empty(), "remote preflight must emit no success");
        } else {
            assert_eq!(outputs.len(), 1, "list only");
            assert_eq!(outputs[0]["command"], "work.list");
            assert_eq!(outputs[0]["ok"], true);
        }
        if !role.starts_with("remote-") {
            // Scoped services use the existing endpoint; ordinary User
            // readiness stays intact.
            let route =
                startup_route::Route::of(!role.starts_with("user"), role == "user-no-start");
            startup_route::assert_absent_routes(&stderr, &[route; BUSINESSES.len()]);
        }
        let errors = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|error| !startup_route::reports_absent_daemon(error))
            .collect::<Vec<_>>();
        assert_eq!(
            errors.len(),
            if role.starts_with("remote-") {
                BUSINESSES.len()
            } else {
                BUSINESSES.len() - 1
            }
        );
        for error in errors {
            assert_eq!(error["ok"], false);
            if role.starts_with("remote-") {
                // The session reaches the device, which this fixture's SSH
                // cannot: a connection failure, not a refusal.
                assert_eq!(error["error"]["kind"], "device", "{error}");
            } else {
                assert_eq!(error["error"]["kind"], "protocol");
                assert_eq!(
                    error["error"]["details"]["code"],
                    serde_json::to_value(ProtocolErrorCode::PermissionDenied).unwrap()
                );
                assert!(
                    error["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains(REFUSAL)
                );
            }
        }
        if role.starts_with("remote-") {
            let ssh = fs::read_to_string(&marker).expect("a hosted session reaches the device");
            assert!(
                // `export -p` is the shell's own, so it lists the environment
                // even though PATH holds only this fixture's ssh.
                ssh.contains("XDG_STATE_HOME")
                    && !ssh.contains(TOKEN)
                    && !ssh.contains(cagents::agent_execution::AUTHORITY_ENV),
                "SSH must never carry the session's capability: {ssh}"
            );
        } else {
            assert!(!marker.exists());
        }
    }
}
