//! Real legacy Codex pairs, including the terminal descriptor issued at conversion.
use super::*;
use crate::{
    agent::Provider,
    chat::{Launch, NativeContinuity, Session},
    host::fixture_test,
    model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
    repository::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    terminal_ipc::{ClientRequest, ServerResponse},
    upgrade::handoff::Store,
};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const ID: &str = "12345678-1234-4234-8234-123456789abc";

fn isolated() -> bool {
    isolated_with_environment(&[])
}

fn isolated_with_environment(environment: &[(&str, &str)]) -> bool {
    // Failure evidence must outlive the build gate's next TMPDIR reset.
    isolated_in(Path::new("/var/tmp"), environment)
}

fn isolated_in(parent: &Path, environment: &[(&str, &str)]) -> bool {
    const CHILD: &str = "CAGENTS_PAIRED_UPGRADE_CONTRACT";
    let exact = thread::current().name().unwrap().to_owned();
    if std::env::var(CHILD).as_deref() == Ok(exact.as_str()) {
        return false;
    }
    let root = fixture_test::root("cagents-paired-upgrade-", parent).keep();
    eprintln!("paired upgrade fixture evidence at {}", root.display());
    for name in ["state", "tmp"] {
        crate::secure_file::prepare_private_directory(&root.join(name)).unwrap();
    }
    let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), &exact);
    let mut command = fixture_test::private_paths(command, &root, &root.join("run"))
        .env(CHILD, &exact)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("OMP_PROFILE")
        .env_remove("PI_PROFILE")
        .env_remove("PI_CONFIG_DIR")
        .timeout(Duration::from_secs(60))
        .output_limits(128 * 1024, 128 * 1024);
    for name in crate::account::credential_overrides(Provider::Codex) {
        command = command.env_remove(*name);
    }
    for (name, value) in environment {
        command = command.env(*name, *value);
    }
    let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
    let (stdout, stderr) = match &result {
        Ok(output) => (&output.stdout, &output.stderr),
        Err(failure) => (&failure.stdout, &failure.stderr),
    };
    fs::write(root.join("stdout.log"), stdout).unwrap();
    fs::write(root.join("stderr.log"), stderr).unwrap();
    let output = result
        .and_then(|output| output.require_success(&command.program))
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line == "running 1 test")
            && stdout
                .lines()
                .any(|line| line == format!("test {exact} ... ok"))
            && stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
        "owning child did not execute its exact contract; evidence {}",
        root.display()
    );
    // The passing child has stopped its paired workers and terminal owners.
    fs::remove_dir_all(&root).unwrap_or_else(|error| {
        panic!(
            "could not remove paired fixture {}: {error}",
            root.display()
        )
    });
    true
}

#[test]
fn paired_upgrade_fixture_removes_passing_roots_and_preserves_failures() {
    const OUTCOME: &str = "CAGENTS_PAIRED_UPGRADE_CLEANUP_CASE";
    if let Ok(outcome) = std::env::var(OUTCOME) {
        if isolated_in(&std::env::temp_dir(), &[]) {
            return;
        }
        fs::write(std::env::temp_dir().join("receipt"), "fixture ran").unwrap();
        assert_eq!(outcome, "pass", "deliberate fixture failure");
        return;
    }
    let thread = thread::current();
    let exact = thread.name().unwrap();
    for outcome in ["pass", "fail"] {
        let parent = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", exact, "--nocapture"])
            .env(OUTCOME, outcome)
            .env("TMPDIR", parent.path())
            .output()
            .unwrap();
        let roots: Vec<_> = fs::read_dir(parent.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        if outcome == "pass" {
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("test result: ok. 1 passed; 0 failed;"),
                "{output:?}"
            );
            assert!(roots.is_empty(), "leaked passing fixture: {roots:?}");
        } else {
            assert!(!output.status.success(), "{output:?}");
            let [root] = roots.as_slice() else {
                panic!("expected a single failed fixture: {roots:?}");
            };
            assert_eq!(
                fs::read_to_string(root.join("tmp/receipt")).unwrap(),
                "fixture ran"
            );
            assert!(
                fs::read_to_string(root.join("stderr.log"))
                    .unwrap()
                    .contains("deliberate fixture failure")
            );
        }
    }
}

fn host(incarnation: &str) -> SharedHost {
    Arc::new(HostLock::new(HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("paired-upgrade"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    })))
}

struct Peer {
    stop: Arc<AtomicBool>,
    complete: std::sync::mpsc::Receiver<Vec<String>>,
    thread: thread::JoinHandle<()>,
}

