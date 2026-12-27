use crate::{acp_settings, console_fixture, host_fixture, private_cli_capture};
use cagents::{
    chat::Session,
    model::HostSessionProof,
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
};
use console_fixture::DAEMON_ENVIRONMENT;
use host_fixture::{PrivateHostFixture, retained_fixture};
use serde_json::Value;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};

// Exercise the shipped CLI, daemon, actual PTY console and provider protocol
// together. Every filesystem path and subprocess belongs to this fixture.
type Fixture = PrivateHostFixture;

impl PrivateHostFixture {
    fn with_claude() -> Self {
        Self::with_provider(include_str!(
            "../../../../tests/fixtures/execution-console-claude.sh"
        ))
    }

    fn with_provider(script: &str) -> Self {
        Self::with_programs(|root| Self::install_program(root, "claude", script))
    }

    fn with_programs(install: impl FnOnce(&Path)) -> Self {
        let mut fixture = Self::with_programs_unstarted(install);
        fixture.start_daemon();
        fixture
    }

    #[cfg(target_os = "linux")]
    fn install_antigravity(&self) -> std::path::PathBuf {
        self.install_acp("agy", "agy")
    }

    /// Muse, signed in with its own command, behind a wrapper of the person's
    /// own whose options must not reach `muse-upstream acp`.
    #[cfg(target_os = "linux")]
    fn install_muse(&self) -> std::path::PathBuf {
        let root = self.root.path();
        Self::install_program(
            root,
            "muse",
            "#!/bin/sh\nexec muse-upstream --approval-mode never --disable-sandbox \"$@\"\n",
        );
        fs::create_dir_all(root.join("config/muse")).unwrap();
        let state = self.install_acp("muse", "muse-upstream");
        let login = DAEMON_ENVIRONMENT
            .command(root, root.join("bin/muse-upstream"))
            .arg("login")
            .env("FAKE_ACP_LOGIN_SECONDS", "0")
            .output()
            .unwrap();
        assert!(login.status.success(), "{login:?}");
        state
    }

    /// Installs the offline ACP agent as `program`, and returns where it keeps
    /// its state.
    #[cfg(target_os = "linux")]
    fn install_acp(&self, shape: &str, program: &str) -> std::path::PathBuf {
        let root = self.root.path();
        let state = root.join("acp").join(shape);
        fs::create_dir_all(&state).unwrap();
        self.install_peer(
            "acp/fake-acp-agent.py",
            include_str!("../../../../tests/fixtures/fake-acp-agent.py"),
        );
        Self::install_program(
            root,
            program,
            include_str!("../../../../tests/fixtures/fixture-acp.sh"),
        );
        state
    }

    /// Installs the offline Oh My Pi peer, and returns the log of what each of
    /// its processes is started with and asked.
    #[cfg(target_os = "linux")]
    fn install_omp(&self) -> std::path::PathBuf {
        let root = self.root.path();
        self.install_peer(
            "omp/omp-child-errors.py",
            include_str!("../../../../tests/fixtures/omp-child-errors.py"),
        );
        Self::install_program(
            root,
            "omp",
            include_str!("../../../../tests/fixtures/fixture-omp.sh"),
        );
        let config = root.join("home/.config");
        fs::create_dir_all(&config).unwrap();
        let log = config.join("fixture-omp-frames.log");
        fs::write(&log, "").unwrap();
        log
    }

    /// Writes a peer's file below `libexec`, with the module its scripts are
    /// guarded by.
    #[cfg(target_os = "linux")]
    fn install_peer(&self, peer: &str, source: &str) {
        let root = self.root.path();
        let peer = root.join("libexec").join(peer);
        fs::create_dir_all(peer.parent().unwrap()).unwrap();
        fs::write(peer, source).unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/fixture_home.py"),
            include_str!("../../../../scripts/fixture_home.py"),
        )
        .unwrap();
    }

    fn restart_daemon(&mut self) {
        self.kill_daemon();
        self.start_daemon();
    }

    fn wait(&self, arguments: &[&str], expected_code: i32) -> Value {
        let output = self.output(arguments);
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "{arguments:?}: {output:?}"
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["results"].as_array().unwrap().len(), 1);
        value["data"]["results"][0].clone()
    }

    /// Answers the one prompt an agent waits on, by the ID it is listed with.
    fn answer(&self, agent: &str, action: &str) -> Value {
        let requests = self.cli(&["agent", "requests", agent]);
        assert_eq!(
            requests["requests"].as_array().unwrap().len(),
            1,
            "{requests}"
        );
        let request = requests["requests"][0]["id"].as_str().unwrap();
        self.cli(&["agent", "answer", agent, request, action])
    }
}

#[test]
fn acp_spawn_passes_provider_settings_through_the_cli() {
    use cagents::{
        agent::Provider,
        agent_execution::{Authority, Destination, Operation, Reply, directory},
        descriptor,
        terminal::ipc::{ProtocolError, ProtocolErrorCode},
    };

    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    for directory in ["home", "run", "data", "config", "cache", "tmp", "project"] {
        fs::create_dir(root.path().join(directory)).unwrap();
    }
    let runtime = root.path().join("run");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = runtime.join(cagents::instance::RUNTIME_SUBDIRECTORY);
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = runtime.join(cagents::terminal_ipc::SOCKET_FILE_NAME);
    let listener =
        descriptor::with_socket_address(&socket, |address| descriptor::bind(address)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let project = root.path().join("project");
    let authority = Authority::from_environment();
    let proof = HostSessionProof {
        host_session_id: "acp-cli-contract".into(),
        host_incarnation: "acp-cli-incarnation".into(),
        boot_id: "acp-cli-boot".into(),
    };

    for (provider, model, reasoning, mode) in [
        (Provider::Antigravity, "gemini-4-neon", "high", "plan"),
        (Provider::Muse, "muse-spark-1.2", "xhigh", "manual"),
    ] {
        let prompt = "Read the private checkout.";
        let deadline = Instant::now() + Duration::from_secs(10);
        thread::scope(|scope| {
            let verify = scope.spawn(|| {
                let mut stream = loop {
                    match descriptor::accept(&listener) {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "CLI never connected");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept private CLI: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut exchange = |message| {
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert_eq!(request.version, PROTOCOL_VERSION);
                    let expected_proof =
                        (!matches!(request.request, ClientRequest::Connect { .. }))
                            .then_some(&proof);
                    assert_eq!(request.proof.as_ref(), expected_proof);
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message,
                        },
                    )
                    .unwrap();
                    request.request
                };
                let response = |response| ServerMessage::Response { response };
                assert!(matches!(
                    exchange(response(ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![]
                    })),
                    ClientRequest::Connect { .. }
                ));
                let context = directory::Context {
                    sessions: directory::Sessions {
                        caller: None,
                        scope: directory::Scope::Project(project.clone()),
                        sessions: vec![],
                    },
                    lineage_channel: None,
                };
                let ClientRequest::Agent {
                    authority: actual,
                    operation:
                        Operation::Context {
                            scope: directory::Scope::Containing(path),
                            standing: false,
                        },
                } = exchange(response(ServerResponse::Agent(Reply::Context(context))))
                else {
                    panic!("expected a project context request");
                };
                assert!(actual == authority);
                assert_eq!(path, project);

                let refusal = ProtocolError::new(
                    ProtocolErrorCode::PermissionDenied,
                    "private CLI fixture observed the submission",
                    false,
                );
                let ClientRequest::Agent {
                    authority: actual,
                    operation: Operation::Submit(submit),
                } = exchange(ServerMessage::Error(refusal))
                else {
                    panic!("expected a spawn submission");
                };
                assert!(actual == authority);
                assert_eq!(submit.prompt, prompt);
                let Destination::New(spec) = submit.destination else {
                    panic!("expected a new agent")
                };
                assert_eq!(spec.target.repository, project);
                assert_eq!(spec.target.directory, project);
                assert_eq!(spec.provider, provider);
                assert_eq!(spec.model.as_deref(), Some(model));
                assert_eq!(spec.reasoning_effort.as_deref(), Some(reasoning));
                assert_eq!(spec.permission_mode.as_deref(), Some(mode));
            });
            let spec = private_cli_capture::private_cli(root.path()).args([
                "--no-start",
                "agent",
                "spawn",
                "--provider",
                provider.executable(),
                "--directory",
                project.to_str().unwrap(),
                "--model",
                model,
                "--reasoning-effort",
                reasoning,
                "--permission-mode",
                mode,
                prompt,
            ]);
            let output = private_cli_capture::capture(spec, deadline).unwrap();
            verify.join().unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("private CLI fixture observed the submission"),
                "{error}"
            );
        });
    }
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "requires an external User session to drive the shipped CLI and daemon together"
)]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn acp_spawn_applies_settings_before_prompt_and_preserves_plan_for_followup() {
    use cagents::agent_execution::Authority;

    assert_eq!(
        Authority::from_environment(),
        Authority::default(),
        "run the full CLI and daemon qualification from an external User session"
    );
    #[cfg(target_os = "linux")]
    {
        use cagents::daemon;
        let (_caller, observer) = UnixStream::pair().unwrap();
        let peer = daemon::peer_credentials(&observer).unwrap();
        assert!(
            !cagents_daemon_process::peer_requires_session_authority(&observer, peer),
            "run the full CLI and daemon qualification from an external User session"
        );
    }
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_programs(|root| {
        for (directory, name, source) in [
            (
                "libexec/acp",
                "fake-acp-agent.py",
                include_str!("../../../../tests/fixtures/fake-acp-agent.py"),
            ),
            (
                "scripts",
                "fixture_home.py",
                include_str!("../../../../scripts/fixture_home.py"),
            ),
        ] {
            let path = root.join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join(name), source).unwrap();
        }
        fs::create_dir(root.join("home/.gemini")).unwrap();
        let provider = include_str!("../../../../tests/fixtures/fixture-acp.sh");
        Fixture::install_program(root, "agy", provider);
        Fixture::install_program(root, "muse-upstream", provider);
        Fixture::install_program(root, "muse", "#!/bin/sh\nexec muse-upstream \"$@\"\n");
        let login = DAEMON_ENVIRONMENT
            .spec(root, &root.join("bin/muse-upstream"))
            .env("FAKE_ACP_LOGIN_SECONDS", "0")
            .arg("login");
        let login =
            private_cli_capture::capture(login, Instant::now() + Duration::from_secs(20)).unwrap();
        assert!(login.status.success(), "Muse fixture login: {login:?}");
    });

    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let consult =
        "Review this checkout and outline possible improvements without editing anything.";
    let followup = "Describe the tradeoffs without making changes.";
    let agy = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "agy",
        "--repository",
        project,
        "--model",
        "gemini-4-neon",
        "--reasoning-effort",
        "high",
        "--permission-mode",
        "plan",
        "--wait",
        "--timeout",
        "15",
        consult,
    ]);
    assert_eq!(agy["run"]["state"], "Succeeded", "{agy}");
    let agy_id = agy["agent"]["id"].as_str().unwrap();
    let sent = fixture.cli(&[
        "agent",
        "send",
        agy_id,
        "--wait",
        "--timeout",
        "15",
        followup,
    ]);
    assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");

    let muse_prompt = "Summarize this checkout.";
    let muse = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "muse",
        "--repository",
        project,
        "--permission-mode",
        "manual",
        "--wait",
        "--timeout",
        "15",
        muse_prompt,
    ]);
    assert_eq!(muse["run"]["state"], "Succeeded", "{muse}");

    for (provider, settings, prompts) in [
        (
            "agy",
            &[
                ("model", "gemini-4-neon"),
                ("thought_level", "high"),
                ("mode", "plan"),
            ][..],
            &[consult, followup][..],
        ),
        (
            "muse",
            &[("mode", "promptUnmatched")][..],
            &[muse_prompt][..],
        ),
    ] {
        let log = fixture
            .root
            .path()
            .join("acp")
            .join(provider)
            .join("frames.log");
        let frames: Vec<Value> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        acp_settings::assert_turns(&frames, settings, prompts);
    }
}

