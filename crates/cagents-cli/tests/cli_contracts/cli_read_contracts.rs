#![cfg(target_os = "linux")]
//! CLI-only behavior: reads can refuse startup even when a launchable sibling exists.
use crate::user_fixture;
use cagents::process::{
    CancellationToken, CommandSpec, ProcessExecutor, ProcessOutput, SystemProcessExecutor,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{PermissionsExt, symlink},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

// A concurrent child spawn can inherit another fixture's still-writable
// executable copy until exec closes it. Keep creation and child execution in
// one fixture lane so private binaries never race that writable descriptor.
static FIXTURE_EXECUTION: Mutex<()> = Mutex::new(());

struct Fixture {
    root: tempfile::TempDir,
    cli: PathBuf,
    _execution: MutexGuard<'static, ()>,
}
impl Fixture {
    fn new() -> Self {
        let execution = FIXTURE_EXECUTION
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = tempfile::tempdir().unwrap();
        for path in ["bin", "home", "run", "data", "config", "cache"] {
            fs::create_dir(root.path().join(path)).unwrap();
        }
        fs::set_permissions(root.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        let cli = root.path().join("bin/cagents");
        if fs::hard_link(env!("CARGO_BIN_EXE_cagents"), &cli).is_err() {
            crate::copy_executable(env!("CARGO_BIN_EXE_cagents"), &cli);
        }
        let daemon = root.path().join("bin/cagentsd");
        fs::write(
            &daemon,
            "#!/bin/sh\nprintf invoked > \"$HOME/../spawned\"\nexit 72\n",
        )
        .unwrap();
        fs::set_permissions(daemon, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            cli,
            _execution: execution,
        }
    }
    fn command(&self, args: &[&str]) -> CommandSpec {
        let mut command = CommandSpec::new(&self.cli);
        // Keep delegation authority inherited unchanged. All other child state
        // is private to this fixture, including the only possible SSH target.
        for (name, _) in std::env::vars_os() {
            if name != OsStr::new("CAGENTS_AGENT_AUTHORITY") {
                command = command.env_remove(name);
            }
        }
        command
            .env("HOME", self.root.path().join("home"))
            .env("XDG_RUNTIME_DIR", self.root.path().join("run"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("PATH", "/usr/bin:/bin")
            .cwd(self.root.path())
            // Longer than a command waits for a daemon that is taking over.
            .timeout(cagents::control::TAKEOVER + Duration::from_secs(25))
            .output_limits(64 * 1024, 64 * 1024)
            .arg("--json")
            .args(args.iter().copied())
    }
    /// `program` in the same surroundings, for a test that talks to it.
    fn process(&self, program: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        for (name, _) in std::env::vars_os() {
            if name != OsStr::new("CAGENTS_AGENT_AUTHORITY") {
                command.env_remove(name);
            }
        }
        let root = self.root.path();
        command
            .env("HOME", root.join("home"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(root);
        command
    }
    fn run(&self, command: CommandSpec) -> ProcessOutput {
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap()
    }
    fn output(&self, args: &[&str], environment_policy: bool) -> ProcessOutput {
        let mut command = self.command(args);
        if environment_policy {
            command = command.env("CAGENTS_NO_START", "1");
        }
        self.run(command)
    }
}

#[test]
fn every_read_can_skip_daemon_start_through_flag_or_environment() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    for environment in [false, true] {
        for args in [
            vec!["agent", "list"],
            vec!["automation", "list"],
            vec!["channel", "list"],
            vec!["terminal", "list"],
            vec!["project", "list"],
            vec!["sessions"],
            vec!["whoami"],
            vec!["sessions", "--channel"],
            vec!["transcript", "0000"],
            vec!["account", "info"],
            vec!["account", "login-history", "plan1"],
            vec!["usage"],
            vec!["daemon", "start"],
        ] {
            let mut arguments = args;
            if !environment {
                arguments.push("--no-start");
            }
            let output = fixture.output(&arguments, environment);
            assert_eq!(output.exit_code, Some(1), "{arguments:?}: {output:?}");
            let value: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(value["error"]["kind"], "daemon_not_running", "{value}");
            assert!(
                !fixture.root.path().join("spawned").exists(),
                "daemon was spawned: {arguments:?}"
            );
        }
    }
}

/// The store commands are what an installer asks a replacement it is about
/// to switch to, so they must reach only the matched daemon's maintenance
/// options and report its answer and refusals faithfully.
#[test]
fn store_commands_run_only_the_matched_daemon_maintenance_options() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    let daemon = fixture.root.path().join("bin/cagentsd");
    fs::write(
        &daemon,
        r#"#!/bin/sh
printf '%s
' "$*" >> "$HOME/../daemon-calls"
case $1 in
--stored-schema) [ -z "${FIXTURE_SCHEMA-}" ] || printf '%s
' "$FIXTURE_SCHEMA" ;;
--downgrade-store)
    if [ -n "${FIXTURE_REFUSES-}" ]; then
        printf 'cagentsd: a daemon is running; stop it first
' >&2
        exit 1
    fi
    [ -z "${FIXTURE_SCHEMA-}" ] || printf 'converted the shared-model store from schema %s to %s
' "$FIXTURE_SCHEMA" "$2" ;;
*) exit 64 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str], environment: &[(&str, &str)]| {
        let mut command = fixture.command(args);
        for (name, value) in environment {
            command = command.env(name, value);
        }
        let output = fixture.run(command);
        let stream = if output.success {
            &output.stdout
        } else {
            &output.stderr
        };
        let value: Value = serde_json::from_slice(stream)
            .unwrap_or_else(|error| panic!("{args:?}: {error}: {output:?}"));
        (output.success, value)
    };

    let (success, value) = run(&["daemon", "store-schema"], &[("FIXTURE_SCHEMA", "23")]);
    assert!(success, "{value}");
    assert_eq!(value["command"], "daemon.store_schema");
    assert_eq!(value["data"], serde_json::json!({"schema": 23}));
    let (success, value) = run(&["daemon", "store-schema"], &[]);
    assert!(success, "{value}");
    assert_eq!(value["data"], serde_json::json!({"schema": null}));
    let (success, value) = run(
        &["daemon", "downgrade-store", "22"],
        &[("FIXTURE_SCHEMA", "23")],
    );
    assert!(success, "{value}");
    assert_eq!(
        value["data"],
        serde_json::json!({"schema": 22, "converted": true})
    );
    let (success, value) = run(&["daemon", "downgrade-store", "22"], &[]);
    assert!(success, "{value}");
    assert_eq!(
        value["data"],
        serde_json::json!({"schema": 22, "converted": false})
    );
    let (success, value) = run(
        &["daemon", "downgrade-store", "22"],
        &[("FIXTURE_REFUSES", "1")],
    );
    assert!(!success);
    assert_eq!(value["error"]["kind"], "store");
    assert_eq!(
        value["error"]["message"],
        "a daemon is running; stop it first"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("daemon-calls")).unwrap(),
        "--stored-schema\n--stored-schema\n--downgrade-store 22\n--downgrade-store 22\n--downgrade-store 22\n"
    );
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn stopping_an_absent_daemon_twice_succeeds_and_has_a_stable_shape() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    for _ in 0..2 {
        let output = fixture.output(&["daemon", "stop"], false);
        assert!(output.success, "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["data"],
            serde_json::json!({"state":"already_stopped"})
        );
        assert!(!fixture.root.path().join("spawned").exists());
    }
}