impl Peer {
    fn start(socket: &Path, home: PathBuf, cwd: PathBuf) -> Self {
        let listener = crate::descriptor::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (finished, complete) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(50);
            let mut clients = Vec::new();
            let mut methods = Vec::new();
            while !stopping.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "paired Codex peer exceeded its deadline"
                );
                match crate::descriptor::accept(&listener) {
                    Ok((stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let client = tungstenite::accept(stream).unwrap();
                        client.get_ref().set_nonblocking(true).unwrap();
                        clients.push(client);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("paired Codex accept: {error}"),
                }
                clients.retain_mut(|client| {
                    let text = match client.read() {
                        Ok(tungstenite::Message::Text(text)) => text,
                        Ok(_) => return true,
                        Err(tungstenite::Error::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => return true,
                        Err(_) => return false,
                    };
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let method = frame["method"].as_str().unwrap();
                    methods.push(method.to_owned());
                    if frame.get("id").is_none() {
                        assert_eq!(method, "initialized");
                        return true;
                    }
                    let result = match method {
                        "initialize" => serde_json::json!({"userAgent":"cagents/0.1.0","codexHome":home}),
                        "thread/loaded/list" => serde_json::json!({"data":[ID],"nextCursor":null}),
                        "thread/read" => {
                            assert_eq!(frame["params"]["threadId"], ID);
                            serde_json::json!({"thread":{"id":ID,"name":"Existing paired thread","cwd":cwd,"status":{"type":"idle"}}})
                        }
                        "thread/resume" => {
                            assert_eq!(frame["params"]["threadId"], ID);
                            serde_json::json!({"thread":{"id":ID,"canAcceptDirectInput":true,"status":{"type":"idle"}},
                                "model":"fixture-luna","initialTurnsPage":{"data":[{"id":"saved-turn","status":"completed","items":[
                                    {"type":"userMessage","id":"old-prompt","content":[{"type":"text","text":"existing paired prompt"}]},
                                    {"type":"agentMessage","id":"old-answer","text":"existing paired answer","phase":"final_answer"}]}],"nextCursor":null}})
                        }
                        // The adapter reads Codex's effective configuration for where it compacts.
                        "config/read" => serde_json::json!({"config":{},"layers":[]}),
                        "thread/goal/get" => serde_json::json!({"goal":null}),
                        "model/list" | "skills/list" | "thread/list" | "thread/queue/list" | "thread/backgroundTerminals/list" => serde_json::json!({"data":[],"nextCursor":null}),
                        _ => panic!("unrequested provider work: {method}"),
                    };
                    client.send(tungstenite::Message::Text(serde_json::json!({"id":frame["id"],"result":result}).to_string().into())).is_ok()
                });
                thread::sleep(Duration::from_millis(2));
            }
            drop(clients);
            finished.send(methods).unwrap();
        });
        Self {
            stop,
            complete,
            thread,
        }
    }

    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::Release);
        let methods = self
            .complete
            .recv_timeout(Duration::from_secs(3))
            .expect("peer did not stop");
        self.thread.join().unwrap();
        methods
    }
}

fn executable(root: &Path) -> PathBuf {
    let source = root.join("codex.c");
    let executable = root.join("codex");
    // A real foreground native process accepts canonical provider argv and
    // waits on its PTY. The private Rust peer owns the exact shared thread.
    fs::write(
        &source,
        r#"
#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "resume") == 0) {
        if (getenv("CODEX_API_KEY")) return 3;
        puts("effective-recipe-ready");
        fflush(stdout);
    }
    if (access("hold-input", F_OK) == 0) {
        struct termios state;
        if (tcgetattr(0, &state)) return 4;
        cfmakeraw(&state);
        if (tcsetattr(0, TCSANOW, &state)) return 4;
        FILE *ready = fopen("input-ready", "w");
        if (!ready || fclose(ready)) return 4;
        while (access("read-gate", F_OK) != 0) usleep(10000);
    }
    char bytes[4096];
    while (read(0, bytes, sizeof(bytes)) > 0) {}
    return 0;
}
"#,
    )
    .unwrap();
    let command = CommandSpec::new("cc")
        .args([source.to_str().unwrap(), "-o", executable.to_str().unwrap()])
        .timeout(Duration::from_secs(10))
        .output_limits(16 * 1024, 16 * 1024);
    SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap()
        .require_success(&command.program)
        .unwrap();
    executable
}

/// A live Codex terminal, opened as a native chat that shares its id, whose
/// actor has confirmed the shared thread.
struct PairedSource {
    cwd: PathBuf,
    peer: Peer,
    fresh: LaunchRecipe,
    host: SharedHost,
    id: TerminalId,
    terminal: crate::terminal::TerminalHandle,
    actor: crate::chat::runtime::Handle,
    saved: Session,
}

