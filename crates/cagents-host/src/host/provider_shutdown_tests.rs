//! Real cleanup refusal must reach the host result without skipping other owners.
use super::*;
use crate::{
    chat::{
        self,
        protocol::{Adapter, ProcessSpec, Step, TransportSpec},
        runtime::Handle,
    },
    daemon::holder_registry::{self as registry, Kind, Process},
    model::{
        HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalContinuity,
        TerminalId, TerminalSession,
    },
    terminal::{TerminalConfig, TerminalHandle},
};
use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

const TEST: &str =
    "host::provider_shutdown_tests::cleanup_refusal_is_reported_and_healthy_owners_still_stop";
const SCRATCH: &str = "CAGENTS_PROVIDER_SHUTDOWN_TEST_SCRATCH";
const ROOT: &str = "CAGENTS_PROVIDER_SHUTDOWN_TEST_ROOT";
const INHERITED_SCOPE: &str = "CAGENTS_PROVIDER_SHUTDOWN_AUTHORITY_PRESENCE";
const RETAINED_HELPER: &str = "CAGENTS_TEST_RETAINED_ACTOR_HELPER";

fn private_runtime(test: &str, retained_actor: bool) -> Option<PathBuf> {
    if crate::retained_fixture::run_isolated_with_scratch(
        Path::new("/var/tmp"),
        SCRATCH,
        "cagents-shutdown-",
    ) {
        return None;
    }
    if let Some(root) = std::env::var_os(ROOT) {
        let expected = match std::env::var(INHERITED_SCOPE).as_deref() {
            Ok("present") => true,
            Ok("absent") => false,
            _ => panic!("missing or invalid shutdown fixture authority presence marker"),
        };
        assert_eq!(
            crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default(),
            expected,
            "private shutdown fixture lost its inherited authority scope"
        );
        return Some(PathBuf::from(root).canonicalize().unwrap());
    }
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    let scratch = std::env::var_os(SCRATCH)
        .expect("provider shutdown fixture needs its supervisor's scratch directory");
    let root = PathBuf::from(scratch).canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["home", "run", "data", "config", "cache", "tmp"] {
        fs::create_dir(root.join(name)).unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let executable = std::env::current_exe().unwrap();
    let mut command = CommandSpec::new(&executable);
    // Keep delegation and any same-head helper path inherited unchanged.
    // Other child state is private; no process-wide environment mutation races
    // another libtest thread and no capability value is inspected or copied.
    for (name, _) in std::env::vars_os() {
        if name != std::ffi::OsStr::new(crate::agent_execution::AUTHORITY_ENV)
            && name != std::ffi::OsStr::new(RETAINED_HELPER)
            && name != std::ffi::OsStr::new(crate::retained_fixture::OWNER_ENV)
        {
            command = command.env_remove(name);
        }
    }
    command = command
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .cwd(&root)
        .env(ROOT, &root)
        .env(
            INHERITED_SCOPE,
            if crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default()
            {
                "present"
            } else {
                "absent"
            },
        )
        .env("HOME", root.join("home"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .timeout(Duration::from_secs(40))
        .output_limits(256 * 1024, 256 * 1024);
    if retained_actor {
        command = command
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .timeout(Duration::from_secs(90));
    }
    let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
    let (stdout, stderr) = match &result {
        Ok(output) => (&output.stdout, &output.stderr),
        Err(error) => (&error.stdout, &error.stderr),
    };
    for (name, bytes) in [("stdout", stdout), ("stderr", stderr)] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join(name))
            .unwrap();
        file.write_all(bytes).unwrap();
    }
    let output = result.unwrap_or_else(|error| {
        panic!(
            "private shutdown fixture retained at {}: {error}",
            root.display()
        )
    });
    let output = output.require_success(&executable).unwrap_or_else(|error| {
        panic!(
            "private shutdown fixture retained at {}: {error}",
            root.display()
        )
    });
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!("test {test} ... ok")),
        "wrong test output: {stdout}"
    );
    assert!(
        stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "{stdout}"
    );
    None
}

/// Observational incarnation plus retained pidfd. No signal uses a numeric PID.
struct ProcessPin {
    process: Process,
    descriptor: File,
}
impl ProcessPin {
    fn capture(process: Process) -> Self {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, process.pid, 0) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let descriptor = unsafe { File::from_raw_fd(fd as i32) };
        assert_eq!(Process::read(process.pid).unwrap(), process);
        Self {
            process,
            descriptor,
        }
    }
    fn live(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.descriptor.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut poll, 1, 0) };
        assert!(ready >= 0, "{}", io::Error::last_os_error());
        ready == 0 && self.process.is_current()
    }
    fn assert_reaped(&self) {
        assert!(!self.live(), "original fixture process remains live");
        match Process::read(self.process.pid) {
            Ok(current) => assert_ne!(current, self.process, "original remains unreaped"),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => panic!("inspect original fixture process: {error}"),
        }
    }
}
impl Drop for ProcessPin {
    fn drop(&mut self) {
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.descriptor.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
}

fn quiet_chat(root: &Path) -> Handle {
    quiet_chat_transport(root, TransportSpec::JsonLines, None)
}

fn quiet_chat_transport(
    root: &Path,
    transport: TransportSpec,
    session_id: Option<String>,
) -> Handle {
    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<Step, String> {
            Err("no provider work in this fixture".into())
        }
        fn receive(&mut self, frame: serde_json::Value) -> Result<Step, String> {
            let id = frame["sessionId"]
                .as_str()
                .ok_or("The fixture peer did not answer its identity handshake")?;
            Ok(Step {
                events: vec![
                    chat::Event::Session {
                        id: id.to_owned(),
                        title: None,
                    },
                    chat::Event::Ready(true),
                ],
                ..Step::default()
            })
        }
    }
    fixture_chat(root, transport, Quiet, session_id)
}

fn fixture_chat(
    root: &Path,
    transport: TransportSpec,
    adapter: impl Adapter + 'static,
    session_id: Option<String>,
) -> Handle {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.to_owned(),
        environment: Default::default(),
    };
    let mut initial = Step::default();
    if let Some(id) = &session_id {
        // The cat peer echoes the handshake on stdout. Only an event from
        // that response, rather than a startup event, confirms identity.
        initial.writes.push(serde_json::json!({ "sessionId": id }));
    }
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let (ready, received) = std::sync::mpsc::sync_channel(1);
    let expected = session_id.clone();
    let handle = Handle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        session_id,
        move |update| {
            if matches!(update, chat::runtime::Update::Ready) {
                let _ = ready.try_send(());
            }
        },
    )
    .unwrap();
    if let Some(expected) = expected {
        received
            .recv_timeout(Duration::from_secs(5))
            .expect("the fixture provider is ready");
        assert_eq!(handle.confirmed_session_id(), Some(expected));
    }
    handle
}

fn record(session: chat::Session, handle: Handle) -> super::chat::Record {
    {
        let __exec_instance = Uuid::new_v4();
        let __session = session;
        let __handle = handle;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            Default::default(),
            Default::default(),
        );
        super::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    }
}

/// The page a window holds of `source`'s saved history, opened from a daemon
/// started since its process ran.
pub(super) struct HistoryPage {
    id: TerminalId,
    instance: Uuid,
    handle: Handle,
}

impl HistoryPage {
    pub(super) fn open(host: &SharedHost, source: &chat::Session) -> Self {
        let handle = quiet_chat_transport(
            &source.launch.recipe.working_directory,
            TransportSpec::History,
            None,
        );
        assert!(handle.is_read_only_history());
        let mut state = host.lock().unwrap();
        let reader = chat::Session {
            proof: Some(HostSessionProof {
                host_session_id: HostSessionId::new("a-later-daemon"),
                host_incarnation: HostIncarnation::new("a-later-incarnation"),
                ..state.proof().clone()
            }),
            native_continuity: chat::NativeContinuity::ReconnectOnly,
            ..source.clone()
        };
        let page = record(reader, handle.clone());
        page.stream().subscribers.insert(17, false);
        let instance = page.execution_instance();
        state.chats.insert(source.id, page);
        Self {
            id: source.id,
            instance,
            handle,
        }
    }

    /// Whether the window still has the same page, open.
    pub(super) fn is_open(&self, host: &SharedHost) -> bool {
        !self.handle.is_completed()
            && host
                .lock()
                .unwrap()
                .chats
                .get(&self.id)
                .is_some_and(|record| {
                    record.execution_instance() == self.instance
                        && record.stream().subscribers.contains_key(&17)
                })
    }
}

impl Drop for HistoryPage {
    fn drop(&mut self) {
        let _ = self.handle.close();
    }
}

fn publish_restart_fixture(host: &SharedHost, session: &chat::Session) {
    let handle = quiet_chat(&session.launch.recipe.working_directory);
    host.lock()
        .unwrap()
        .chats
        .insert(session.id, record(session.clone(), handle));
}

fn terminal(root: &Path) -> TerminalSession {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "printf %s \"$$\" > root-pid; exec /bin/sleep 60".into(),
        ],
        working_directory: root.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::from_uuid(Uuid::from_u128(3)),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    }
}