fn configure_remote_fixture(fixture: &Fixture, failing_ssh: bool) {
    let config = fixture
        .root
        .path()
        .join("config")
        .join(cagents::instance::STORAGE_NAME);
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("devices.json"),serde_json::to_vec(&serde_json::json!({"devices":[{"name":"fixture","host":"fixture-host","executable":fixture.cli}]})).unwrap()).unwrap();
    let ssh = fixture.root.path().join("bin/ssh");
    let script = if failing_ssh {
        "#!/bin/sh\nprintf 'genuine ssh failure\\n' >&2\nexit 255\n"
    } else {
        r#"#!/bin/sh
set -eu
: > "$HOME/../ssh-invoked"
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
last=''
for arg do last=$arg; done
printf '%s\n' "$last" >> "$HOME/../ssh-calls"
exec /bin/sh -c "$last"
"#
    };
    fs::write(&ssh, script).unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn daemon_requests_and_recovery_hints_keep_the_callers_device() {
    use cagents::{
        agent::Provider,
        agent_execution::{Operation, Reply, mailbox::To, resume::Resumed},
        device_service,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ChatCapacity, ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError,
            ProtocolErrorCode, SOCKET_FILE_NAME, ServerEnvelope, ServerMessage, ServerResponse,
            read_frame, write_frame,
        },
        work::{Column, Request as WorkRequest, Scope},
    };
    use std::sync::mpsc;

    if !user_fixture::enter() {
        return;
    }
    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const PAIRED: &str = "00000000-0000-4000-8000-000000000002";
    const WORK_REFUSAL: &str = "Fixture received the Work target";
    const REPLY_REFUSAL: &str = "Fixture received the reply";
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let checkout = fixture.root.path().join("project");
    fs::create_dir(&checkout).unwrap();
    fs::write(checkout.join(".git"), "gitdir: elsewhere\n").unwrap();
    let alias = fixture.root.path().join("home/alias");
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();
    let expected_alias = alias.clone();
    let directory = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY);
    cagents::secure_file::prepare_private_directory(&directory).unwrap();
    let listener = UnixListener::bind(directory.join(SOCKET_FILE_NAME)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (finished, stop) = mpsc::channel();
    let peer = thread::spawn(move || {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("hint-peer"),
            boot_id: BootId::new("private-boot"),
            host_incarnation: HostIncarnation::new("private-incarnation"),
        };
        let deadline = Instant::now() + Duration::from_secs(55);
        while Instant::now() < deadline {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    match stop.recv_timeout(Duration::from_millis(5)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        _ => return,
                    }
                }
                Err(error) => panic!("private hint peer: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // An installed CLI first asks which version serves, which the
            // services before that question don't answer either.
            while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut stream) {
                let message = match request.request {
                    ClientRequest::Connect { .. } => ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                    },
                    ClientRequest::Authenticate { authority } => {
                        assert!(authority.token().is_none());
                        ServerMessage::Response {
                            response: ServerResponse::Accepted,
                        }
                    }
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::Home,
                    } => ServerMessage::Response {
                        response: ServerResponse::DeviceOperation {
                            reply: device_service::Reply::Home {
                                path: "/fixture".into(),
                                shell: "/bin/sh".into(),
                                environment: Default::default(),
                            },
                        },
                    },
                    ClientRequest::ChatCapacityInspect => ServerMessage::Response {
                        response: ServerResponse::ChatCapacity {
                            capacity: ChatCapacity {
                                used: 16,
                                resident: 16,
                                spawning: 0,
                                limit: 16,
                                residents: vec![],
                                omitted_residents: 0,
                            },
                            persistence_warning: None,
                        },
                    },
                    ClientRequest::Work(operation) => {
                        match operation {
                            WorkRequest::Pin {
                                scope,
                                item,
                                column: Some(Column::Active),
                            } => {
                                assert_eq!(scope, Scope::Project("project".into()));
                                assert_eq!(item, "/fixture/alias");
                            }
                            WorkRequest::RemovalPlan {
                                scope,
                                item,
                                fetch: false,
                            } => {
                                assert_eq!(scope, Scope::Project("project".into()));
                                assert_eq!(std::path::Path::new(&item), expected_alias.as_path());
                            }
                            other => panic!("unexpected Work request: {other:?}"),
                        }
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            WORK_REFUSAL,
                            false,
                        ))
                    }
                    ClientRequest::Agent {
                        operation: Operation::Deliver(outgoing),
                        ..
                    } if matches!(&outgoing.to, To::Sender(id) if id == "ab12") => {
                        assert_eq!(outgoing.body, "reply from tool shell");
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            REPLY_REFUSAL,
                            false,
                        ))
                    }
                    ClientRequest::Agent {
                        operation: Operation::Deliver(_),
                        ..
                    } => ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        format!(
                            "Session {SESSION} has stopped: its provider exited, so it cannot receive messages (provider said `cagents sessions --all`). Resume its conversation first with `cagents resume {SESSION}`, or message another session from `cagents sessions --all`"
                        ),
                        false,
                    )),
                    ClientRequest::Agent {
                        operation: Operation::Resume(handle),
                        ..
                    } if handle == SESSION => ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "No room for another chat: 16 chats are open, and the limit is 16.\n\nClose a chat you have finished with, then try again; `cagents chat capacity` lists the open ones. None of them could be stopped to make room: only a finished Claude chat that no window shows and that has nothing left running or scheduled can be. Chats that only show saved history don't count. To allow more at once, run `cagents chat capacity set 48`.",
                        false,
                    )),
                    ClientRequest::Agent {
                        operation: Operation::Resume(handle),
                        ..
                    } if handle == PAIRED => ServerMessage::Response {
                        response: ServerResponse::Agent(Reply::Resumed(Resumed {
                            stopped: PAIRED.parse().unwrap(),
                            session: PAIRED.parse().unwrap(),
                            provider: Provider::Codex,
                            title: None,
                            agent: None,
                            already_running: false,
                            starting: false,
                            note: Some(format!(
                                "The provider is still starting. Run `cagents resume {PAIRED}` again to restore the paired terminal"
                            )),
                        })),
                    },
                    ClientRequest::Agent {
                        operation: Operation::Resume(handle),
                        ..
                    } => {
                        assert!(matches!(handle.as_str(), "abcd" | "reviewer"), "{handle}");
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            format!(
                                "No session or agent matches {handle}; `cagents resume` lists the stopped sessions you can resume"
                            ),
                            false,
                        ))
                    }
                    request => panic!("unexpected hint peer request: {request:?}"),
                };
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
            }
        }
        panic!("private hint peer timed out");
    });

    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    for (device, target) in [
        (None, "cagents"),
        (Some("local"), "cagents --device local"),
        (Some("fixture"), "cagents --device fixture"),
    ] {
        let mut arguments = vec!["--no-start"];
        if let Some(device) = device {
            arguments.extend(["--device", device]);
        }
        let mut command = fixture.command(&arguments).env("PATH", &path);
        let send = command.clone().args(["send", SESSION, "hello"]);
        let output = fixture.run(send);
        assert_eq!(output.exit_code, Some(1), "{output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "protocol");
        assert_eq!(
            error["error"]["details"],
            serde_json::json!({"code": "invalid_request", "retryable": false})
        );
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("(provider said `cagents sessions --all`)"),
            "{message}"
        );
        assert!(message.ends_with(&format!("`{target} resume {SESSION}`, or message another session from `{target} sessions --all`")), "{message}");

        let resume = fixture.run(command.clone().args(["resume", PAIRED]));
        assert_eq!(resume.exit_code, Some(0), "{resume:?}");
        let value: Value = serde_json::from_slice(&resume.stdout).unwrap();
        assert_eq!(
            value["data"]["sessions"][0]["note"],
            format!(
                "The provider is still starting. Run `{target} resume {PAIRED}` again to restore the paired terminal"
            )
        );
        // A name this computer has nothing by may be on a linked one; one
        // missing there was looked for where the person said.
        let missing = fixture.run(command.clone().args(["resume", "reviewer"]));
        assert_eq!(missing.exit_code, Some(4), "{missing:?}");
        let value: Value = serde_json::from_slice(&missing.stdout).unwrap();
        let elsewhere = if device == Some("fixture") {
            ""
        } else {
            ". If it is on fixture, write `fixture:reviewer` instead; `cagents --device fixture ls --all` lists what runs there"
        };
        assert_eq!(
            value["data"]["sessions"][0]["error"],
            format!(
                "No session or agent matches reviewer; `{target} resume` lists the stopped sessions you can resume{elsewhere}"
            )
        );
        // Pasted as printed, it raises the limit of the computer that is full.
        let mut capacity = command.clone();
        capacity.arguments.remove(0); // The fixture defaults to --json.
        let capacity = fixture.run(capacity.args(["chat", "capacity"]));
        assert_eq!(capacity.exit_code, Some(0), "{capacity:?}");
        let capacity = String::from_utf8(capacity.stdout).unwrap();
        assert!(
            capacity.contains(&format!(
                "raise the limit with `{target} chat capacity set N`"
            )),
            "{capacity}"
        );
        if device == Some("fixture") {
            for work in [
                ["pin", "~/alias", "active", "--project", "project"],
                [
                    "rm",
                    alias.to_str().unwrap(),
                    "--dry-run",
                    "--project",
                    "project",
                ],
            ] {
                let output = fixture.run(command.clone().arg("work").args(work));
                assert_eq!(output.exit_code, Some(1), "{output:?}");
                let error: Value = serde_json::from_slice(&output.stderr).unwrap();
                assert_eq!(error["error"]["details"]["code"], "invalid_request");
                assert!(
                    error["error"]["message"]
                        .as_str()
                        .unwrap()
                        .ends_with(WORK_REFUSAL),
                    "{error}"
                );
            }
            command.arguments.remove(0); // The fixture defaults to --json.
            let repaired = fixture.run(command.clone().args(["resume", PAIRED]));
            let repaired = String::from_utf8(repaired.stdout).unwrap();
            assert!(
                repaired.contains(&format!(
                    "`{target} resume {PAIRED}` again to restore the paired terminal"
                )),
                "{repaired}"
            );
            let output = fixture.run(command.args(["resume", "abcd", SESSION]));
            assert_eq!(output.exit_code, Some(4), "{output:?}");
            let message = String::from_utf8(output.stdout).unwrap();
            assert!(
                message.contains(
                    "`cagents --device fixture resume` lists the stopped sessions you can resume"
                ),
                "{message}"
            );
            assert!(
                message.contains("`cagents --device fixture chat capacity` lists the open ones"),
                "{message}"
            );
            assert!(
                message.contains("`cagents --device fixture chat capacity set 48`"),
                "{message}"
            );
        }
    }
    // A chat this computer's last update left behind is no news of another's.
    let record = fixture
        .root
        .path()
        .join("data")
        .join(cagents::instance::STORAGE_NAME)
        .join("daemon-upgrade");
    cagents::secure_file::prepare_private_directory(&record).unwrap();
    let record = record.join("daemon-upgrade.unattached.json");
    let left = serde_json::json!({
        "version": 1,
        "conversations": [{
            "id": SESSION,
            "provider": "claude",
            "conversation": null,
            "working_directory": "/fixture",
            "reason": "Fixture left it behind",
        }],
    });
    fs::write(&record, left.to_string()).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    for (device, reported) in [("local", true), ("fixture", false)] {
        let start = ["--no-start", "--device", device, "daemon", "start"];
        let output = fixture.run(fixture.command(&start).env("PATH", &path));
        assert!(output.success, "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["data"]["upgrade_attention"].is_object(),
            reported,
            "{device}: {value}"
        );
        assert!(
            output.stderr.is_empty(),
            "{device}: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // The report listener may have gone away. Its address still names the
    // instance that served this terminal, but an explicit runtime wins.
    let mut reply = fixture
        .command(&["reply", "ab12", "reply from tool shell", "--no-start"])
        .env_remove("XDG_RUNTIME_DIR");
    reply.environment.remove(OsStr::new("XDG_RUNTIME_DIR"));
    let report_env = "CAGENTS_CONVERSATION_SOCKET";
    let report_name = "report-0123456789abcdef0123456789abcdef";
    let report = directory.join(report_name);
    let output = fixture.run(reply.clone().env(report_env, &report));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(
        error["error"]["details"]["code"], "invalid_request",
        "{error}"
    );
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with(REPLY_REFUSAL),
        "{error}"
    );

    let output = fixture.run(
        reply
            .clone()
            .env(report_env, &report)
            .env("XDG_RUNTIME_DIR", fixture.root.path().join("home")),
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "daemon_not_running", "{error}");

    let wrong_instance = directory.with_file_name("cagents-development-other");
    cagents::secure_file::prepare_private_directory(&wrong_instance).unwrap();
    let output = fixture.run(reply.env(report_env, wrong_instance.join(report_name)));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "socket_path", "{error}");
    assert!(!fixture.root.path().join("spawned").exists());

    finished.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn protocol_version_is_local_before_device_selection_or_service_preparation() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    for device in ["fixture", "unknown-device"] {
        for policy in ["none", "flag", "environment"] {
            let mut args = vec!["--device", device, "daemon", "protocol-version"];
            if policy == "flag" {
                args.push("--no-start");
            }
            let mut command = fixture.command(&args).env("PATH", &path);
            if policy == "environment" {
                command = command.env("CAGENTS_NO_START", "1");
            }
            let output = fixture.run(command);
            assert!(output.success, "{device}/{policy}: {output:?}");
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["command"], "daemon.protocol_version");
            assert_eq!(
                value["data"]["protocol_version"],
                cagents::terminal::ipc::PROTOCOL_VERSION
            );
            assert!(output.stderr.is_empty());
            assert!(!fixture.root.path().join("spawned").exists());
            assert!(!fixture.root.path().join("ssh-invoked").exists());
        }
    }
}