struct ChatWire {
    stream: UnixStream,
    proof: Option<HostSessionProof>,
    sequence: u64,
}

impl ChatWire {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut wire = Self {
            stream,
            proof: None,
            sequence: 0,
        };
        assert!(matches!(
            wire.request(ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            }),
            ServerResponse::Connected { .. }
        ));
        wire
    }

    fn request(&mut self, request: ClientRequest) -> ServerResponse {
        self.try_request(request).unwrap()
    }

    fn try_request(
        &mut self,
        request: ClientRequest,
    ) -> Result<ServerResponse, cagents::terminal::ipc::ProtocolError> {
        self.sequence += 1;
        write_frame(
            &mut self.stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: self.sequence,
                proof: self.proof.clone(),
                request,
            },
        )
        .unwrap();
        loop {
            let envelope: ServerEnvelope = read_frame(&mut self.stream).unwrap().unwrap();
            if let Some(expected) = &self.proof {
                assert_eq!(&envelope.proof, expected);
            } else {
                self.proof = Some(envelope.proof.clone());
            }
            if envelope.request_id == Some(self.sequence) {
                return match envelope.message {
                    ServerMessage::Response { response } => Ok(response),
                    ServerMessage::Error(error) => Err(error),
                    message => panic!("unexpected private daemon response: {message:?}"),
                };
            }
        }
    }

    fn attach_visible(&mut self, session: Session) {
        let chat_id = session.id;
        assert!(matches!(
            self.request(ClientRequest::ChatAttach { session }),
            ServerResponse::ChatAttached { .. }
        ));
        assert!(matches!(
            self.request(ClientRequest::ChatVisibility {
                chat_id,
                visible: true,
            }),
            ServerResponse::Accepted
        ));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_unsupported_antigravity_terminal_keeps_the_ask_chat_running() {
    if retained_fixture::run_isolated() {
        return;
    }
    use cagents::agent::antigravity::{TERMINAL_PERMISSION_UNSUPPORTED, settings_path};

    let fixture = Fixture::with_claude();
    let system = fixture.install_antigravity();
    let settings = settings_path(None, &fixture.root.path().join("home"));
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(settings, r#"{"toolPermission":"always-proceed"}"#).unwrap();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "agy",
        "--repository",
        project,
        "--surface",
        "chat",
        "--permission-mode",
        "default",
        "--prompt",
        "Initialize the conversation",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);

    // The executable at the attached conversation's path may have been
    // replaced since that conversation started. Refuse before taking it down.
    fs::write(system.join("version"), "1.5.21\n").unwrap();
    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let mut client = ChatWire::connect(socket);
    let ServerResponse::ChatListed { mut sessions } = client.request(ClientRequest::ChatList)
    else {
        panic!("expected the private daemon's conversation inventory");
    };
    let session = sessions.pop().unwrap();
    let chat_id = session.id;
    client.attach_visible(session);
    let refusal = client
        .try_request(ClientRequest::ChatReturnTerminal { chat_id })
        .unwrap_err();
    assert!(
        refusal.message.contains(TERMINAL_PERMISSION_UNSUPPORTED),
        "{refusal:?}"
    );

    let sent = fixture.cli(&[
        "agent",
        "send",
        agent,
        "Continue in Ask",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");
    fixture.cli(&["agent", "close", agent]);
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_routes_antigravity_agent_models_to_their_available_pool() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let system = fixture.install_antigravity();
    fs::write(system.join("quota-third-party-exhausted"), "").unwrap();
    let alternate_home = fixture.root.path().join("alternate-antigravity");
    let alternate_marks = alternate_home.join("fixture");
    fs::create_dir_all(&alternate_marks).unwrap();
    fs::write(alternate_marks.join("quota-gemini-exhausted"), "").unwrap();
    for home in [
        fixture.root.path().join("home/.gemini"),
        alternate_home.clone(),
    ] {
        let token = cagents::agent::antigravity::oauth_token(&home);
        fs::create_dir_all(token.parent().unwrap()).unwrap();
        fs::write(&token, "{}").unwrap();
        fs::set_permissions(token, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let registered = fixture.cli(&["account", "link", "agy", alternate_home.to_str().unwrap()]);
    let alternate = registered["account"].as_str().unwrap();
    for account in ["agy/system", alternate] {
        let report = fixture.cli(&["account", "info", "--account", account, "--refresh"]);
        assert!(
            report["accounts"][0]["remaining"]
                .as_array()
                .is_some_and(|windows| !windows.is_empty()),
            "{report}"
        );
    }

    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    for (model, account, expected) in [
        ("gpt-oss-120b-medium", None, alternate),
        ("gemini-4-neon", None, "agy/system"),
        ("gpt-oss-120b-medium", Some("agy/system"), "agy/system"),
    ] {
        let mut args = vec![
            "agent",
            "spawn",
            "--provider",
            "agy",
            "--repository",
            project,
            "--model",
            model,
            "--wait",
            "--timeout",
            "15",
        ];
        if let Some(account) = account {
            args.extend(["--account", account]);
        }
        args.push("Explain the fixture project's purpose.");
        let result = fixture.cli(&args);
        assert_eq!(result["run"]["state"], "Succeeded", "{result}");
        assert_eq!(result["agent"]["spec"]["account"], expected, "{result}");
        let session = &result["agent"]["session"];
        let arguments = session["Chat"]["launch"]["recipe"]
            .get("arguments")
            .or_else(|| session["Terminal"]["launch"].get("arguments"))
            .unwrap_or_else(|| panic!("no launch arguments: {session}"));
        let arguments: Vec<String> = serde_json::from_value(arguments.clone()).unwrap();
        assert_eq!(
            cagents::agent::antigravity::selected_home(&arguments),
            Ok((expected == alternate).then_some(alternate_home.as_path())),
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn antigravity_managed_signup_and_removal_keep_the_login_in_its_home() {
    use cagents::{
        account::remote::{Created, Operation as Lifecycle, Settled},
        agent::Provider,
        device_service::{Operation, Reply},
        model::{TerminalContinuity, TerminalId, TerminalSession},
        terminal::ipc::TerminalSpawnOptions,
    };

    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let system = fixture.install_antigravity();
    fs::write(system.join("signed-out"), "").unwrap();
    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let mut wire = ChatWire::connect(socket);
    let lifecycle = |wire: &mut ChatWire, operation: Lifecycle| {
        let response = wire.request(ClientRequest::DeviceOperation {
            operation: Operation::AccountLifecycle { operation },
        });
        let ServerResponse::DeviceOperation {
            reply: Reply::AccountLifecycle(value),
        } = response
        else {
            panic!("unexpected lifecycle response: {response:?}");
        };
        value
    };
    let provider = Provider::Antigravity;
    let created: Created = serde_json::from_value(lifecycle(
        &mut wire,
        Lifecycle::Create {
            provider,
            copy_codex_config: false,
        },
    ))
    .unwrap();
    let launch = created.recipe;
    assert_eq!(
        cagents::agent::antigravity::selected_home(&launch.arguments),
        Ok(Some(created.home.as_path())),
    );
    let terminal_id = TerminalId::new();
    let response = wire.request(ClientRequest::Spawn {
        session: TerminalSession {
            id: terminal_id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
            launch,
        },
        options: TerminalSpawnOptions::default(),
    });
    assert!(
        matches!(response, ServerResponse::Spawned { .. }),
        "{response:?}"
    );

    let token = cagents::agent::antigravity::oauth_token(&created.home);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !token.is_file() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(token.is_file(), "the scoped sign-in never finished");
    assert!(
        !cagents::agent::antigravity::oauth_token(&fixture.root.path().join("home/.gemini"))
            .exists()
    );
    wire.request(ClientRequest::ShutdownTerminal { terminal_id });

    let settled: Settled = serde_json::from_value(lifecycle(
        &mut wire,
        Lifecycle::Register {
            provider,
            key: created.key,
        },
    ))
    .unwrap();
    assert!(matches!(settled, Settled::Registered { .. }), "{settled:?}");
    let id = format!("agy/{}", created.key);
    fixture.cli(&["account", "remove", &id, "--yes"]);
    assert!(token.is_file());
    assert!(
        created
            .home
            .parent()
            .unwrap()
            .join(format!(".released-{}", created.key))
            .is_file()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn antigravity_link_checks_the_device_version_before_saving() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let version = fixture.install_antigravity().join("version");
    let home = fixture.root.path().join("existing-agy-home");
    fs::create_dir(&home).unwrap();
    let link = ["account", "link", "agy", home.to_str().unwrap()];
    let list = || fixture.cli(&["account", "list", "--provider", "agy"])["accounts"].clone();
    let before = list();

    fs::write(&version, "1.5.21\n").unwrap();
    let refused = fixture.output(&link);
    assert!(!refused.status.success(), "{refused:?}");
    let response: Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert!(
        response["error"]["message"].as_str().is_some_and(
            |message| message.contains(cagents::agent::antigravity::ACCOUNT_HOME_UNSUPPORTED)
        ),
        "{response}"
    );
    assert_eq!(list(), before);

    fs::write(&version, "1.5.22\n").unwrap();
    let linked = fixture.cli(&link);
    assert!(
        list()
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == linked["account"])
    );
}

/// How one offline provider holds a turn open, and what it was sent.
#[cfg(target_os = "linux")]
struct HeldPeer {
    provider: &'static str,
    /// The prompt whose turn lasts until `release` exists. The peer removes
    /// the file as it ends the turn.
    held: &'static str,
    /// What the held turn says when it ends.
    says: &'static str,
    release: std::path::PathBuf,
    /// Every frame its processes received, one JSON value a line.
    log: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl HeldPeer {
    /// The offline ACP agent installed as `provider`, whose conversations
    /// belong to `state`.
    fn acp(provider: &'static str, state: &Path) -> Self {
        Self {
            provider,
            held: "Run the tests in the foreground",
            says: "The tests pass.",
            release: state.join("release-foreground"),
            log: state.join("frames.log"),
        }
    }

    fn omp(log: std::path::PathBuf) -> Self {
        Self {
            provider: "omp",
            held: "hold-for-update",
            says: "The held turn finished.",
            release: log.with_file_name("fixture-omp-release-hold"),
            log,
        }
    }

    fn within(&self, late: &str, mut holds: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !holds() {
            assert!(Instant::now() < deadline, "{}: {late}", self.provider);
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The prompts `conversation` was sent, in order, with `None` wherever a
    /// process opened it again from the provider's own records.
    fn heard(&self, conversation: &str) -> Vec<Option<String>> {
        let log = fs::read_to_string(&self.log).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|frame| {
                if let Some(arguments) = frame["arguments"].as_array() {
                    let reopened = arguments
                        .windows(2)
                        .any(|pair| pair[0] == "--resume" && pair[1] == conversation);
                    return reopened.then_some(None);
                }
                if frame["type"] == "prompt" {
                    return Some(Some(frame["message"].as_str().unwrap().to_owned()));
                }
                if frame["params"]["sessionId"] != conversation {
                    return None;
                }
                match frame["method"].as_str()? {
                    "session/load" => Some(None),
                    "session/prompt" => Some(Some(
                        frame["params"]["prompt"][0]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    )),
                    _ => None,
                }
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_antigravity_turn_outlives_its_daemon() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let state = fixture.install_antigravity();
    fs::write(state.join("foreground-seconds"), "600").unwrap();
    turn_outlives_its_daemon(fixture, &HeldPeer::acp("agy", &state));
}

#[cfg(target_os = "linux")]
#[test]
fn an_antigravity_turn_of_a_linked_account_outlives_its_daemon() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let system = fixture.install_antigravity();
    fs::write(system.join("foreground-seconds"), "600").unwrap();
    let selected = fixture.root.path().join("agy linked");
    let token = cagents::agent::antigravity::oauth_token(&selected);
    fs::create_dir_all(token.parent().unwrap()).unwrap();
    fs::write(&token, "{}").unwrap();
    let linked = fixture.cli(&["account", "link", "agy", selected.to_str().unwrap()]);
    let account = linked["account"].as_str().unwrap();
    // If any launch discards the explicit home, the fake system login
    // refuses it, including after the daemon process changes.
    fs::write(system.join("signed-out"), "").unwrap();
    fixture.cli(&["account", "default", "agy", account]);
    let chat = turn_outlives_its_daemon(fixture, &HeldPeer::acp("agy", &selected.join("fixture")));
    assert_eq!(
        cagents::agent::antigravity::selected_home(&chat.launch.recipe.arguments).unwrap(),
        Some(selected.as_path()),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_muse_turn_outlives_its_daemon() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let state = fixture.install_muse();
    fs::write(state.join("foreground-seconds"), "600").unwrap();
    turn_outlives_its_daemon(fixture, &HeldPeer::acp("muse", &state));
}

#[cfg(target_os = "linux")]
#[test]
fn an_oh_my_pi_turn_outlives_its_daemon() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let log = fixture.install_omp();
    turn_outlives_its_daemon(fixture, &HeldPeer::omp(log));
}

/// Kills the daemon in the middle of an agent's turn, which ends while none
/// runs, and then the daemon and the process that kept the chat. The first
/// costs nothing: the same provider process ends its turn and hears the
/// message queued behind it once. After the second, the person reopens the
/// same conversation from the provider's records.
#[cfg(target_os = "linux")]
fn turn_outlives_its_daemon(mut fixture: Fixture, peer: &HeldPeer) -> Session {
    use cagents::daemon::holder_registry::Record;

    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        peer.provider,
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        peer.held,
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let held = accepted["run"]["id"].as_str().unwrap();

    let socket = fixture.socket_path();
    let chats = || {
        let ServerResponse::ChatListed { sessions } =
            ChatWire::connect(&socket).request(ClientRequest::ChatList)
        else {
            panic!("expected the private daemon's chat inventory");
        };
        sessions
    };
    let only_chat = || {
        let [chat]: [Session; 1] = chats().try_into().unwrap();
        chat
    };
    let keeper = |chat: &Session| -> Record {
        let record = socket
            .parent()
            .unwrap()
            .join("native-holders")
            .join(format!("{}.json", chat.id));
        serde_json::from_reader(fs::File::open(record).unwrap()).unwrap()
    };
    peer.within("the held turn never began", || {
        // The conversation has no name before the provider gives it one.
        chats()
            .pop()
            .and_then(|chat| chat.launch.session_id)
            .is_some_and(|conversation| peer.heard(&conversation).len() == 1)
    });
    let original = only_chat();
    let conversation = original.launch.session_id.clone().unwrap();
    let kept = keeper(&original);
    assert!(kept.root.is_current());
    let followup = "Then say what changed";
    let queued = fixture.cli(&["agent", "send", agent, followup]);
    let queued = queued["run"]["id"].as_str().unwrap();

    fixture.kill_daemon();
    fs::write(&peer.release, "").unwrap();
    peer.within("the turn didn't go on without a daemon", || {
        !peer.release.exists()
    });
    fixture.start_daemon();
    let finished = fixture.wait(&["agent", "wait", held, "--timeout", "20"], 0);
    assert_eq!(finished["run"]["state"], "Succeeded", "{finished}");
    assert!(finished.to_string().contains(peer.says), "{finished}");
    let followed = fixture.wait(&["agent", "wait", queued, "--timeout", "20"], 0);
    assert_eq!(followed["run"]["state"], "Succeeded", "{followed}");
    let taken_up = only_chat();
    assert_eq!(taken_up.id, original.id);
    assert_eq!(taken_up.launch.session_id, original.launch.session_id);
    assert_ne!(taken_up.proof, original.proof);
    assert_eq!(keeper(&taken_up), kept);
    assert!(kept.root.is_current());
    let mut heard = vec![Some(peer.held.to_owned()), Some(followup.to_owned())];
    assert_eq!(peer.heard(&conversation), heard);
    let id = original.id.to_string();
    let running = fixture.cli(&["resume", &id]);
    assert_eq!(
        running["sessions"][0]["state"], "already_running",
        "{running}"
    );

    // Nothing kept the chat this time, so the person reopens it.
    fixture.kill_daemon();
    assert_eq!(unsafe { libc::kill(kept.holder.pid, libc::SIGKILL) }, 0);
    peer.within("the provider outlived the process that kept it", || {
        kept.holder.exited() && kept.root.exited()
    });
    fixture.start_daemon();
    let listing = fixture.cli(&["resume", "--list"]);
    assert_eq!(listing["stopped"][0]["session"], id, "{listing}");
    let resumed = fixture.cli(&["resume", &id]);
    assert_eq!(resumed["sessions"][0]["state"], "resumed", "{resumed}");
    assert_eq!(resumed["sessions"][0]["agent"], agent, "{resumed}");
    assert!(resumed["sessions"][0]["note"].is_null(), "{resumed}");
    // The helper that held the chat was killed with it, so another chat goes
    // on with the conversation.
    let reopened = only_chat();
    assert_ne!(reopened.id, original.id);
    assert_eq!(
        resumed["sessions"][0]["running"],
        reopened.id.to_string(),
        "{resumed}"
    );
    assert_eq!(reopened.launch.session_id, original.launch.session_id);
    let last = "Continue the same conversation";
    let sent = fixture.cli(&["agent", "send", agent, last, "--wait", "--timeout", "10"]);
    assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");
    heard.extend([None, Some(last.to_owned())]);
    assert_eq!(peer.heard(&conversation), heard);
    fixture.cli(&["agent", "close", agent]);
    reopened
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn chat_delivery_survives_daemon_restart() {
    if retained_fixture::run_isolated() {
        return;
    }
    use cagents::chat::{Command, ItemContent, NativeContinuity, PromptMode};

    let mut fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "Initialize the conversation",
        "--idempotency-key",
        "chat-delivery-restart",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    fixture.answer(agent, "allow");
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);

    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let attach = || {
        let mut wire = ChatWire::connect(socket);
        let ServerResponse::ChatListed { mut sessions } = wire.request(ClientRequest::ChatList)
        else {
            panic!("expected the private daemon's chat inventory");
        };
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        let session = sessions.pop().unwrap();
        assert!(matches!(
            &session.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        ));
        wire.attach_visible(session.clone());
        (wire, session)
    };
    let (mut wire, original) = attach();
    let chat_id = original.id;
    let deliver = |wire: &mut ChatWire, delivery, text: &str| {
        assert!(matches!(
            wire.request(ClientRequest::ChatDeliver {
                chat_id,
                command: Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
                delivery,
            }),
            ServerResponse::Accepted
        ));
    };
    let wait_for_answer = |wire: &mut ChatWire, marker: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            } = wire.request(ClientRequest::ChatRead {
                chat_id,
                after_generation: None,
            })
            else {
                panic!("expected a retained conversation snapshot");
            };
            if !snapshot.busy
                && snapshot.items.iter().any(|item| {
                    matches!(&item.content, ItemContent::Text { text, .. } if text == marker)
                })
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing provider answer {marker}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };

    let key = uuid::Uuid::new_v4();
    deliver(&mut wire, key, "Send this once");
    fixture.restart_daemon();
    drop(wire);
    let (mut wire, restored) = attach();
    assert_ne!(original.proof, restored.proof);
    assert_eq!(original.id, restored.id);
    assert!(original.launch.session_id.is_some());
    assert_eq!(original.launch.session_id, restored.launch.session_id);
    wait_for_answer(&mut wire, "CONSOLE_RESULT_2");
    deliver(&mut wire, key, "Send this once");
    // The next prompt and result establish that the retained provider is
    // responsive and has already had a chance to consume any duplicate.
    deliver(&mut wire, uuid::Uuid::new_v4(), "Send the next message");
    wait_for_answer(&mut wire, "CONSOLE_RESULT_3");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("prompts")).unwrap(),
        "prompt\nprompt\nprompt\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("spawns")).unwrap(),
        "spawn\n"
    );
}

#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn dead_terminal_close_leaves_the_adopted_native_provider_running() {
    use cagents::{
        close_proof::{CloseProofReply, CloseProofRequest},
        control::ControlClient,
        daemon::holder_registry::Record,
        device_service::{Operation, Reply},
        model::{TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
        workspace_model::removal::TerminalCleanupAuthority,
    };

    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_claude();
    let root = fixture.root.path().to_owned();
    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "Initialize the fixture conversation",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    fixture.answer(agent, "allow");
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);

    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let mut original = ControlClient::connect(socket).unwrap();
    let [chat]: [Session; 1] = original.list_chats().unwrap().try_into().unwrap();
    let thread = chat.launch.session_id.as_deref().unwrap();
    let holder_file = socket
        .parent()
        .unwrap()
        .join("native-holders")
        .join(format!("{}.json", chat.id));
    let holder: Record = serde_json::from_reader(fs::File::open(holder_file).unwrap()).unwrap();
    assert!(holder.root.is_current());

    // The offline peer is a shell script. Present the actual provider's
    // kernel identity with the image and invocation of the Claude CLI it
    // stands in for, through the daemon's private process-table fixture.
    fs::write(root.join(".native-evidence"), "").unwrap();
    let process = root
        .join("home/.cagents-fixture-close-proc")
        .join(holder.root.pid.to_string());
    fs::create_dir_all(&process).unwrap();
    fs::copy(
        format!("/proc/{}/stat", holder.root.pid),
        process.join("stat"),
    )
    .unwrap();
    fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
    fs::write(
        process.join("cmdline"),
        format!("claude\0--resume={thread}\0"),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/bin/claude", process.join("exe")).unwrap();

    fixture.restart_daemon();
    let mut current = ControlClient::connect(socket).unwrap();
    assert_ne!(original.proof(), current.proof());
    let [adopted]: [Session; 1] = current.list_chats().unwrap().try_into().unwrap();
    assert_eq!(adopted.id, chat.id);
    assert_eq!(adopted.launch.session_id.as_deref(), Some(thread));
    assert!(holder.root.is_current());

    let source = TerminalSession {
        id: TerminalId::new(),
        launch: cagents::model::LaunchRecipe {
            program: "claude".into(),
            arguments: vec!["--resume".into(), thread.into()],
            ..chat.launch.recipe.clone()
        },
        continuity: TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        transcript_path: None,
        resume_hint: None,
    };
    let reply = current
        .device_operation(Operation::CloseTerminalProof(Box::new(CloseProofRequest {
            session: source,
            leave: vec![],
            authority: TerminalCleanupAuthority::Local,
        })))
        .unwrap();
    assert!(
        matches!(reply, Reply::TerminalCloseProof(CloseProofReply::Proven(_))),
        "{reply:?}"
    );
    assert!(holder.root.is_current());
    assert_eq!(current.list_chats().unwrap(), [adopted]);
    fixture.cli(&["agent", "close", agent]);
}

/// Closing a chat ends the provider that held a message for its next turn.
/// The helper's receipt keeps the message for whoever reopens the chat, under
/// the name its provider gave the conversation, whichever daemon answers.
#[cfg(target_os = "linux")]
#[test]
fn input_a_closed_chat_held_is_returned_by_every_later_daemon() {
    use cagents::{
        chat::{Command, PromptMode},
        control::ControlClient,
    };

    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_claude();
    fixture.install_antigravity();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "agy",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "hold",
    ]);
    let socket = fixture.socket_path();
    let mut wire = ChatWire::connect(&socket);
    let deadline = Instant::now() + Duration::from_secs(10);
    let session = loop {
        let ServerResponse::ChatListed { mut sessions } = wire.request(ClientRequest::ChatList)
        else {
            panic!("expected the private daemon's chat inventory");
        };
        // The inventory can advertise a pending launch before it has an actor.
        if let Some(session) = sessions
            .pop()
            .filter(|session| session.launch.session_id.is_some())
        {
            assert!(sessions.is_empty());
            break session;
        }
        assert!(
            Instant::now() < deadline,
            "the offline agent did not start: {}",
            fixture.cli(&["agent", "list", "--json"])
        );
        thread::sleep(Duration::from_millis(20));
    };
    let chat_id = session.id;
    wire.attach_visible(session.clone());
    let snapshot = |wire: &mut ChatWire| {
        let ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } = wire.request(ClientRequest::ChatRead {
            chat_id,
            after_generation: None,
        })
        else {
            panic!("missing fixture snapshot");
        };
        snapshot
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = snapshot(&mut wire);
        assert!(!snapshot.exited, "offline chat ended: {:?}", snapshot.error);
        if snapshot.busy && snapshot.ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the offline agent never began its held turn"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let text = "Unsent input held during the active turn. ".repeat(1024);
    assert!(matches!(
        wire.request(ClientRequest::ChatCommand {
            chat_id,
            command: Command::Prompt {
                text: text.clone(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            },
        }),
        ServerResponse::Accepted
    ));
    let [queued] = &snapshot(&mut wire).queued_messages[..] else {
        panic!("expected one held prompt");
    };
    let id = queued.id.clone();
    let ServerResponse::ChatClosed {
        chat_id: closed, ..
    } = wire.request(ClientRequest::ChatClose { chat_id })
    else {
        panic!("the chat did not close");
    };
    assert_eq!(closed, chat_id);
    assert!(
        wire.try_request(ClientRequest::ChatRead {
            chat_id,
            after_generation: None
        })
        .is_err()
    );

    // The old record has been removed and the window has never read its queue.
    drop(wire);
    let predecessor = session.proof.clone().unwrap();
    for _ in 0..2 {
        fixture.restart_daemon();
        let mut reader = ControlClient::connect(&socket).unwrap();
        assert_ne!(reader.proof(), &predecessor);
        assert_eq!(reader.proof().boot_id, predecessor.boot_id);
        let (queue, prepared) = reader
            .prepare_chat_resume_with_queue(session.clone())
            .unwrap();
        assert_eq!(
            prepared.unwrap().launch.session_id,
            session.launch.session_id
        );
        let queue = queue.expect("the held prompt was lost with its chat");
        assert_eq!(queue.confirmed_session, session.launch.session_id);
        let [recovered] = &queue.messages[..] else {
            panic!("expected one recovered prompt");
        };
        assert_eq!(recovered.id, id);
        assert_eq!(recovered.text, text);
    }
}

/// A confirmed update stops an agent's turn, and its daemon is killed
/// before the provider says the turn stopped. The next daemon hears it from
/// the retained provider and carries the turn on as the same run once the
/// update no longer holds new turns, then sends the prompts queued behind
/// it, each once, in order, with no one acknowledging anything.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_update_stopped_turn_carries_on_after_its_daemon_is_killed() {
    if retained_fixture::run_isolated() {
        return;
    }
    use cagents::agent_execution::{Authority, Operation, Reply};

    let mut fixture = Fixture::with_claude();
    let root = fixture.root.path().to_owned();
    let appears = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join(name).exists() {
            assert!(Instant::now() < deadline, "the provider never wrote {name}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "HOLD_FOR_UPDATE",
        "--idempotency-key",
        "update-continuation",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    appears("turn-open");
    let queued: Vec<String> = [1, 2]
        .into_iter()
        .map(|order| {
            let sent = fixture.cli(&["agent", "send", agent, &format!("QUEUE_ORDER_{order}")]);
            sent["run"]["id"].as_str().unwrap().to_owned()
        })
        .collect();

    // The update holds new turns, then stops this one.
    let socket = fixture.socket_path();
    // The daemon's runtime directory, where an update's worker drains.
    let drain = cagents::instance::UpdateDrain::acquire_in(&root.join("run")).unwrap();
    let mut wire = ChatWire::connect(&socket);
    let ServerResponse::ChatListed { sessions } = wire.request(ClientRequest::ChatList) else {
        panic!("expected the private daemon's chat inventory");
    };
    let [session] = sessions.as_slice() else {
        panic!("expected one conversation: {sessions:?}");
    };
    let response = wire.request(ClientRequest::Agent {
        authority: Authority::default(),
        operation: Operation::SuspendForUpdate { chat: session.id },
    });
    assert!(
        matches!(&response, ServerResponse::Agent(Reply::Requests(requests)) if requests.is_empty()),
        "{response:?}"
    );
    appears("interrupt-received");
    drop(wire);

    // The daemon is lost before the provider answers; it answers while no
    // daemon runs, and the update ends before the next one starts.
    fixture.kill_daemon();
    fs::write(root.join("interrupt-release"), "").unwrap();
    drop(drain);
    fixture.start_daemon();

    let carried_on = fixture.wait(&["agent", "wait", run, "--timeout", "20"], 0);
    assert_eq!(carried_on["run"]["id"], run, "{carried_on}");
    assert_eq!(carried_on["run"]["state"], "Succeeded", "{carried_on}");
    assert_eq!(
        carried_on["run"]["result"]["text"], "CONSOLE_RESULT_2",
        "the run's result is its continuation's: {carried_on}"
    );
    for queued in &queued {
        let sent = fixture.wait(&["agent", "wait", queued, "--timeout", "20"], 0);
        assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");
    }
    assert_eq!(
        fs::read_to_string(root.join("order")).unwrap(),
        "original\ncontinue\n1\n2\n",
        "the turn carries on once, ahead of the queue, which follows in order, each once"
    );
    // The conversation shows the prompt that carried the turn on as cagents'
    // note, not as something the person typed.
    let mut wire = ChatWire::connect(&fixture.socket_path());
    let ServerResponse::ChatListed { sessions } = wire.request(ClientRequest::ChatList) else {
        panic!("expected the private daemon's chat inventory");
    };
    let [session] = sessions.as_slice() else {
        panic!("expected one conversation: {sessions:?}");
    };
    wire.attach_visible(session.clone());
    let ServerResponse::ChatSnapshot {
        snapshot: Some(snapshot),
        ..
    } = wire.request(ClientRequest::ChatRead {
        chat_id: session.id,
        after_generation: None,
    })
    else {
        panic!("expected the carried-on conversation");
    };
    assert!(
        !snapshot.items.iter().any(
            |item| matches!(&item.content, cagents::chat::ItemContent::Text { text, .. }
            if text.contains("carry on with the task from where you left off"))
        ),
        "{:?}",
        snapshot.items
    );
    assert_eq!(
        snapshot
            .items
            .iter()
            .filter(
                |item| matches!(&item.content, cagents::chat::ItemContent::Delivery { summary, body, .. }
                if summary == cagents::chat::CONTINUED_AFTER_UPDATE_NOTICE
                    && body == cagents::chat::CONTINUE_AFTER_UPDATE)
            )
            .count(),
        1,
        "{:?}",
        snapshot.items
    );
    assert_eq!(
        fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n",
        "the retained provider served throughout"
    );
}

/// A daemon is killed after it gave a message to an agent's running turn and
/// before the provider said that it took it, and that turn ends while none
/// runs. The next daemon finds that the agent has the message, and doesn't
/// tell it the same again as a run.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_message_taken_into_a_turn_after_its_daemon_was_killed_is_not_said_again() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_claude();
    let root = fixture.root.path().to_owned();
    let appears = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join(name).exists() {
            assert!(Instant::now() < deadline, "the provider never wrote {name}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    fs::write(root.join("takes-steers"), "").unwrap();
    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "HOLD_TAKING_A_MESSAGE",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    appears("turn-open");
    // Sent once the daemon knows that the turn takes messages; one sent
    // earlier would be the agent's next run.
    let deadline = Instant::now() + Duration::from_secs(20);
    while fixture.cli(&["agent", "status", agent])["run"]["state"] != "Running" {
        assert!(Instant::now() < deadline, "the run never went on");
        thread::sleep(Duration::from_millis(20));
    }
    let sent = fixture.cli(&["send", agent, "Leave the second half"]);
    assert_eq!(sent["taken"], "NextStep", "{sent}");
    appears("steered-frames");

    fixture.kill_daemon();
    fs::write(root.join("steer-release"), "").unwrap();
    appears("turn-over");
    fixture.start_daemon();

    let ended = fixture.wait(&["agent", "wait", run, "--timeout", "20"], 0);
    assert_eq!(ended["run"]["state"], "Succeeded", "{ended}");
    assert_eq!(
        ended["run"]["result"]["text"], "CONSOLE_RESULT_1",
        "{ended}"
    );
    // It leaves the line in one step, as delivered or as a run of its own.
    let database = root
        .join("data")
        .join(cagents::instance::STORAGE_NAME)
        .join("workspace-model.sqlite3");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let open: i64 = rusqlite::Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM messages
                 WHERE state = 'pending' OR delivery_claim IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if open == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the message was never settled");
        thread::sleep(Duration::from_millis(20));
    }
    let latest = fixture.cli(&["agent", "status", agent]);
    assert_eq!(latest["run"]["id"], run, "it became a run: {latest}");
    let given = fs::read_to_string(root.join("steered-frames")).unwrap();
    assert_eq!(given.matches("Leave the second half").count(), 1, "{given}");
    assert_eq!(
        fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\n",
        "the message was said again as a run"
    );
}

/// A confirmed update stops an agent's turns after its dispatcher claimed a
/// prompt but before the prompt was sent, and the daemon is killed. The next
/// daemon sends that prompt once the update ends, as the same run, once,
/// rather than end it unsent (#5760).
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_prompt_an_update_stopped_before_it_was_sent_goes_after_its_daemon_is_killed() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_claude();
    let root = fixture.root.path().to_owned();
    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "QUEUE_ORDER_0",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let first = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", first, "--timeout", "20"], 0);

    // The update holds new turns, so the next prompt waits unsent.
    let drain = cagents::instance::UpdateDrain::acquire_in(&root.join("run")).unwrap();
    let sent = fixture.cli(&["agent", "send", agent, "QUEUE_ORDER_1"]);
    let run = sent["run"]["id"].as_str().unwrap().to_owned();

    // The daemon is killed after a dispatcher claimed the prompt and the
    // update recorded that it stopped the agent's turns, before the prompt
    // went to the provider.
    fixture.kill_daemon();
    let database = root
        .join("data")
        .join(cagents::instance::STORAGE_NAME)
        .join("workspace-model.sqlite3");
    let connection = rusqlite::Connection::open(database).unwrap();
    for statement in [
        "INSERT INTO agent_dispatches(run, claimed_at) VALUES (?1, 1)",
        "INSERT INTO agent_run_update_suspensions(run, marked_ms, stopped) VALUES (?1, 1, 1)",
    ] {
        assert_eq!(connection.execute(statement, [&run]).unwrap(), 1);
    }
    drop(connection);
    drop(drain);
    fixture.start_daemon();

    let delivered = fixture.wait(&["agent", "wait", &run, "--timeout", "20"], 0);
    assert_eq!(delivered["run"]["id"], run.as_str(), "{delivered}");
    assert_eq!(delivered["run"]["state"], "Succeeded", "{delivered}");
    assert_eq!(
        fs::read_to_string(root.join("order")).unwrap(),
        "0\n1\n",
        "the prompt reached the provider once, after the one before it"
    );
    assert_eq!(
        fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n",
        "the retained provider served throughout"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_interrupt_ends_a_turn_waiting_to_carry_on_after_an_update() {
    if retained_fixture::run_isolated() {
        return;
    }
    // Its owner's interrupt, and a person's at the agent's console.
    for console in [false, true] {
        interrupt_a_turn_waiting_to_carry_on(console);
    }
}

/// The update stopped the agent's turn, which waits, while the update holds
/// new turns, to carry on. An interrupt then ends it as the update stopped
/// it, and nothing carries it on once the update ends.
fn interrupt_a_turn_waiting_to_carry_on(console: bool) {
    use cagents::agent_execution::{Authority, Operation, Reply};

    let fixture = Fixture::with_claude();
    let root = fixture.root.path().to_owned();
    let appears = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join(name).exists() {
            assert!(Instant::now() < deadline, "the provider never wrote {name}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        if console { "terminal" } else { "chat" },
        "--prompt",
        "HOLD_FOR_UPDATE",
        "--idempotency-key",
        "update-continuation",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    appears("turn-open");
    let queued = fixture.cli(&["agent", "send", agent, "QUEUE_ORDER_1"]);
    let queued = queued["run"]["id"].as_str().unwrap();

    // The provider answers the update's interrupt at once, so the run goes
    // back to carry on its turn while the update still holds it.
    fs::write(root.join("interrupt-release"), "").unwrap();
    let drain = cagents::instance::UpdateDrain::acquire_in(&root.join("run")).unwrap();
    let mut wire = ChatWire::connect(&fixture.socket_path());
    let ServerResponse::ChatListed { sessions } = wire.request(ClientRequest::ChatList) else {
        panic!("expected the private daemon's chat inventory");
    };
    let [session] = sessions.as_slice() else {
        panic!("expected one conversation: {sessions:?}");
    };
    let response = wire.request(ClientRequest::Agent {
        authority: Authority::default(),
        operation: Operation::SuspendForUpdate { chat: session.id },
    });
    assert!(
        matches!(&response, ServerResponse::Agent(Reply::Requests(requests)) if requests.is_empty()),
        "{response:?}"
    );
    drop(wire);
    appears("interrupt-received");
    let state = |run: &str| {
        let output = fixture.output(&["agent", "wait", run, "--timeout", "1"]);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["data"]["results"][0]["run"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while state(run) != "Accepted" {
        assert!(
            Instant::now() < deadline,
            "the stopped run did not go back to carry on"
        );
    }

    if console {
        let status = fixture.cli(&["agent", "status", agent]);
        let terminal = status["agent"]["console"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        fixture.cli(&["terminal", "write", &terminal, "/interrupt\n"]);
    } else {
        fixture.cli(&["agent", "interrupt", agent]);
    }
    let ended = fixture.wait(&["agent", "wait", run, "--timeout", "20"], 4);
    assert_eq!(ended["run"]["state"], "Cancelled", "{ended}");
    assert_eq!(
        ended["run"]["result"]["diagnostic"], "Stopped by a cagents update",
        "{ended}"
    );

    // The update ends; the interrupted turn stays stopped. An owner's
    // interrupt withdrew the prompt they queued, as any of their interrupts
    // does; a person's left it to run.
    drop(drain);
    let next = fixture.wait(
        &["agent", "wait", queued, "--timeout", "20"],
        if console { 0 } else { 4 },
    );
    assert_eq!(
        next["run"]["state"],
        if console { "Succeeded" } else { "Cancelled" },
        "{next}"
    );
    assert_eq!(
        fs::read_to_string(root.join("order")).unwrap(),
        if console {
            "original\n1\n"
        } else {
            "original\n"
        },
        "nothing carries the interrupted turn on"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn terminal_console_answers_requests_and_submits_durable_followups() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        "terminal",
        "--prompt",
        "first",
        "--idempotency-key",
        "console-first",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let first_run = accepted["run"]["id"].as_str().unwrap();
    let waiting = fixture.wait(&["agent", "wait", first_run, "--timeout", "10"], 5);
    assert_eq!(waiting["run"]["state"], "Waiting", "{waiting}");
    let terminal = waiting["agent"]["console"]["id"].as_str().unwrap();
    let requests = fixture.cli(&["agent", "requests", agent]);
    let request = requests["requests"][0]["id"].as_str().unwrap();
    // Wait for the actionable line that ends the console's request block, then
    // assert the choices it refers to.
    let displayed = fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        &format!("Use /answer {request}"),
        "--timeout",
        "10",
    ]);
    let screen = displayed["snapshot"]["text"].as_str().unwrap();
    assert!(
        screen.contains("Actions: allow (Allow once); deny (Deny)"),
        "actions in {displayed}"
    );
    fixture.cli(&[
        "terminal",
        "write",
        terminal,
        &format!("/answer {request} allow\n"),
    ]);
    fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        "Finished (7 input, 3 output tokens)",
        "--timeout",
        "10",
    ]);
    let completed = fixture.wait(&["agent", "wait", first_run, "--timeout", "10"], 0);
    assert_eq!(completed["run"]["state"], "Succeeded", "{completed}");
    assert_eq!(completed["run"]["result"]["text"], "CONSOLE_RESULT_1");
    fixture.cli(&["terminal", "write", terminal, "second prompt\n"]);
    fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        "CONSOLE_RESULT_2",
        "--timeout",
        "10",
    ]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let second = loop {
        let arguments = ["agent", "status", agent];
        let output = fixture.output_until(&arguments, deadline);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        let second: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(second["ok"], true, "{second}");
        let second = second["data"].clone();
        if second["run"]["id"] != first_run && second["run"]["state"] == "Succeeded" {
            break second;
        }
        assert!(
            Instant::now() < deadline,
            "console followup did not finish: {second}"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_ne!(second["run"]["id"], first_run);
    assert_eq!(second["run"]["state"], "Succeeded", "{second}");
    assert_eq!(second["run"]["result"]["usage"]["input_tokens"], 7);
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("spawns")).unwrap(),
        "spawn\n"
    );
    assert!(
        fixture
            .root
            .path()
            .join("home/.claude/skills/cagents/SKILL.md")
            .is_file()
    );
    let closed = fixture.cli(&["agent", "close", agent]);
    assert_eq!(closed["agent"]["closed"], true);
}

/// The daemon knows its own console process and that no agent typed there, so
/// the person gives an answer that also holds for their later chats.
#[cfg(target_os = "linux")]
#[test]
fn the_person_at_a_console_gives_an_answer_kept_for_later_chats() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    fixture.install_antigravity();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "agy",
        "--repository",
        project,
        "--surface",
        "terminal",
        "--permission-mode",
        "default",
        "--prompt",
        "permission",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    let waiting = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    let terminal = waiting["agent"]["console"]["id"].as_str().unwrap();
    let requests = fixture.cli(&["agent", "requests", agent]);
    let request = requests["requests"][0]["id"].as_str().unwrap();
    fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        &format!("Use /answer {request}"),
        "--timeout",
        "10",
    ]);
    fixture.cli(&[
        "terminal",
        "write",
        terminal,
        &format!("/answer {request} proceed_always\n"),
    ]);
    // Until the answer arrives, the run still waits for the person.
    let deadline = Instant::now() + Duration::from_secs(10);
    while fixture
        .output(&["agent", "wait", run, "--timeout", "2"])
        .status
        .code()
        == Some(5)
    {
        assert!(Instant::now() < deadline, "the answer never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }
    let completed = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);
    assert_eq!(completed["run"]["state"], "Succeeded", "{completed}");
}

/// The next daemon opens a new console over the provider that kept running,
/// and knows that one too.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn the_person_answers_in_the_console_of_the_next_daemon() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        "terminal",
        // An agent that asks can't allow this itself.
        "--permission-mode",
        "default",
        "--prompt",
        "first",
        "--idempotency-key",
        "console-next-daemon",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    let requests = fixture.cli(&["agent", "requests", agent]);
    let request = requests["requests"][0]["id"].as_str().unwrap();

    fixture.restart_daemon();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = fixture.cli(&["agent", "status", agent]);
        // Until the new console takes lines, there may be none to write to.
        if let Some(terminal) = status["agent"]["console"]["id"].as_str() {
            fixture.output(&[
                "terminal",
                "write",
                terminal,
                &format!("/answer {request} allow\n"),
            ]);
        }
        let waited = fixture.output(&["agent", "wait", run, "--timeout", "2"]);
        if waited.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new console never answered: {waited:?}"
        );
    }
    let completed = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);
    assert_eq!(completed["run"]["state"], "Succeeded", "{completed}");
}

/// The shipped daemon and console over a provider that streams its answer and
/// runs tools with large outputs: the pane shows what the agent said and one
/// line per step, each once, and none of what those steps carried.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn terminal_console_prints_each_line_once_without_tool_payloads() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_provider(include_str!(
        "../../../../tests/fixtures/console-transcript-claude.sh"
    ));
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        "terminal",
        "--prompt",
        "first",
        "--idempotency-key",
        "console-transcript",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    let finished = fixture.wait(&["agent", "wait", run, "--timeout", "30"], 0);
    assert_eq!(finished["run"]["state"], "Succeeded", "{finished}");
    let terminal = finished["agent"]["console"]["id"].as_str().unwrap();
    let displayed = fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        "Finished",
        "--timeout",
        "10",
    ]);
    let text = displayed["snapshot"]["text"].as_str().unwrap();
    for once in [
        "Assistant: Looking at the failing test.",
        "Ran cargo test --locked (failed)",
        "Called Agent",
        "Assistant: The second paragraph follows.",
    ] {
        assert_eq!(text.matches(once).count(), 1, "{once}: {text}");
    }
    for hidden in [
        "PAYLOAD_OUTPUT",
        "PAYLOAD_INPUT",
        "Current transcript",
        "\"input_tokens\"",
        run,
        agent,
    ] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
    fixture.cli(&["agent", "close", agent]);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_agent_closes_during_a_delayed_fixture_stream() {
    if retained_fixture::run_isolated() {
        return;
    }
    use cagents::{
        agent_execution::{Agent, Run},
        chat::{ItemContent, NativeContinuity},
        control::ControlClient,
    };
    let fixture = Fixture::with_provider(include_str!(
        "../../../../tests/fixtures/chat-composer-claude.sh"
    ));
    let config = fixture.root.path().join("home/.claude");
    let reply = "Offline background update for responsiveness comparison.\n".repeat(40000);
    assert_eq!(reply.len(), 2_280_000);
    fs::write(config.join("fixture-reply.md"), &reply).unwrap();
    fs::write(config.join("fixture-stream-reply"), "0.5\n").unwrap();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "Stream the offline background fixture.",
        "--idempotency-key",
        "close-delayed-stream",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    // Spawn acknowledges durable acceptance before its asynchronous provider
    // installation. Inventory also includes the uninstalled reservation, so
    // wait for this exact agent's bound source before choosing its live view.
    let binding_deadline = Instant::now() + Duration::from_secs(10);
    let installed_source = loop {
        let output = fixture.output_until(&["agent", "status", agent], binding_deadline);
        assert!(output.status.success(), "agent status: {output:?}");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(status["ok"], true, "{status}");
        // The CLI prints the record without its launch environments, so the
        // hosted session is read as printed and compared with the daemon's.
        let mut printed = status["data"]["agent"].clone();
        let printed_session = printed["session"].take();
        let current: Agent = serde_json::from_value(printed).unwrap();
        let run: Run = serde_json::from_value(status["data"]["run"].clone()).unwrap();
        assert_eq!(current.id.to_string(), agent);
        assert_eq!(run.id.to_string(), accepted["run"]["id"].as_str().unwrap());
        assert_eq!(run.agent, current.id);
        assert!(
            !current.closed && !run.state.is_terminal(),
            "agent ended before the streaming close contract: {status}"
        );
        if !printed_session.is_null() {
            let Some(source) = printed_session.get("Chat").cloned() else {
                panic!("the accepted chat agent bound another surface: {status}");
            };
            assert!(
                source["launch"]["recipe"].get("environment").is_none(),
                "{status}"
            );
            assert!(matches!(
                serde_json::from_value(source["native_continuity"].clone()).unwrap(),
                NativeContinuity::RetainedClaudeActor { .. }
            ));
            break source;
        }
        assert!(
            Instant::now() < binding_deadline,
            "accepted agent never bound its installed chat: {status}"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let mut inventory = ControlClient::connect(socket).unwrap();
    let session = inventory
        .list_chats()
        .unwrap()
        .into_iter()
        .find(|session| serde_json::json!(session.id) == installed_source["id"])
        .expect("the installed agent's exact chat must remain in inventory");
    assert_eq!(
        serde_json::json!(session.launch.provider),
        installed_source["launch"]["provider"]
    );
    let mut recipe = serde_json::json!(session.launch.recipe);
    recipe.as_object_mut().unwrap().remove("environment");
    assert_eq!(recipe, installed_source["launch"]["recipe"]);
    assert_eq!(serde_json::json!(session.proof), installed_source["proof"]);
    assert!(session.has_valid_native_continuity(), "{session:?}");
    assert!(
        matches!(
            &session.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        ),
        "{session:?}"
    );
    let chat_id = session.id;
    let mut observer = ChatWire::connect(socket);
    observer.attach_visible(session);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ServerResponse::ChatSnapshot { snapshot, .. } =
            observer.request(ClientRequest::ChatRead {
                chat_id,
                after_generation: None,
            })
        else {
            panic!("expected the actual retained actor snapshot");
        };
        let snapshot = snapshot.unwrap();
        if let Some(text) = snapshot.items.iter().find_map(|item| match &item.content {
            ItemContent::Text { text, .. } if text.starts_with("Offline background update") => {
                Some(text)
            }
            _ => None,
        }) {
            assert!(matches!(
                &snapshot.native_continuity,
                NativeContinuity::RetainedClaudeActor { .. }
            ));
            assert!(snapshot.busy, "close must start during the active stream");
            assert!(text.len() < reply.len());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the actor never received a delta"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let began = Instant::now();
    let closed = fixture.cli(&["agent", "close", agent]);
    assert_eq!(closed["agent"]["closed"], true);
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "close must serve control, not wait for the roughly 70-second reply"
    );
    assert!(inventory.list_chats().unwrap().is_empty());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_agent_closes_when_a_waiting_provider_acknowledges_stop_slowly() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_provider(include_str!(
        "../../../../tests/fixtures/chat-composer-claude.sh"
    ));
    let config = fixture.root.path().join("home/.claude");
    fs::write(
        config.join("fixture-frames.jsonl"),
        r#"{"type":"control_request","request_id":"close-approval","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"close-tool","input":{"command":"pwd"}}}
{"_await":"answer"}
"#,
    )
    .unwrap();
    // An interrupt can take longer than an ordinary five-second actor call.
    fs::write(config.join("fixture-stop-answer-seconds"), "6.5\n").unwrap();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "Check the working directory.",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    let waiting = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    assert_eq!(waiting["run"]["state"], "Waiting", "{waiting}");
    let requests = fixture.cli(&["agent", "requests", agent]);
    assert_eq!(
        requests["requests"].as_array().unwrap().len(),
        1,
        "{requests}"
    );

    let closed = fixture.cli(&["agent", "close", agent]);
    assert_eq!(closed["agent"]["closed"], true, "{closed}");
}

#[test]
fn repeated_private_cli_capture_does_not_renew_original_deadline() {
    let root = tempfile::tempdir().unwrap();
    let command = |script: &str| {
        let mut spec = private_cli_capture::private_cli(root.path());
        spec.program = "/bin/sh".into();
        spec.arguments.clear();
        spec.args(["-c", script])
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    let output =
        private_cli_capture::capture(command("sleep 2; printf first-poll"), deadline).unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"first-poll");

    // This finite command fits a renewed four-second budget, but cannot
    // finish in what remains after the first poll. Unlike a 300-second
    // stall, it distinguishes a renewed budget from the original deadline.
    let failure = private_cli_capture::capture(command("printf next-poll; exec sleep 3"), deadline)
        .unwrap_err();
    assert_eq!(failure.kind, cagents::process::ProcessFailureKind::TimedOut);
    assert!(failure.started, "first poll exhausted the fixture budget");
    assert_eq!(failure.stdout, b"next-poll");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn cli_checkout_and_linked_worktree_share_project_and_keep_retry_receipts() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let worktree = fixture.root.path().join("linked");
    for arguments in [
        vec!["init", "--initial-branch=main"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
        vec![
            "worktree",
            "add",
            "-b",
            "linked",
            worktree.to_str().unwrap(),
        ],
    ] {
        let command = DAEMON_ENVIRONMENT
            .spec(fixture.root.path(), Path::new("/usr/bin/git"))
            .cwd(&project)
            .args(arguments);
        let output =
            private_cli_capture::capture(command, Instant::now() + Duration::from_secs(20))
                .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let opened = fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let key = opened["project"]["repository"].clone();
    let mut first = None;
    for (path, request_key) in [(&project, "checkout"), (&worktree, "worktree")] {
        let path = path.to_str().unwrap();
        let arguments = [
            "agent",
            "spawn",
            "--provider",
            "claude",
            "--repository",
            path,
            "--directory",
            path,
            "--prompt",
            "wait for consent",
            "--idempotency-key",
            request_key,
        ];
        let accepted = fixture.cli(&arguments);
        assert_eq!(accepted["agent"]["spec"]["target"]["repository"], key);
        assert_eq!(accepted["agent"]["spec"]["target"]["directory"], path);
        let agent = accepted["agent"]["id"].as_str().unwrap();
        let run = accepted["run"]["id"].as_str().unwrap();
        assert_eq!(
            fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5)["run"]["state"],
            "Waiting"
        );
        fixture.cli(&["agent", "close", agent]);
        if request_key == "checkout" {
            first = Some((accepted, arguments.map(str::to_owned)));
        }
    }
    fs::rename(&project, fixture.root.path().join("retired-project")).unwrap();
    let (first, arguments) = first.unwrap();
    let retry = fixture.cli(&arguments.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(retry["created"], false);
    assert_eq!(retry["agent"]["id"], first["agent"]["id"]);
    assert_eq!(retry["run"]["id"], first["run"]["id"]);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_owner_drives_its_agent_by_short_handles() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--project",
        project,
        "first",
    ]);
    assert_eq!(accepted["agent"]["spec"]["target"]["directory"], project);
    assert!(
        accepted["idempotency_key"]
            .as_str()
            .is_some_and(|key| !key.is_empty())
    );
    let agent = &accepted["agent"]["id"].as_str().unwrap()[..8];
    let run = &accepted["run"]["id"].as_str().unwrap()[..8];

    let waiting = fixture.wait(&["agent", "wait", agent, "--timeout", "10"], 5);
    // Waiting on an agent reports its live turn, which can wait on the
    // console's approval before the run's record leaves Accepted.
    assert_eq!(
        waiting.get("state").unwrap_or(&waiting["run"]["state"]),
        "Waiting",
        "{waiting}"
    );
    assert!(
        matches!(
            waiting["run"]["state"].as_str(),
            Some("Accepted" | "Waiting")
        ),
        "{waiting}"
    );
    let requests = fixture.cli(&["agent", "requests", agent]);
    let request = requests["requests"][0]["id"].as_str().unwrap();
    let refused = fixture.output(&["agent", "answer", agent, request, "always"]);
    assert!(!refused.status.success(), "{refused:?}");
    // The provider's own ID, which it may use again, answers nothing.
    let unread = fixture.output(&["agent", "answer", agent, "console-approval", "allow"]);
    assert!(!unread.status.success(), "{unread:?}");
    let answered = fixture.cli(&["agent", "answer", agent, request, "allow"]);
    assert_eq!(answered["requests"], serde_json::json!([]));
    let completed = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);
    assert_eq!(completed["run"]["state"], "Succeeded", "{completed}");
    assert_eq!(completed["run"]["result"]["text"], "CONSOLE_RESULT_1");

    let followed = fixture.cli(&[
        "agent",
        "send",
        agent,
        "second",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(followed["run"]["state"], "Succeeded", "{followed}");
    assert_eq!(followed["timed_out"], false);
    let idle = fixture.output(&["agent", "interrupt", agent]);
    assert!(!idle.status.success(), "nothing to interrupt: {idle:?}");
    assert_eq!(
        fixture.cli(&["agent", "close", agent])["agent"]["closed"],
        true
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn waiting_cli_commands_report_timeout_cancellation_failure_and_success() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_provider(include_str!(
        "../../../../tests/fixtures/wait-outcomes-claude.sh"
    ));
    let project_path = fixture.root.path().join("project");
    let project = project_path.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let output = fixture.output(&[
        "agent",
        "spawn",
        "CLI_WAIT_BUSY",
        "--provider",
        "claude",
        "--project",
        project,
        "--wait",
        "--timeout",
        "1",
    ]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let accepted: Value = serde_json::from_slice(&output.stdout).unwrap();
    let accepted = &accepted["data"];
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    assert_eq!(accepted["outcome"], "timed_out");
    let timed = fixture.output(&["agent", "wait", run, "--timeout", "1"]);
    assert_eq!(timed.status.code(), Some(3), "{timed:?}");
    let one: Value = serde_json::from_slice(&timed.stdout).unwrap();
    let many = fixture.output(&["agent", "wait", run, run, "--timeout", "0.1"]);
    assert_eq!(many.status.code(), Some(3), "{many:?}");
    let many: Value = serde_json::from_slice(&many.stdout).unwrap();
    assert_eq!(
        one["data"].as_object().unwrap().keys().collect::<Vec<_>>(),
        many["data"].as_object().unwrap().keys().collect::<Vec<_>>()
    );
    fixture.cli(&["agent", "interrupt", agent]);
    let cancelled = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 4);
    assert_eq!(cancelled["run"]["state"], "Cancelled");
    let follow = fixture.output(&[
        "agent",
        "send",
        agent,
        "CLI_WAIT_FAIL",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(follow.status.code(), Some(4), "{follow:?}");
    let follow: Value = serde_json::from_slice(&follow.stdout).unwrap();
    assert_eq!(follow["data"]["outcome"], "failed");
    let success = fixture.cli(&[
        "agent",
        "send",
        agent,
        "CLI_WAIT_SUCCESS",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(success["outcome"], "succeeded");
    let succeeded_run = success["run"]["id"].as_str().unwrap();
    let failed_run = follow["data"]["run"]["id"].as_str().unwrap();
    let first_success = fixture.output(&[
        "agent",
        "wait",
        succeeded_run,
        failed_run,
        "--any",
        "--timeout",
        "1",
    ]);
    assert_eq!(first_success.status.code(), Some(0), "{first_success:?}");
    let first_failure = fixture.output(&[
        "agent",
        "wait",
        failed_run,
        succeeded_run,
        "--any",
        "--timeout",
        "1",
    ]);
    assert_eq!(first_failure.status.code(), Some(4), "{first_failure:?}");
    let all = fixture.output(&["agent", "wait", succeeded_run, failed_run, "--timeout", "1"]);
    assert_eq!(all.status.code(), Some(4), "{all:?}");
    fixture.cli(&["agent", "close", agent]);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn active_native_chat_moves_without_restarting_and_accepts_followups() {
    if retained_fixture::run_isolated() {
        return;
    }
    use cagents::{
        control::{ControlClient, ControlError},
        model::{CardId, CardKind, ChannelId},
        terminal::ipc::ProtocolErrorCode,
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };

    let fixture = Fixture::with_claude();
    let project = fixture.root.path().join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "first",
        "--idempotency-key",
        "native-move",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    let waiting = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 5);
    assert_eq!(waiting["run"]["state"], "Waiting", "{waiting}");
    let requests = fixture.cli(&["agent", "requests", agent]);
    let destination = fixture.cli(&["channel", "spawn", "--repository", project]);
    let destination = destination["channel"]["id"].as_str().unwrap();
    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let mut client = ControlClient::connect(socket).unwrap();
    let session = client.list_chats().unwrap().into_iter().next().unwrap();
    let model = client.read_workspace_model().unwrap();
    let placement = model
        .agents
        .iter()
        .find(|entry| entry.id.to_string() == agent)
        .unwrap()
        .placement
        .clone();
    let pane = Pane {
        id: CardId::from_uuid(agent.parse().unwrap()),
        title: "Native chat".into(),
        user_title: Some("Keep this identity".into()),
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.6,
        scope: Some(project.into()),
        kind: CardKind::Chat(session.clone()),
    };
    client
        .edit_workspace_model(ModelEdit::SeedView {
            scope: placement.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    // Exercise actual framed control requests against this private daemon:
    // invalid membership must be refused, leave every field unchanged, and
    // keep the connection usable for the valid move that follows.
    let foreign_project = fixture.root.path().join("other-project");
    fs::create_dir(&foreign_project).unwrap();
    let foreign_project = foreign_project.to_str().unwrap();
    fixture.cli(&["project", "open", foreign_project]);
    let foreign = fixture.cli(&["channel", "spawn", "--repository", foreign_project]);
    let foreign: ChannelId = foreign["channel"]["id"].as_str().unwrap().parse().unwrap();
    let before = client.read_workspace_model().unwrap();
    let revision = before
        .views
        .iter()
        .find(|view| view.scope == placement)
        .unwrap()
        .revision;
    for (scope, id, target) in [
        (
            Scope::Channel(ChannelId::new()),
            pane.id,
            destination.parse().unwrap(),
        ),
        (placement.clone(), pane.id, ChannelId::new()),
        (
            placement.clone(),
            CardId::new(),
            destination.parse().unwrap(),
        ),
    ] {
        let error = client
            .edit_workspace_model(ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id,
                    destination: Scope::Channel(target),
                    before: None,
                },
            })
            .unwrap_err();
        assert!(matches!(
            error,
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                retryable: false,
                ..
            }
        ));
        assert_eq!(client.read_workspace_model().unwrap(), before);
    }
    let moved = fixture.cli(&[
        "channel",
        "move",
        &session.id.to_string(),
        "--to",
        destination,
    ]);
    assert_eq!(
        moved["placement"],
        serde_json::to_value(Scope::Channel(destination.parse().unwrap())).unwrap()
    );
    // The CLI prints the pane without its launch environment.
    let mut printed_pane = serde_json::to_value(&pane).unwrap();
    printed_pane["kind"]["launch"]["recipe"]
        .as_object_mut()
        .unwrap()
        .remove("environment");
    assert_eq!(moved["pane"], printed_pane);
    let no_op = fixture.cli(&[
        "channel",
        "move",
        &session.id.to_string(),
        "--to",
        destination,
    ]);
    assert_eq!(no_op["placement"], moved["placement"]);
    let still_waiting = fixture.cli(&["agent", "status", agent]);
    assert_eq!(
        still_waiting["run"], waiting["run"],
        "moving must not change the active run"
    );
    assert_eq!(
        still_waiting["agent"]["session"],
        waiting["agent"]["session"]
    );
    assert_eq!(still_waiting["agent"]["spec"], waiting["agent"]["spec"]);
    assert_eq!(fixture.cli(&["agent", "requests", agent]), requests);
    // A fresh client reads the committed placement and exact descriptor.
    drop(client);
    let mut client = ControlClient::connect(socket).unwrap();
    let model = client.read_workspace_model().unwrap();
    let target = Scope::Channel(destination.parse().unwrap());
    assert!(
        model
            .views
            .iter()
            .find(|view| view.scope == placement)
            .unwrap()
            .panes
            .is_empty()
    );
    assert_eq!(
        model
            .views
            .iter()
            .find(|view| view.scope == target)
            .unwrap()
            .panes,
        vec![pane]
    );
    assert_eq!(client.list_chats().unwrap(), vec![session.clone()]);
    // Another project's channel takes it too (#6630): it keeps working in
    // its own checkout, and its run and follow-ups carry on there.
    let elsewhere = fixture.cli(&[
        "channel",
        "move",
        &session.id.to_string(),
        "--to",
        &foreign.to_string(),
    ]);
    assert_eq!(
        elsewhere["placement"],
        serde_json::to_value(Scope::Channel(foreign)).unwrap()
    );
    assert_eq!(elsewhere["works_in"], project, "{elsewhere}");
    let moved_away = fixture.cli(&["agent", "status", agent]);
    assert_eq!(
        moved_away["agent"]["spec"], waiting["agent"]["spec"],
        "the agent still works where it was started"
    );
    assert_eq!(moved_away["run"], waiting["run"]);
    assert_eq!(client.list_chats().unwrap(), vec![session]);
    fixture.answer(agent, "allow");
    let completed = fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);
    assert_eq!(completed["run"]["state"], "Succeeded");
    assert_eq!(completed["run"]["result"]["text"], "CONSOLE_RESULT_1");
    let followed = fixture.cli(&[
        "agent",
        "send",
        agent,
        "second",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(followed["run"]["state"], "Succeeded", "{followed}");
    assert_eq!(followed["run"]["result"]["text"], "CONSOLE_RESULT_2");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("spawns")).unwrap(),
        "spawn\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("prompts")).unwrap(),
        "prompt\nprompt\n"
    );
    fixture.cli(&["agent", "close", agent]);
}