#[test]
fn listener_failure_precedes_real_holder_adoption_and_preserves_the_checkpoint() {
    use crate::upgrade::handoff::{Carried, Checkpoint, Phase, Store};
    use std::{
        cell::Cell,
        os::unix::fs::{FileTypeExt, MetadataExt},
    };

    const EXACT: &str = "host::provider_shutdown_tests::listener_failure_precedes_real_holder_adoption_and_preserves_the_checkpoint";
    let Some(root) = private_runtime(EXACT, false) else {
        return;
    };
    let proof = |incarnation: &str| HostSessionProof {
        host_session_id: HostSessionId::new("listener-startup"),
        boot_id: daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let old_proof = proof("before-listener");
    let paths = RuntimePaths::discover().unwrap();
    let old_lease = HostLease::acquire(&paths, &old_proof).unwrap();
    let mut source = terminal(&root);
    source.id = TerminalId::new();
    source.launch.arguments = vec![
        "-c".into(),
        "printf 'launched\\n' >> launches; printf 'listener-ready\\n'; \
         IFS= read -r line; printf 'continued:%s\\n' \"$line\"; IFS= read -r line"
            .into(),
    ];
    source.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: old_proof.host_session_id.clone(),
        boot_id: old_proof.boot_id.clone(),
        host_incarnation: old_proof.host_incarnation.clone(),
    };
    let first = TerminalHandle::spawn(
        source.clone(),
        TerminalConfig {
            holder_recovery: Some(crate::terminal::holder::Recovery {
                source: source.clone(),
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: Default::default(),
                execution_environment: None,
                execution_recipe: None,
                archived_history: None,
                launched_ceiling: None,
            }),
            ..Default::default()
        },
        |_| {},
    )
    .unwrap();
    let visible_text = |handle: &TerminalHandle, expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot();
            handle.acknowledge_redraw(snapshot.generation);
            let text: String = snapshot
                .lines
                .iter()
                .flat_map(|line| line.cells.iter().map(|cell| cell.text.as_str()))
                .collect();
            if text.contains(expected) {
                break;
            }
            assert!(Instant::now() < deadline, "missing {expected:?}: {text:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    visible_text(&first, "listener-ready");
    let original = first.holder_identity().unwrap().clone();
    let original_root = ProcessPin::capture(original.root.clone());
    let original_holder = ProcessPin::capture(original.holder.clone());
    let holders = crate::terminal::holder::directory().unwrap();
    let holder_socket = crate::terminal::holder::socket(&holders, source.id);
    first.carry(holder_socket.clone()).unwrap();
    assert!(first.is_completed());
    drop(first);

    let store = Store::discover().unwrap();
    let mut checkpoint = Checkpoint::new(
        old_proof,
        Vec::new(),
        vec![Carried {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
        }],
        Vec::new(),
    );
    checkpoint.phase = Phase::Ready;
    checkpoint.preserve_carried = true;
    store.save(&checkpoint).unwrap();
    let checkpoint_bytes = fs::read(&store.path).unwrap();
    let checkpoint_stat = fs::metadata(&store.path).unwrap();
    drop(old_lease);

    let lease = HostLease::acquire(&paths, &proof("after-listener")).unwrap();
    let host = Arc::new(state::HostLock::new(HostState::new(proof(
        "after-listener",
    ))));
    // Production opens the durable execution registry before recovering an
    // original holder; a bare HostState deliberately has no such connection.
    host.lock()
        .unwrap()
        .install_model(model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    assert!(host.services().execution_registry().is_some());
    host.lock().unwrap().enable_holder_recovery();
    // Inject a real bind failure after acquiring the actual lease. This socket
    // is only this fixture's blocker; it never accepts or serves a client.
    let blocker = crate::descriptor::bind(&paths.socket).unwrap();
    let blocker_stat = fs::symlink_metadata(&paths.socket).unwrap();
    let restored = Cell::new(false);
    let restore = |_: &UnixListener| {
        state::restore_upgrade(&host).map_err(io::Error::other)?;
        restored.set(true);
        Ok(())
    };
    let error = listener_before_restore(&paths, None, restore).unwrap_err();
    assert!(matches!(error, HostError::Io(ref error) if error.kind() == io::ErrorKind::AddrInUse));
    assert!(!restored.get());
    assert!(HostLease::is_held(&paths).unwrap());
    assert!(host.lock().unwrap().terminals.is_empty());
    assert_eq!(fs::read(&store.path).unwrap(), checkpoint_bytes);
    let unchanged = fs::metadata(&store.path).unwrap();
    assert_eq!(
        (unchanged.dev(), unchanged.ino()),
        (checkpoint_stat.dev(), checkpoint_stat.ino())
    );
    assert_eq!(store.load().unwrap().unwrap().phase, Phase::Ready);
    assert_eq!(
        crate::terminal::holder::evidence(&holder_socket).unwrap(),
        Some(original.clone())
    );
    assert!(original_root.live() && original_holder.live());
    assert_eq!(fs::read(root.join("launches")).unwrap(), b"launched\n");

    // The positive control invokes the SAME real restore through the gate.
    // Only remove the exact private blocker inode this test just created.
    drop(blocker);
    let named = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!(
        (named.dev(), named.ino()),
        (blocker_stat.dev(), blocker_stat.ino())
    );
    assert!(named.file_type().is_socket());
    fs::remove_file(&paths.socket).unwrap();
    let reserved = reserve_serving_listener(&paths).unwrap();
    let descriptor = reserved.as_raw_fd();
    let listener = listener_before_restore(&paths, Some(reserved), restore).unwrap();
    assert_eq!(listener.as_raw_fd(), descriptor);
    assert!(restored.get());
    assert!(store.load().unwrap().is_none());
    assert_eq!(fs::metadata(&paths.socket).unwrap().mode() & 0o777, 0o600);
    // SAFETY: fcntl observes this test's still-owned listener descriptor.
    let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0, "{}", io::Error::last_os_error());
    assert_ne!(flags & libc::O_NONBLOCK, 0);
    let successor = host.lock().unwrap().terminals[&source.id].handle.clone();
    assert_eq!(successor.holder_identity(), Some(&original));
    assert!(original_root.live() && original_holder.live());
    // Adoption restores the cached screen with a hidden worker. Follow the
    // public Attach + Visible host path before requiring fresh PTY snapshots.
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.attach(1, source.id).unwrap();
        state
            .set_visibility(
                1,
                source.id,
                crate::terminal_ipc::TerminalVisibility::Visible,
            )
            .unwrap();
    }
    visible_text(&successor, "listener-ready");
    successor.input(b"after-bind\n".to_vec()).unwrap();
    visible_text(&successor, "continued:after-bind");
    assert_eq!(fs::read(root.join("launches")).unwrap(), b"launched\n");
    assert!(
        finish_terminal_shutdown(&[successor])
            .into_iter()
            .all(|result| result.is_ok())
    );
    original_root.assert_reaped();
    // The first worker handed its actual Child to the existing reaper when
    // carried. Joining the adopted worker proves its holder exited, but the
    // original parent's wait may still be completing for that same process.
    let reaped_by = Instant::now() + Duration::from_secs(5);
    while Process::read(original_holder.process.pid)
        .is_ok_and(|current| current == original_holder.process)
    {
        assert!(
            Instant::now() < reaped_by,
            "original carried holder was not reaped"
        );
        thread::sleep(Duration::from_millis(10));
    }
    original_holder.assert_reaped();
    assert!(HostLease::is_held(&paths).unwrap());
    drop(listener);
    drop(lease);
    assert!(!paths.socket.exists());
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[test]
fn cleanup_refusal_is_reported_and_healthy_owners_still_stop() {
    let Some(root) = private_runtime(TEST, false) else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("shutdown-error"),
        boot_id: daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("shutdown-error"),
    };
    let paths = daemon::RuntimePaths::discover().unwrap();
    let _lease = daemon::HostLease::acquire(&paths, &proof).unwrap();
    let id = TerminalId::from_uuid(Uuid::from_u128(1));
    let socket = root.join(format!("cagents-codex-{id}/control.sock"));
    let source = chat::Session {
        id,
        launch: chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                working_directory: root.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
        owned_codex_listener: Some(chat::OwnedCodexListener {
            socket: socket.clone(),
            allocator: proof.clone(),
        }),
    };
    // Genuine execed helper and owned root; this is not a Codex conversation fixture.
    let holder = chat::native_holder::spawn(
        ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            program: "/bin/sleep".into(),
            arguments: vec!["60".into()],
            working_directory: root.clone(),
            environment: Default::default(),
        },
        source.clone(),
        chat::native_holder::ProjectLimits::Nothing,
    )
    .unwrap();
    // Finish the private ledger's first schema commit before the holder's
    // bounded Release. The test exercises refusal isolation and a repaired close.
    chat::native_holder::fixture_initialize_close_receipts().unwrap();
    let directory = registry::directory(Kind::Native).unwrap();
    let evidence = registry::evidence(&registry::socket(&directory, id), Kind::Native)
        .unwrap()
        .unwrap();
    let failed_pin = ProcessPin::capture(evidence.root.clone());
    assert!(failed_pin.live());
    let receipt = directory.join(format!(
        "{id}-{}-{}.closed",
        evidence.holder.pid, evidence.holder.start
    ));
    let failed = quiet_chat(&root);
    failed.close().unwrap();
    struct Cleanup {
        handle: Handle,
        receipt: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.receipt);
            let _ = self.handle.close();
        }
    }
    let cleanup = Cleanup {
        handle: failed.clone(),
        receipt: receipt.clone(),
    };
    let mut invalid = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&receipt)
        .unwrap();
    invalid.write_all(b"invalid cleanup receipt").unwrap();
    drop(invalid);
    failed.fixture_retained_native_holder(holder, "Native teardown remains unconfirmed".into());
    let healthy = quiet_chat(&root);
    let mut healthy_source = source.clone();
    healthy_source.id = TerminalId::from_uuid(Uuid::from_u128(2));
    healthy_source.launch.recipe.program = "/bin/cat".into();
    healthy_source.launch.recipe.arguments.clear();
    healthy_source.owned_codex_listener = None;
    let session = terminal(&root);
    let pty = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid: i32 = loop {
        if let Ok(text) = fs::read_to_string(root.join("root-pid"))
            && let Ok(pid) = text.parse()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "healthy PTY did not start");
        thread::sleep(Duration::from_millis(5));
    };
    let pty_pin = ProcessPin::capture(Process::read(pid).unwrap());
    assert_eq!(fs::read_link(format!("/proc/{pid}/cwd")).unwrap(), root);
    let mut state = HostState::new(proof);
    state.register_client(1);
    state.finish_spawn(1, session, pty.clone(), true).unwrap();
    state.chats.insert(id, record(source, failed.clone()));
    state
        .chats
        .insert(healthy_source.id, record(healthy_source, healthy.clone()));
    let (handles, _) = state.graceful_shutdown();
    let host: SharedHost = Arc::new(state::HostLock::new(state));
    let error = finish_chat_shutdown(&host).unwrap_err();
    assert!(
        error.contains(&format!("Provider {id} shutdown was not confirmed")),
        "{error}"
    );
    assert!(!failed.is_completed());
    assert!(
        failed_pin.live(),
        "refused cleanup must retain the original owner"
    );
    assert!(
        healthy.is_completed(),
        "later healthy provider must still close"
    );
    // Same terminal request-all/wait-all order as the actual run tail, after Err.
    for handle in &handles {
        handle.request_shutdown();
    }
    for handle in handles {
        handle.shutdown().unwrap();
    }
    assert!(pty.is_completed());
    pty_pin.assert_reaped();
    assert!(
        failed_pin.live(),
        "healthy teardown must not release failed custody"
    );
    fs::remove_file(&receipt).unwrap();
    failed.close().unwrap();
    assert!(failed.is_completed());
    failed_pin.assert_reaped();
    drop(cleanup);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn ordinary_shutdown_commits_final_outcomes_and_retires_completed_retained_actor() {
    ordinary_retained_shutdown(
        "host::provider_shutdown_tests::ordinary_shutdown_commits_final_outcomes_and_retires_completed_retained_actor",
        FinalCommit::Healthy,
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn ordinary_shutdown_retains_uncommitted_actor_and_still_closes_healthy_owners() {
    ordinary_retained_shutdown(
        "host::provider_shutdown_tests::ordinary_shutdown_retains_uncommitted_actor_and_still_closes_healthy_owners",
        FinalCommit::RetriedInPlace,
    );
}

/// The daemon exits between closing the provider and retiring its helper, as
/// when a final commit or attention wait outlasts it. The next daemon must
/// finish that exit before any client connects, not adopt the closed helper
/// as a live conversation that blocks its own resume.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn next_daemon_finishes_an_exit_interrupted_between_close_and_retirement() {
    ordinary_retained_shutdown(
        "host::provider_shutdown_tests::next_daemon_finishes_an_exit_interrupted_between_close_and_retirement",
        FinalCommit::LeftToNextDaemon,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FinalCommit {
    Healthy,
    /// The final Store commit fails once; the same daemon retries it.
    RetriedInPlace,
    /// The final Store commit fails and that daemon exits with it unfinished.
    LeftToNextDaemon,
}

fn ordinary_retained_shutdown(test: &str, final_commit: FinalCommit) {
    let fail_commit = final_commit != FinalCommit::Healthy;
    use crate::{agent::Provider, model::ProjectKind, workspace_model::ModelEdit};

    let Some(root) = private_runtime(test, true) else {
        return;
    };
    // The actual same-head cagentsd helper execs this private SDK carrier. It
    // finishes one genuine protocol turn and exits before ordinary shutdown.
    // The gate puts final outcomes after graceful_shutdown stops new broker
    // work. An already admitted drain may finish, so success checks the actual
    // journal clock rather than assuming a pending page cannot be consumed.
    for name in ["bin", "project", "home/.claude"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let provider = root.join("bin/claude");
    fs::write(
        &provider,
        r#"#!/usr/bin/python3
import json, os, pathlib, sys, time
root = pathlib.Path(__file__).resolve().parent.parent
(root / 'provider-pid').write_text(str(os.getpid()))
session = next((v.split('=', 1)[1] for v in sys.argv[1:] if v.startswith('--session-id=')), 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa')
def send(value): print(json.dumps(value), flush=True)
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get('type') == 'control_request':
        send({'type':'control_response', 'response':{'subtype':'success', 'request_id':frame['request_id'], 'response':{}}})
    elif frame.get('type') == 'user':
        (root / 'provider-received').write_text('received')
        deadline = time.monotonic() + 15
        while not (root / 'release-final').exists():
            if time.monotonic() >= deadline: raise RuntimeError('final-outcome gate timed out')
            time.sleep(0.01)
        received = frame['uuid']
        send({'type':'user', 'uuid':received, 'session_id':session, 'message':{'role':'user', 'content':[{'type':'text', 'text':'One final ordinary shutdown turn'}]}})
        send({'type':'assistant', 'uuid':'final-answer', 'session_id':session, 'message':{'role':'assistant', 'content':[{'type':'text', 'text':'Final ordinary shutdown answer'}]}})
        send({'type':'result', 'uuid':'final-result', 'subtype':'success', 'is_error':False, 'session_id':session})
        (root / 'provider-done').write_text('done')
        break
"#,
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("ordinary-retained-shutdown"),
        boot_id: daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("ordinary-retained-shutdown"),
    };
    let paths = daemon::RuntimePaths::discover().unwrap();
    let lease = daemon::HostLease::acquire(&paths, &proof).unwrap();
    let registry_path = root.join("registry.sqlite3");
    let mut registry = model::Registry::at(&registry_path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Ordinary retained shutdown".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let mut state = HostState::new(proof.clone());
    state.install_model(registry);
    let host = Arc::new(state::HostLock::new(state));
    let notifications =
        notifications::Broker::start(&host, crate::notifications::Application::Cagents).unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let source = chat::fresh_session(
        Provider::Claude,
        TerminalId::from_uuid(Uuid::from_u128(1)),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = source.id;
    super::chat::start_execution(
        &host,
        0,
        source,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    // Cleanup retries the same semantic path after removing only the injected
    // private Store fault. The external guardian still owns failure-family
    // settlement; this never treats a pidfd kill as a successful retirement.
    struct Cleanup {
        host: Option<SharedHost>,
        root: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::write(self.root.join("release-final"), b"release");
            if let Ok(db) = rusqlite::Connection::open(self.root.join("registry.sqlite3")) {
                let _ = db.execute_batch("DROP TRIGGER IF EXISTS fail_shutdown_commit;");
            }
            if let Some(host) = &self.host {
                let _ = finish_chat_shutdown(host);
            }
        }
    }
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().expect("real retained actor");
    let helper_pin = ProcessPin::capture(identity.record.holder.clone());
    let provider_pin = ProcessPin::capture(identity.record.root.clone());
    let mut cleanup = Cleanup {
        host: Some(host.clone()),
        root: root.clone(),
    };
    assert!(helper_pin.live() && provider_pin.live());
    let wait = |condition: &mut dyn FnMut() -> bool, reason: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "{reason}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut || handle.update_activity().1, "SDK did not initialize");
    assert_eq!(
        fs::read_to_string(root.join("provider-pid"))
            .unwrap()
            .parse::<i32>()
            .unwrap(),
        identity.record.root.pid
    );
    handle
        .command(chat::Command::Prompt {
            text: "One final ordinary shutdown turn".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        &mut || root.join("provider-received").exists(),
        "SDK did not consume the prompt",
    );
    let healthy = quiet_chat(&root);
    let mut healthy_source = host.lock().unwrap().chats[&id].session();
    healthy_source.id = TerminalId::from_uuid(Uuid::from_u128(2));
    assert!(
        id < healthy_source.id,
        "healthy owner must follow the refused owner"
    );
    healthy_source.launch.provider = Provider::Omp;
    healthy_source.launch.recipe.program = "/bin/cat".into();
    healthy_source.launch.recipe.arguments.clear();
    healthy_source.launch.session_id = None;
    healthy_source.native_continuity = Default::default();
    {
        let mut state = host.lock().unwrap();
        state
            .chats
            .insert(healthy_source.id, record(healthy_source, healthy.clone()));
        state.graceful_shutdown();
    }
    let registry = agent_execution::registry(&host).unwrap();
    let committed_before = registry
        .lock()
        .unwrap()
        .native_actor_committed_through(identity.instance, &identity.record)
        .unwrap();
    let fault = rusqlite::Connection::open(&registry_path).unwrap();
    if fail_commit {
        fault.execute_batch("CREATE TRIGGER fail_shutdown_commit BEFORE INSERT ON native_actor_cursors BEGIN SELECT RAISE(ABORT, 'fixture final Store failure'); END;").unwrap();
    }
    fs::write(root.join("release-final"), b"release").unwrap();
    wait(
        &mut || {
            root.join("provider-done").exists()
                && handle
                    .retained_outcome_clock_until(Instant::now() + Duration::from_secs(2))
                    .is_ok_and(|(_, latest)| latest > committed_before)
                && !provider_pin.live()
                && !identity.record.root.is_current()
        },
        "completed SDK did not journal its real final outcomes",
    );
    provider_pin.assert_reaped();
    let (_, final_sequence) = handle
        .retained_outcome_clock_until(Instant::now() + Duration::from_secs(2))
        .unwrap();
    assert!(final_sequence > committed_before);
    if fail_commit {
        let pending = handle.uncommitted_outcomes().unwrap();
        assert!(pending.iter().any(|entry| matches!(
            &entry.update,
            chat::runtime::Update::Attention(_) | chat::runtime::Update::AttentionContext { .. }
        )));
        let error = finish_chat_shutdown(&host).unwrap_err();
        assert!(error.contains("fixture final Store failure"), "{error}");
        assert!(helper_pin.live(), "failed commit must retain the helper");
        assert!(healthy.is_completed(), "healthy owner was skipped");
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .native_actor_committed_through(identity.instance, &identity.record)
                .unwrap(),
            committed_before
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .native_actor_retirement(identity.instance)
                .unwrap()
                .is_none()
        );
        assert!(!handle.uncommitted_outcomes().unwrap().is_empty());
        fault
            .execute_batch("DROP TRIGGER fail_shutdown_commit;")
            .unwrap();
    }
    if final_commit == FinalCommit::LeftToNextDaemon {
        // The pane keeps the descriptor it last saw.
        let saved = host.lock().unwrap().chats[&id].session();
        // That daemon exits now, with its provider closed and helper unretired.
        let old_host = Arc::downgrade(&host);
        let old_proxy_alive = handle.resource_lifetime();
        cleanup.host = None;
        drop((handle, healthy, notifications, registry, host, lease));
        wait(
            &mut || old_host.strong_count() == 0 && !old_proxy_alive(),
            "the exiting daemon did not detach from its helper",
        );
        assert!(
            helper_pin.live(),
            "an unfinished exit must retain the helper"
        );
        let next = HostSessionProof {
            host_session_id: HostSessionId::new("next-daemon"),
            boot_id: proof.boot_id.clone(),
            host_incarnation: HostIncarnation::new("next-daemon"),
        };
        let _next_lease = daemon::HostLease::acquire(&paths, &next).unwrap();
        let mut state = HostState::new(next);
        state.enable_holder_recovery();
        state.install_model(model::Registry::at(&registry_path).unwrap());
        let successor = Arc::new(state::HostLock::new(state));
        let notifications =
            notifications::Broker::start(&successor, crate::notifications::Application::Cagents)
                .unwrap();
        successor
            .services()
            .set_notifications(Some(notifications.handle()));
        cleanup.host = Some(successor.clone());
        // The reconciliation a daemon runs before its listener admits a client.
        super::chat::retained_actor::reconcile_previous_boot_history(&successor).unwrap();
        super::chat::restore_orphaned_native(&successor, &[]).unwrap();
        super::chat::retained_actor::reconcile_retired_actors(&successor).unwrap();
        assert!(
            successor.lock().unwrap().chats.is_empty(),
            "a closed helper must not be adopted as a live conversation"
        );
        let registry = agent_execution::registry(&successor).unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .native_actor_committed_through(identity.instance, &identity.record)
                .unwrap()
                >= final_sequence,
            "the next daemon must commit the final outcomes the exit left"
        );
        let retired = registry
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .expect("the next daemon must durably retire the exact actor");
        assert_eq!(retired.owner(), &identity.record);
        let confirmed = retired
            .confirmed_session()
            .expect("retirement names the conversation")
            .to_owned();
        wait(
            &mut || !helper_pin.live() && !identity.record.holder.is_current(),
            "the finished helper did not exit",
        );
        helper_pin.assert_reaped();
        // The pane reopens its saved conversation instead of waiting on an
        // owner that will never answer.
        let crate::terminal_ipc::ServerResponse::ChatResumePrepared { session } =
            super::chat::process(
                &successor,
                0,
                crate::terminal_ipc::ClientRequest::ChatPrepareResume {
                    source: saved.clone(),
                },
            )
            .unwrap()
        else {
            panic!("expected a prepared resume");
        };
        assert_ne!(session.id, saved.id, "a resume starts a successor");
        assert_eq!(
            session.launch.session_id.as_deref(),
            Some(confirmed.as_str())
        );
        assert!(session.proof.is_none());
        drop(cleanup);
        return;
    }
    finish_chat_shutdown(&host).unwrap();
    assert!(healthy.is_completed());
    let registry = registry.lock().unwrap();
    assert!(
        registry
            .native_actor_committed_through(identity.instance, &identity.record)
            .unwrap()
            >= final_sequence
    );
    let retired = registry
        .native_actor_retirement(identity.instance)
        .unwrap()
        .expect("durable exact semantic retirement");
    assert_eq!(retired.actor(), identity.instance);
    assert_eq!(retired.owner(), &identity.record);
    assert_eq!(retired.source().id, id);
    assert!(retired.confirmed_session().is_some());
    drop(registry);
    wait(
        &mut || !helper_pin.live() && !identity.record.holder.is_current(),
        "semantically retired helper did not exit and reap",
    );
    helper_pin.assert_reaped();
    let directory = registry::directory(Kind::Native).unwrap();
    assert!(
        registry::discover(&directory, &proof.boot_id, Kind::Native)
            .unwrap()
            .is_empty()
    );
    drop(cleanup);
}

/// An ordinary daemon stop ends a managed agent's provider and its turn but
/// keeps the agent, its pane and its channel, so the next daemon reopens the
/// card in place instead of tombstoning it. Uses a ReconnectOnly provider (the
/// Codex-style card that a stop used to close); no private runtime is needed.
#[test]
fn ordinary_shutdown_keeps_managed_agents_with_their_panes_and_channels() {
    use crate::{
        agent_execution::{
            Destination, HostedSession, Origin, Spec, State, Submit, Surface, Target, Update,
        },
        model::{CardId, CardKind, ProjectKind},
        workspace_model::{ModelEdit, views::Scope},
    };
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    let mut registry = model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Stop fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: crate::agent::Provider::Codex,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Mid-turn when the daemon stops".into(),
                idempotency_key: "ordinary-stop".into(),
            },
            1,
        )
        .unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("ordinary-stop"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: HostIncarnation::new("ordinary-stop"),
    };
    let session = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: repository.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(Uuid::new_v4().to_string()),
            draft_model: None,
        },
        native_continuity: Default::default(),
        owned_codex_listener: None,
        proof: Some(proof.clone()),
        terminal: None,
    };
    let source = HostedSession::Chat(session.clone());
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    registry.register_agent_authority(&source).unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            2,
        )
        .unwrap();
    let channel = accepted.agent.channel().unwrap();
    let scope = Scope::Channel(channel);
    let pane = crate::workspace_model::views::Pane {
        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
        title: "Codex".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind: CardKind::Chat(session.clone()),
        scope: None,
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let mut state = HostState::new(proof);
    state.install_model(registry);
    let handle = quiet_chat(&repository);
    state
        .chats
        .insert(session.id, record(session.clone(), handle.clone()));
    let host = Arc::new(state::HostLock::new(state));

    finish_chat_shutdown(&host).unwrap();

    assert!(handle.is_completed(), "the provider itself still stops");
    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    let agent = registry.agent(accepted.agent.id).unwrap();
    assert!(!agent.closed, "a daemon stop must not close the agent");
    assert_eq!(agent.session, Some(source));
    assert!(registry.retained_agent_authority(session.id).is_err());
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        State::Cancelled
    );
    let model = registry.model().unwrap();
    assert!(model.channel(channel).is_some(), "the channel stays");
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    assert_eq!(view.panes, vec![pane.clone()], "the pane stays in place");
    assert!(view.retired.is_empty());
    drop(registry);

    // Resuming the conversation records its successor in the stopped
    // session's lineage; once that successor runs, it takes the agent over.
    let proof = host.lock().unwrap().proof().clone();
    let successor = chat::Session {
        id: TerminalId::new(),
        proof: Some(proof),
        ..session.clone()
    };
    let unrelated = chat::Session {
        id: TerminalId::new(),
        ..successor.clone()
    };
    let registry = agent_execution::registry(&host).unwrap();
    drop(
        registry
            .lock()
            .unwrap()
            .succeed(successor.id, session.id, None, |_| false)
            .unwrap(),
    );
    publish_restart_fixture(&host, &unrelated);
    assert!(
        !agent_execution::follow_restart(&host, &unrelated),
        "a session outside the lineage adopts nothing"
    );
    publish_restart_fixture(&host, &successor);
    assert!(agent_execution::follow_restart(&host, &successor));
    let registry = registry.lock().unwrap();
    let agent = registry.agent(accepted.agent.id).unwrap();
    assert!(!agent.closed);
    assert_eq!(agent.session, Some(HostedSession::Chat(successor.clone())));
    assert!(registry.agent_for_session(session.id).unwrap().is_none());
    let model = registry.model().unwrap();
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    assert_eq!(
        view.panes,
        vec![crate::workspace_model::views::Pane {
            kind: CardKind::Chat(successor.clone()),
            ..pane
        }],
        "the pane follows the agent to its successor"
    );
    drop(registry);
    let registry = agent_execution::registry(&host).unwrap();

    // A successor given no work is only a reopening its card may give up:
    // ending it leaves the agent stopped, for the next resume to take over.
    let actor = host.lock().unwrap().remove_chat(successor.id).unwrap();
    actor.handle().close().unwrap();
    agent_execution::retired(&host, &successor).unwrap();
    let agent = registry.lock().unwrap().agent(accepted.agent.id).unwrap();
    assert!(!agent.closed, "giving up a reopening keeps the agent");
    let again = chat::Session {
        id: TerminalId::new(),
        ..successor.clone()
    };
    drop(
        registry
            .lock()
            .unwrap()
            .succeed(again.id, successor.id, None, |_| false)
            .unwrap(),
    );
    publish_restart_fixture(&host, &again);
    assert!(agent_execution::follow_restart(&host, &again));

    // Once given work, ending it ends the agent's process and the agent.
    let handle = host.lock().unwrap().chats[&again.id].handle();
    agent_execution::begin_work(&host, again.id, &handle).finish(true);
    let actor = host.lock().unwrap().remove_chat(again.id).unwrap();
    actor.handle().close().unwrap();
    agent_execution::retired(&host, &again).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
}

/// A managed Codex chat bound to its agent and shown in its channel pane, as
/// a previous boot left it: its prompt settled, its process gone.
fn reopenable_codex_agent(
    directory: &Path,
) -> (
    model::Registry,
    crate::agent_execution::Agent,
    chat::Session,
    crate::workspace_model::views::Pane,
) {
    reopenable_agent(
        directory,
        crate::agent::Provider::Codex,
        chat::NativeContinuity::ReconnectOnly,
    )
}

/// An open `provider` agent whose run an unclean restart interrupted, bound
/// to a chat the first boot's daemon ran with `continuity`, and shown in its
/// channel's pane.
fn reopenable_agent(
    directory: &Path,
    provider: crate::agent::Provider,
    continuity: chat::NativeContinuity,
) -> (
    model::Registry,
    crate::agent_execution::Agent,
    chat::Session,
    crate::workspace_model::views::Pane,
) {
    use crate::{
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        model::{CardId, CardKind, ProjectKind},
        workspace_model::{ModelEdit, views::Scope},
    };
    let repository = directory.canonicalize().unwrap();
    let mut registry = model::Registry::at(&directory.join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Reopen fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Find the flaky login test".into(),
                idempotency_key: "reopen-in-place".into(),
            },
            1,
        )
        .unwrap();
    let session = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider,
            recipe: LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: repository,
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(Uuid::new_v4().to_string()),
            draft_model: None,
        },
        native_continuity: continuity,
        owned_codex_listener: None,
        proof: Some(boot_proof("first")),
        terminal: None,
    };
    let source = HostedSession::Chat(session.clone());
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    registry.register_agent_authority(&source).unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            crate::agent_execution::Update::Started {
                provider_key: "turn".into(),
            },
            2,
        )
        .unwrap();
    // The next daemon finds no proof of the turn's outcome.
    registry.interrupt_unproven_agent_runs(3).unwrap();
    let pane = crate::workspace_model::views::Pane {
        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
        title: "Codex".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind: CardKind::Chat(session.clone()),
        scope: None,
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let agent = registry.agent(accepted.agent.id).unwrap();
    (registry, agent, session, pane)
}

