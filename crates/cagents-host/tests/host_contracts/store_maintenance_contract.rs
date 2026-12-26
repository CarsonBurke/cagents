#![cfg(target_os = "linux")]
//! Store maintenance forwards the updater's lease to the matched daemon.

use crate::{cli, host_fixture::retained_fixture, user_fixture};
use cagents::{
    agent::Provider,
    agent_execution::{
        Agent, Authority, Destination, Operation, Reply, Spec, State, Submit, Surface, Target,
    },
    chat::{self, Intent, ItemContent, NativeContinuity, PromptMode, client::ClientHandle},
    control::{ControlClient, ControlError},
    daemon::{self, HostLease, RuntimePaths, holder_registry, lease_handoff::LeaseHandoff},
    instance::{self, UiUpdateGuard},
    model::{
        AgentId, BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind,
        HostSessionProof, LaunchRecipe, ProjectKind, TerminalContinuity, TerminalId,
        TerminalSession,
    },
    terminal_ipc::{
        ClientRequest, ProtocolErrorCode, ServerResponse, ShutdownOutcome, StartupState,
    },
    upgrade::handoff::{Phase, Store},
    workspace_model::{
        CheckoutFixture, ModelEdit,
        views::{Pane, Scope},
    },
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(20);

fn maintenance(lock: &File, slot: i32, arguments: &[&str]) -> Output {
    let mut command = Command::new(cli::cagents());
    command
        .arg("daemon")
        .args(arguments)
        .env("CAGENTS_DAEMON_LEASE_FD", slot.to_string());
    let source = lock.as_raw_fd();
    // SAFETY: only descriptor syscalls run after fork. The fixture owns the
    // lease, and it reopens exactly the slot the new CLI is given.
    unsafe {
        command.pre_exec(move || {
            daemon::seal_inherited_descriptors()?;
            if libc::dup2(source, slot) < 0 || libc::fcntl(slot, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.output().unwrap()
}

#[test]
fn inherited_store_maintenance_forwards_reservation_to_matched_daemon() {
    if !user_fixture::enter() {
        return;
    }
    let paths = RuntimePaths::discover().unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&paths.directory)
        .unwrap();
    // A reaped source supplies genuine exit evidence. No child besides the
    // two matched executables inherits the reservation.
    let mut source = Command::new("/usr/bin/true").spawn().unwrap();
    let source_pid = source.id();
    assert!(source.wait().unwrap().success());
    let metadata = format!("{{\"pid\":{source_pid}}}");
    let mut lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&paths.lock)
        .unwrap();
    // SAFETY: the fixture owns the live descriptor and flock takes scalar arguments.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    lock.write_all(metadata.as_bytes()).unwrap();

    for slot in [3, 199] {
        for arguments in [&["store-schema"][..], &["downgrade-store", "22"][..]] {
            let output = maintenance(&lock, slot, arguments);
            assert!(output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            assert_eq!(fs::read_to_string(&paths.lock).unwrap(), metadata);
            assert!(HostLease::is_held(&paths).unwrap());
        }
    }

    let proof = HostSessionProof {
        host_session_id: "maintenance-successor".into(),
        boot_id: daemon::read_boot_id().unwrap(),
        host_incarnation: "maintenance-successor".into(),
    };
    let _successor =
        HostLease::acquire_with_handoff(&paths, &proof, Some(lock.try_clone().unwrap())).unwrap();
    for slot in [3, 199] {
        let output = maintenance(&lock, slot, &["store-schema"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("a cagents daemon is running"),
            "{output:?}"
        );
    }
}

pub(super) struct WorkspaceDaemon;

fn daemon_log() -> String {
    fs::read_to_string("fixture-daemon.log").unwrap_or_default()
}

impl WorkspaceDaemon {
    pub(super) fn start(
        guard: Option<&UiUpdateGuard>,
        candidate: bool,
        lease: Option<&LeaseHandoff>,
    ) -> (Self, ControlClient) {
        let executable = cli::cagentsd().canonicalize().unwrap();
        let root = std::env::current_dir().unwrap();
        let log = root.join("fixture-daemon.log");
        let mut command = Command::new(cli::cagents());
        command
            .args(["daemon", "start"])
            .env(cagents::account::probe::login_path::ADOPTED_ENV, "1")
            .env("CAGENTS_LOCAL_DEBUG", "1")
            .env(instance::DEVELOPMENT_DAEMON_LOG_ENV, &log);
        let bin = root.join("bin");
        if bin.join("claude").is_file() {
            let path =
                std::env::join_paths([bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
                    .unwrap();
            command
                .env("PATH", path)
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"));
        }
        if let Some(guard) = guard {
            guard.inherit_for_install(&mut command).unwrap();
        }
        if candidate {
            command.env("CAGENTS_INSTALL_CANDIDATE_DAEMON", &executable);
        }
        if let Some(lease) = lease {
            lease.inherit(&mut command).unwrap();
        }
        let daemon = Self;
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}\n{}", daemon_log());
        let socket = RuntimePaths::discover().unwrap().socket;
        let mut client = ControlClient::connect(&socket).unwrap();
        client.authenticate(Authority::default()).unwrap();
        // It answers before the workspace is open. A candidate only answers
        // once it has everything, which is what its tests look at.
        let deadline = Instant::now() + WAIT;
        while !candidate
            && matches!(
                client.startup_state().unwrap(),
                StartupState::Restoring { .. }
            )
        {
            assert!(Instant::now() < deadline, "{}", daemon_log());
            thread::sleep(Duration::from_millis(20));
        }
        (daemon, client)
    }
}

impl Drop for WorkspaceDaemon {
    fn drop(&mut self) {
        // The User fixture has its own runtime and a single daemon at a time.
        if let Err(error) = daemon::terminate_daemon_from_lock(Duration::from_secs(5)) {
            assert!(
                std::thread::panicking(),
                "could not stop the fixture daemon: {error}\n{}",
                daemon_log()
            );
        }
    }
}

fn daemon_command(arguments: &[&str]) -> Output {
    Command::new(cli::cagents())
        .args(arguments)
        .output()
        .unwrap()
}

fn open_workspace() -> rusqlite::Connection {
    let workspace = instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("workspace-model.sqlite3");
    rusqlite::Connection::open(workspace).unwrap()
}

fn wait_for_workspace(client: &mut ControlClient, identity: uuid::Uuid) {
    let deadline = Instant::now() + WAIT;
    loop {
        match client.workspace_registry_identity() {
            Ok(opened) => {
                assert_eq!(opened, identity);
                return;
            }
            Err(error) => assert!(
                Instant::now() < deadline,
                "workspace writer did not reopen: {error}"
            ),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn assert_workspace_unavailable(client: &mut ControlClient, expected: ProtocolErrorCode) {
    let reply = client.workspace_registry_identity();
    assert!(
        matches!(&reply, Err(ControlError::Remote { code, .. }) if *code == expected),
        "expected {expected:?} from workspace identity, got {reply:?}"
    );
}

fn capture_census(path: &Path) {
    let output = daemon_command(&[
        "daemon",
        "capture-update-census",
        "--output",
        path.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{output:?}");
}

fn verify_census(census: &Path, outcome: &Path) -> (Output, serde_json::Value) {
    let output = daemon_command(&[
        "--no-start",
        "daemon",
        "verify-update-census",
        "--census",
        census.to_str().unwrap(),
        "--outcome",
        outcome.to_str().unwrap(),
    ]);
    let receipt = serde_json::from_reader(File::open(outcome).unwrap()).unwrap();
    (output, receipt)
}

#[test]
fn a_managed_replacement_with_a_locked_workspace_is_unresolved() {
    if !user_fixture::enter() {
        return;
    }
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let paths = RuntimePaths::discover().unwrap();
    let identity = client.workspace_registry_identity().unwrap();
    let fixture = std::env::current_dir().unwrap();
    let census_path = fixture.join("census.json");
    let outcome_path = fixture.join("outcome.json");
    capture_census(&census_path);
    drop(client);
    drop(old);
    let output = daemon_command(&["daemon", "downgrade-store", "34"]);
    assert!(output.status.success(), "{output:?}");
    let lock = open_workspace();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        lock.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        34
    );

    let guard = UiUpdateGuard::acquire().unwrap();
    let (candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    let state = client.startup_state().unwrap();
    let (outcome, receipt) = verify_census(&census_path, &outcome_path);
    assert!(
        !outcome.status.success(),
        "unexpected usable recovery: {state:?} {outcome:?}"
    );
    assert_eq!(receipt["outcome"]["state"], "unverified");
    assert_eq!(
        receipt["outcome"]["serving"],
        serde_json::to_value(client.proof()).unwrap()
    );
    assert_eq!(state, StartupState::Ready);
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::StoreBusy);
    lock.execute_batch("ROLLBACK").unwrap();
    let candidate_proof = client.proof().clone();
    wait_for_workspace(&mut client, identity);
    assert_eq!(client.proof(), &candidate_proof);
    let candidate_pid = daemon::lease_owner(&paths.lock, client.proof()).unwrap();
    drop(client);
    drop(candidate);

    // The released worker already passes both descriptors without the marker.
    let lease = LeaseHandoff::wait(&paths, candidate_pid).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (inherited, mut client) = WorkspaceDaemon::start(Some(&guard), false, Some(&lease));
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::StoreBusy);
    let (outcome, receipt) = verify_census(&census_path, &outcome_path);
    assert!(!outcome.status.success(), "{outcome:?}");
    assert_eq!(receipt["outcome"]["state"], "unverified");
    // Shutdown joins the reopen worker. Release its SQLite writer before
    // stopping this fixture so an in-flight reopen can finish.
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lease);
    drop(client);
    drop(inherited);

    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (previous, mut client) = WorkspaceDaemon::start(Some(&guard), false, None);
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::Internal);
    let (outcome, receipt) = verify_census(&census_path, &outcome_path);
    assert!(outcome.status.success(), "{outcome:?}: {receipt}");
    assert_eq!(receipt["outcome"]["state"], "usable");
    lock.execute_batch("ROLLBACK").unwrap();
    drop(client);
    drop(previous);

    let (_candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert_eq!(client.workspace_registry_identity().unwrap(), identity);
    drop(guard);
    // These processes really start under the explicitly marked daemon. Their
    // fixture scripts refuse the marker before starting their real I/O.
    let terminal = start_terminal(&mut client, &fixture);
    terminal_exchange(&mut client, terminal, "from the candidate");
    client.close_terminal(terminal).unwrap();
    let chat = retained_chat(&fixture, &paths.socket);
    begin_chat(&chat);
    chat.close().unwrap();
}

#[test]
fn delivery_ledger_fallback_does_not_block_managed_workspace_readiness() {
    if !user_fixture::enter() {
        return;
    }
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let identity = client.workspace_registry_identity().unwrap();
    let fixture = std::env::current_dir().unwrap();
    let census_path = fixture.join("census.json");
    capture_census(&census_path);
    drop(client);
    drop(old);

    let ledger = instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("chat-deliveries.sqlite3");
    // Force the delivery ledger to use its independent in-memory fallback.
    // The workspace registry and its writers can still open normally.
    fs::rename(&ledger, ledger.with_extension("original")).unwrap();
    fs::create_dir(&ledger).unwrap();
    let guard = UiUpdateGuard::acquire().unwrap();
    let (_candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    assert_eq!(client.workspace_registry_identity().unwrap(), identity);
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    let (outcome, receipt) = verify_census(&census_path, &fixture.join("outcome.json"));
    assert!(outcome.status.success(), "{outcome:?}: {receipt}");
    assert_eq!(receipt["outcome"]["state"], "usable");
    assert!(ledger.is_dir(), "the separate ledger stayed unavailable");
}

#[test]
fn a_failed_strip_repair_keeps_the_managed_workspace_usable() {
    if !user_fixture::enter() {
        return;
    }
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let identity = client.workspace_registry_identity().unwrap();
    let fixture = std::env::current_dir().unwrap();
    let checkout = CheckoutFixture::new();
    let scope = Scope::Worktree {
        repository: checkout.repository.clone(),
        path: checkout.linked.clone(),
    };
    client
        .edit_workspace_model(ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "Strip fixture".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let pane = Pane {
        id: CardId::new(),
        // Its site, as starting names a browser pane anything else is saved under.
        title: "example.invalid".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.,
        scope: Some(checkout.linked.clone()),
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.invalid".parse().unwrap(),
            history: Vec::new(),
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    };
    client
        .edit_workspace_model(ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane],
            closed: Vec::new(),
        })
        .unwrap();
    let original = client
        .read_workspace_view(scope.clone())
        .unwrap()
        .0
        .unwrap();
    assert_eq!(original.panes.len(), 1);
    let census = fixture.join("strip-census.json");
    capture_census(&census);
    drop(client);
    drop(old);

    // The strip's repair must allocate a destination channel. Exhaust that
    // counter without altering the schema or the pane's readable data.
    open_workspace()
        .execute(
            "UPDATE metadata SET next_channel_ordinal = ?1 WHERE key = 0",
            [i64::MAX],
        )
        .unwrap();
    let guard = UiUpdateGuard::acquire().unwrap();
    let (_candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    assert_eq!(client.workspace_registry_identity().unwrap(), identity);
    assert_eq!(
        client.read_workspace_view(scope).unwrap().0.unwrap(),
        original
    );
    let log = daemon_log();
    assert!(
        log.contains("a worktree strip was left in place")
            && log.contains("metadata.next_channel_ordinal"),
        "the fixture did not induce a failed strip repair\n{log}"
    );
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    let (outcome, receipt) = verify_census(&census, &fixture.join("strip-outcome.json"));
    assert!(outcome.status.success(), "{outcome:?}: {receipt}");
    assert_eq!(receipt["outcome"]["state"], "usable");
}

pub(super) fn install_claude_fixture(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("bin");
    let provider = bin.join("claude");
    let config = root.join("home/.claude");
    fs::create_dir_all(bin.join("lib")).unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    fs::write(
        bin.join("lib/fixture-home.sh"),
        include_str!("../../../../tests/fixtures/lib/fixture-home.sh"),
    )
    .unwrap();
    let (shebang, script) = include_str!("../../../../tests/fixtures/execution-console-claude.sh")
        .split_once('\n')
        .unwrap();
    fs::write(
        &provider,
        format!(
            "{shebang}\n[ \"${{CAGENTS_INSTALL_CANDIDATE_DAEMON+x}}\" != x ] || exit 20\n{script}"
        ),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    (provider, config)
}

fn retained_chat(root: &Path, socket: &Path) -> ClientHandle {
    let (provider, config) = install_claude_fixture(root);
    let session = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: provider.to_str().unwrap().into(),
                arguments: Vec::new(),
                working_directory: root.into(),
                environment: [("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into())].into(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: NativeContinuity::ReconnectOnly,
    };
    let chat =
        ClientHandle::fixture_start_on(UnixStream::connect(socket).unwrap(), session, |_| {})
            .unwrap();
    chat.set_visible(true).unwrap();
    chat
}

pub(super) fn start_managed_chat(client: &mut ControlClient, directory: &Path) -> Agent {
    let request = |operation| ClientRequest::Agent {
        authority: Authority::default(),
        operation,
    };
    let reply = client
        .request_strict(request(Operation::Submit(Submit {
            name: Some("retained".into()),
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: directory.into(),
                    directory: directory.into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            // The fixture completes this initial turn without a user
            // approval, so taking over during the lock is the first claim.
            prompt: "QUEUE_ORDER_1".into(),
            idempotency_key: "workspace-reopen-native-agent".into(),
        })))
        .unwrap();
    let ServerResponse::Agent(Reply::Accepted(accepted)) = reply else {
        panic!("expected an accepted managed chat: {reply:?}");
    };
    let id = accepted.agent.id;
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = client
            .request_strict(request(Operation::Status(id)))
            .unwrap();
        let ServerResponse::Agent(Reply::Status { agent, run }) = reply else {
            panic!("expected managed chat status: {reply:?}");
        };
        if run.state == State::Succeeded && agent.session.is_some() {
            return agent;
        }
        assert!(
            !run.state.is_terminal() && Instant::now() < deadline,
            "managed Claude did not finish its first turn: {run:?}\n{}",
            daemon_log()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn managed_chat_authority(
    database: &rusqlite::Connection,
    agent: AgentId,
    session: TerminalId,
) -> (bool, [HostSessionProof; 3]) {
    let (interactive, proofs) = database
        .query_row(
            "SELECT COALESCE(policy.interactive, 0),
                    json_extract(agent.record, '$.session.Chat.proof'),
                    json_extract(authority.source, '$.Chat.proof'),
                    json_extract(actor.ownership, '$.source.proof')
             FROM agents agent
             JOIN agent_authorities authority ON authority.session_id = agent.session_id
             JOIN native_actor_ownerships actor
                  ON json_extract(actor.ownership, '$.source.id') = agent.session_id
             LEFT JOIN agent_policies policy ON policy.agent = agent.id
             WHERE agent.id = ?1 AND agent.session_id = ?2",
            (agent.to_string(), session.to_string()),
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    [
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ],
                ))
            },
        )
        .unwrap();
    (
        interactive,
        proofs.map(|proof| serde_json::from_str(&proof).unwrap()),
    )
}

fn prompt(text: &str) -> chat::Command {
    chat::Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    }
}

fn wait_for_chat(chat: &ClientHandle, what: &str, ready: impl Fn(&chat::Snapshot) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = chat.snapshot();
        if ready(&snapshot) {
            return;
        }
        assert!(
            !snapshot.exited && Instant::now() < deadline,
            "chat did not produce {what}: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_reply(chat: &ClientHandle, marker: &str) {
    wait_for_chat(chat, marker, |snapshot| {
        !snapshot.busy
            && snapshot.items.iter().any(
                |item| matches!(&item.content, ItemContent::Text { text, .. } if text == marker),
            )
    });
}

fn begin_chat(chat: &ClientHandle) {
    wait_for_chat(chat, "ready provider", |snapshot| snapshot.ready);
    chat.send(prompt("Begin the original conversation"))
        .unwrap();
    wait_for_chat(chat, "fixture approval", |snapshot| {
        !snapshot.requests.is_empty()
    });
    chat.send(chat::Command::Answer {
        request_id: chat.snapshot().requests[0].id.clone(),
        action: "allow".into(),
        answers: Vec::new(),
    })
    .unwrap();
    wait_for_reply(chat, "CONSOLE_RESULT_1");
}

fn listed_chat(client: &mut ControlClient) -> chat::Session {
    let [chat] = client.list_chats().unwrap().try_into().unwrap();
    chat
}

/// The daemon's entry for a new conversation, once it names the provider's
/// session. The daemon learns that identity from the retained actor's state,
/// which its proxy thread samples apart from the transcript reads a window
/// makes. A window can therefore show the turn that reported the session
/// before the daemon's inventory names it.
fn newly_confirmed_chat(client: &mut ControlClient) -> chat::Session {
    let deadline = Instant::now() + WAIT;
    loop {
        let chat = listed_chat(client);
        if chat.launch.session_id.is_some() {
            return assert_retained(client, chat);
        }
        assert!(
            Instant::now() < deadline,
            "the daemon never named the confirmed conversation: {chat:?}\n{}",
            daemon_log()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn confirmed_chat(client: &mut ControlClient) -> chat::Session {
    let chat = listed_chat(client);
    assert!(
        chat.launch.session_id.is_some(),
        "{chat:?}\n{}",
        daemon_log()
    );
    assert_retained(client, chat)
}

fn assert_retained(client: &ControlClient, chat: chat::Session) -> chat::Session {
    assert!(
        matches!(
            &chat.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        ),
        "{chat:?}\n{}",
        daemon_log()
    );
    assert_eq!(
        chat.proof.as_ref(),
        Some(client.proof()),
        "{chat:?}\n{}",
        daemon_log()
    );
    chat
}

fn adopted_chat(client: &mut ControlClient, original: &chat::Session) -> chat::Session {
    let restored = confirmed_chat(client);
    assert_eq!(restored.id, original.id);
    assert_eq!(restored.launch.session_id, original.launch.session_id);
    assert_ne!(restored.proof, original.proof);
    restored
}

fn terminal_exchange(client: &mut ControlClient, id: TerminalId, phase: &str) {
    client.write(id, format!("{phase}\n").into_bytes()).unwrap();
    client
        .wait_for_text(id, &format!("PTY received {phase}"), WAIT)
        .unwrap();
}

fn terminal_fixture_session(root: &Path) -> TerminalSession {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            r#"[ "${CAGENTS_INSTALL_CANDIDATE_DAEMON+x}" != x ] || exit 20
printf '%s\n' "$$" >> terminal-pids
stty -echo
printf 'PTY listening\n'
while IFS= read -r phase; do
    printf 'PTY received %s\n' "$phase"
done"#
                .into(),
        ],
        working_directory: root.into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    }
}

fn start_terminal(client: &mut ControlClient, root: &Path) -> TerminalId {
    let session = terminal_fixture_session(root);
    let terminal = session.id;
    client.spawn(session, Default::default()).unwrap();
    client
        .wait_for_text(terminal, "PTY listening", WAIT)
        .unwrap();
    terminal
}

pub(super) fn holder_owner(
    id: TerminalId,
    kind: holder_registry::Kind,
) -> Result<Option<holder_registry::Record>, String> {
    let socket = holder_registry::socket(&holder_registry::directory(kind)?, id);
    holder_registry::recovery_candidate(&socket, kind)
}

fn assert_adopted_terminal(client: &mut ControlClient, id: TerminalId) {
    let roster = client.list().unwrap();
    let Some(restored) = roster.iter().find(|entry| entry.session.id == id) else {
        let listed: Vec<_> = roster.iter().map(|entry| entry.session.id).collect();
        let owner = holder_owner(id, holder_registry::Kind::Terminal);
        let checkpoint = Store::discover()
            .and_then(|store| store.load())
            .map(|saved| {
                saved.map(|saved| {
                    let carried: Vec<_> =
                        saved.carried.iter().map(|entry| entry.source.id).collect();
                    (saved.phase, carried)
                })
            });
        panic!(
            "original terminal {id} absent from {listed:?}; holder={owner:?}; checkpoint={checkpoint:?}\n{}",
            daemon_log()
        );
    };
    assert!(restored.session.continuity.can_resume_live(client.proof()));
}

fn prepare_replacement(
    mut client: ControlClient,
    paths: &RuntimePaths,
    terminal: TerminalId,
    chats: u64,
) -> u32 {
    let (pid, source) = daemon::lease_owner_process(&paths.lock, client.proof()).unwrap();
    let capability = client.shutdown_preflight().unwrap().capability;
    assert_eq!(
        client.prepare_upgrade(capability, false).unwrap(),
        (1, chats)
    );
    drop(client);
    assert!(source.wait_for_exit(WAIT).unwrap(), "source exit timed out");
    let checkpoint = Store::discover().unwrap().load().unwrap().unwrap();
    assert_eq!(checkpoint.phase, Phase::Ready);
    assert!(checkpoint.terminals.is_empty());
    let [carried] = checkpoint.carried.as_slice() else {
        panic!("original terminal not carried into the accepted upgrade checkpoint");
    };
    assert_eq!(carried.source.id, terminal);
    pid
}

fn start_successor(
    guard: UiUpdateGuard,
    paths: &RuntimePaths,
    source_pid: u32,
) -> (WorkspaceDaemon, ControlClient) {
    let lease = LeaseHandoff::wait(paths, source_pid).unwrap();
    WorkspaceDaemon::start(Some(&guard), false, Some(&lease))
}

#[test]
fn a_locked_managed_workspace_admits_prepare_and_confirmed_shutdown() {
    if !user_fixture::enter()
        || retained_fixture::run_isolated_with_timeout(Duration::from_secs(80))
    {
        return;
    }
    let paths = RuntimePaths::discover().unwrap();
    let root = std::env::current_dir().unwrap();
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let terminal = start_terminal(&mut client, &root);
    let chat = retained_chat(&root, &paths.socket);
    begin_chat(&chat);
    let original_chat = newly_confirmed_chat(&mut client);
    let native = holder_registry::Kind::Native;
    let provider = holder_owner(original_chat.id, native).unwrap().unwrap();
    drop(chat);
    let guard = UiUpdateGuard::acquire().unwrap();
    let source_pid = prepare_replacement(client, &paths, terminal, 1);
    drop(old);

    let lock = open_workspace();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (candidate, mut client) = start_successor(guard, &paths, source_pid);
    let mut observer = ControlClient::connect(&paths.socket).unwrap();
    assert!(
        observer
            .watch_workspace_with_reopening()
            .unwrap()
            .reopening_labels
            .is_some()
    );
    assert_adopted_terminal(&mut client, terminal);
    terminal_exchange(&mut client, terminal, "before re-preparing");
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::StoreBusy);
    let first_chat = adopted_chat(&mut client, &original_chat);
    assert_eq!(
        holder_owner(first_chat.id, native).unwrap(),
        Some(provider.clone())
    );
    let guard = UiUpdateGuard::acquire().unwrap();
    let source_pid = prepare_replacement(client, &paths, terminal, 1);
    drop(candidate);
    assert!(matches!(
        observer.next_workspace_model_edit(),
        Err(ControlError::ConnectionClosed)
    ));

    let (_candidate, mut client) = start_successor(guard, &paths, source_pid);
    let mut observer = ControlClient::connect(&paths.socket).unwrap();
    assert!(
        observer
            .watch_workspace_with_reopening()
            .unwrap()
            .reopening_labels
            .is_some()
    );
    assert_adopted_terminal(&mut client, terminal);
    terminal_exchange(&mut client, terminal, "before confirmed shutdown");
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::StoreBusy);
    let second_chat = adopted_chat(&mut client, &first_chat);
    assert_eq!(
        holder_owner(second_chat.id, native).unwrap(),
        Some(provider.clone())
    );
    let (_, serving) = daemon::lease_owner_process(&paths.lock, client.proof()).unwrap();
    let capability = client.shutdown_preflight().unwrap().capability;
    assert_eq!(capability.live_terminals, 2);
    assert!(matches!(
        client.confirm_shutdown(capability).unwrap(),
        ShutdownOutcome::Accepted {
            live_terminals_before: 2,
            termination_requested: true
        }
    ));
    drop(client);
    assert!(
        serving.wait_for_exit(WAIT).unwrap(),
        "confirmed shutdown did not release the locked successor"
    );
    assert!(matches!(
        observer.next_workspace_model_edit(),
        Err(ControlError::ConnectionClosed)
    ));
    assert!(
        provider.root.exited(),
        "confirmed shutdown left Claude running\n{}",
        daemon_log()
    );
    lock.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn adopted_terminal_and_chat_stay_usable_while_a_managed_workspace_reopens() {
    if !user_fixture::enter()
        || retained_fixture::run_isolated_with_timeout(Duration::from_secs(80))
    {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let census_path = root.join("live-census.json");
    let outcome_path = root.join("live-outcome.json");
    let paths = RuntimePaths::discover().unwrap();
    install_claude_fixture(&root);
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let identity = client.workspace_registry_identity().unwrap();
    let saved_project = root.join("opened");
    fs::create_dir(&saved_project).unwrap();
    client
        .edit_workspace_model(ModelEdit::OpenProject {
            repository: saved_project.clone(),
            name: "Saved project".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let terminal = start_terminal(&mut client, &root);
    terminal_exchange(&mut client, terminal, "before");
    let pending_start = terminal_fixture_session(&root);
    let pending_id = pending_start.id;
    let terminal_pids = fs::read_to_string(root.join("terminal-pids")).unwrap();
    let original_terminal_owner = holder_owner(terminal, holder_registry::Kind::Terminal)
        .unwrap()
        .unwrap();
    assert_eq!(
        original_terminal_owner.root.pid,
        terminal_pids.trim().parse::<i32>().unwrap()
    );

    let agent = start_managed_chat(&mut client, &saved_project);
    let original = confirmed_chat(&mut client);
    let pane = CardId::from_uuid(agent.id.as_uuid());
    client
        .edit_workspace_model(ModelEdit::SeedView {
            scope: agent.placement,
            panes: vec![Pane {
                id: pane,
                title: "Retained Claude".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.,
                scope: None,
                kind: CardKind::Chat(original.clone()),
            }],
            closed: Vec::new(),
        })
        .unwrap();
    let original_actor = holder_owner(original.id, holder_registry::Kind::Native)
        .unwrap()
        .unwrap();

    capture_census(&census_path);
    let source_proof = client.proof().clone();
    let guard = UiUpdateGuard::acquire().unwrap();
    let source_pid = prepare_replacement(client, &paths, terminal, 1);
    drop(old);

    let lock = open_workspace();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (_candidate, mut client) = start_successor(guard, &paths, source_pid);
    let candidate_proof = client.proof().clone();
    assert_ne!(candidate_proof, source_proof);
    assert_workspace_unavailable(&mut client, ProtocolErrorCode::StoreBusy);
    // A start dispatched before the window observed reopening still needs the writer.
    assert!(matches!(
        client.spawn(pending_start, Default::default()),
        Err(ControlError::Remote { code: ProtocolErrorCode::Internal, message, .. })
            if message == cagents::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
    ));
    assert!(
        client
            .list()
            .unwrap()
            .iter()
            .all(|entry| entry.session.id != pending_id)
    );
    let mut observer = ControlClient::connect(&paths.socket).unwrap();
    assert!(matches!(
        observer.watch_workspace_state(),
        Err(ControlError::Remote { code: ProtocolErrorCode::Internal, message, retryable: false })
            if message == cagents::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
    ));
    assert!(observer.read_agent_labels().is_err());
    let observed = observer.watch_workspace_with_reopening().unwrap();
    let committed = observed.model;
    assert_eq!(committed.identity, identity);
    assert!(
        committed
            .projects
            .iter()
            .any(|project| project.repository == saved_project)
    );
    assert!(
        observed
            .reopening_labels
            .unwrap()
            .iter()
            .any(|(id, _)| *id == agent.id)
    );
    // A window can observe the committed model, while a publisher still
    // has no baseline from which to make shared workspace changes.
    assert!(client.read_workspace_state().is_err());
    let workspace_edit = ModelEdit::OpenProject {
        repository: root.clone(),
        name: "Fixture folder".into(),
        kind: ProjectKind::Folder,
    };
    assert!(client.edit_workspace_model(workspace_edit.clone()).is_err());
    assert_adopted_terminal(&mut client, terminal);
    // Test user I/O before the readiness assertion, so a custody hold fails
    // at the operation that a working adopted pane actually needs.
    terminal_exchange(&mut client, terminal, "while locked");
    let restored = adopted_chat(&mut client, &original);
    let mut replacement = restored.clone();
    replacement.id = TerminalId::new();
    replacement.proof = None;
    replacement.terminal = None;
    replacement.owned_codex_listener = None;
    replacement.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        root.join("alternate-account").to_str().unwrap().into(),
    );
    assert!(chat::is_account_recovery(&restored, &replacement));
    assert!(matches!(
        client.request_strict(ClientRequest::ChatRecoverAccount {
            source: restored.clone(),
            replacement,
            idle_generation: None,
            execution_environment: Default::default(),
        }),
        Err(ControlError::Remote { code: ProtocolErrorCode::NotAdmitted, message, retryable: true })
            if message == cagents::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
    ));
    let chat = ClientHandle::fixture_connect(
        UnixStream::connect(&paths.socket).unwrap(),
        restored,
        Intent::RestoreExisting,
        None,
    )
    .unwrap();
    chat.set_visible(true).unwrap();
    let locked_prompt = prompt("Continue while the workspace is locked");
    let delivery = uuid::Uuid::new_v4();
    chat.send_from(chat.place(), locked_prompt.clone(), Some(delivery))
        .unwrap();
    wait_for_reply(&chat, "CONSOLE_RESULT_2");
    assert_eq!(
        managed_chat_authority(&lock, agent.id, original.id),
        (false, std::array::from_fn(|_| source_proof.clone()))
    );
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert!(matches!(
        client.shutdown_with_policy(true, None).unwrap(),
        ShutdownOutcome::EmptyRequired { current_count } if current_count > 0
    ));
    let (outcome, receipt) = verify_census(&census_path, &outcome_path);
    assert!(!outcome.status.success(), "{outcome:?}");
    assert_eq!(receipt["outcome"]["state"], "unverified");

    lock.execute_batch("ROLLBACK").unwrap();
    wait_for_workspace(&mut client, identity);
    assert_eq!(client.proof(), &candidate_proof);
    assert!(
        observer.read_agent_labels().is_err(),
        "the read-only observer must obtain a fresh snapshot after the writer opens"
    );
    let mut observer = ControlClient::connect(&paths.socket).unwrap();
    assert_eq!(observer.watch_workspace_model().unwrap().identity, identity);
    let model = client.edit_workspace_model(workspace_edit).unwrap();
    assert!(
        model
            .projects
            .iter()
            .any(|project| project.repository == root)
    );
    let deadline = Instant::now() + WAIT;
    loop {
        let authority = managed_chat_authority(&lock, agent.id, original.id);
        if authority == (true, std::array::from_fn(|_| candidate_proof.clone())) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the adopted Claude actor did not publish its agent, issuing authority, census and interactive claim: {authority:?}\n{}",
            daemon_log()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let shared = client.read_workspace_model().unwrap();
    assert!(
        shared
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .any(|current| current.id == pane
                && matches!(&current.kind, CardKind::Chat(chat)
            if chat.id == original.id && chat.proof.as_ref() == Some(&candidate_proof)))
    );
    terminal_exchange(&mut client, terminal, "after unlock");
    // A prompt can be retried after reconnection. Its original acceptance
    // must survive the transition from the locked workspace to its writer.
    chat.send_from(chat.place(), locked_prompt, Some(delivery))
        .unwrap();
    chat.send(prompt("Continue after the workspace reopens"))
        .unwrap();
    wait_for_reply(&chat, "CONSOLE_RESULT_3");
    assert_eq!(
        fs::read_to_string(root.join("terminal-pids")).unwrap(),
        terminal_pids
    );
    let owner = holder_owner(terminal, holder_registry::Kind::Terminal)
        .unwrap()
        .unwrap();
    assert_eq!(owner.root, original_terminal_owner.root);
    assert_eq!(owner.holder, original_terminal_owner.holder);
    assert_eq!(
        holder_owner(original.id, holder_registry::Kind::Native).unwrap(),
        Some(original_actor)
    );
    assert_eq!(fs::read_to_string(root.join("spawns")).unwrap(), "spawn\n");
    assert_eq!(
        fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\nprompt\nprompt\n"
    );
    let (outcome, receipt) = verify_census(&census_path, &outcome_path);
    assert!(outcome.status.success(), "{outcome:?}: {receipt}");
    assert_eq!(receipt["outcome"]["state"], "usable");
    chat.close().unwrap();
    client.close_terminal(terminal).unwrap();
}