#[test]
fn local_lifecycle_refuses_remote_selection_before_local_or_remote_effects() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    for device in ["fixture", "unknown-device"] {
        for command in [
            vec!["daemon", "upgrade", "--yes"],
            vec!["daemon", "abandon-upgrade", "--yes"],
            vec!["daemon", "stop-for-rebuild", "--including-subagents"],
            vec!["daemon", "bridge"],
            vec!["daemon", "store-schema"],
            vec!["daemon", "downgrade-store", "22"],
            vec![
                "coordinate-install",
                "--prefix",
                "/missing-prefix",
                "--installer",
                "/missing-installer",
            ],
            vec!["restart-windows", "--instance", "missing-instance"],
            vec!["network"],
        ] {
            let mut args = vec!["--device", device];
            args.extend(command);
            let output = fixture.run(fixture.command(&args).env("PATH", &path));
            assert_eq!(output.exit_code, Some(1), "{args:?}: {output:?}");
            let value: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(
                value["error"]["kind"], "daemon_local_only",
                "{args:?}: {value}"
            );
            assert!(output.stdout.is_empty());
            assert!(!fixture.root.path().join("spawned").exists());
            assert!(!fixture.root.path().join("ssh-invoked").exists());
        }
    }
    assert_eq!(
        fs::read_dir(fixture.root.path().join("run"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn remote_stop_is_idempotent_and_no_start_reads_report_remote_absence() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    for _ in 0..2 {
        let output = fixture.run(
            fixture
                .command(&["--device", "fixture", "daemon", "stop"])
                .env("PATH", &path),
        );
        assert!(output.success, "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["data"],
            serde_json::json!({"state":"already_stopped"})
        );
    }
    for environment in [false, true] {
        let mut command = fixture.command(&["--device", "fixture", "agent", "list"]);
        if environment {
            command = command.env("CAGENTS_NO_START", "1");
        } else {
            command = command.arg("--no-start");
        }
        let output = fixture.run(command.env("PATH", &path));
        assert_eq!(output.exit_code, Some(1), "{output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "daemon_not_running");
    }
    assert!(!fixture.root.path().join("spawned").exists());
    let calls = fs::read_to_string(fixture.root.path().join("ssh-calls")).unwrap();
    assert!(
        calls
            .lines()
            .all(|line| line.contains(" --no-start daemon bridge")),
        "{calls}"
    );
}

#[test]
fn remote_status_reports_a_stopped_daemon_without_starting_it() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    for policy in ["none", "flag"] {
        let mut command = fixture.command(&["--device", "fixture", "daemon", "status"]);
        if policy == "flag" {
            command = command.arg("--no-start");
        }
        let output = fixture.run(command.env("PATH", &path));
        assert!(output.success, "{policy}: {output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["command"], "daemon.status", "{value}");
        assert_eq!(value["data"]["device"], "fixture", "{value}");
        assert_eq!(value["data"]["running"], false, "{value}");
        assert_eq!(value["data"]["daemon_present"], false, "{value}");
        assert!(
            !fixture.root.path().join("spawned").exists(),
            "{policy}: status started the remote daemon"
        );
    }
    let calls = fs::read_to_string(fixture.root.path().join("ssh-calls")).unwrap();
    assert!(
        calls
            .lines()
            .all(|line| line.contains(" --no-start daemon bridge")),
        "{calls}"
    );
}

fn hold_remote_daemon_lease(
    fixture: &Fixture,
    owner_pid: Option<u32>,
) -> cagents::instance::OwnedLock {
    use std::os::unix::fs::OpenOptionsExt;

    let runtime = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY);
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let lease = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(runtime.join("cagentsd.lock"))
        .unwrap();
    if let Some(pid) = owner_pid {
        serde_json::to_writer(&lease, &serde_json::json!({ "pid": pid })).unwrap();
    }
    cagents::instance::owned_file_lock(lease, libc::LOCK_EX).unwrap()
}

#[test]
fn remote_status_reports_a_daemon_lease_without_starting_another_daemon() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    // Startup can hold the lease before it records a PID. Keep the legacy
    // transition answer while the probe cannot establish an owner.
    let _lease = hold_remote_daemon_lease(&fixture, None);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    let output = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "status"])
            .env("PATH", path),
    );
    assert!(output.success, "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["data"]["device"], "fixture", "{reply}");
    assert_eq!(reply["data"]["daemon_present"], true, "{reply}");
    assert_eq!(reply["data"]["running"], false, "{reply}");
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn remote_status_reports_an_exited_owner_even_while_an_updater_holds_its_lease() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    let mut previous_owner = std::process::Command::new("/bin/true").spawn().unwrap();
    let _lease = hold_remote_daemon_lease(&fixture, Some(previous_owner.id()));
    assert!(previous_owner.wait().unwrap().success());

    let bridge = fixture.output(&["--no-start", "daemon", "bridge"], false);
    assert_eq!(
        bridge.exit_code,
        Some(i32::from(cagents::device::BRIDGE_TRANSITION_EXIT)),
        "{bridge:?}"
    );
    assert!(bridge.stdout.is_empty(), "{bridge:?}");
    let diagnostic = std::str::from_utf8(&bridge.stderr).unwrap();
    assert!(
        diagnostic
            .lines()
            .any(|line| line == "cagents daemon bridge: daemon_transitioning"),
        "{diagnostic}"
    );

    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    let output = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "status"])
            .env("PATH", &path),
    );
    assert!(output.success, "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["data"]["device"], "fixture", "{reply}");
    assert_eq!(reply["data"]["running"], false, "{reply}");
    assert_eq!(reply["data"]["daemon_present"], false, "{reply}");

    let stop = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "stop"])
            .env("PATH", &path),
    );
    assert_eq!(stop.exit_code, Some(1), "{stop:?}");
    assert!(stop.stdout.is_empty(), "{stop:?}");
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn remote_status_explains_an_old_cli_that_rejects_the_no_start_flag() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    fs::write(
        fixture.root.path().join("bin/ssh"),
        r#"#!/bin/sh
set -eu
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
last=''
for arg do last=$arg; done
case "$last" in
    *' --no-start daemon bridge'*)
        printf "%s\n" "error: unexpected argument '--no-start' found" "Usage: cagents [COMMAND]" >&2
        exit 2 ;;
    *) exit 99 ;;