fn boot_proof(boot: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(format!("{boot}-daemon")),
        boot_id: crate::model::BootId::new(boot),
        host_incarnation: HostIncarnation::new(format!("{boot}-incarnation")),
    }
}

/// Whether the window may open the view showing `agent`'s pane: a managed
/// pane that disagrees with its agent blocks its whole view.
fn pane_opens(registry: &model::Registry, agent: crate::model::AgentId) -> bool {
    let model = registry.model().unwrap();
    let agent = registry.agent(agent).unwrap();
    let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
    let pane = model
        .views
        .iter()
        .flat_map(|view| &view.panes)
        .find(|pane| pane.id == id)
        .unwrap();
    crate::workspace_model::views::ManagedDisplayIndex::new(&model).permits_projection(&agent, pane)
}

/// After an unclean restart a Codex chat reopens under its own chat ID with
/// the new daemon's proof. Its agent must follow, or the pane the window then
/// saves disagrees with the agent and blocks the channel at the next start.
#[test]
fn a_chat_reopened_in_place_after_a_reboot_keeps_its_agent_and_pane() {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let directory = tempfile::tempdir().unwrap();
    let (mut registry, agent, session, pane) = reopenable_codex_agent(directory.path());
    let same_boot = chat::Session {
        proof: Some(HostSessionProof {
            host_session_id: HostSessionId::new("first-daemon-again"),
            ..boot_proof("first")
        }),
        ..session.clone()
    };
    assert!(
        registry
            .adopt_successor(&session, &same_boot, None)
            .is_err(),
        "within one boot the process it replaces may still be running"
    );

    let current = boot_proof("second");
    let mut state = HostState::new(current.clone());
    state.install_model(registry);
    let host = Arc::new(state::HostLock::new(state));
    let reopened = chat::Session {
        proof: Some(current),
        ..session.clone()
    };
    publish_restart_fixture(&host, &reopened);
    assert!(agent_execution::follow_restart(&host, &reopened));

    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    let adopted = registry.agent(agent.id).unwrap();
    assert!(!adopted.closed);
    assert_eq!(adopted.session, Some(HostedSession::Chat(reopened.clone())));
    assert!(
        registry.retained_agent_authority(session.id).is_err(),
        "the earlier boot's authority is gone"
    );
    let model = registry.model().unwrap();
    let shown = model
        .views
        .iter()
        .flat_map(|view| &view.panes)
        .find(|candidate| candidate.id == pane.id)
        .unwrap();
    assert_eq!(shown.kind, CardKind::Chat(reopened.clone()));
    assert!(pane_opens(&registry, agent.id));
    drop(registry);
    assert!(
        !agent_execution::follow_restart(&host, &reopened),
        "adopting the running process again changes nothing"
    );
}

