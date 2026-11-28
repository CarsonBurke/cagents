#[path = "support/acp_settings.rs"]
mod acp_settings;
#[path = "support/cli.rs"]
mod cli;
#[path = "support/hosted_agent_cleanup.rs"]
mod hosted_agent_cleanup;

#[path = "support/private_cli_capture.rs"]
mod private_cli_capture;
#[path = "../../../tests/support/retained_fixture.rs"]
mod retained_fixture;

use cagents::{
    chat::Session,
    model::HostSessionProof,
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
};
use serde_json::Value;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

// Exercise the shipped CLI, daemon, actual PTY console and provider protocol
// together. Every filesystem path and subprocess belongs to this fixture.
struct Fixture {
    root: tempfile::TempDir,
    daemon: Child,
    agents: hosted_agent_cleanup::Agents,
}

impl Fixture {
    fn command(root: &Path, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env(cagents::account::probe::login_path::ADOPTED_ENV, "1")
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("TMPDIR", root.join("tmp"))
            .env("TERM", "xterm-256color")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .current_dir(root)
            .stdin(Stdio::null());
        command
    }

    fn new() -> Self {
        Self::with_provider(include_str!(
            "../../../tests/fixtures/execution-console-claude.sh"
        ))
    }

    fn with_provider(script: &str) -> Self {
        Self::with_programs(|root| Self::install_program(root, "claude", script))
    }