esac
"#,
    )
    .unwrap();
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    let output = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "status"])
            .env("PATH", path),
    );
    assert_eq!(output.exit_code, Some(1), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(reply["error"]["kind"], "device_cli_too_old", "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cagents device update fixture"),
        "{reply}"
    );
    assert!(!fixture.root.path().join("spawned").exists());
}

/// A device whose cagents predates multiplexing answers through a stream per
/// connection, as it did before.
#[test]
fn a_device_cli_without_multiplexing_still_answers() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, false);
    fs::write(
        fixture.root.path().join("bin/ssh"),
        r#"#!/bin/sh
set -eu
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
last=''
for arg do last=$arg; done
printf '%s\n' "$last" >> "$HOME/../ssh-calls"
case "$last" in
    *' daemon bridge --multiplex')
        printf "%s\n" "error: unexpected argument '--multiplex' found" "Usage: cagents daemon bridge [OPTIONS]" >&2
        exit 2 ;;
esac
exec /bin/sh -c "$last"
"#,
    )
    .unwrap();
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    let output = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "status", "--no-start"])
            .env("PATH", path),
    );
    assert!(output.success, "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["running"], false, "{value}");
    let calls = fs::read_to_string(fixture.root.path().join("ssh-calls")).unwrap();
    assert!(
        calls
            .lines()
            .any(|line| line.ends_with(" daemon bridge --multiplex")),
        "{calls}"
    );
    assert!(
        calls.lines().any(|line| line.ends_with(" daemon bridge")),
        "{calls}"
    );
}