/// A pane already saved with an in-place reopen its agent never adopted
/// blocks its channel, so the reopen that would adopt it never happens. The
/// next boot's startup lets the agent follow the pane once neither process
/// can still run.
#[test]
fn startup_lets_an_agent_follow_its_pane_reopened_in_an_earlier_boot() {
    use crate::{
        agent_execution::HostedSession,
        model::CardKind,
        workspace_model::{
            ModelEdit,
            views::{Change, Scope},
        },
    };
    let directory = tempfile::tempdir().unwrap();
    let (mut registry, agent, session, pane) = reopenable_codex_agent(directory.path());
    let reopened = chat::Session {
        proof: Some(boot_proof("second")),
        ..session.clone()
    };
    let scope = Scope::Channel(agent.channel().unwrap());
    let revision = registry
        .model()
        .unwrap()
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .revision;
    // The window saves the reopened process into the pane, as builds without
    // in-place adoption did.
    registry
        .apply(&ModelEdit::ChangeView {
            scope,
            expected_revision: revision,
            operation: Uuid::new_v4(),
            change: Change::Update {
                before: pane.clone(),
                pane: crate::workspace_model::views::Pane {
                    kind: CardKind::Chat(reopened.clone()),
                    ..pane.clone()
                },
            },
        })
        .unwrap();
    assert!(!pane_opens(&registry, agent.id), "the diverged pane blocks");

    assert_eq!(
        registry
            .adopt_reopened_panes(&crate::model::BootId::new("second"))
            .unwrap(),
        0,
        "the reopened process may still run in its own boot"
    );
    assert!(!pane_opens(&registry, agent.id));

    assert_eq!(
        registry
            .adopt_reopened_panes(&crate::model::BootId::new("third"))
            .unwrap(),
        1
    );
    let adopted = registry.agent(agent.id).unwrap();
    assert_eq!(adopted.session, Some(HostedSession::Chat(reopened)));
    assert!(registry.retained_agent_authority(session.id).is_err());
    assert!(pane_opens(&registry, agent.id), "the channel opens again");
    assert_eq!(
        registry
            .adopt_reopened_panes(&crate::model::BootId::new("third"))
            .unwrap(),
        0
    );
}