fn paired_source(mode: &str) -> PairedSource {
    // The owning test process removes the shared root after this case passes.
    let root = tempfile::Builder::new()
        .prefix("paired-source-")
        .tempdir()
        .unwrap()
        .keep();
    let cwd = root.canonicalize().unwrap();
    if matches!(mode, "settling-input" | "unrelated-job") {
        fs::write(cwd.join("hold-input"), b"").unwrap();
    }
    let executable = executable(&cwd);
    let home = cwd.join("codex-home");
    fs::create_dir(&home).unwrap();
    let socket = cwd.join("codex.sock");
    let peer = Peer::start(&socket, home.clone(), cwd.clone());
    // Select the complete fixture runtime configuration before publishing the
    // terminal. Foreground observation includes these account/runtime fields;
    // an omitted inherited HOME or PATH would itself be a genuine recipe drift.
    let mut environment: BTreeMap<String, String> = [
        "HOME",
        "PATH",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), std::env::var(name).unwrap()))
    .collect();
    if let Some(path) =
        crate::agent_execution::bundled::matched_path(environment.get("PATH").map(String::as_str))
    {
        environment.insert("PATH".into(), path);
    }
    environment.insert("CODEX_HOME".into(), home.display().to_string());
    let mut arguments = vec!["--remote".into(), format!("unix://{}", socket.display())];
    if mode == "bypass" {
        arguments.push(crate::agent::codex::BYPASS_SWITCH.into());
    }
    let fresh = LaunchRecipe {
        program: executable.to_string_lossy().into_owned(),
        arguments,
        working_directory: cwd.clone(),
        environment,
        unset_environment: Default::default(),
    };
    let exact = crate::model::agent_recovery::bind_session(&fresh, ID).unwrap();
    let issued = match mode {
        "exact" | "bypass" | "settling-input" => exact.clone(),
        "fresh" | "fresh-chat" => fresh.clone(),
        // The shell leaves a job behind that is no part of the agent's
        // tree, then becomes the agent.
        "unrelated-job" => LaunchRecipe {
            program: "/bin/bash".into(),
            arguments: vec![
                "-c".into(),
                format!(
                    "(sleep 120 &); exec '{}' --remote 'unix://{}'",
                    executable.display(),
                    socket.display()
                ),
            ],
            ..fresh.clone()
        },
        "shell" | "shell-hint" => LaunchRecipe {
            program: "/bin/bash".into(),
            arguments: vec![
                "-c".into(),
                format!(
                    "exec '{}' --remote 'unix://{}'",
                    executable.display(),
                    socket.display()
                ),
            ],
            ..fresh.clone()
        },
        _ => unreachable!(),
    };
    let original = host("original");
    let id = TerminalId::new();
    let terminal = TerminalSession {
        id,
        launch: issued.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: issued,
            last_exit: None,
        },
    };
    spawn_terminal(&original, 1, terminal, TerminalSpawnOptions::default()).unwrap();
    let terminal = original.lock().unwrap().terminals[&id].handle.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    while terminal.observe_agent_process().is_none() {
        assert!(
            Instant::now() < deadline,
            "Codex source did not become foreground"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let proof = original.lock().unwrap().proof().clone();
    let request = Session {
        id,
        launch: Launch {
            provider: Provider::Codex,
            recipe: exact,
            session_id: Some(ID.into()),
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: NativeContinuity::ReconnectOnly,
    };
    let preview = super::super::chat::process(
        &original,
        1,
        ClientRequest::ChatPreview {
            session: request.clone(),
            source: proof.clone(),
        },
    )
    .unwrap();
    let ServerResponse::ChatPreviewed { preview } = preview else {
        panic!("missing exact preview")
    };
    let attached = super::super::chat::process(
        &original,
        1,
        ClientRequest::ChatStartSelected {
            session: request,
            source: proof,
            token: preview.token,
        },
    )
    .unwrap();
    let ServerResponse::ChatAttached {
        session: initial, ..
    } = attached
    else {
        panic!("missing paired attachment")
    };
    assert_eq!(
        initial.terminal.as_ref().unwrap().launch,
        original.lock().unwrap().terminals[&id].session.launch
    );
    assert_eq!(
        initial.terminal.as_ref().unwrap().continuity.live_proof(),
        Some(original.lock().unwrap().proof().clone())
    );
    let actor = original.lock().unwrap().chats[&id].handle();
    let deadline = Instant::now() + Duration::from_secs(5);
    while actor.confirmed_session_id().as_deref() != Some(ID) {
        assert!(
            Instant::now() < deadline,
            "paired actor did not confirm its thread"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Observe the descriptor through the public attachment after the real
    // confirmation, rather than inventing a learned identity in the fixture.
    let deadline = Instant::now() + Duration::from_secs(5);
    let saved = loop {
        let attached = super::super::chat::process(
            &original,
            1,
            ClientRequest::ChatAttach {
                session: initial.clone(),
            },
        )
        .unwrap();
        let ServerResponse::ChatAttached { session, snapshot } = attached else {
            panic!("missing confirmed pair")
        };
        if session.launch.session_id.as_deref() == Some(ID)
            && snapshot.ready
            && !snapshot.history_loading
        {
            break session;
        }
        assert!(
            Instant::now() < deadline,
            "public pair attachment did not become ready"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(saved.launch.session_id.as_deref(), Some(ID));
    PairedSource {
        cwd,
        peer,
        fresh,
        host: original,
        id,
        terminal,
        actor,
        saved,
    }
}

fn run_pair(mode: &str) {
    let PairedSource {
        cwd,
        peer,
        fresh,
        host: original,
        id,
        terminal,
        actor,
        saved,
    } = paired_source(mode);
    let expected_execution = saved.launch.terminal_recipe().unwrap();
    // The thread keeps its own permissions, so its view restarts naming none.
    let restored_execution = saved
        .launch
        .terminal_recipe_with_permission_mode(None)
        .unwrap();
    assert_eq!(restored_execution != expected_execution, mode == "bypass");
    // The review predicts this terminal restarts, as preparing finds below.
    let impact =
        super::update::inspect(&original, crate::update::impact::Policy::Interrupt, false).unwrap();
    let reviewed = impact.sessions.iter().find(|session| session.id == id);
    assert_eq!(
        reviewed.map(|session| session.disposition),
        Some(crate::update::impact::Disposition::Resumes),
        "{reviewed:?}"
    );
    let store_path = cwd.join("checkpoint");
    let capability = original
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let prepared = prepare_upgrade_with_policy(&original, capability, false, None, || {
        Store::open(&store_path)
    });
    assert_eq!(prepared.unwrap(), (1, 1));
    let prepared = Store::open(&store_path).unwrap().load().unwrap().unwrap();
    assert_eq!(prepared.chats[0].source, saved);
    let mut checkpoint_source = prepared.terminals[0].source.clone();
    checkpoint_source.continuity = saved.terminal.as_ref().unwrap().continuity.clone();
    assert_eq!(checkpoint_source, **saved.terminal.as_ref().unwrap());
    assert_eq!(prepared.terminals[0].recipe, expected_execution);
    if !matches!(mode, "exact" | "bypass") {
        assert_ne!(prepared.terminals[0].source.launch, expected_execution);
    }
    finish_upgrade(&original).unwrap();
    assert!(actor.is_completed());
    assert!(terminal.is_completed());
    let mut source = saved;
    if mode == "fresh-chat" {
        // Compatibility input, not a claim that today's selected conversion
        // emits this historical Chat recipe. Its source/pair/process are real;
        // encode the old issued fresh Chat recipe separately from execution.
        let store = Store::open(&store_path).unwrap();
        let mut checkpoint = store.load().unwrap().unwrap();
        checkpoint.chats[0].source.launch.recipe = fresh;
        source = checkpoint.chats[0].source.clone();
        assert_ne!(source.launch.recipe, checkpoint.chats[0].launch.recipe);
        store.save(&checkpoint).unwrap();
    }
    if mode == "shell-hint" {
        // Explicit old-writer compatibility input: today's public conversion
        // publishes the observed hint already. Older conversion copied the
        // original shell descriptor with no hint into the chat, while terminal
        // checkpointing learned the effective resume hint independently.
        let store = Store::open(&store_path).unwrap();
        let mut checkpoint = store.load().unwrap().unwrap();
        checkpoint.chats[0]
            .source
            .terminal
            .as_mut()
            .unwrap()
            .resume_hint = None;
        source = checkpoint.chats[0].source.clone();
        checkpoint.terminals[0].source.resume_hint =
            crate::model::agent_recovery::hint_from_launch(&expected_execution);
        assert_ne!(
            checkpoint.terminals[0].source.resume_hint,
            checkpoint.chats[0]
                .source
                .terminal
                .as_ref()
                .unwrap()
                .resume_hint
        );
        store.save(&checkpoint).unwrap();
        for mutation in 0..5 {
            let mut changed = checkpoint.clone();
            match mutation {
                0 => changed.terminals[0]
                    .source
                    .launch
                    .arguments
                    .push("different".into()),
                1 => changed.terminals[0].source.launch.working_directory = "/different".into(),
                2 => {
                    changed.terminals[0]
                        .source
                        .launch
                        .environment
                        .insert("CODEX_HOME".into(), "/different".into());
                }
                3 => {
                    changed.terminals[0].source.resume_hint = Some("unqualified observation".into())
                }
                _ => {
                    let mut wrong = expected_execution.clone();
                    wrong.arguments.extend(["--model".into(), "another".into()]);
                    changed.terminals[0].source.resume_hint =
                        crate::model::agent_recovery::hint_from_launch(&wrong);
                }
            }
            assert!(
                changed.validate().is_err(),
                "old encoding cannot change pair identity or execution"
            );
        }
    }
    let proc_root = cwd.join("empty-proc");
    fs::create_dir(&proc_root).unwrap();
    for generation in 1..=2 {
        let replacement = host(&format!("replacement-{generation}"));
        replacement.lock().unwrap().install_model(
            crate::host::model::Registry::at(&cwd.join("replacement-model.sqlite3")).unwrap(),
        );
        restore_upgrade_from(
            &replacement,
            Store::open(&store_path).unwrap(),
            &proc_root,
            None,
        )
        .unwrap();
        let resolved = super::super::chat::resolve_upgrade(&replacement, &source).unwrap();
        let stale = super::super::chat::process(
            &replacement,
            1,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap_err();
        assert_eq!(stale.code, ProtocolErrorCode::ProofMismatch);
        let attached = super::super::chat::process(
            &replacement,
            1,
            ClientRequest::ChatAttach {
                session: resolved.clone(),
            },
        )
        .unwrap();
        let ServerResponse::ChatAttached { session, .. } = attached else {
            panic!("upgraded pair did not attach through the public dispatcher")
        };
        assert_eq!(session, resolved);
        assert!(crate::chat::is_upgrade_recovery(&source, &resolved));
        assert_eq!(resolved.launch.session_id.as_deref(), Some(ID));
        let mut paired = resolved.terminal.as_ref().unwrap().clone();
        paired.continuity = source.terminal.as_ref().unwrap().continuity.clone();
        assert_eq!(&paired, source.terminal.as_ref().unwrap());
        let current_terminal = replacement.lock().unwrap().terminals[&id].handle.clone();
        let current_actor = replacement.lock().unwrap().chats[&id].handle();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(process) = current_terminal.observe_agent_process() {
                assert_eq!(
                    crate::model::agent_recovery::resume_recipe(&process.recovery).as_ref(),
                    Some(&restored_execution)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "restored CLI execution was not observed"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            let snapshot = current_actor.snapshot(None).unwrap();
            if snapshot.ready && !snapshot.history_loading {
                break snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "restored paired history did not load"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            crate::chat::ItemContent::Text { text, .. } if text == "existing paired answer")));
        if generation == 1 {
            let capability = replacement
                .lock()
                .unwrap()
                .shutdown_preflight(Instant::now())
                .unwrap()
                .capability;
            prepare_upgrade_with_policy(&replacement, capability, false, None, || {
                Store::open(&store_path)
            })
            .unwrap();
            let prepared = Store::open(&store_path).unwrap().load().unwrap().unwrap();
            assert!(prepared.chats[0].previous_sources.is_empty());
            // The view was restarted without its permission options; the
            // checkpoint still names its launch as recorded.
            assert_eq!(prepared.terminals[0].recipe, expected_execution);
            finish_upgrade(&replacement).unwrap();
            assert!(current_terminal.is_completed());
            assert!(current_actor.is_completed());
        } else {
            super::super::client::process_request(
                &replacement,
                1,
                ClientRequest::Attach {
                    terminal_id: id,
                    after_generation: 0,
                    after_event_sequence: 0,
                },
            )
            .unwrap();
            let close_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match super::super::client::process_request(
                    &replacement,
                    1,
                    ClientRequest::ShutdownTerminal { terminal_id: id },
                ) {
                    Err(error)
                        if error.retryable
                            && error.message
                                == "Terminal process family did not stabilize within the close inspection"
                            && Instant::now() < close_deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    result => {
                        result.unwrap();
                        break;
                    }
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if current_terminal.is_completed()
                    && current_actor.is_completed()
                    && !replacement.lock().unwrap().terminals.contains_key(&id)
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "paired terminal close did not retire both workers and the terminal record"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let methods = peer.finish();
    assert!(methods.iter().any(|method| method == "thread/resume"));
    assert!(!methods.iter().any(|method| method == "turn/start"));
}

#[test]
fn paired_effective_account_home_is_admitted_before_worker_start() {
    let root = tempfile::tempdir().unwrap();
    let selected = root.path().join("selected");
    let unrelated = root.path().join("unrelated");
    fs::create_dir(&selected).unwrap();
    fs::create_dir(&unrelated).unwrap();
    let host = host("effective-account-admission");
    let reservation = crate::host::AccountReservation::test_install(
        &host,
        &[crate::account::Account::linked(
            Provider::Codex,
            uuid::Uuid::new_v4(),
            selected.clone(),
        )],
        crate::account::registry::Store::at(root.path().join("registry")),
        &crate::account::home::Homes::at(root.path().join("homes")),
    )
    .unwrap();
    let launch = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: root.path().into(),
        environment: [("HOME".into(), unrelated.display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let issued = TerminalSession {
        id: TerminalId::new(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
        launch,
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    };
    super::super::account_lifecycle::ensure_launch(
        &host,
        &issued.launch.working_directory,
        &issued.launch.environment,
        &Default::default(),
        true,
    )
    .unwrap();
    let mut effective = issued.launch.clone();
    effective.program = root.path().join("codex").display().to_string();
    effective.arguments = vec!["resume".into(), ID.into()];
    effective
        .environment
        .insert("CODEX_HOME".into(), selected.display().to_string());
    let failure = start_terminal_view_owned(
        &host,
        1,
        issued,
        Default::default(),
        None,
        false,
        None,
        None,
        None,
        Some(effective),
    )
    .unwrap_err();
    assert!(failure.message.contains("account"), "{failure:?}");
    let state = host.lock().unwrap();
    assert!(state.spawning.is_empty());
    assert!(state.terminals.is_empty());
    drop(state);
    drop(reservation);
}

#[test]
fn legacy_paired_fresh_and_shell_recipes_preserve_issued_identity_across_two_restarts() {
    if isolated() {
        return;
    }
    run_pair("fresh");
    run_pair("shell");
    run_pair("shell-hint");
}

#[test]
fn legacy_paired_exact_recipe_survives_checkpoint_restore_and_strict_client_identity() {
    if isolated() {
        return;
    }
    run_pair("exact");
}

/// The view of an agent that a later version marked can't start here. Its chat
/// has no provider of ours to start, and nothing else waits for either.
#[test]
fn a_paired_view_that_needs_a_newer_version_leaves_the_update_to_the_others() {
    if isolated() {
        return;
    }
    let PairedSource {
        cwd,
        peer,
        host: original,
        id,
        saved,
        ..
    } = paired_source("exact");
    let store_path = cwd.join("checkpoint");
    let capability = original
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    prepare_upgrade_with_policy(&original, capability, false, None, || {
        Store::open(&store_path)
    })
    .unwrap();
    finish_upgrade(&original).unwrap();

    let mut registry =
        crate::host::model::Registry::at(&cwd.join("replacement-model.sqlite3")).unwrap();
    mark_for_newer(&mut registry, &cwd, saved);
    let replacement = host("replacement");
    replacement.lock().unwrap().install_model(registry);
    let proc_root = cwd.join("empty-proc");
    fs::create_dir(&proc_root).unwrap();
    restore_upgrade_from(
        &replacement,
        Store::open(&store_path).unwrap(),
        &proc_root,
        None,
    )
    .unwrap();
    let state = replacement.lock().unwrap();
    assert!(!state.terminals.contains_key(&id));
    assert!(state.chats.contains_key(&id));
    drop(state);
    crate::host::finish_chat_shutdown(&replacement).unwrap();
    peer.finish();
}

/// Has an agent in `session` that a later version marked.
fn mark_for_newer(registry: &mut crate::host::model::Registry, project: &Path, session: Session) {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: project.into(),
            name: "Fixture".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let submit = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Codex,
            account: None,
            target: Target {
                repository: project.into(),
                directory: project.into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "List the files here".into(),
        idempotency_key: "marked".into(),
    };
    let agent = registry
        .submit_agent(&Origin::User, &submit, 1)
        .unwrap()
        .agent
        .id;
    registry
        .bind_agent(agent, None, HostedSession::Chat(session))
        .unwrap();
    registry.hold_for_newer(&agent.to_string());
}

/// A view started without approvals, by hand or by an older daemon, would set
/// the thread back to that if an upgrade ran its command again.
#[test]
fn a_paired_view_restarts_without_the_permission_options_it_started_with() {
    if isolated() {
        return;
    }
    run_pair("bypass");
}

#[test]
fn legacy_paired_fresh_chat_checkpoint_preserves_both_issued_recipes() {
    if isolated() {
        return;
    }
    run_pair("fresh-chat");
}

#[test]
fn paired_effective_execution_survives_actual_holder_adoption_without_restarting_root() {
    if isolated_with_environment(&[("CODEX_API_KEY", "synthetic-inherited-fixture-key")]) {
        return;
    }
    run_effective_holder(false);
}

#[test]
fn failed_native_restore_keeps_carried_effective_account_scope() {
    if isolated_with_environment(&[("CODEX_API_KEY", "synthetic-inherited-fixture-key")]) {
        return;
    }
    run_effective_holder(true);
}

fn run_effective_holder(failed_native: bool) {
    let root = tempfile::Builder::new()
        .prefix("paired-holder-")
        .tempdir()
        .unwrap()
        .keep();
    let executable = executable(&root);
    let home = root.join("codex-home");
    fs::create_dir(&home).unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let boot = crate::daemon::read_boot_id().unwrap();
    let make_proof = |generation| HostSessionProof {
        host_session_id: HostSessionId::new(format!("paired-holder-{generation}")),
        boot_id: boot.clone(),
        host_incarnation: HostIncarnation::new(format!("paired-holder-{generation}")),
    };
    let continuity = |proof: &HostSessionProof| TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let mut proof = make_proof(0);
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    let issued = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "printf wrong-issued-recipe; exit 4".into()],
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: continuity(&proof),
    };
    let effective = LaunchRecipe {
        program: executable.to_string_lossy().into_owned(),
        arguments: vec!["resume".into(), ID.into()],
        working_directory: root.clone(),
        environment: [("CODEX_HOME".into(), home.to_string_lossy().into_owned())].into(),
        unset_environment: ["CODEX_API_KEY".into()].into(),
    };
    let recovery = crate::terminal::holder::Recovery {
        source: issued.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: Default::default(),
        execution_environment: None,
        execution_recipe: Some(effective.clone()),
        archived_history: None,
        launched_ceiling: None,
    };
    let refused = TerminalHandle::spawn(
        issued.clone(),
        TerminalConfig {
            holder_recovery: Some(recovery.clone()),
            ..Default::default()
        },
        |_| {},
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("retained holder context"),
        "public configuration cannot supply a separate execution recipe"
    );
    let mut handle = TerminalHandle::spawn_with_execution(
        issued.clone(),
        TerminalConfig {
            holder_recovery: Some(recovery),
            initially_visible: false,
            ..Default::default()
        },
        Some(effective.clone()),
        |_| {},
    )
    .unwrap();
    let original = handle.holder_identity().unwrap().clone();
    let original_process = |process: &crate::daemon::holder_registry::Process| {
        let pin = crate::daemon::PinnedProcess::open(process.pid.try_into().unwrap()).unwrap();
        assert!(process.is_current() && !pin.exited().unwrap());
        pin
    };
    let original_root = original_process(&original.root);
    let original_holder = original_process(&original.holder);
    let socket =
        crate::terminal::holder::socket(&crate::terminal::holder::directory().unwrap(), issued.id);
    for generation in 0..=2 {
        assert_eq!(handle.holder_identity(), Some(&original));
        handle.reveal().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot();
            handle.acknowledge_redraw(snapshot.generation);
            if snapshot.lines.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("effective-recipe-ready")
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "exact execution/unset environment did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(original.root.is_current());
        if generation == 2 {
            handle.shutdown().unwrap();
            // Worker teardown can signal an adopted holder without reaping
            // it. Discovery still sees that exact process until it exits.
            let deadline = Instant::now() + handle.shutdown_join_budget();
            assert!(
                original_root.wait_for_exit_until(deadline).unwrap(),
                "the original paired terminal root did not exit"
            );
            assert!(
                original_holder.wait_for_exit_until(deadline).unwrap(),
                "the adopted terminal holder did not exit"
            );
            // A zombie retains its recorded process identity until the
            // original child reaper collects it.
            crate::test_timing::eventually("the adopted terminal holder to be reaped", || {
                !original.holder.is_current()
            });
            assert!(
                crate::terminal::holder::discover(
                    &crate::terminal::holder::directory().unwrap(),
                    &boot
                )
                .unwrap()
                .is_empty()
            );
            break;
        }
        let previous_proof = proof.clone();
        handle.carry(socket.clone()).unwrap();
        drop(handle);
        drop(lease.take());
        proof = make_proof(generation + 1);
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        if failed_native {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_missing_native_with_carried_scope(
                    &root,
                    &issued,
                    &effective,
                    &previous_proof,
                    &proof,
                    &original,
                );
            }));
            // A failed assertion must not abandon the holder deliberately
            // detached above. Reclaim only this original owner through the
            // normal authenticated successor path, then close it normally.
            if original.root.is_current() {
                let cleanup = (|| -> Result<(), String> {
                    let (mut recovery, _) =
                        crate::terminal::inspect_holder(&socket, &original, &proof)?;
                    recovery.previous_sources.push(recovery.source.clone());
                    recovery.source.continuity = continuity(&proof);
                    let cleanup = TerminalHandle::spawn_with_execution(
                        recovery.source.clone(),
                        TerminalConfig {
                            holder_recovery: Some(recovery),
                            adoption: Some(socket.clone()),
                            initially_visible: false,
                            ..Default::default()
                        },
                        Some(effective.clone()),
                        |_| {},
                    )
                    .map_err(|error| error.to_string())?;
                    cleanup.shutdown().map_err(|error| error.to_string())
                })();
                if let Err(error) = cleanup {
                    eprintln!("original carried fixture owner remains unresolved: {error}");
                }
            }
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
            return;
        }
        let (mut recovery, _) =
            crate::terminal::inspect_holder(&socket, &original, &proof).unwrap();
        assert_eq!(recovery.execution_recipe.as_ref(), Some(&effective));
        assert_eq!(recovery.source.launch, issued.launch);
        assert_eq!(recovery.source.resume_hint, issued.resume_hint);
        recovery.previous_sources.push(recovery.source.clone());
        recovery.source.continuity = continuity(&proof);
        let mut changed = recovery.clone();
        changed.execution_recipe = None;
        assert!(
            TerminalHandle::spawn_with_execution(
                changed.source.clone(),
                TerminalConfig {
                    holder_recovery: Some(changed),
                    adoption: Some(socket.clone()),
                    initially_visible: false,
                    ..Default::default()
                },
                Some(effective.clone()),
                |_| {}
            )
            .is_err(),
            "an older/mismatched context must not be adopted"
        );
        let (retained, _) = crate::terminal::inspect_holder(&socket, &original, &proof).unwrap();
        assert_eq!(retained.execution_recipe.as_ref(), Some(&effective));
        assert!(original.root.is_current());
        let execution = recovery.execution_recipe.clone();
        handle = TerminalHandle::spawn_with_execution(
            recovery.source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                adoption: Some(socket.clone()),
                initially_visible: false,
                ..Default::default()
            },
            execution,
            |_| {},
        )
        .unwrap();
    }
}

fn restore_missing_native_with_carried_scope(
    root: &Path,
    issued: &TerminalSession,
    effective: &LaunchRecipe,
    previous_proof: &HostSessionProof,
    proof: &HostSessionProof,
    original: &crate::terminal::holder::Record,
) {
    use crate::upgrade::handoff::{Carried, Chat, Checkpoint, Phase};
    // The terminal holder and child are real. A distinct native conversation
    // deliberately has no holder, exercising the actual unattached-chat branch
    // without claiming prior native provider issuance. Carried terminals and
    // native checkpoint entries must have separate IDs.
    let native_id = TerminalId::new();
    let mut source = Session {
        id: native_id,
        launch: Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                arguments: vec!["--remote".into(), "unix://".into()],
                ..effective.clone()
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(previous_proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: NativeContinuity::ReconnectOnly,
    };
    assert!(source.claim_owned_codex_listener(root, previous_proof));
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    source.native_continuity = NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    let mut checkpoint = Checkpoint::new(
        previous_proof.clone(),
        Vec::new(),
        vec![Carried {
            source: issued.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
        }],
        vec![Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        }],
    );
    checkpoint.phase = Phase::Ready;
    checkpoint.preserve_carried = true;
    let store_root = root.join("failed-native-upgrade");
    let store = Store::open(&store_root).unwrap();
    store.save(&checkpoint).unwrap();
    let restored = Arc::new(HostLock::new(HostState::new(proof.clone())));
    // Match host::run: install the real execution registry and enable holder
    // recovery before authenticated original adoption reads the checkpoint.
    {
        let mut state = restored.lock().unwrap();
        state.install_model(
            crate::host::model::Registry::at(&root.join("failed-native-model.sqlite3")).unwrap(),
        );
        state.enable_holder_recovery();
    }
    let holders = crate::terminal::holder::directory().unwrap();
    let proc_root = root.join("empty-proc");
    fs::create_dir(&proc_root).unwrap();
    assert_eq!(
        restore_upgrade_from(&restored, store, &proc_root, Some(&holders)).unwrap(),
        vec![native_id]
    );
    let handle = {
        let state = restored.lock().unwrap();
        assert!(state.chats.is_empty(), "native restore must remain refused");
        let terminal = &state.terminals[&issued.id];
        assert_eq!(terminal.session.launch, issued.launch);
        assert_eq!(terminal.execution_launch(), effective);
        assert_eq!(terminal.handle.holder_identity(), Some(original));
        assert!(original.root.is_current());
        terminal.handle.clone()
    };
    let unattached = Store::open(&store_root).unwrap().unattached().unwrap();
    assert_eq!(unattached.len(), 1);
    assert_eq!(unattached[0].id, native_id);
    let selected = PathBuf::from(&effective.environment["CODEX_HOME"]);
    let account = crate::account::Account::linked(Provider::Codex, uuid::Uuid::new_v4(), selected);
    let account_store = crate::account::registry::Store::at(root.join("account-registry"));
    let homes = crate::account::home::Homes::at(root.join("account-homes"));
    let foreign = root.join("foreign-home");
    fs::create_dir(&foreign).unwrap();
    let unrelated = crate::host::AccountReservation::test_install(
        &restored,
        &[crate::account::Account::linked(
            Provider::Codex,
            uuid::Uuid::new_v4(),
            foreign,
        )],
        account_store.clone(),
        &homes,
    )
    .unwrap();
    drop(unrelated);
    assert!(
        crate::host::AccountReservation::test_install(
            &restored,
            std::slice::from_ref(&account),
            account_store.clone(),
            &homes,
        )
        .is_err(),
        "the live adopted worker still owns its effective account home"
    );
    handle.shutdown().unwrap();
    assert!(!original.root.is_current());
    let reserved =
        crate::host::AccountReservation::test_install(&restored, &[account], account_store, &homes)
            .unwrap();
    assert!(super::super::account_lifecycle::ensure_terminal(&restored, issued.id).is_err());
    drop(reserved);
}

/// A Codex terminal opened as a native chat is checkpointed from the chat, so
/// a job it runs beside the agent is lost by the update. Preparing refuses
/// that; the review has to say so before the update interrupts anything.
#[test]
fn a_paired_terminal_running_an_unrelated_job_blocks_the_review() {
    if isolated() {
        return;
    }
    let PairedSource {
        cwd,
        peer,
        host,
        id,
        terminal,
        actor,
        ..
    } = paired_source("unrelated-job");
    queue_input(&cwd, &terminal);
    let impact =
        super::update::inspect(&host, crate::update::impact::Policy::Interrupt, false).unwrap();
    let chat = impact
        .sessions
        .iter()
        .find(|session| session.id == id)
        .expect("the conversation is reviewed");
    release_input(&cwd, &terminal);
    let prepared = prepare_preserving_upgrade(&host, impact.capability.clone(), false);
    let refusal = prepared.expect_err("an unrelated job cannot be checkpointed");
    assert!(
        !impact.ready() && chat.disposition == crate::update::impact::Disposition::Blocked,
        "the review missed what preparing refuses ({}): {chat:?}",
        refusal.message
    );
    // The refusal left both owners running; closing the terminal ends both,
    // with the job.
    assert!(!terminal.is_completed() && !actor.is_completed());
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&cwd.join("model.sqlite3")).unwrap());
    close_pair(&host, id, &terminal, &actor);
    peer.finish();
}

#[test]
fn settling_input_in_a_paired_terminal_delays_review_and_preparation() {
    use crate::update::impact::{Policy, WaitReason};

    if isolated() {
        return;
    }
    let PairedSource {
        cwd,
        peer,
        host,
        id,
        terminal,
        actor,
        ..
    } = paired_source("settling-input");
    let confirmed = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
    assert!(confirmed.ready());
    queue_input(&cwd, &terminal);
    let waiting = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
    let refusal = prepare_preserving_upgrade(&host, confirmed.capability, false)
        .expect_err("preparation must leave unread input with its original terminal");
    assert!(!terminal.is_completed() && !actor.is_completed());
    release_input(&cwd, &terminal);
    let settled = super::update::inspect(&host, Policy::Interrupt, false).unwrap();
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&cwd.join("model.sqlite3")).unwrap());
    close_pair(&host, id, &terminal, &actor);
    peer.finish();
    assert!(waiting.settling_terminal_input(), "{waiting:?}");
    assert_eq!(waiting.sessions.len(), 1, "{waiting:?}");
    assert_eq!(waiting.sessions[0].id, id);
    assert!(waiting.sessions[0].paired_input_pending);
    assert_eq!(
        waiting.sessions[0].wait_reason(),
        Some(WaitReason::TerminalInput)
    );
    assert!(settled.ready() && waiting.preserves_consent(&settled));
    assert!(
        refusal
            .message
            .contains("input it was sent is still pending"),
        "{refusal:?}"
    );
    assert!(refusal.is_daemon_busy(), "{refusal:?}");
}

fn queue_input(cwd: &Path, terminal: &crate::terminal::TerminalHandle) {
    crate::test_timing::eventually("the paired terminal to hold its input", || {
        cwd.join("input-ready").is_file()
    });
    terminal
        .paste(
            "x".repeat(1024 * 1024),
            crate::terminal::PasteOrigin::Clipboard,
        )
        .unwrap();
    crate::test_timing::eventually("input to queue on the paired terminal", || {
        terminal.input_settling().is_some()
    });
}

fn release_input(cwd: &Path, terminal: &crate::terminal::TerminalHandle) {
    fs::write(cwd.join("read-gate"), b"").unwrap();
    crate::test_timing::eventually("the original paired terminal to read its input", || {
        terminal.input_settling().is_none()
    });
}

fn close_pair(
    host: &SharedHost,
    id: TerminalId,
    terminal: &crate::terminal::TerminalHandle,
    actor: &crate::chat::runtime::Handle,
) {
    super::super::client::process_request(
        host,
        1,
        ClientRequest::Attach {
            terminal_id: id,
            after_generation: 0,
            after_event_sequence: 0,
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match super::super::client::process_request(
            host,
            1,
            ClientRequest::ShutdownTerminal { terminal_id: id },
        ) {
            Err(error)
                if error.retryable
                    && error.message
                        == "Terminal process family did not stabilize within the close inspection"
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            result => {
                result.unwrap();
                break;
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(terminal.is_completed()
        && actor.is_completed()
        && !host.lock().unwrap().terminals.contains_key(&id))
    {
        assert!(
            Instant::now() < deadline,
            "paired terminal close did not retire both workers and the terminal record"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