/// What a window on another computer says to a bridge, and hears from it, in
/// the frames any two versions speak: a kind, a stream, a length, and that
/// many bytes.
struct Window {
    link: UnixStream,
    ping: Vec<u8>,
    /// What packed frames held. None here is so long that it is cut in two.
    unpacked: zstd::stream::write::Decoder<'static, VecDeque<u8>>,
    packed_frames: usize,
}
impl Window {
    const HELLO: u8 = 1;
    const OPEN: u8 = 2;
    const OPENED: u8 = 3;
    const REFUSED: u8 = 4;
    const DATA: u8 = 5;
    const PING: u8 = 9;
    const PONG: u8 = 10;
    const GO_AWAY: u8 = 11;
    const PACKED: u8 = 12;

    /// Starts `program` as a bridge, with `options` before the command.
    fn on(fixture: &Fixture, program: &Path, options: &[&str]) -> (Self, Child) {
        Self::launch(fixture.process(program).args(options))
    }

    fn launch(command: &mut std::process::Command) -> (Self, Child) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        // The builder holds the bridge's end of the session until it is gone.
        let bridge = command
            .args(["daemon", "bridge", "--multiplex"])
            .stdin(OwnedFd::from(theirs.try_clone().unwrap()))
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut window = Self {
            link: ours,
            ping: vec![0; 8],
            unpacked: zstd::stream::write::Decoder::new(VecDeque::new()).unwrap(),
            packed_frames: 0,
        };
        window.say(Self::HELLO, 0, b"cagents-multiplex\0\x01");
        window.hears(Self::HELLO);
        (window, bridge)
    }
    fn say(&mut self, kind: u8, stream: u32, payload: &[u8]) {
        let mut frame = vec![kind];
        frame.extend(stream.to_be_bytes());
        frame.extend((payload.len() as u32).to_be_bytes());
        frame.extend(payload);
        self.link.write_all(&frame).unwrap();
    }
    fn hears(&mut self, expected: u8) -> Vec<u8> {
        fn frame(from: &mut impl Read) -> (u8, Vec<u8>) {
            let mut header = [0; 9];
            from.read_exact(&mut header).unwrap();
            let length = u32::from_be_bytes(header[5..].try_into().unwrap());
            let mut payload = vec![0; length as usize];
            from.read_exact(&mut payload).unwrap();
            (header[0], payload)
        }
        loop {
            let (kind, payload) = if self.unpacked.get_ref().is_empty() {
                frame(&mut self.link)
            } else {
                frame(self.unpacked.get_mut())
            };
            if kind == expected {
                return payload;
            }
            if kind == Self::PACKED {
                self.packed_frames += 1;
                self.unpacked.write_all(&payload).unwrap();
                self.unpacked.flush().unwrap();
            }
        }
    }
    fn ping(&mut self) {
        let ping = self.ping.clone();
        self.say(Self::PING, 0, &ping);
        assert_eq!(self.hears(Self::PONG), ping);
    }
    fn echoes(&mut self, stream: u32, words: &str) {
        self.say(Self::DATA, stream, words.as_bytes());
        assert_eq!(self.hears(Self::DATA), words.as_bytes());
    }
}