/// A daemon that stops cleanly records that the agent's process ended, so a
/// later daemon in the same boot may reopen the chat in place and keep the
/// agent. Without that record the earlier process may still be running.
#[test]
fn a_chat_reopened_in_place_after_a_recorded_stop_keeps_its_agent() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (registry, agent, session, _) = reopenable_codex_agent(directory.path());
    let first = session.proof.clone().unwrap();
    let mut state = HostState::new(first.clone());
    state.install_model(registry);
    let handle = quiet_chat(&directory.path().canonicalize().unwrap());
    state
        .chats
        .insert(session.id, record(session.clone(), handle.clone()));
    let host = Arc::new(state::HostLock::new(state));
    let restarted = HostSessionProof {
        host_session_id: HostSessionId::new("first-daemon-again"),
        ..first
    };
    let reopened = chat::Session {
        proof: Some(restarted.clone()),
        ..session.clone()
    };
    assert!(
        agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .adopt_successor(&session, &reopened, None)
            .is_err(),
        "nothing yet proves the running process ended"
    );

    finish_chat_shutdown(&host).unwrap();
    assert!(handle.is_completed());
    drop(host);
    let registry = model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let mut state = HostState::new(restarted);
    state.install_model(registry);
    let host = Arc::new(state::HostLock::new(state));
    publish_restart_fixture(&host, &reopened);
    assert!(agent_execution::follow_restart(&host, &reopened));
    let registry = agent_execution::registry(&host).unwrap();
    assert_eq!(
        registry.lock().unwrap().agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(reopened))
    );
}