    fn install_program(root: &Path, name: &str, script: &str) {
        let program = root.join("bin").join(name);
        fs::write(&program, script).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn with_programs(install: impl FnOnce(&Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".cagents-fixture-root"), "").unwrap();
        fs::create_dir_all(root.path().join("bin/lib")).unwrap();
        fs::write(
            root.path().join("bin/lib/fixture-home.sh"),
            include_str!("../../../tests/fixtures/lib/fixture-home.sh"),
        )
        .unwrap();
        for directory in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "tmp",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        fs::set_permissions(root.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        // These console scenarios use a private checkout with a HEAD. Keep
        // its Git identity, configuration and initial commit in this fixture.
        for arguments in [
            vec!["init", "--initial-branch=main", "--template="],
            vec!["commit", "--allow-empty", "-m", "fixture"],
        ] {
            let output = Self::command(root.path(), Path::new("/usr/bin/git"))
                .current_dir(root.path().join("project"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "private Git setup: {output:?}");
        }
        install(root.path());
        let daemon = Self::spawn_daemon(root.path());
        let fixture = Self {
            root,
            daemon,
            agents: Default::default(),
        };
        fixture.wait_for_daemon();
        fixture
    }

    #[cfg(target_os = "linux")]
    fn install_antigravity(&self) -> std::path::PathBuf {
        let root = self.root.path();
        let state = root.join("acp/agy");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(root.join("libexec/acp")).unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/fixture_home.py"),
            include_str!("../../../scripts/fixture_home.py"),
        )
        .unwrap();
        fs::write(
            root.join("libexec/acp/fake-acp-agent.py"),
            include_str!("../../../tests/fixtures/fake-acp-agent.py"),
        )
        .unwrap();
        let executable = root.join("bin/agy");
        fs::write(
            &executable,
            include_str!("../../../tests/fixtures/fixture-acp.sh"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        state
    }

    fn spawn_daemon(root: &Path) -> Child {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("daemon.log"))
            .unwrap();
        Self::command(root, Path::new(env!("CARGO_BIN_EXE_cagentsd")))
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap()
    }

    fn wait_for_daemon(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let output = self.output_until(&["daemon", "status"], deadline);
            if output.status.success()
                && serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"]["running"]
                    == true
            {
                return;
            }
            assert!(Instant::now() < deadline, "fixture daemon did not start");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn restart_daemon(&mut self) {
        use std::os::unix::process::ExitStatusExt;

        self.daemon.kill().unwrap();
        assert_eq!(self.daemon.wait().unwrap().signal(), Some(libc::SIGKILL));
        self.daemon = Self::spawn_daemon(self.root.path());
        self.wait_for_daemon();
    }

    fn output(&self, arguments: &[&str]) -> Output {
        // Explicit close includes the provider's bounded interrupt/teardown
        // budget, which is deliberately longer than ordinary RPCs.
        let timeout = if arguments.starts_with(&["agent", "close"]) {
            80
        } else {
            20
        };
        self.output_until(arguments, Instant::now() + Duration::from_secs(timeout))
    }

    fn output_until(&self, arguments: &[&str], deadline: Instant) -> Output {
        let spec = private_cli_capture::private_cli(self.root.path())
            .env("TERM", "xterm-256color")
            .args(arguments.iter().copied());
        let output = private_cli_capture::capture(spec, deadline)
            .unwrap_or_else(|failure| panic!("CLI failed: {arguments:?}: {failure:?}"));
        self.agents.observe(&output);
        output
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

    /// Runs an `agent spawn` that names an idempotency key, repeating it with
    /// that key while the daemon's acceptance goes unanswered, as the CLI's
    /// error instructs. Acceptance commits durably before the daemon answers,
    /// and a stalled disk can hold that commit past even the CLI's 30 s
    /// acceptance budget, which this capacity contract does not test. The key
    /// keeps a repeat from starting the work twice. Says whether it repeated.
    fn answered_spawn(&self, arguments: &[&str]) -> (Output, bool) {
        let hang_guard = Instant::now() + Duration::from_secs(120);
        let mut repeated = false;
        loop {
            // Thirty seconds per submit, its built-in retry and the 10 s wait
            // can together outlast output()'s whole 20 s, so allow more here.
            let output = self.output_until(arguments, Instant::now() + Duration::from_secs(80));
            let unanswered = !output.status.success()
                && serde_json::from_slice::<Value>(&output.stderr).is_ok_and(|error| {
                    error["error"]["details"]["idempotency_key"].is_string()
                        && error["error"]["message"]
                            .as_str()
                            .is_some_and(|message| message.contains("the daemon did not answer"))
                });
            if !unanswered {
                return (output, repeated);
            }
            assert!(
                Instant::now() < hang_guard,
                "acceptance never answered: {output:?}"
            );
            repeated = true;
        }
    }

    /// Returns an `agent spawn --wait` receipt with its run, once settled, as
    /// `settled`. The CLI's wait budget is not the contract under test: under
    /// load a run can still be starting when it lapses, so this keeps waiting
    /// on that exact run.
    fn settled_spawn(&self, spawned: Output) -> Value {
        let json = |output: &Output| {
            // Exit 3 is the CLI's timed-out wait; anything else is a failure.
            assert!(matches!(output.status.code(), Some(0 | 3)), "{output:?}");
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["ok"], true, "{value}");
            value["data"].clone()
        };
        let mut receipt = json(&spawned);
        let run = receipt["run"]["id"].as_str().unwrap().to_owned();
        let mut settled = receipt.clone();
        let mut timed_out = !spawned.status.success();
        let hang_guard = Instant::now() + Duration::from_secs(120);
        while timed_out {
            assert!(Instant::now() < hang_guard, "run never settled: {settled}");
            let waited = self.output(&["agent", "wait", &run, "--timeout", "10"]);
            settled = json(&waited)["results"][0].clone();
            timed_out = !waited.status.success();
        }
        receipt["settled"] = settled;
        receipt
    }

    fn cli(&self, arguments: &[&str]) -> Value {
        let output = self.output(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        value["data"].clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let panicking = thread::panicking();
        if panicking {
            self.root.disable_cleanup(true);
            hosted_agent_cleanup::diagnostics(self.root.path());
        }
        // Daemon stop deliberately preserves retained actors. Only after all
        // assertions, explicitly retire exact agents this private CLI accepted.
        let result = self
            .agents
            .close(self.root.path())
            .and_then(|()| hosted_agent_cleanup::stop(self.root.path()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.daemon.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let daemon_stopped = self.daemon.try_wait().ok().flatten().is_some();
        if !daemon_stopped {
            let _ = self.daemon.kill();
        }
        let _ = self.daemon.wait();
        if let Err(error) = result.and_then(|()| {
            if daemon_stopped {
                Ok(())
            } else {
                Err("Private daemon did not exit after public cleanup".into())
            }
        }) {
            self.root.disable_cleanup(true);
            hosted_agent_cleanup::diagnostics(self.root.path());
            eprintln!(
                "Private cleanup evidence retained at {}: {error}",
                self.root.path().display()
            );
            if !panicking {
                panic!("private fixture cleanup failed: {error}");
            }
        }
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
            !daemon::peer_requires_session_authority(&observer, peer),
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
                include_str!("../../../tests/fixtures/fake-acp-agent.py"),
            ),
            (
                "scripts",
                "fixture_home.py",
                include_str!("../../../scripts/fixture_home.py"),
            ),
        ] {
            let path = root.join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join(name), source).unwrap();
        }
        fs::create_dir(root.join("home/.gemini")).unwrap();
        let provider = include_str!("../../../tests/fixtures/fixture-acp.sh");
        Fixture::install_program(root, "agy", provider);
        Fixture::install_program(root, "muse-upstream", provider);
        Fixture::install_program(root, "muse", "#!/bin/sh\nexec muse-upstream \"$@\"\n");
        let login = Fixture::command(root, &root.join("bin/muse-upstream"))
            .env("FAKE_ACP_LOGIN_SECONDS", "0")
            .arg("login")
            .output()
            .unwrap();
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
                let ServerMessage::Response { response } = envelope.message else {
                    panic!("unexpected private daemon response: {:?}", envelope.message);
                };
                return response;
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
fn antigravity_agent_reopens_its_exact_conversation_after_a_daemon_crash() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::new();
    let provider = fixture.install_antigravity();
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
        "--prompt",
        "Initialize the conversation",
        "--idempotency-key",
        "antigravity-daemon-crash",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);

    let status = fixture.cli(&["daemon", "status"]);
    let socket = Path::new(status["socket"].as_str().unwrap());
    let session = |socket| {
        let ServerResponse::ChatListed { mut sessions } =
            ChatWire::connect(socket).request(ClientRequest::ChatList)
        else {
            panic!("expected the private daemon's conversation inventory");
        };
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        sessions.pop().unwrap()
    };
    let original = session(socket);
    let thread = original.launch.session_id.as_ref().unwrap();
    let id = original.id.to_string();

    fixture.restart_daemon();
    let listing = fixture.cli(&["resume", "--list"]);
    assert_eq!(listing["stopped"][0]["session"], id, "{listing}");
    let resumed = fixture.cli(&["resume", &id]);
    assert_eq!(resumed["sessions"][0]["state"], "resumed", "{resumed}");
    assert_eq!(resumed["sessions"][0]["agent"], agent, "{resumed}");
    assert_eq!(resumed["sessions"][0]["running"], id, "{resumed}");
    assert!(resumed["sessions"][0]["note"].is_null(), "{resumed}");
    let restored = session(socket);
    assert_ne!(restored.proof, original.proof);
    assert_eq!(restored.id, original.id);
    assert_eq!(restored.launch.session_id.as_ref(), Some(thread));

    let again = fixture.cli(&["resume", &id]);
    assert_eq!(again["sessions"][0]["state"], "already_running", "{again}");
    let sent = fixture.cli(&[
        "agent",
        "send",
        agent,
        "Continue the same conversation",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");
    fixture.cli(&["agent", "close", agent]);

    let log = fs::read_to_string(provider.join("frames.log")).unwrap();
    let relevant: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["params"]["sessionId"] == thread.as_str())
        .filter(|frame| {
            matches!(
                frame["method"].as_str(),
                Some("session/prompt" | "session/load")
            )
        })
        .collect();
    let methods: Vec<_> = relevant
        .iter()
        .map(|frame| frame["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        ["session/prompt", "session/load", "session/prompt"]
    );
    assert_eq!(
        relevant[0]["params"]["prompt"][0]["text"],
        "Initialize the conversation"
    );
    assert_eq!(
        relevant[2]["params"]["prompt"][0]["text"],
        "Continue the same conversation"
    );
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

    let mut fixture = Fixture::new();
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
    fixture.cli(&["agent", "answer", agent, "console-approval", "allow"]);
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

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn user_cli_keeps_100_completed_chats_open_and_replays_without_another_prompt() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture =
        Fixture::with_provider(include_str!("../../../tests/fixtures/automation-claude.sh"));
    let project_path = fixture.root.path().join("project");
    let project = project_path.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let mut completed = std::collections::BTreeMap::new();
    let mut first = None;
    for index in 0..100 {
        let name = format!("capacity-{index}");
        let (spawned, repeated) = fixture.answered_spawn(&[
            "agent",
            "spawn",
            "--provider",
            "claude",
            "--repository",
            project,
            "--directory",
            project,
            "--surface",
            "chat",
            "--name",
            &name,
            "--prompt",
            "capacity fixture",
            "--idempotency-key",
            &name,
            "--wait",
            "--timeout",
            "10",
        ]);
        let receipt = fixture.settled_spawn(spawned);
        assert!(receipt["retried"].is_boolean(), "{receipt}");
        // A repeat, or the CLI's own retry after a lost answer, finds the
        // acceptance its unanswered attempt committed.
        assert!(
            receipt["created"] == true || receipt["retried"] == true || repeated,
            "conversation {index}: {receipt}"
        );
        let accepted = &receipt["settled"];
        assert_eq!(accepted["agent"]["origin"], "User");
        assert_eq!(accepted["agent"]["closed"], false);
        assert!(accepted["agent"]["session"]["Chat"].is_object());
        assert_eq!(accepted["run"]["state"], "Succeeded");
        assert_eq!(accepted["run"]["result"]["text"], "SCHEDULED_RESULT");
        let agent = accepted["agent"]["id"].as_str().unwrap().to_owned();
        let run = accepted["run"]["id"].as_str().unwrap().to_owned();
        assert!(completed.insert(agent, run).is_none());
        if index == 0 {
            first = Some(accepted.clone());
        }
    }
    assert_eq!(completed.len(), 100);
    // `agent list` currently has no cursor and reads at most 1024 summaries.
    // Query every exact ID through its documented bounded status command:
    // this avoids aggregating 100 verbose JSON rows in the fixture's stdout pipe.
    // All 100 remain open; neither this loop nor setup closes an agent.
    for (agent, run) in &completed {
        let retained = fixture.cli(&["agent", "status", agent]);
        assert_eq!(retained["agent"]["id"].as_str(), Some(agent.as_str()));
        assert_eq!(retained["run"]["id"].as_str(), Some(run.as_str()));
        assert_eq!(retained["agent"]["origin"], "User");
        assert_eq!(retained["agent"]["closed"], false);
        assert_eq!(retained["run"]["state"], "Succeeded");
    }
    let retried = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        "chat",
        "--name",
        "capacity-0",
        "--prompt",
        "capacity fixture",
        "--idempotency-key",
        "capacity-0",
        "--wait",
        "--timeout",
        "10",
    ]);
    let first = first.unwrap();
    assert_eq!(retried["created"], false);
    assert_eq!(retried["agent"]["id"], first["agent"]["id"]);
    assert_eq!(retried["run"]["id"], first["run"]["id"]);
    assert_eq!(retried["run"]["state"], "Succeeded");
    assert_eq!(retried["agent"]["closed"], false);
    let prompts = fs::read_to_string(fixture.root.path().join("prompts")).unwrap();
    assert_eq!(prompts.lines().count(), 100);
    assert!(prompts.lines().all(|line| line == "prompt"));
    // Existing fixture Drop retires the private counted inventory only after
    // all retained-conversation and exactly-once provider assertions above.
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
    let fixture = Fixture::new();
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
    // Wait for the actionable line that ends the console's request block, then
    // assert the choices it refers to.
    let displayed = fixture.cli(&[
        "terminal",
        "wait",
        terminal,
        "--text",
        "Use /answer console-approval",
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
        "/answer console-approval allow\n",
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
        "../../../tests/fixtures/console-transcript-claude.sh"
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
        "../../../tests/fixtures/chat-composer-claude.sh"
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
    let fixture = Fixture::new();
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
        let output = Fixture::command(fixture.root.path(), Path::new("/usr/bin/git"))
            .current_dir(&project)
            .args(arguments)
            .output()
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
    let fixture = Fixture::new();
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
    assert_eq!(waiting["run"]["state"], "Waiting", "{waiting}");
    let requests = fixture.cli(&["agent", "requests", agent]);
    assert_eq!(
        requests["requests"][0]["id"], "console-approval",
        "{requests}"
    );
    let refused = fixture.output(&["agent", "answer", agent, "console-approval", "always"]);
    assert!(!refused.status.success(), "{refused:?}");
    let answered = fixture.cli(&["agent", "answer", agent, "console-approval", "allow"]);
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
        "../../../tests/fixtures/wait-outcomes-claude.sh"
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

    let fixture = Fixture::new();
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
        (placement.clone(), pane.id, foreign),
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
    assert_eq!(client.list_chats().unwrap(), vec![session]);
    fixture.cli(&["agent", "answer", agent, "console-approval", "allow"]);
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