/// The command a fixture's bridges are started as, which an update repoints.
struct Installed<'a>(&'a Path);
impl Installed<'_> {
    fn path(&self) -> PathBuf {
        self.0.join("installed")
    }
    fn becomes(&self, program: &Path) {
        symlink(program, self.0.join("next")).unwrap();
        fs::rename(self.0.join("next"), self.path()).unwrap();
    }
    fn becomes_script(&self, name: &str, script: &str) {
        let program = self.0.join(name);
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        self.becomes(&program);
    }
}

/// Start the old executable under the name that already leads to the new
/// one. This is exactly what the bridge sees when the link changes after
/// exec but before main. The replacement preserves the command name, so
/// comparing only the mapped executable would hand the session on forever.
#[test]
fn a_bridge_notices_an_update_during_startup_once() {
    use std::os::unix::process::CommandExt;
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let installed = Installed(root);
    installed.becomes_script(
        "launcher",
        r#"echo "$$" >> "$HOME/../became"
exec /bin/bash -c 'exec -a "$0" "$HOME/../bin/cagents" "$@"' "$0" "$@""#,
    );
    let (mut window, mut bridge) =
        Window::launch(fixture.process(&fixture.cli).arg0(installed.path()));
    // The fixture's daemon exits as soon as it is started. A bridge
    // still waiting for the next ping would instead refuse as stale.
    window.say(Window::OPEN, 1, &[]);
    assert_ne!(window.hears(Window::REFUSED), [4]);
    assert!(root.join("spawned").exists());
    let process = bridge.id().to_string();
    let started = || fs::read_to_string(root.join("became")).unwrap_or_default();
    assert!(started().lines().any(|line| line == process));
    window.ping();
    drop(window);
    assert!(bridge.wait().unwrap().success());
    assert_eq!(
        started().lines().count(),
        2,
        "one rehearsal and one handover"
    );
}