/// A provider the daemon ran itself, as Antigravity's is, was connected only
/// through that daemon. After the daemon is lost uncleanly within one boot,
/// nothing recorded its stop, yet nothing can give it work either: the chat
/// reopened in place by the next daemon takes the agent over, and the earlier
/// process's authority is revoked rather than left to it.
#[test]
fn a_chat_reopened_in_place_after_its_daemon_was_lost_keeps_its_agent() {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let directory = tempfile::tempdir().unwrap();
    let (registry, agent, session, pane) = reopenable_agent(
        directory.path(),
        crate::agent::Provider::Antigravity,
        chat::NativeContinuity::ReconnectOnly,
    );
    let restarted = HostSessionProof {
        host_session_id: HostSessionId::new("first-daemon-again"),
        host_incarnation: HostIncarnation::new("first-incarnation-again"),
        ..boot_proof("first")
    };
    let mut state = HostState::new(restarted.clone());
    state.install_model(registry);
    let host = Arc::new(state::HostLock::new(state));
    let reopened = chat::Session {
        proof: Some(restarted),
        ..session.clone()
    };
    publish_restart_fixture(&host, &reopened);
    assert!(agent_execution::follow_restart(&host, &reopened));

    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    let adopted = registry.agent(agent.id).unwrap();
    assert!(!adopted.closed);
    assert_eq!(adopted.session, Some(HostedSession::Chat(reopened.clone())));
    assert!(
        registry.retained_agent_authority(session.id).is_err(),
        "the lost daemon's provider keeps no authority"
    );
    let shown = registry
        .model()
        .unwrap()
        .views
        .into_iter()
        .flat_map(|view| view.panes)
        .find(|candidate| candidate.id == pane.id)
        .unwrap();
    assert_eq!(shown.kind, CardKind::Chat(reopened));
    assert!(pane_opens(&registry, agent.id));
}

#[test]
fn resolving_an_exact_chat_its_lost_daemon_ran_only_reports_the_missing_owner() {
    use crate::{
        agent::Provider,
        agent_execution::HostedSession,
        terminal_ipc::{ClientRequest, ProtocolErrorCode},
    };
    for provider in [Provider::Antigravity, Provider::Muse, Provider::Omp] {
        let directory = tempfile::tempdir().unwrap();
        let (registry, agent, session, _) = reopenable_agent(
            directory.path(),
            provider,
            chat::NativeContinuity::ReconnectOnly,
        );
        let mut state = HostState::new(boot_proof("second"));
        state.install_model(registry);
        state.register_client(17);
        let host = Arc::new(state::HostLock::new(state));
        let resolve = |source| {
            super::client::process_request(&host, 17, ClientRequest::ResolveUpgradeChat { source })
                .unwrap_err()
        };
        let missing = resolve(session.clone());
        assert_eq!(missing.code, ProtocolErrorCode::TerminalNotFound);
        assert!(missing.retryable, "older windows see a retryable refusal");

        let mut other_thread = session.clone();
        other_thread.launch.session_id = Some(Uuid::new_v4().to_string());
        assert_eq!(
            resolve(other_thread).code,
            ProtocolErrorCode::TerminalUnavailable
        );
        assert!(host.lock().unwrap().chats.is_empty());
        let registry = agent_execution::registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        assert_eq!(
            registry.agent(agent.id).unwrap().session,
            Some(HostedSession::Chat(session))
        );
        assert!(!registry.agent_process_ended(agent.id).unwrap());
    }
}

#[test]
fn an_exact_prior_chat_descriptor_can_attach_only_after_the_agent_follows() {
    use crate::{
        agent::Provider,
        terminal_ipc::{ClientRequest, ServerResponse},
    };
    let directory = tempfile::tempdir().unwrap();
    let (host, _, session, reopened, handle) = restarted_beside_its_agent(
        directory.path(),
        Provider::Antigravity,
        chat::NativeContinuity::ReconnectOnly,
        false,
    );
    let resolve = |client, source| {
        super::client::process_request(&host, client, ClientRequest::ResolveUpgradeChat { source })
    };
    for client in [17, 18] {
        host.lock().unwrap().register_client(client);
        assert!(resolve(client, session.clone()).is_err());
    }
    assert!(agent_execution::follow_restart(&host, &reopened));
    for client in [17, 18] {
        let (response, _, _) = resolve(client, session.clone()).unwrap();
        let ServerResponse::UpgradeChatResolved { session: resolved } = response else {
            panic!("unexpected resolve response: {response:?}");
        };
        assert_eq!(resolved, reopened);
        let (response, _, _) = super::client::process_request(
            &host,
            client,
            ClientRequest::ChatAttach { session: resolved },
        )
        .unwrap();
        assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    }
    let mut other_thread = session;
    other_thread.launch.session_id = Some(Uuid::new_v4().to_string());
    assert!(resolve(17, other_thread).is_err());
    assert_eq!(host.lock().unwrap().chats.len(), 1);
    handle.close().unwrap();
}

/// A retained provider outlives the daemon that started it, so a chat
/// reopened beside it in the same boot does not take its agent over, and
/// nothing records that it stopped.
#[test]
fn a_retained_provider_from_an_earlier_daemon_keeps_its_agent() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (registry, agent, session, _) = reopenable_agent(
        directory.path(),
        crate::agent::Provider::Claude,
        chat::NativeContinuity::RetainedClaudeActor { protocol: 1 },
    );
    let restarted = HostSessionProof {
        host_session_id: HostSessionId::new("first-daemon-again"),
        host_incarnation: HostIncarnation::new("first-incarnation-again"),
        ..boot_proof("first")
    };
    let mut state = HostState::new(restarted.clone());
    state.install_model(registry);
    let host = Arc::new(state::HostLock::new(state));
    let reopened = chat::Session {
        proof: Some(restarted),
        native_continuity: chat::NativeContinuity::ReconnectOnly,
        ..session.clone()
    };
    publish_restart_fixture(&host, &reopened);
    assert!(!agent_execution::follow_restart(&host, &reopened));

    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert_eq!(
        registry.agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(session))
    );
    assert!(!registry.agent_process_ended(agent.id).unwrap());
}

/// A `provider` agent's chat restarted in place by the next daemon of the
/// same boot, running beside an agent still bound to the lost daemon's
/// process, with client 17 attached when `attached`.
fn restarted_beside_its_agent(
    directory: &Path,
    provider: crate::agent::Provider,
    continuity: chat::NativeContinuity,
    attached: bool,
) -> (
    SharedHost,
    crate::agent_execution::Agent,
    chat::Session,
    chat::Session,
    Handle,
) {
    let (registry, agent, session, _) = reopenable_agent(directory, provider, continuity);
    let restarted = HostSessionProof {
        host_session_id: HostSessionId::new("first-daemon-again"),
        host_incarnation: HostIncarnation::new("first-incarnation-again"),
        ..boot_proof("first")
    };
    let reopened = chat::Session {
        proof: Some(restarted.clone()),
        native_continuity: chat::NativeContinuity::ReconnectOnly,
        ..session.clone()
    };
    let mut state = HostState::new(restarted);
    state.install_model(registry);
    let handle = quiet_chat_transport(
        &directory.canonicalize().unwrap(),
        TransportSpec::JsonLines,
        reopened.launch.session_id.clone(),
    );
    let running = record(reopened.clone(), handle.clone());
    if attached {
        running.stream().subscribers.insert(17, false);
    }
    state.chats.insert(reopened.id, running);
    (
        Arc::new(state::HostLock::new(state)),
        agent,
        session,
        reopened,
        handle,
    )
}

fn send_from_window(
    host: &SharedHost,
    chat: TerminalId,
) -> Result<crate::terminal_ipc::ServerResponse, crate::terminal_ipc::ProtocolError> {
    agent_execution::interactive(
        host,
        17,
        crate::terminal_ipc::ClientRequest::ChatCommand {
            chat_id: chat,
            command: chat::Command::Prompt {
                text: "Carry on".into(),
                mode: chat::PromptMode::Send,
                attachments: Vec::new(),
            },
        },
        |_| Ok(crate::terminal_ipc::ServerResponse::Accepted),
    )
}

/// A restarted chat whose agent did not follow it when it started, as when
/// that adoption was refused for the moment, gets the agent at the window's
/// next send instead of refusing it.
#[test]
fn a_send_to_a_restarted_chat_lets_its_agent_follow() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (host, agent, _, reopened, handle) = restarted_beside_its_agent(
        directory.path(),
        crate::agent::Provider::Antigravity,
        chat::NativeContinuity::ReconnectOnly,
        true,
    );
    send_from_window(&host, reopened.id).unwrap();
    let registry = agent_execution::registry(&host).unwrap();
    assert!(
        host.lock()
            .unwrap()
            .idle_adoptions
            .contains_key(&reopened.id)
    );
    assert_eq!(
        registry.lock().unwrap().agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(reopened))
    );
    handle.close().unwrap();
}

#[test]
fn a_restart_closed_before_adoption_keeps_the_previous_binding() {
    use crate::{
        agent_execution::HostedSession,
        terminal_ipc::{ClientRequest, ServerResponse},
    };
    let directory = tempfile::tempdir().unwrap();
    let (host, agent, previous, reopened, handle) = restarted_beside_its_agent(
        directory.path(),
        crate::agent::Provider::Antigravity,
        chat::NativeContinuity::ReconnectOnly,
        true,
    );
    let capture = || {
        agent_execution::RestartAttachment::capture(
            &host.lock().unwrap(),
            &reopened,
            Some(17),
            None,
        )
        .unwrap()
    };
    let reserved = capture();
    // Paired terminal close first reserves the native actor while it is live.
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(reopened.id, reopened.clone());
    assert!(handle.owns_work());
    assert!(!reserved.follow(&host));
    assert!(host.lock().unwrap().clear_chat_reservation(&reopened));

    let restart = capture();
    // Close wins the dispatch gate after the send has captured its candidate.
    let result = super::chat::process(
        &host,
        17,
        ClientRequest::ChatClose {
            chat_id: reopened.id,
        },
    )
    .unwrap();
    assert!(matches!(result, ServerResponse::ChatClosed { .. }));
    assert!(handle.is_completed());
    assert!(!restart.follow(&host));
    let refused = send_from_window(&host, reopened.id).unwrap_err();
    assert_eq!(refused.message, chat::failure::delivery::DETACHED_REQUEST);

    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert_eq!(
        registry.agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(previous))
    );
    assert!(!registry.agent_process_ended(agent.id).unwrap());
    assert!(
        !host
            .lock()
            .unwrap()
            .idle_adoptions
            .contains_key(&reopened.id)
    );
}

#[test]
fn a_read_only_history_reader_does_not_take_over_the_agent() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (registry, agent, source, _) = reopenable_agent(
        directory.path(),
        crate::agent::Provider::Claude,
        chat::NativeContinuity::ReconnectOnly,
    );
    let restarted = HostSessionProof {
        host_session_id: HostSessionId::new("first-daemon-again"),
        host_incarnation: HostIncarnation::new("first-incarnation-again"),
        ..boot_proof("first")
    };
    let reader = chat::Session {
        proof: Some(restarted.clone()),
        ..source.clone()
    };
    let handle = quiet_chat_transport(directory.path(), TransportSpec::History, None);
    assert!(handle.is_read_only_history());
    assert!(!handle.is_completed());
    let mut state = HostState::new(restarted);
    state.install_model(registry);
    let read_only = record(reader.clone(), handle.clone());
    read_only.stream().subscribers.insert(17, false);
    state.chats.insert(reader.id, read_only);
    let host = Arc::new(state::HostLock::new(state));

    // The start callback and a subsequent window request must both leave
    // the binding intact. The history reader is still available for reads.
    assert!(!agent_execution::follow_restart(&host, &reader));
    assert!(send_from_window(&host, reader.id).is_err());
    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert_eq!(
        registry.agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(source))
    );
    assert!(!registry.agent_process_ended(agent.id).unwrap());
    drop(registry);
    handle.close().unwrap();
}

#[test]
fn a_stopped_chat_with_resident_history_can_adopt_a_running_successor() {
    use crate::agent_execution::HostedSession;

    let directory = tempfile::tempdir().unwrap();
    let (mut registry, agent, source, _) = reopenable_codex_agent(directory.path());
    let proof = source.proof.clone().unwrap();
    let successor = chat::Session {
        id: TerminalId::new(),
        ..source.clone()
    };
    drop(
        registry
            .succeed(successor.id, source.id, None, |_| false)
            .unwrap(),
    );
    let mut state = HostState::new(proof);
    state.install_model(registry);
    let reader = quiet_chat_transport(directory.path(), TransportSpec::History, None);
    let read_only = record(source.clone(), reader.clone());
    read_only.stream().subscribers.insert(17, false);
    state.chats.insert(source.id, read_only);
    let host = Arc::new(state::HostLock::new(state));
    publish_restart_fixture(&host, &successor);

    // A reader alone does not supply proof that the earlier provider ended.
    assert!(!agent_execution::follow_restart(&host, &successor));
    agent_execution::stopped(&host, &source).unwrap();
    assert!(agent_execution::follow_restart(&host, &successor));
    let registry = agent_execution::registry(&host).unwrap();
    assert_eq!(
        registry.lock().unwrap().agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(successor.clone()))
    );
    assert!(!reader.is_completed());
    let running = host.lock().unwrap().remove_chat(successor.id).unwrap();
    running.handle().close().unwrap();
    reader.close().unwrap();
}

#[test]
fn work_delivered_before_restart_adoption_retires_the_agent_on_close() {
    for keyed in [false, true] {
        assert_close_after_work_before_adoption(true, keyed);
    }
}

#[test]
fn work_refused_before_restart_adoption_leaves_the_agent_stopped_on_close() {
    for keyed in [false, true] {
        assert_close_after_work_before_adoption(false, keyed);
    }
}

fn assert_close_after_work_before_adoption(accepted: bool, keyed: bool) {
    use crate::{
        agent_execution::HostedSession,
        terminal_ipc::{ClientRequest, ServerResponse},
    };

    struct PromptFixture(bool);
    impl Adapter for PromptFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: chat::Command) -> Result<Step, String> {
            assert!(matches!(command, chat::Command::Prompt { .. }));
            self.0.then(Step::default).ok_or("Prompt refused".into())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let (mut registry, agent, previous, _) = reopenable_codex_agent(directory.path());
    let proof = previous.proof.clone().unwrap();
    let successor = chat::Session {
        id: TerminalId::new(),
        ..previous.clone()
    };
    registry
        .stop_agent_process(&HostedSession::Chat(previous.clone()), 4)
        .unwrap();
    drop(
        registry
            .succeed(successor.id, previous.id, None, |_| false)
            .unwrap(),
    );

    let handle = fixture_chat(
        directory.path(),
        TransportSpec::JsonLines,
        PromptFixture(accepted),
        None,
    );
    let running = record(successor.clone(), handle);
    let client = 17;
    running.stream().subscribers.insert(client, false);
    let mut state = HostState::new(proof);
    state.install_model(registry);
    state.services.set_chat_deliveries(Some(Arc::new(
        chat::runtime::Deliveries::in_memory().unwrap(),
    )));
    state.chats.insert(successor.id, running);
    let host = Arc::new(state::HostLock::new(state));
    let request = |request| super::chat::process(&host, client, request);

    let command = chat::Command::Prompt {
        text: "Carry on".into(),
        mode: chat::PromptMode::Send,
        attachments: Vec::new(),
    };
    let outcome = request(if keyed {
        ClientRequest::ChatDeliver {
            chat_id: successor.id,
            command,
            delivery: Uuid::new_v4(),
        }
    } else {
        ClientRequest::ChatCommand {
            chat_id: successor.id,
            command,
        }
    });
    if accepted {
        assert!(matches!(outcome.unwrap(), ServerResponse::Accepted));
    } else {
        let refusal = outcome.unwrap_err();
        assert_eq!(refusal.message, "Prompt refused");
        // Only a key proves that nothing sent under it was delivered.
        assert_eq!(refusal.code == ProtocolErrorCode::NotAdmitted, keyed);
    }
    let registry = agent_execution::registry(&host).unwrap();
    assert_eq!(
        registry.lock().unwrap().agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(previous))
    );
    assert!(agent_execution::follow_restart(&host, &successor));
    assert!(matches!(
        request(ClientRequest::ChatClose {
            chat_id: successor.id,
        })
        .unwrap(),
        ServerResponse::ChatClosed { .. }
    ));
    let store = registry.lock().unwrap();
    assert_eq!(store.agent(agent.id).unwrap().closed, accepted);
    if !accepted {
        assert!(store.agent_process_ended(agent.id).unwrap());
    }
}