/// An update of a device repoints the command its bridges were started as. A
/// bridge goes on as the new version, in the same process and with its streams
/// open, and doesn't become one that couldn't.
#[test]
fn a_bridge_becomes_the_installed_version_with_its_streams_open() {
    becomes_the_installed_version(&[0; 8], false);
}

/// The same for a window that asks to have what it is told packed, which the
/// version before the update and the one after it each do anew.
#[test]
fn a_bridge_that_packs_becomes_the_installed_version_with_its_streams_open() {
    becomes_the_installed_version(&[0, 0, 0, 0, 0, 0, 0, 0, 24], true);
}

fn becomes_the_installed_version(ping: &[u8], packs: bool) {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let directory = root
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY);
    cagents::secure_file::prepare_private_directory(&directory).unwrap();
    let daemon =
        UnixListener::bind(directory.join(cagents::terminal_ipc::SOCKET_FILE_NAME)).unwrap();
    thread::spawn(move || {
        for connection in daemon.incoming() {
            let connection = connection.unwrap();
            thread::spawn(move || io::copy(&mut &connection, &mut &connection));
        }
    });

    let told = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    let installed = Installed(root);
    installed.becomes(&fixture.cli);
    let (mut window, mut bridge) = Window::on(&fixture, &installed.path(), &["--no-start"]);
    window.ping = ping.to_vec();
    window.say(Window::OPEN, 1, &[]);
    window.hears(Window::OPENED);
    window.echoes(1, "before any update");

    // As a version that doesn't know the argument answers.
    installed.becomes_script("older", r#"echo "$*" >> "${0%/*}/refused"; exit 2"#);
    let deadline = Instant::now() + Duration::from_secs(15);
    while told("refused").is_empty() {
        assert!(
            Instant::now() < deadline,
            "the installed version was not tried"
        );
        window.ping();
        thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..5 {
        window.ping();
        thread::sleep(Duration::from_millis(20));
    }
    window.echoes(1, "still the version it was");
    assert_eq!(window.packed_frames > 0, packs);
    assert_eq!(
        told("refused"),
        "--no-start daemon bridge --multiplex --carry 2\n"
    );

    let next = format!(
        r#"echo "$$" >> "${{0%/*}}/became"; exec '{}' "$@""#,
        fixture.cli.display()
    );
    installed.becomes_script("newer", &next);
    let process = bridge.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !told("became").lines().any(|line| line == process) {
        assert!(Instant::now() < deadline, "{:?}", told("became"));
        window.ping();
        thread::sleep(Duration::from_millis(20));
    }
    // All that the older version packed comes before the answer to a ping.
    window.ping();
    let before = window.packed_frames;
    window.echoes(1, "the same stream");
    assert_eq!(window.packed_frames > before, packs);
    window.say(Window::OPEN, 2, &[]);
    window.hears(Window::OPENED);
    window.echoes(2, "another stream");
    // Once in a process of its own, then in the bridge's.
    assert_eq!(told("became").lines().count(), 2);

    drop(window);
    assert!(bridge.wait().unwrap().success());
}

/// A bridge that is no longer the installed version, and can't become it,
/// would start the service of the version before the update. It has the window
/// connect again, which starts the installed one.
#[test]
fn a_replaced_bridge_leaves_starting_the_service_to_the_installed_version() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    let installed = Installed(fixture.root.path());
    installed.becomes(&fixture.cli);
    let (mut window, mut bridge) = Window::on(&fixture, &installed.path(), &[]);

    installed.becomes_script("other", "exit 2");
    window.say(Window::OPEN, 1, &[]);
    assert_eq!(window.hears(Window::REFUSED), [4]);
    window.hears(Window::GO_AWAY);
    assert!(!fixture.root.path().join("spawned").exists());

    drop(window);
    assert!(bridge.wait().unwrap().success());
}