/// Codex can take seconds to say whether its running turn took a message.
/// The window that sent it reads the transcript and stops the turn on the
/// same connection meanwhile, and still hears what became of the message.
#[test]
fn stop_and_the_transcript_pass_a_message_the_provider_has_yet_to_answer() {
    use crate::{
        terminal_ipc::{ClientEnvelope, ClientRequest, ServerResponse, read_frame},
        test_timing::EVENTUALLY,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Its turn outlives every Stop until `closing`, so that each message
    /// below reaches a running turn; the final close then need not wait.
    struct Unanswering {
        closing: Arc<AtomicBool>,
    }
    impl Adapter for Unanswering {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: chat::Command) -> Result<Step, String> {
            use chat::protocol::PromptAcknowledgement::{Pending, Settled};
            let mut events = Vec::new();
            let prompt_acknowledgement = match command {
                chat::Command::Prompt { text, .. } => Some(Pending(text)),
                chat::Command::Interrupt => {
                    if self.closing.load(Ordering::Acquire) {
                        events.push(chat::Event::Status {
                            busy: false,
                            detail: "Interrupted".into(),
                        });
                    }
                    None
                }
                // The provider's answer to the message `model` names.
                chat::Command::SetModel { model, reasoning } => Some(Settled {
                    request: model,
                    result: reasoning.map_or(Ok(()), Err),
                }),
                other => panic!("unexpected command {other:?}"),
            };
            Ok(Step {
                events,
                prompt_acknowledgement,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let (mut registry, _, previous, _) = reopenable_codex_agent(directory.path());
    let proof = previous.proof.clone().unwrap();
    let running = chat::Session {
        id: TerminalId::new(),
        ..previous.clone()
    };
    registry
        .stop_agent_process(
            &crate::agent_execution::HostedSession::Chat(previous.clone()),
            4,
        )
        .unwrap();
    drop(
        registry
            .succeed(running.id, previous.id, None, |_| false)
            .unwrap(),
    );
    let closing = Arc::new(AtomicBool::new(false));
    let handle = fixture_chat(
        directory.path(),
        TransportSpec::JsonLines,
        Unanswering {
            closing: Arc::clone(&closing),
        },
        None,
    );
    let client = 17;
    let hosted = record(running.clone(), handle.clone());
    hosted.stream().subscribers.insert(client, true);
    let mut state = HostState::new(proof.clone());
    state.install_model(registry);
    state.services.set_chat_deliveries(Some(Arc::new(
        chat::runtime::Deliveries::in_memory().unwrap(),
    )));
    state.chats.insert(running.id, hosted);
    let host = Arc::new(state::HostLock::new(state));
    // The agent runs in this chat, so each request takes the agent's turn.
    assert!(agent_execution::follow_restart(&host, &running));

    let (mut window, server) = UnixStream::pair().unwrap();
    window.set_read_timeout(Some(EVENTUALLY)).unwrap();
    let serving = std::thread::spawn({
        let host = Arc::clone(&host);
        move || client::serve_fixture_user(server, client, host)
    });
    let mut reader = window.try_clone().unwrap();
    let mut sent = 0;
    let mut send = |proof: Option<HostSessionProof>, request| {
        sent += 1;
        let envelope = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: sent,
            proof,
            request,
        };
        write_frame(&mut window, &envelope).unwrap();
        sent
    };
    // The next answer to come, whichever request it is for.
    let mut answer = || {
        loop {
            let envelope: ServerEnvelope = read_frame(&mut reader).unwrap().unwrap();
            let Some(id) = envelope.request_id else {
                continue;
            };
            return match envelope.message {
                ServerMessage::Response { response } => (id, Ok(response)),
                ServerMessage::Error(error) => (id, Err(error)),
                other => panic!("unexpected answer {other:?}"),
            };
        }
    };
    let connect = send(
        None,
        ClientRequest::Connect {
            expected_host: None,
            resume: Vec::new(),
        },
    );
    let (id, connected) = answer();
    assert_eq!(id, connect);
    assert!(matches!(connected, Ok(ServerResponse::Connected { .. })));
    let mut send = |request| send(Some(proof.clone()), request);
    let authenticate = send(ClientRequest::Authenticate {
        authority: crate::agent_execution::Authority::default(),
    });
    let (id, authenticated) = answer();
    assert_eq!(id, authenticate);
    assert!(matches!(authenticated, Ok(ServerResponse::Accepted)));

    for (mode, refusal) in [
        (chat::PromptMode::Steer, None),
        (chat::PromptMode::Steer, Some("no active turn")),
        (chat::PromptMode::Queue, Some("the queue is full")),
    ] {
        let message = send(ClientRequest::ChatDeliver {
            chat_id: running.id,
            command: chat::Command::Prompt {
                text: "And the docs".into(),
                mode,
                attachments: Vec::new(),
            },
            delivery: Uuid::new_v4(),
        });
        let read = send(ClientRequest::ChatRead {
            chat_id: running.id,
            after_generation: None,
        });
        let stop = send(ClientRequest::ChatCommand {
            chat_id: running.id,
            command: chat::Command::Interrupt,
        });
        let (id, transcript) = answer();
        assert_eq!(id, read, "the transcript waited for {message}");
        assert!(matches!(
            transcript,
            Ok(ServerResponse::ChatSnapshot {
                snapshot: Some(_),
                ..
            })
        ));
        let (id, stopped) = answer();
        assert_eq!(id, stop, "Stop waited for {message}");
        assert!(matches!(stopped, Ok(ServerResponse::Accepted)));

        handle
            .command(chat::Command::SetModel {
                model: "And the docs".into(),
                reasoning: refusal.map(Into::into),
            })
            .unwrap();
        let (id, outcome) = answer();
        assert_eq!(id, message);
        match refusal {
            None => assert!(matches!(outcome, Ok(ServerResponse::Accepted))),
            Some(refusal) => {
                let error = outcome.unwrap_err();
                assert_eq!(error.code, ProtocolErrorCode::NotAdmitted);
                assert_eq!(error.message, refusal);
            }
        }
    }

    reader.shutdown(std::net::Shutdown::Both).unwrap();
    serving.join().unwrap();
    closing.store(true, Ordering::Release);
    handle.close().unwrap();
}

/// A window that is not attached to the restarted chat neither moves its
/// agent nor sends; it is told to reconnect.
#[test]
fn a_send_from_a_detached_window_moves_nothing() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (host, agent, session, reopened, handle) = restarted_beside_its_agent(
        directory.path(),
        crate::agent::Provider::Antigravity,
        chat::NativeContinuity::ReconnectOnly,
        false,
    );
    let refused = send_from_window(&host, reopened.id).unwrap_err();
    assert_eq!(refused.message, chat::failure::delivery::DETACHED_REQUEST);
    let registry = agent_execution::registry(&host).unwrap();
    assert_eq!(
        registry.lock().unwrap().agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(session))
    );
    handle.close().unwrap();
}

/// When the agent cannot safely follow, because its earlier provider may
/// outlive the lost daemon, the send is refused in words that say so and
/// what to do, and the agent stays where it was.
#[test]
fn a_send_whose_agent_cannot_follow_the_restart_says_so() {
    use crate::agent_execution::HostedSession;
    let directory = tempfile::tempdir().unwrap();
    let (host, agent, session, reopened, handle) = restarted_beside_its_agent(
        directory.path(),
        crate::agent::Provider::Claude,
        chat::NativeContinuity::RetainedClaudeActor { protocol: 1 },
        true,
    );
    let refused = send_from_window(&host, reopened.id).unwrap_err();
    assert_eq!(refused.message, chat::failure::delivery::UNFOLLOWED_RESTART);
    let outcome = chat::failure::DeliveryOutcome::parse(&refused.message).unwrap();
    assert!(!outcome.unknown && outcome.notice);
    let registry = agent_execution::registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert_eq!(
        registry.agent(agent.id).unwrap().session,
        Some(HostedSession::Chat(session))
    );
    assert!(!registry.agent_process_ended(agent.id).unwrap());
    drop(registry);
    handle.close().unwrap();
}