/// Another computer asks whatever is installed here, and learns why nothing
/// will come of it, without a service that runs or is started.
#[test]
fn another_computer_is_answered_without_a_service() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    let ask = |questions: &str| {
        let mut command = fixture.process(&fixture.cli);
        let mut asked = command
            .arg("network")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = asked.stdin.take().unwrap();
        input.write_all(questions.as_bytes()).unwrap();
        drop(input);
        let output = asked.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let answers = ask(concat!(
        r#"{"ask":"hello"}"#,
        "\n",
        r#"{"ask":"status"}"#,
        "\n",
        r#"{"ask":"go","version":"9.9.9","press":"one","by":"laptop"}"#,
        "\n",
        r#"{"ask":"something later"}"#,
        "\n",
    ));
    assert_eq!(answers.len(), 4, "{answers:?}");
    assert!(answers[0]["hello"]["version"].is_string(), "{answers:?}");
    let status = &answers[1]["status"];
    assert_eq!(status["serving"], false, "{answers:?}");
    assert!(status.get("running").is_none(), "{answers:?}");
    // This one lies in no installation.
    assert!(status["cant"].is_string(), "{answers:?}");
    assert_eq!(answers[2]["refused"]["reason"], "cant", "{answers:?}");
    assert_eq!(answers[3]["unsupported"], "something later", "{answers:?}");
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn a_genuine_ssh_failure_is_not_an_already_stopped_remote_daemon() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    configure_remote_fixture(&fixture, true);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    // Neither stop nor status may read a broken connection as a stopped daemon.
    for command in ["stop", "status"] {
        let output = fixture.run(
            fixture
                .command(&["--device", "fixture", "daemon", command])
                .env("PATH", &path),
        );
        assert_eq!(output.exit_code, Some(1), "{command}: {output:?}");
        assert!(output.stdout.is_empty(), "{command}: {output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "device", "{command}: {error}");
        assert!(!fixture.root.path().join("spawned").exists());
    }
}

#[test]
fn unresolved_runtime_is_an_error_rather_than_an_already_stopped_daemon() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();
    for runtime in [None, Some("relative-runtime")] {
        let mut command = fixture
            .command(&["daemon", "stop"])
            .env_remove("XDG_RUNTIME_DIR");
        // CommandSpec removes inherited variables before applying its explicit
        // environment map. Remove the fixture override as well for this case.
        command.environment.remove(OsStr::new("XDG_RUNTIME_DIR"));
        if let Some(runtime) = runtime {
            command = command.env("XDG_RUNTIME_DIR", runtime);
        }
        let output = fixture.run(command);
        assert_eq!(output.exit_code, Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "socket_path", "{error}");
        assert!(!fixture.root.path().join("spawned").exists());
    }
}

#[test]
fn a_closed_listener_with_a_held_inventory_lease_is_not_daemon_absence() {
    if !user_fixture::enter() {
        return;
    }
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let fixture = Fixture::new();
    let runtime = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY);
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(runtime.join("cagentsd.lock"))
        .unwrap();
    // SAFETY: lock is an owned regular private fixture descriptor.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    for arguments in [["daemon", "stop"], ["agent", "list"], ["daemon", "start"]] {
        let output = fixture.output(&arguments, true);
        assert_eq!(output.exit_code, Some(1), "{output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "daemon_busy", "{error}");
    }
    configure_remote_fixture(&fixture, false);
    let path = format!(
        "{}:/usr/bin:/bin",
        fixture.root.path().join("bin").display()
    );
    let output = fixture.run(
        fixture
            .command(&["--device", "fixture", "daemon", "stop"])
            .env("PATH", path),
    );
    assert_eq!(output.exit_code, Some(1), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "device", "{error}");
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn no_start_daemon_start_still_requires_a_protocol_handshake() {
    if !user_fixture::enter() {
        return;
    }
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let fixture = Fixture::new();
    let runtime = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY);
    fs::create_dir(&runtime).unwrap();
    let listener =
        UnixListener::bind(runtime.join(cagents::terminal_ipc::SOCKET_FILE_NAME)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let peer_finished = finished.clone();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut accepted = 0;
        while !peer_finished.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted += 1;
                    drop(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(error) => panic!("{error}"),
            }
        }
        accepted
    });
    let output = fixture.output(&["daemon", "start", "--no-start"], false);
    finished.store(true, Ordering::Relaxed);
    let accepted = worker.join().unwrap();
    assert!(
        accepted > 0,
        "the private listener must actually receive a connection"
    );
    assert_eq!(output.exit_code, Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "connection", "{error}");
    assert!(!fixture.root.path().join("spawned").exists());
}

#[test]
fn json_flag_after_double_dash_stays_human_and_diagnostics_accepts_local_device() {
    if !user_fixture::enter() {
        return;
    }
    let fixture = Fixture::new();

    // `--json` after `--` is positional text, not a JSON output flag.
    let mut human_usage_error = fixture.command(&["send", "--bogus-flag", "id", "--", "--json"]);
    human_usage_error.arguments.remove(0); // Fixture defaults to --json.
    let output = fixture.run(human_usage_error);
    assert_eq!(output.exit_code, Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("cagents: "), "{stderr}");
    assert!(serde_json::from_str::<Value>(&stderr).is_err(), "{stderr}");

    // `--json` before `--` still formats usage errors as JSON.
    let output = fixture.run(fixture.command(&["send", "--bogus-flag", "id", "--", "hello"]));
    assert_eq!(output.exit_code, Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "usage", "{error}");

    // `diagnostics` accepts `--device local` and refuses remote devices.
    let output = fixture.run(fixture.command(&["--device", "local", "diagnostics"]));
    assert!(output.success, "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "diagnostics", "{value}");

    let output = fixture.run(fixture.command(&["--device", "other", "diagnostics"]));
    assert_eq!(output.exit_code, Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "diagnostics_local_only", "{error}");
}
