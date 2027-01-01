//! Closing a Codex conversation whose native owner died without leaving a
//! close receipt. Its pane must close once nothing could still be running for
//! it, and only then.
use super::*;
use crate::daemon::holder_registry::{self as registry, Kind, Record};
use crate::{
    host::fixture_test,
    model::{HostIncarnation, HostSessionId},
    process::CommandSpec,
};
use std::os::unix::fs::PermissionsExt;

const MODE: &str = "CAGENTS_TEST_LOST_CODEX_OWNER_ROOT";

/// Reruns `test` with a private runtime directory, so its daemon lease and
/// holder registry are its own. Returns the fixture root in that rerun, and
/// `None` in the outer process once the rerun has passed.
fn isolated(test: &str) -> Option<std::path::PathBuf> {
    if let Some(root) = std::env::var_os(MODE) {
        let root = std::path::PathBuf::from(root);
        assert_eq!(
            std::env::var_os("XDG_RUNTIME_DIR"),
            Some(root.join("run").into_os_string())
        );
        // This rerun runs one test, which shares the host with others.
        crate::host::upgrade_inspect::wait_out_starting_processes_for_test();
        return Some(root);
    }
    // Darwin's usual per-user TMPDIR can exceed the Codex listener's address
    // limit before the allocation identifier and socket name are appended.
    #[cfg(target_os = "macos")]
    let base = std::path::PathBuf::from("/var/tmp");
    #[cfg(target_os = "linux")]
    let base = std::env::temp_dir();
    let directory = fixture_test::root(".tmp", &base);
    let root = directory.path();
    let selector = format!("host::chat::lost_codex_owner_close_tests::{test}");
    let command = fixture_test::exact(
        CommandSpec::new(std::env::current_exe().unwrap()),
        &selector,
    );
    let command = fixture_test::private_paths(command, root, &root.join("run"))
        .env(MODE, root)
        .env("HOME", root)
        .timeout(Duration::from_secs(30));
    fixture_test::run_logged(&command, root, "child.stdout", "child.stderr")
        .assert_passed(&command);
    None
}

struct Fixture {
    host: SharedHost,
    source: Session,
    _lease: crate::daemon::HostLease,
}

impl Fixture {
    /// A started Codex conversation of this daemon, with an owned listener and
    /// nothing resident: what a pane holds after its holder died.
    fn new(root: &std::path::Path) -> Self {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("lost-codex-owner"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        // The daemon prepares its holder registry as it starts.
        crate::secure_file::prepare_private_directory(&registry::directory(Kind::Native).unwrap())
            .unwrap();
        let host = Arc::new(HostLock::new(HostState::new(proof.clone())));
        let store =
            super::super::model::Registry::at(&root.join("lost-codex-owner.sqlite")).unwrap();
        host.services()
            .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(store))));
        let id = TerminalId::new();
        let allocation = root.join(format!("cagents-codex-{id}"));
        std::fs::create_dir(&allocation).unwrap();
        std::fs::set_permissions(&allocation, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = allocation.join("control.sock");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let source = Session {
            id,
            launch: chat::Launch {
                provider: Provider::Codex,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                recipe: crate::model::LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                    working_directory: project,
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: Some(chat::OwnedCodexListener {
                socket,
                allocator: proof,
            }),
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        };
        assert!(source.owns_codex_listener());
        Self {
            host,
            source,
            _lease: lease,
        }
    }

    fn socket(&self) -> &std::path::Path {
        &self.source.owned_codex_listener.as_ref().unwrap().socket
    }

    fn close_after_unproved_loss(&self) {
        let result = close_retained_from_pane(&self.host, &self.source);
        #[cfg(target_os = "linux")]
        result.unwrap();
        #[cfg(target_os = "macos")]
        {
            let refusal = result.unwrap_err();
            assert!(
                refusal.contains(LOST_EXECUTION_UNPROVED)
                    || refusal.contains("Cannot confirm detached provider cleanup"),
                "{refusal}"
            );
            assert!(self.socket().parent().unwrap().exists());
        }
    }

    /// A discovery record for this conversation's holder, as the holder writes
    /// it, naming `holder` and the provider `root`.
    fn record(&self, holder: registry::Process, root: registry::Process) -> Record {
        let directory = registry::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let record = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: self.source.id,
            holder,
            root,
        };
        record.create(&directory).unwrap();
        assert_eq!(
            registry::recovery_candidate(
                &registry::socket(&directory, self.source.id),
                Kind::Native
            )
            .unwrap(),
            Some(record.clone())
        );
        record
    }

    #[cfg(target_os = "linux")]
    fn assert_settled(&self) {
        let state = self.host.lock().unwrap();
        assert!(!state.native_closing.contains_key(&self.source.id));
        assert!(!state.chats.contains_key(&self.source.id));
    }
}

/// A finished local actor: it read its history, exited and closed, so it owns
/// no work and inventory hides it. A stand-in for a Codex actor whose provider
/// ended with its turn, which a test cannot start without a provider.
#[cfg(target_os = "linux")]
fn finished_actor(root: &std::path::Path) -> chat::runtime::Handle {
    let handle = history_actor(root, |_| {});
    handle.close().unwrap();
    assert!(handle.is_completed() && !handle.owns_work());
    handle
}

/// A local actor that read its history and owns no work, whose worker still
/// runs and tells `notify` when it ends.
#[cfg(target_os = "linux")]
fn history_actor(
    root: &std::path::Path,
    notify: impl Fn(chat::runtime::Update) + Send + Sync + 'static,
) -> chat::runtime::Handle {
    let session_id = "12345678-1234-4234-8234-123456789abc";
    let project = root.join("missing-project");
    let launch = chat::Launch {
        provider: Provider::Claude,
        session_id: Some(session_id.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: project.clone(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                root.join("claude").to_str().unwrap().into(),
            )]
            .into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let encoded: String = project
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = root
        .join("claude/projects")
        .join(encoded)
        .join(format!("{session_id}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(
        &transcript,
        serde_json::json!({"type":"user","uuid":"saved-item","parentUuid":null,"sessionId":session_id,"message":{"role":"user","content":"saved turn"}}).to_string() + "\n",
    )
    .unwrap();
    let (spec, mut adapter) = chat::protocol::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = chat::runtime::Handle::start(
        spec,
        adapter,
        initial,
        store,
        launch.session_id.clone(),
        notify,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle
        .snapshot(None)
        .is_some_and(|snapshot| snapshot.exited)
    {
        assert!(Instant::now() < deadline, "history reader did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!handle.owns_work());
    handle
}

/// A provider actor that still owns its provider's work: its own process
/// has ended, and the provider it serves is left with a native holder the
/// caller hands it. A stand-in for a Codex actor, which a test cannot start
/// without a provider.
fn provider_actor(root: &std::path::Path) -> chat::runtime::Handle {
    use chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec};
    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<Step, String> {
            Err("no provider work in this fixture".into())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.to_owned(),
        environment: Default::default(),
    };
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle =
        chat::runtime::Handle::start(spec, Box::new(Quiet), initial, store, None, |_| {}).unwrap();
    handle.close().unwrap();
    handle
}

fn current() -> registry::Process {
    registry::Process::read(std::process::id() as i32).unwrap()
}

/// A process that has exited, leaving no group or session behind.
fn exited(pid: i32) -> registry::Process {
    registry::Process { pid, start: 1 }
}

/// #2426 and the pane that could not be closed: the holder is gone and so is
/// its record, so exact cleanup has nothing to adopt. Before, every Close was
/// refused with "No exact native holder or confirmed close receipt is
/// available" and the pane stayed open for good.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_pane_whose_codex_owner_left_no_trace_closes() {
    let Some(root) = isolated("a_pane_whose_codex_owner_left_no_trace_closes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
    // The allocation it no longer needs is given back.
    assert!(!fixture.socket().parent().unwrap().exists());
    // Closing it again is not a new refusal.
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
}

/// A holder that died with its provider: its record outlives both until
/// discovery runs, and names nothing that could still be stopped.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_pane_whose_holder_and_provider_both_exited_closes_and_retires_their_record() {
    let Some(root) =
        isolated("a_pane_whose_holder_and_provider_both_exited_closes_and_retires_their_record")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    fixture.record(exited(i32::MAX - 1), exited(i32::MAX - 2));
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    assert!(!has_native_owner(&fixture.source).unwrap());
    fixture.assert_settled();
}

#[cfg(target_os = "macos")]
#[test]
fn a_missing_native_owner_keeps_its_allocation_without_exact_retirement() {
    let Some(root) =
        isolated("a_missing_native_owner_keeps_its_allocation_without_exact_retirement")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let result = close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(result.contains(LOST_EXECUTION_UNPROVED), "{result}");
    assert!(fixture.socket().parent().unwrap().exists());

    let record = fixture.record(exited(i32::MAX - 1), exited(i32::MAX - 2));
    let result = close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(
        result.contains("Cannot confirm detached provider cleanup"),
        "{result}"
    );
    assert_eq!(
        registered_native_owner(&fixture.source).unwrap(),
        Some(record)
    );
    assert!(fixture.socket().parent().unwrap().exists());
}

/// A provider that outlived its holder may still be running a turn. Nothing
/// can stop it through the pane, so the pane keeps refusing, and its record
/// stays as the only evidence of the provider.
#[test]
fn a_provider_that_outlived_its_holder_keeps_the_refusal() {
    let Some(root) = isolated("a_provider_that_outlived_its_holder_keeps_the_refusal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let record = fixture.record(exited(i32::MAX - 1), current());
    let refusal = close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    // It says what still runs; the pane names the processes and ends them
    // (see `lost_processes`), so it gives no command to run.
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    assert!(!refusal.contains('`'), "{refusal}");
    assert_eq!(
        registry::recovery_candidate(
            &registry::socket(
                &registry::directory(Kind::Native).unwrap(),
                fixture.source.id
            ),
            Kind::Native,
        )
        .unwrap(),
        Some(record)
    );
}

/// A provider must not hold its holder's channel to the daemon: if it does,
/// the holder's death never reaches the daemon while the provider runs on,
/// and every Close of the pane waits on the dead holder until it times out.
#[test]
fn a_provider_inherits_nothing_from_its_holder() {
    const READY: &str = "CAGENTS_TEST_PROVIDER_DESCRIPTORS_READY";
    if let Some(ready) = std::env::var_os(READY) {
        // mkdir publishes readiness without opening a descriptor. Leave
        // the table alone so the parent can inspect it after exec and startup.
        std::fs::create_dir(ready).unwrap();
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let Some(root) = isolated("a_provider_inherits_nothing_from_its_holder") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let ready = root.join("provider-ready");
    let executable = std::env::current_exe().unwrap();
    let _spawned = Spawned::running(
        &fixture.source,
        "/usr/bin/env",
        &[
            // Given a home, the test binary makes none, whose lock it would
            // hold open.
            &format!("HOME={}", root.display()),
            &format!("{READY}={}", ready.display()),
            executable.to_str().unwrap(),
            "--exact",
            "host::chat::lost_codex_owner_close_tests::a_provider_inherits_nothing_from_its_holder",
        ],
    );
    let record = Spawned::record(&fixture.source);
    // The holder reports successful exec before the dynamic loader has
    // necessarily closed its own files. Wait for the provider's test body.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.is_dir() {
        assert!(record.root.is_current(), "the descriptor probe exited");
        assert!(
            Instant::now() < deadline,
            "the descriptor probe never started"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(record.root.is_current());
    #[cfg(target_os = "linux")]
    let descriptors = std::fs::read_dir(format!("/proc/{}/fd", record.root.pid))
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let fd = entry.file_name().into_string().unwrap();
            (!["0", "1", "2"].contains(&fd.as_str()))
                .then(|| (fd, entry.path().read_link().unwrap()))
        })
        .collect::<Vec<_>>();
    #[cfg(target_os = "macos")]
    let descriptors = {
        use std::os::unix::fs::MetadataExt;
        // The child is the test binary itself; its `__mod_init_func`
        // constructor runs `test_binary_setup!` -> `pin_own_image()`, which
        // opens `current_exe()` read-only (`O_CLOEXEC`) on macOS. Allow only
        // that exact read-only regular vnode and fail on any other FD > 2.
        let own_image = std::fs::metadata(&executable).unwrap();
        let open_vnodes =
            crate::process::inspect::open_files(record.root.pid as u32, 64).unwrap_or_default();
        // SAFETY: the kernel record contains only integers.
        let mut entries: [libc::proc_fdinfo; 64] = unsafe { std::mem::zeroed() };
        let bytes = std::mem::size_of_val(&entries) as libc::c_int;
        // SAFETY: entries describes a writable buffer of exactly bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                record.root.pid,
                libc::PROC_PIDLISTFDS,
                0,
                entries.as_mut_ptr().cast(),
                bytes,
            )
        };
        let entry = std::mem::size_of::<libc::proc_fdinfo>();
        assert!(written > 0 && written < bytes && (written as usize).is_multiple_of(entry));
        entries[..written as usize / entry]
            .iter()
            .filter(|fd| fd.proc_fd > 2)
            .filter(|fd| {
                !open_vnodes.iter().any(|file| {
                    file.descriptor == fd.proc_fd
                        && file.regular
                        && !file.writable
                        && file.device == own_image.dev()
                        && file.inode == own_image.ino()
                })
            })
            .map(|fd| (fd.proc_fd, fd.proc_fdtype))
            .collect::<Vec<_>>()
    };
    assert!(record.root.is_current());
    assert!(descriptors.is_empty(), "inherited {descriptors:?}");
}

/// A server still accepting connections at the conversation's endpoint is
/// running, whatever happened to the record that would have named it.
#[test]
fn a_listener_still_being_served_keeps_the_refusal() {
    let Some(root) = isolated("a_listener_still_being_served_keeps_the_refusal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let _server = crate::descriptor::bind(fixture.socket()).unwrap();
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(fixture.socket().exists());
}

/// A start or close that holds the conversation's allocation may be about to
/// publish a server. Close's claim refuses while it is held, before any loss
/// is considered, and the pane closes once it is released.
#[test]
fn a_start_holding_the_allocation_keeps_the_refusal() {
    let Some(root) = isolated("a_start_holding_the_allocation_keeps_the_refusal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let reservation = {
        let mut state = fixture.host.lock().unwrap();
        capacity::Reservation::closing(&fixture.host, &mut state, &fixture.source).unwrap()
    };
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(fixture.socket().parent().unwrap().exists());
    drop(reservation);
    fixture.close_after_unproved_loss();
}

/// A terminal about to run Codex's CLI on the conversation launches a writer
/// of it, which the process scan cannot see before it exists. One already
/// spawning holds the Close; while the Close holds its claim, none can
/// spawn (see `settle_lost_execution`).
#[test]
fn a_terminal_spawning_codex_on_the_conversation_keeps_the_refusal() {
    let Some(root) = isolated("a_terminal_spawning_codex_on_the_conversation_keeps_the_refusal")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let conversation = fixture.source.launch.session_id.clone().unwrap();
    let terminal = crate::model::TerminalSession {
        id: TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: crate::model::LaunchRecipe {
            program: "codex".into(),
            arguments: vec!["resume".into(), conversation],
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Live {
            host_session_id: HostSessionId::new("lost-codex-owner"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
    };
    fixture
        .host
        .lock()
        .unwrap()
        .reserve_spawn_of(&terminal)
        .unwrap();
    let refusal = close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(refusal.contains("elsewhere in Cagents"), "{refusal}");
    assert!(fixture.socket().parent().unwrap().exists());
    fixture.host.lock().unwrap().cancel_spawn(terminal.id);
    // Under the Close's claim, the terminal cannot spawn.
    let closing = {
        let mut state = fixture.host.lock().unwrap();
        capacity::Reservation::closing(&fixture.host, &mut state, &fixture.source).unwrap()
    };
    let refused = fixture
        .host
        .lock()
        .unwrap()
        .reserve_spawn_of(&terminal)
        .unwrap_err();
    assert!(refused.retryable, "{refused:?}");
    drop(closing);
    fixture.close_after_unproved_loss();
    #[cfg(target_os = "linux")]
    fixture.assert_settled();
    // Once it closed, the terminal may resume the conversation.
    fixture
        .host
        .lock()
        .unwrap()
        .reserve_spawn_of(&terminal)
        .unwrap();
}

/// The evidence proves nothing of a Close that does not hold its claim on
/// the conversation: a start could launch a writer while it is read.
#[test]
fn a_lost_execution_settles_only_under_its_close_claim() {
    let Some(root) = isolated("a_lost_execution_settles_only_under_its_close_claim") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let proof = fixture.host.lock().unwrap().proof().clone();
    let refusal = settle_lost_execution(&fixture.host, &fixture.source, &proof).unwrap_err();
    assert!(refusal.contains("lost its claim"), "{refusal}");
    let closing = {
        let mut state = fixture.host.lock().unwrap();
        capacity::Reservation::closing(&fixture.host, &mut state, &fixture.source).unwrap()
    };
    let outcome = settle_lost_execution(&fixture.host, &fixture.source, &proof);
    #[cfg(target_os = "linux")]
    outcome.unwrap();
    #[cfg(target_os = "macos")]
    assert!(outcome.unwrap_err().contains(LOST_EXECUTION_UNPROVED));
    drop(closing);
}

/// The state the report left: the same daemon, no record, no receipt, and the
/// allocation itself already given back.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_pane_whose_allocation_is_already_gone_closes() {
    let Some(root) = isolated("a_pane_whose_allocation_is_already_gone_closes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    std::fs::remove_dir(fixture.socket().parent().unwrap()).unwrap();
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
}

/// A process that names the conversation's listener, such as a server still
/// starting there or a CLI attached to it, may yet write the conversation.
#[test]
fn a_process_naming_the_listener_keeps_the_refusal() {
    let Some(root) = isolated("a_process_naming_the_listener_keeps_the_refusal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let named = CodexProcess::new(&root, &[fixture.socket().to_str().unwrap()]);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(fixture.socket().parent().unwrap().exists());
    drop(named);
    fixture.close_after_unproved_loss();
}

/// A receipt shows how this terminal's owner closed another descriptor of
/// its conversation. It proves nothing about this one either way, so this
/// one's Close asks what can still run, as it would with no receipt: once
/// nothing can, it closes, and the receipt stays for the close it confirms.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_receipt_for_another_descriptor_does_not_hold_the_close() {
    let Some(root) = isolated("a_receipt_for_another_descriptor_does_not_hold_the_close") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let record = fixture.record(exited(i32::MAX - 1), exited(i32::MAX - 2));
    let mut other = fixture.source.clone();
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let proof = fixture.source.proof.clone().unwrap();
    chat::native_holder::publish_closed_source(&record, &proof, &other).unwrap();
    // The holder retires its record once its receipt is published.
    record.remove(&registry::directory(Kind::Native).unwrap());
    // The receipt is well formed: it proves the other conversation's close.
    assert!(
        chat::native_holder::closed_source(&other, &proof)
            .unwrap()
            .is_some()
    );
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
    assert!(
        chat::native_holder::closed_source(&other, &proof)
            .unwrap()
            .is_some()
    );
}

/// A holder spawned for the fixture's conversation, serving a provider that
/// never listens.
struct Spawned {
    holder: Option<chat::native_holder::Holder>,
    context: Arc<chat::protocol::ExecutionContext>,
    _working: tempfile::TempDir,
}

impl Spawned {
    /// The discovery record the holder published for `source`.
    fn record(source: &Session) -> Record {
        registry::recovery_candidate(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
        .expect("the spawned holder published its record")
    }

    /// The owner as Close holds it once it has adopted the holder. The
    /// holder Close adopts is durable and outlives its channel; this one's
    /// provider is never confirmed, so it would end as soon as its channel
    /// closed. The fixture keeps the channel, and the holder lives until the
    /// test ends it.
    fn owner(&self) -> chat::native_holder::Detached {
        self.holder.as_ref().unwrap().owner()
    }

    fn new(source: &Session) -> Self {
        Self::running(source, "/bin/sleep", &["60"])
    }

    fn running(source: &Session, program: &str, arguments: &[&str]) -> Self {
        let started = Self::starting(source, program, arguments);
        started.context.installed();
        started
    }

    fn starting(source: &Session, program: &str, arguments: &[&str]) -> Self {
        let working = tempfile::tempdir_in("/var/tmp").unwrap();
        let context = Arc::new(chat::protocol::ExecutionContext::new(Some(Arc::new(
            std::fs::File::open(working.path()).unwrap(),
        ))));
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        let spec = chat::protocol::ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: chat::protocol::TransportSpec::OwnedUnixWebSocket { socket },
            program: program.into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            working_directory: working.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let nothing = chat::native_holder::ProjectLimits::Nothing;
        let holder = chat::native_holder::spawn(spec, source.clone(), nothing).unwrap();
        Self {
            holder: Some(holder),
            context,
            _working: working,
        }
    }
}

fn kill(process: &registry::Process) {
    unsafe { libc::kill(process.pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while process.is_current() {
        assert!(Instant::now() < deadline, "the killed process never exited");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Close adopted a live holder, then its Release failed or was never
/// answered, and the holder died with its provider before the retry. That
/// close can never be confirmed by a receipt, and every retry refused it with
/// "The native cleanup receipt is unavailable"; it now settles as the lost
/// owner it is. `released` is whether the earlier attempt's Release had
/// already settled, leaving only the confirmation to fail.
#[cfg(target_os = "linux")]
fn pending_close_whose_owner_then_ended(root: &std::path::Path, released: bool) {
    let fixture = Fixture::new(root);
    let spawned = Spawned::new(&fixture.source);
    let record = Spawned::record(&fixture.source);
    let owner = spawned.owner();
    fixture.host.lock().unwrap().native_closing.insert(
        fixture.source.id,
        native_cleanup::NativeClose::adopted(fixture.source.clone(), owner, released),
    );
    // A pending close of a live owner waits for it.
    if !released {
        assert!(has_native_owner(&fixture.source).unwrap());
    }
    kill(&record.holder);
    kill(&record.root);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
    assert!(!has_native_owner(&fixture.source).unwrap());
}

#[test]
fn shared_chat_removal_accepts_only_its_original_native_cleanup() {
    let Some(root) = isolated("shared_chat_removal_accepts_only_its_original_native_cleanup")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let spawned = Spawned::new(&fixture.source);
    struct Cleanup(chat::native_holder::Detached, Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.1.holder, &self.1.root] {
                if process.is_current() {
                    kill(process);
                }
            }
        }
    }
    let record = Spawned::record(&fixture.source);
    let owner = Cleanup(spawned.owner(), record.clone());
    let pane = crate::workspace_model::views::Pane {
        id: crate::model::CardId::new(),
        title: "Original chat".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: crate::model::CardKind::Chat(fixture.source.clone()),
    };
    let mut replacement = fixture.source.clone();
    replacement.launch.session_id = Some("replacement-conversation".into());
    // A provider that names its conversation after launch closes under the
    // source it launched with, while its pane names the conversation.
    let mut unnamed = fixture.source.clone();
    unnamed.launch.session_id = None;
    for (source, named, blocked) in [
        (fixture.source.clone(), fixture.source.clone(), false),
        (replacement.clone(), replacement.clone(), true),
        (unnamed.clone(), fixture.source.clone(), false),
        (unnamed.clone(), unnamed, true),
        (fixture.source.clone(), replacement, false),
    ] {
        let mut state = fixture.host.lock().unwrap();
        state.native_closing.insert(
            fixture.source.id,
            native_cleanup::NativeClose::adopted(source, owner.0.clone(), false).named_as(named),
        );
        assert_eq!(shared_removal_in_transition(&state, &pane), blocked);
    }
    let launch = fixture.source.launch.recipe.clone();
    let paired = crate::model::TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let mut paired_owner = fixture.source.clone();
    paired_owner.id = TerminalId::new();
    paired_owner.terminal = Some(Box::new(paired.clone()));
    let mut state = fixture.host.lock().unwrap();
    state.native_closing.clear();
    state.native_closing.insert(
        paired_owner.id,
        native_cleanup::NativeClose::adopted(paired_owner, owner.0.clone(), false),
    );
    assert!(terminal_claim_pending(&state, paired.id));
    assert!(
        state.terminal_removal_basis(&paired).is_err(),
        "a different chat ID's pending paired cleanup cannot prove terminal absence"
    );
    drop(state);
    drop(owner);
    assert!(!record.holder.is_current() && !record.root.is_current());
}

#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_pending_close_whose_owner_then_ended_closes() {
    let Some(root) = isolated("a_pending_close_whose_owner_then_ended_closes") else {
        return;
    };
    pending_close_whose_owner_then_ended(&root, false);
}

#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_released_close_whose_owner_then_ended_closes() {
    let Some(root) = isolated("a_released_close_whose_owner_then_ended_closes") else {
        return;
    };
    pending_close_whose_owner_then_ended(&root, true);
}

/// A pending close whose holder died while its provider runs on may still be
/// writing the conversation, so the close keeps refusing and stays pending,
/// and settles once the provider has ended too.
#[test]
fn a_pending_close_whose_provider_outlived_its_holder_waits_for_it() {
    let Some(root) = isolated("a_pending_close_whose_provider_outlived_its_holder_waits_for_it")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let spawned = Spawned::new(&fixture.source);
    let record = Spawned::record(&fixture.source);
    // The holder dies while it still serves its provider.
    kill(&record.holder);
    assert!(record.root.is_current(), "the provider outlived its holder");
    let owner = spawned.owner();
    fixture.host.lock().unwrap().native_closing.insert(
        fixture.source.id,
        native_cleanup::NativeClose::adopted(fixture.source.clone(), owner, false),
    );
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(
        fixture
            .host
            .lock()
            .unwrap()
            .native_closing
            .contains_key(&fixture.source.id)
    );
    assert!(has_native_owner(&fixture.source).unwrap());
    kill(&record.root);
    fixture.close_after_unproved_loss();
    #[cfg(target_os = "linux")]
    fixture.assert_settled();
}

/// The pane a person has open while its holder dies and Codex runs on: the
/// actor is still resident and asks its holder to Release. That reached only
/// the dead holder's closed channel, and Close reported "Broken pipe (os error
/// 32)" (or, while the provider still held that channel, waited until "Resource
/// temporarily unavailable"). Close now names what still runs and how to end
/// it, and the pane closes once it has ended.
#[test]
fn an_open_pane_whose_holder_died_names_what_runs_then_closes() {
    let Some(root) = isolated("an_open_pane_whose_holder_died_names_what_runs_then_closes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let mut spawned = Spawned::new(&fixture.source);
    let record = Spawned::record(&fixture.source);
    let handle = provider_actor(&root);
    handle.fixture_retained_native_holder(
        spawned.holder.take().unwrap(),
        "The provider is still running".into(),
    );
    assert!(handle.owns_work());
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .insert(fixture.source.id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = fixture.source.clone();
            let __handle = handle;
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::new(),
                BTreeMap::new(),
            );
            super::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: true,
                stream: __stream,
            }
        });
    let close = || {
        let target = {
            let state = fixture.host.lock().unwrap();
            CloseTarget::capture(&state, &state.chats[&fixture.source.id]).unwrap()
        };
        close_captured(&fixture.host, target)
    };
    kill(&record.holder);
    assert!(record.root.is_current(), "the provider outlived its holder");
    let refusal = close().expect_err("Close refused").message;
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    assert!(
        fixture
            .host
            .lock()
            .unwrap()
            .chats
            .contains_key(&fixture.source.id)
    );
    // The pane names the provider, and the person ends it from there and
    // closes the pane again.
    let found = lost_processes(&fixture.host, &fixture.source, &[]).unwrap();
    assert!(
        found
            .iter()
            .any(|process| process.process.pid == record.root.pid && process.proved),
        "{found:?}"
    );
    assert_eq!(
        lost_processes(&fixture.host, &fixture.source, &shown(&found)).unwrap(),
        []
    );
    assert!(record.root.reaped(), "ending left the provider running");
    #[cfg(target_os = "linux")]
    {
        close().unwrap();
        fixture.assert_settled();
        assert!(!has_native_owner(&fixture.source).unwrap());
        assert!(!fixture.socket().parent().unwrap().exists());
    }
    #[cfg(target_os = "macos")]
    {
        let refusal = close().expect_err("a lost watch cannot prove teardown");
        assert!(
            refusal
                .message
                .contains("Cannot confirm detached provider cleanup"),
            "{}",
            refusal.message
        );
        assert!(
            fixture
                .host
                .lock()
                .unwrap()
                .chats
                .contains_key(&fixture.source.id)
        );
    }
}

/// A tool that outlives Codex and its helper still blocks the conversation.
/// Linux can prove the adopted process group; Darwin only has numeric
/// membership once both leaders are gone and must decline to signal it.
#[test]
fn a_codex_tool_left_after_its_provider_and_helper_died_requires_signal_proof() {
    let Some(root) =
        isolated("a_codex_tool_left_after_its_provider_and_helper_died_requires_signal_proof")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let spawned = Spawned::running(
        &fixture.source,
        "/bin/sh",
        &[
            "-c",
            "/bin/sleep 120 & echo $! > \"$0\"; exec /bin/sleep 120",
            "tool-pid",
        ],
    );
    let record = Spawned::record(&fixture.source);
    let tool_pid = {
        let pid_file = spawned._working.path().join("tool-pid");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok())
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "the provider never started its tool"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let tool = registry::Process::read(tool_pid).unwrap();
    struct ToolGuard(crate::daemon::PinnedProcess);
    impl Drop for ToolGuard {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let pin = crate::daemon::PinnedProcess::open(tool.pid as u32).unwrap();
    assert!(tool.is_current());
    let tool_guard = ToolGuard(pin);
    kill(&record.holder);
    kill(&record.root);
    assert!(tool.is_current(), "the tool outlived its provider");
    let refusal = close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    let found = lost_processes(&fixture.host, &fixture.source, &[]).unwrap();
    assert_eq!(
        found
            .iter()
            .map(|process| (process.process.pid, process.name.as_str(), process.proved))
            .collect::<Vec<_>>(),
        [(tool_pid, "sleep", cfg!(target_os = "linux"))]
    );
    #[cfg(target_os = "linux")]
    {
        let remaining = lost_processes(&fixture.host, &fixture.source, &shown(&found)).unwrap();
        assert!(remaining.is_empty());
        assert!(tool.reaped(), "ending left the tool running");
    }
    #[cfg(target_os = "macos")]
    {
        let remaining =
            lost_processes(&fixture.host, &fixture.source, &[found[0].process]).unwrap();
        assert_eq!(remaining, found);
        assert!(
            !tool_guard.0.exited().unwrap(),
            "the unproved tool was signaled"
        );
        assert!(tool_guard.0.signal(libc::SIGKILL).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !tool_guard.0.exited().unwrap() {
            assert!(Instant::now() < deadline, "the fixture tool never exited");
            thread::sleep(Duration::from_millis(10));
        }
    }
    drop(tool_guard);
    fixture.close_after_unproved_loss();
    #[cfg(target_os = "linux")]
    {
        fixture.assert_settled();
        assert!(!has_native_owner(&fixture.source).unwrap());
    }
    #[cfg(target_os = "macos")]
    assert!(
        has_native_owner(&fixture.source)
            .unwrap_err()
            .message
            .contains("Cannot confirm detached provider cleanup")
    );
}

/// While anything of the old conversation may still run, reopening it keeps
/// refusing, as it does without a receipt.
#[test]
fn a_conversation_whose_listener_is_served_does_not_reopen() {
    let Some(root) = isolated("a_conversation_whose_listener_is_served_does_not_reopen") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let _server = crate::descriptor::bind(fixture.socket()).unwrap();
    process_inner(
        &fixture.host,
        0,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .expect_err("a served conversation was reopened");
}

/// #2426: a turn finished and its provider exited with it, taking the holder
/// and its record. The finished actor stays resident but owns no work, so the
/// pane's inventory no longer lists it and Close goes to exact cleanup, which
/// refused it with "No exact native holder or confirmed close receipt is
/// available". The pane now closes, and the resident goes with it.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_finished_resident_whose_owner_ended_closes() {
    let Some(root) = isolated("a_finished_resident_whose_owner_ended_closes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let handle = finished_actor(&root);
    install(&fixture, handle);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
    assert!(!fixture.socket().parent().unwrap().exists());
}

/// Installs `handle` as the finished resident of `fixture`'s conversation.
#[cfg(target_os = "linux")]
fn install(fixture: &Fixture, handle: chat::runtime::Handle) {
    let stream = crate::host::chat::presentation::ChatStream::shared(
        handle,
        uuid::Uuid::new_v4(),
        &fixture.source,
        BTreeMap::new(),
        BTreeMap::new(),
    );
    fixture.host.lock().unwrap().chats.insert(
        fixture.source.id,
        super::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: true,
            stream,
        },
    );
}

/// The daemon stopped itself when a pane closed as its actor was ending: Close
/// dropped the record while it held the host, which waits for the actor's
/// worker, and the worker's last update waited for the host.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_whose_last_update_waits_for_the_host_closes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(root) = isolated("a_resident_whose_last_update_waits_for_the_host_closes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let id = fixture.source.id;
    let installed = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(AtomicBool::new(false));
    let handle = history_actor(&root, {
        let host = Arc::downgrade(&fixture.host);
        let (installed, observed) = (installed.clone(), observed.clone());
        move |update| {
            if installed.load(Ordering::Acquire)
                && matches!(update, chat::runtime::Update::Observed { .. })
                && let Some(host) = host.upgrade()
            {
                observed.store(
                    host.lock().unwrap().chats.contains_key(&id),
                    Ordering::Release,
                );
            }
        }
    });
    install(&fixture, handle.clone());
    installed.store(true, Ordering::Release);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    // Close joins the reader while the exact record is still fenced. A
    // handle on another thread cannot defer that proof to its own drop.
    assert!(observed.load(Ordering::Acquire));
    assert!(handle.is_completed());
    fixture.assert_settled();
}

/// Even dropping the only handle under HostState must let the worker's
/// last callback acquire that same lock. The isolated deadline catches the
/// original deadlock without leaving either thread behind in the test suite.
#[cfg(target_os = "linux")]
#[test]
fn dropping_a_chats_last_handle_under_the_host_lock_does_not_wait() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(root) = isolated("dropping_a_chats_last_handle_under_the_host_lock_does_not_wait")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let dropping = Arc::new(AtomicBool::new(false));
    let (enter, entered) = crossbeam_channel::bounded(1);
    let (finish, finished) = crossbeam_channel::bounded(1);
    let handle = history_actor(&root, {
        let host = Arc::downgrade(&fixture.host);
        let dropping = dropping.clone();
        move |update| {
            if matches!(update, chat::runtime::Update::Observed { .. })
                && dropping.swap(false, Ordering::AcqRel)
            {
                enter.send(()).unwrap();
                let host = host.upgrade().unwrap();
                drop(host.lock().unwrap());
                finish.send(()).unwrap();
            }
        }
    });
    install(&fixture, handle);
    let mut host = fixture.host.lock().unwrap();
    dropping.store(true, Ordering::Release);
    drop(host.remove_chat(fixture.source.id).unwrap());
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(finished.is_empty());
    drop(host);
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// An open agent bound to `fixture`'s conversation, with its capability, as
/// `cagents agent spawn --provider codex` leaves one whose provider then died
/// in this boot with no daemon stop recorded.
fn bound_agent(fixture: &Fixture, root: &std::path::Path) -> crate::agent_execution::Accepted {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    let directory = fixture.source.launch.recipe.working_directory.clone();
    let registry = fixture.host.services().execution_registry().unwrap();
    let mut registry = registry.lock().unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: directory.clone(),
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
                repository: directory.clone(),
                directory,
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "List the files here".into(),
        idempotency_key: root.display().to_string(),
    };
    let accepted = registry.submit_agent(&Origin::User, &submit, 1).unwrap();
    assert!(registry.claim_agent_dispatch(&accepted, 1).unwrap());
    let source = HostedSession::Chat(fixture.source.clone());
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    registry.register_agent_authority(&source).unwrap();
    assert!(!registry.agent_process_ended(accepted.agent.id).unwrap());
    accepted
}

#[cfg(target_os = "linux")]
#[test]
fn visible_automation_settlement_closes_a_detached_codex_owner() {
    use crate::agent_execution::{HostedSession, Spec, State, Surface, Target, Update};
    use crate::automations::{Definition, Schedule, SchedulePattern, SessionMode, Trigger};
    use crate::host::agent_execution::{self, AutomationRelease, Reconciliation};

    let Some(root) = isolated("visible_automation_settlement_closes_a_detached_codex_owner") else {
        return;
    };
    let mut fixture = Fixture::new(&root);
    let codex_home = root.join("codex");
    fixture.source.launch.recipe.environment.extend([
        ("HOME".into(), root.to_str().unwrap().into()),
        ("CODEX_HOME".into(), codex_home.to_str().unwrap().into()),
    ]);
    let store = agent_execution::registry(&fixture.host).unwrap();
    let (agent, done) = {
        let mut store = store.lock().unwrap();
        let directory = fixture.source.launch.recipe.working_directory.clone();
        store
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: directory.clone(),
                name: "Fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let identity = crate::host::automations::target::Identity::capture(
            &std::fs::File::open(&directory).unwrap(),
        )
        .unwrap();
        let automation = store
            .create_automation(
                Definition {
                    name: "Codex settlement fixture".into(),
                    prompt: "List the files here".into(),
                    agent: Spec {
                        provider: Provider::Codex,
                        account: None,
                        target: Target {
                            repository: directory.clone(),
                            directory,
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    },
                    when: crate::automations::When::Schedule(Schedule {
                        pattern: SchedulePattern::Daily { hour: 3, minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    visibility: None,
                    session_mode: SessionMode::Fresh,
                    reuse_minutes: None,
                    account_chosen: false,
                    command: None,
                    precheck: None,
                },
                1,
                identity,
            )
            .unwrap();
        let accepted = store
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                2,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert!(store.claim_agent_dispatch(&accepted, 2).unwrap());
        let source = HostedSession::Chat(fixture.source.clone());
        store
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        store.register_agent_authority(&source).unwrap();
        // The firing shows its own pane, as dispatch does. An explicit Open
        // would hand the conversation to the user (#7600), leaving nothing
        // for the automation to settle.
        assert!(
            store
                .publish_automation_dispatch(accepted.agent.id, accepted.run.id)
                .unwrap()
                .is_some()
        );
        let started = store
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "codex-turn".into(),
                },
                2,
            )
            .unwrap();
        let done = store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                3,
            )
            .unwrap();
        (accepted.agent.id, done)
    };
    chat::native_holder::fixture_initialize_close_receipts().unwrap();
    let mut spawned = Spawned::new(&fixture.source);
    let record = Spawned::record(&fixture.source);
    let mut holder = spawned.holder.take().unwrap();
    holder
        .confirm(
            fixture.source.launch.session_id.clone().unwrap(),
            chat::protocol::ServerIdentity {
                user_agent: "cagents/0.157.1 (Linux)".into(),
                canonical_home: root.clone(),
                reported_home: root.display().to_string(),
            },
            record.root.clone(),
        )
        .unwrap();
    let handle = provider_actor(&root);
    struct Cleanup(Handle);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.close();
        }
    }
    let _cleanup = Cleanup(handle.clone());
    handle.fixture_detached_native_holder(holder);
    assert!(handle.is_completed() && handle.owns_work());
    let id = fixture.source.id;
    fixture.host.lock().unwrap().chats.insert(id, {
        let __exec_instance = uuid::Uuid::new_v4();
        let __session = fixture.source.clone();
        let __handle = handle;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        super::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: true,
            stream: __stream,
        }
    });
    let control = fixture.host.lock().unwrap().control_gate.clone();
    let _admission = control.shared();
    let reconcile = || {
        agent_execution::reconcile_agent_run_under_control(
            &fixture.host,
            &done,
            AutomationRelease::Fresh,
        )
    };
    let stopped = || store.lock().unwrap().agent_process_ended(agent).unwrap();
    let capacity = || super::capacity::status(&fixture.host).used;

    let socket = registry::socket(&registry::directory(Kind::Native).unwrap(), id);
    let unavailable = socket.with_extension("unavailable");
    std::fs::rename(&socket, &unavailable).unwrap();
    let attempted = reconcile();
    std::fs::rename(&unavailable, &socket).unwrap();
    assert!(
        attempted.is_err(),
        "a live owner without a close receipt cannot settle"
    );
    assert!(record.root.is_current());
    assert!(!stopped());
    assert_eq!(capacity(), 1);

    assert_eq!(reconcile().unwrap(), Reconciliation::Idle);
    assert!(!record.root.is_current());
    assert!(stopped());
    assert_eq!(capacity(), 0);
    assert_eq!(store.lock().unwrap().agent_run(done.id).unwrap(), done);
    drop(_admission);

    let thread = fixture.source.launch.session_id.as_ref().unwrap();
    let saved = codex_home.join("sessions/2026/12/10");
    std::fs::create_dir_all(&saved).unwrap();
    let records = [
        serde_json::json!({"type":"session_meta","payload":{"id":thread}}),
        serde_json::json!({"type":"response_item","payload":{
            "type":"message","role":"assistant","content":[{"type":"output_text","text":"saved Codex automation answer"}]
        }}),
    ];
    std::fs::write(
        saved.join(format!("rollout-2026-12-10T00-00-00-{thread}.jsonl")),
        records.map(|record| record.to_string()).join("\n") + "\n",
    )
    .unwrap();
    assert_eq!(
        detach_stopped_automation_chats(&fixture.host, std::slice::from_ref(&fixture.source)).len(),
        1
    );
    fixture.host.lock().unwrap().register_client(18);
    let resolved = upgrade_resolution::resolve(&fixture.host, 18, &fixture.source).unwrap();
    let restored = process(
        &fixture.host,
        18,
        ClientRequest::ChatAttach { session: resolved },
    )
    .unwrap();
    let ServerResponse::ChatAttached { snapshot, .. } = restored else {
        panic!("the saved Codex automation conversation was not attached");
    };
    assert!(!snapshot.items.is_empty());
    assert!(
        fixture.host.lock().unwrap().chats[&id]
            .handle()
            .is_read_only_history()
    );
    assert_eq!(capacity(), 0);
}

fn agent_closed(fixture: &Fixture, id: crate::model::AgentId) -> bool {
    let registry = fixture.host.services().execution_registry().unwrap();
    let registry = registry.lock().unwrap();
    registry.agent(id).unwrap().closed
        && registry
            .retained_agent_authority_source(fixture.source.id)
            .unwrap()
            .is_none()
}

#[test]
fn pane_close_retires_owned_codex_startup_after_its_receipt_is_consumed() {
    let Some(root) =
        isolated("pane_close_retires_owned_codex_startup_after_its_receipt_is_consumed")
    else {
        return;
    };
    close_failed_owned_startup(&root, true);
}

#[test]
fn agent_close_retires_owned_codex_startup_after_its_receipt_is_consumed() {
    let Some(root) =
        isolated("agent_close_retires_owned_codex_startup_after_its_receipt_is_consumed")
    else {
        return;
    };
    close_failed_owned_startup(&root, false);
}

fn close_failed_owned_startup(root: &std::path::Path, from_pane: bool) {
    use crate::{
        agent_execution::{Operation, Reply},
        chat::protocol::LaunchOutcome,
    };
    use std::process::{Command, Stdio};

    let mut fixture = Fixture::new(root);
    let issued = fixture.source.clone();
    let socket = fixture.socket().to_owned();
    // Keep the pane's original request and the issued descriptor available.
    // Only the latter names the listener chosen for this launch.
    let mut requested = issued.clone();
    requested.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("previous");
    requested.reset_owned_codex_listener();
    if from_pane {
        fixture.source = requested.clone();
    }
    let agent = bound_agent(&fixture, root).agent.id;
    let mut started = Spawned::starting(&issued, "/bin/sleep", &["60"]);
    let original = Spawned::record(&issued);
    fixture.host.lock().unwrap().native_actor_startups.insert(
        issued.id,
        retained_actor::Startup {
            source: issued.clone(),
            requested,
            context: started.context.clone(),
            local: true,
            owned_codex: Some(retained_actor::OwnedCodexStartup { writer_lock: None }),
            failed_close: None,
        },
    );
    // Lose the uninstalled handle. The launch cleanup owner requests teardown
    // through its original channel and consumes the holder's exact receipt.
    started.holder.take().unwrap().preserve();
    // The holder gives the provider time to end, and up to 15 seconds to the
    // receipt it saves on a busy disk.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match started.context.reconcile_cleanup().unwrap() {
            LaunchOutcome::TeardownProved => break,
            LaunchOutcome::Uncertain => {
                assert!(Instant::now() < deadline, "startup cleanup did not settle");
                thread::sleep(Duration::from_millis(10));
            }
            LaunchOutcome::NoProvider => panic!("this startup spawned a provider"),
        }
    }
    assert!(!original.root.is_current());
    assert!(
        chat::native_holder::closed_source_for_stop(&issued, issued.proof.as_ref().unwrap())
            .unwrap()
            .is_none()
    );

    let close = || {
        if from_pane {
            close_retained_from_pane(&fixture.host, &fixture.source)
        } else {
            match super::super::agent_execution::process(
                &fixture.host,
                Default::default(),
                Operation::Close(agent),
            )? {
                Reply::Closed(agent) if agent.closed => Ok(()),
                reply => panic!("unexpected close reply: {reply:?}"),
            }
        }
    };
    let assert_pending = || {
        let registry = super::super::agent_execution::registry(&fixture.host).unwrap();
        let registry = registry.lock().unwrap();
        assert!(!registry.agent(agent).unwrap().closed);
        assert!(
            registry
                .retained_agent_authority_source(issued.id)
                .unwrap()
                .is_some()
        );
        drop(registry);
        let state = fixture.host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert!(state.native_actor_startups.contains_key(&issued.id));
    };

    let thread = issued.launch.session_id.as_deref().unwrap();
    let mut writer = CodexProcess::new(root, &["resume", thread]);
    if !from_pane {
        let retry = codex_start(&fixture).unwrap_err();
        assert!(
            retry.message.contains(&writer.refusal()),
            "{}",
            retry.message
        );
        assert_pending();
    }
    let refusal = close().unwrap_err();
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    assert!(writer.0.try_wait().unwrap().is_none());
    assert_pending();
    drop(writer);

    // An app-server can learn the thread over RPC. Its argv does not have
    // to name it while it holds the rollout open for writing.
    let rollout = root.join(format!("rollout-2026-11-29T00-00-00-{thread}.jsonl"));
    let mut writer = CodexProcess(
        Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(std::fs::File::create(rollout).unwrap())
            .spawn()
            .unwrap(),
    );
    let refusal = close().unwrap_err();
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    assert!(writer.0.try_wait().unwrap().is_none());
    assert_pending();
    drop(writer);

    let parent = socket.parent().unwrap();
    crate::secure_file::prepare_private_directory(parent).unwrap();
    let listener = crate::descriptor::bind(&socket).unwrap();
    let refusal = close().unwrap_err();
    assert!(
        refusal.contains("Codex is still running for this conversation"),
        "{refusal}"
    );
    assert_pending();
    drop(listener);
    std::fs::remove_file(&socket).unwrap();

    close().unwrap();
    assert!(agent_closed(&fixture, agent));
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .native_actor_startups
            .contains_key(&issued.id)
    );
}

/// The pane of a Codex agent whose holder and provider died in this boot.
/// Nothing settled it: the lost-owner proof refused any conversation an
/// agent claimed, and the agent's own close found no receipt either. Its
/// Close now ends the agent with the pane.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_lost_codex_agents_pane_closes_and_ends_the_agent() {
    let Some(root) = isolated("a_lost_codex_agents_pane_closes_and_ends_the_agent") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let accepted = bound_agent(&fixture, &root);
    fixture.record(exited(i32::MAX - 1), exited(i32::MAX - 2));
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    fixture.assert_settled();
    assert!(agent_closed(&fixture, accepted.agent.id));
    assert!(!fixture.socket().parent().unwrap().exists());
}

/// `cagents agent close` takes the same route for that agent.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn a_lost_codex_agent_closes_by_command() {
    let Some(root) = isolated("a_lost_codex_agent_closes_by_command") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let accepted = bound_agent(&fixture, &root);
    let reply = super::super::agent_execution::process(
        &fixture.host,
        Default::default(),
        crate::agent_execution::Operation::Close(accepted.agent.id),
    )
    .unwrap();
    assert!(matches!(reply, crate::agent_execution::Reply::Closed(agent) if agent.closed));
    assert!(agent_closed(&fixture, accepted.agent.id));
    fixture.assert_settled();
}

/// A Codex agent whose provider outlived its holder may still be working, so
/// neither its pane nor its agent closes, and both stay as they were.
#[test]
fn a_codex_agent_whose_provider_survives_keeps_the_refusal() {
    let Some(root) = isolated("a_codex_agent_whose_provider_survives_keeps_the_refusal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let accepted = bound_agent(&fixture, &root);
    fixture.record(exited(i32::MAX - 1), current());
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    let registry = fixture.host.services().execution_registry().unwrap();
    assert!(
        !registry
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(has_native_owner(&fixture.source).unwrap());
}

#[cfg(target_os = "macos")]
const CODEX_FIXTURE_MARKER: &str = "FIXTURE_STARTED_ARGV";

#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static OFFLINE_CODEX_SERVER: extern "C" fn() = {
    extern "C" fn serve_fixture() {
        let Some(marker) = std::env::var_os(CODEX_FIXTURE_MARKER) else {
            return;
        };
        let Ok(arguments) = std::env::args_os()
            .skip(1)
            .map(std::ffi::OsString::into_string)
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        if !matches!(arguments.as_slice(), [server, listen, endpoint]
            if server == "app-server" && listen == "--listen" && endpoint.starts_with("unix://"))
        {
            return;
        }
        // Only a private fixture with the exact app-server argv enters.
        // The holder gives it null stdin and owns the shutdown signal.
        let notes = arguments.join("\n") + "\n";
        if let Err(error) = std::fs::write(marker, notes) {
            eprintln!("offline Codex fixture: {error}");
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(0);
    }
    serve_fixture
};

/// A fake app-server records its actual launch, then waits without speaking the
/// provider protocol. These tests cover execution admission, not provider RPC.
fn codex_start_fixture(root: &std::path::Path) -> Fixture {
    let mut fixture = Fixture::new(root);
    let program = root.join("codex");
    #[cfg(target_os = "linux")]
    {
        std::fs::write(
            &program,
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"${0%/*}/started-argv\"\nexec /bin/sleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(target_os = "macos")]
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &program).unwrap();
    let home = root.join("codex-home");
    std::fs::create_dir(&home).unwrap();
    fixture.source.launch.recipe.program = program.to_str().unwrap().into();
    let environment = BTreeMap::from([("CODEX_HOME".into(), home.to_str().unwrap().into())]);
    #[cfg(target_os = "macos")]
    let environment = {
        let mut environment = environment;
        environment.insert(
            CODEX_FIXTURE_MARKER.into(),
            root.join("started-argv").to_str().unwrap().into(),
        );
        environment
    };
    fixture.source.launch.recipe.environment = environment;
    fixture
        .host
        .set_codex_listeners(CodexListenerRoots::at(root.into()));
    fixture
}

fn codex_start(fixture: &Fixture) -> Result<ServerResponse, ProtocolError> {
    start(
        &fixture.host,
        1,
        fixture.source.clone(),
        None,
        false,
        None,
        Default::default(),
    )
}

fn assert_codex_started(fixture: &Fixture, root: &std::path::Path) {
    let response = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatStart {
            session: fixture.source.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    if fixture.source.launch.recipe.arguments == ["--remote", "unix://"] {
        let ServerResponse::ChatAttached { session, .. } = &response else {
            unreachable!()
        };
        assert!(
            fixture.source.resolved_to_owned_codex_listener(session),
            "the resumed allocation must pass the saved pane's checkpoint contract"
        );
    }
    let (expected, handle) = {
        let state = fixture.host.lock().unwrap();
        let chat = &state.chats[&fixture.source.id];
        let session = chat.session();
        let endpoint = &session.owned_codex_listener.as_ref().unwrap().socket;
        (
            format!("app-server\n--listen\nunix://{}\n", endpoint.display()),
            chat.handle(),
        )
    };
    let holder_socket = registry::socket(
        &registry::directory(Kind::Native).unwrap(),
        fixture.source.id,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let argv = loop {
        let observed = std::fs::read_to_string(root.join("started-argv"));
        if observed.as_ref().is_ok_and(|argv| argv == &expected) {
            break observed.unwrap();
        }
        if Instant::now() >= deadline {
            let holder = registry::execution_record(&holder_socket);
            let image = holder
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|record| record.root.executable());
            let failure = handle.failure();
            let cleanup = handle.close();
            panic!(
                "the fake app-server never recorded {expected:?}: {observed:?}; failure {failure:?}; holder {holder:?}; image {image:?}; cleanup {cleanup:?}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        ["app-server", "--listen", expected.lines().nth(2).unwrap()]
    );
    handle.close().unwrap();
    let record = registry::recovery_candidate(&holder_socket, Kind::Native).unwrap();
    assert!(
        record.is_none(),
        "closing must reap the fake app-server's holder"
    );
}

/// A readable same-user process with a Codex executable name and controlled
/// arguments. It never contacts a provider; stdin keeps it alive until drop.
pub(super) struct CodexProcess(std::process::Child);

#[cfg(target_os = "macos")]
const CODEX_WRITER_MARKER: &str = "CAGENTS_TEST_CODEX_WRITER_FIXTURE";

#[cfg(target_os = "macos")]
extern "C" fn hold_codex_writer() {
    if std::env::var_os(CODEX_WRITER_MARKER).is_none() {
        return;
    }
    use std::io::{Read, Write};
    if std::io::stdout().write_all(b"ready").is_err() || std::io::stdout().flush().is_err() {
        std::process::exit(1);
    }
    let mut buffer = [0_u8; 64];
    loop {
        match std::io::stdin().read(&mut buffer) {
            Ok(0) => std::process::exit(0),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => std::process::exit(0),
        }
    }
}

#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static OFFLINE_CODEX_WRITER: extern "C" fn() = hold_codex_writer;

impl CodexProcess {
    pub(super) fn new(root: &std::path::Path, arguments: &[&str]) -> Self {
        use std::io::Read;
        let program = root.join("writer/codex");
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        #[cfg(target_os = "linux")]
        let mut child = {
            std::fs::copy("/bin/bash", &program).unwrap();
            std::process::Command::new(&program)
                .args(["-c", "printf ready; IFS= read -r release", "codex"])
                .args(arguments)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        #[cfg(target_os = "macos")]
        let mut child = {
            std::hint::black_box(hold_codex_writer as extern "C" fn());
            // Copying and ad-hoc-signing Apple's arm64e `/bin/bash` is killed
            // by AMFI on Apple Silicon. Reuse the arm64 test binary instead.
            if !program.exists() {
                std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
            }
            std::process::Command::new(&program)
                .args(arguments)
                .env(CODEX_WRITER_MARKER, "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut ready = [0; 5];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(&ready, b"ready");
        Self(child)
    }

    fn refusal(&self) -> String {
        let pid = self.0.id();
        format!(
            "Codex is still running this conversation (process {pid}). Stop process {pid}, then try again."
        )
    }
}

impl Drop for CodexProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Startup and a lost/unlinked endpoint can leave a writer alive with no
/// served socket. The same ChatStart must refuse until that writer exits.
#[test]
fn codex_start_refuses_a_surviving_process_then_starts_after_it_exits() {
    let Some(root) = isolated("codex_start_refuses_a_surviving_process_then_starts_after_it_exits")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let old_socket = fixture.socket().to_owned();
    fixture.source.owned_codex_listener = None;
    let named = CodexProcess::new(&root, &[old_socket.to_str().unwrap()]);
    assert!(!old_socket.exists());
    let failure = codex_start(&fixture).unwrap_err();
    assert!(
        failure.retryable,
        "the same pane can retry after its writer exits"
    );
    assert!(
        failure.message.ends_with(&named.refusal()),
        "{}",
        failure.message
    );
    // A stale saved boot is no permission to replace this boot's orphaned
    // app-server, even after its ownership record and socket disappeared.
    fixture.source.proof.as_mut().unwrap().boot_id = crate::model::BootId::new("earlier-boot");
    let stale_failure = codex_start(&fixture).unwrap_err();
    assert!(stale_failure.retryable);
    assert!(
        stale_failure.message.ends_with(&named.refusal()),
        "{}",
        stale_failure.message
    );
    assert!(!root.join("started-argv").exists());
    assert!(fixture.host.lock().unwrap().chat_spawning.is_empty());
    drop(named);
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_start_legacy_pane_without_a_surviving_process_starts() {
    let Some(root) = isolated("codex_start_legacy_pane_without_a_surviving_process_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.owned_codex_listener = None;
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_start_earlier_boot_legacy_pane_starts() {
    let Some(root) = isolated("codex_start_earlier_boot_legacy_pane_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let mut record = fixture.record(current(), current());
    record.remove(&registry::directory(Kind::Native).unwrap());
    record.boot = crate::model::BootId::new("earlier-boot");
    record
        .create(&registry::directory(Kind::Native).unwrap())
        .unwrap();
    fixture.source.proof.as_mut().unwrap().boot_id = record.boot;
    fixture.source.owned_codex_listener = None;
    assert_codex_started(&fixture, &root);
}

#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn codex_start_legacy_pane_with_an_ended_holder_record_starts() {
    let Some(root) = isolated("codex_start_legacy_pane_with_an_ended_holder_record_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.record(exited(i32::MAX - 1), exited(i32::MAX - 2));
    fixture.source.owned_codex_listener = None;
    let control = registry::socket(
        &registry::directory(Kind::Native).unwrap(),
        fixture.source.id,
    );
    drop(registry::bind(&control).unwrap());
    assert_codex_started(&fixture, &root);
}

#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn codex_start_paired_console_without_surviving_execution_starts() {
    let Some(root) = isolated("codex_start_paired_console_without_surviving_execution_starts")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            fixture.source.id,
            fixture.source.launch.recipe.clone(),
            None,
        )
        .session,
    ));
    std::os::unix::fs::symlink(root.join("missing-socket"), fixture.socket()).unwrap();
    assert_codex_started(&fixture, &root);
}

/// Reopening a conversation whose pane closed after losing its owner: that
/// owner left no receipt, and the old refusal asked the user to restore the
/// pane they had just closed and close it again. It reopens, and starts.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
#[test]
fn codex_picker_resume_of_an_ended_pane_starts() {
    let Some(root) = isolated("codex_picker_resume_of_an_ended_pane_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap();
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .unwrap() else {
        panic!("expected a prepared resume");
    };
    assert_ne!(session.id, fixture.source.id);
    // The same conversation, on a listener of its own.
    assert_eq!(session.launch.provider, Provider::Codex);
    assert_eq!(session.launch.session_id, fixture.source.launch.session_id);
    assert!(session.owned_codex_listener.is_none());
    fixture.source = session;
    assert_codex_started(&fixture, &root);
}

#[cfg(target_os = "linux")]
fn assert_codex_resume_with_ended_holder(
    mut fixture: Fixture,
    root: &std::path::Path,
    record: &Record,
) {
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .expect("Prepare must accept the proved end of this Codex execution") else {
        panic!("expected a prepared resume");
    };
    assert_ne!(session.id, fixture.source.id);
    assert_eq!(session.launch.session_id, fixture.source.launch.session_id);
    let directory = registry::directory(record.kind).unwrap();
    assert_eq!(
        registry::execution_record(&registry::socket(&directory, record.terminal)).unwrap(),
        Some(record.clone()),
        "the check needs the original discovery record to remain after Prepare"
    );
    fixture.source = session;
    assert_codex_started(&fixture, root);
}

#[cfg(target_os = "linux")]
#[test]
fn codex_picker_resume_after_native_holder_pid_reuse_starts() {
    use std::os::unix::process::CommandExt;

    let Some(root) = isolated("codex_picker_resume_after_native_holder_pid_reuse_starts") else {
        return;
    };
    let fixture = codex_start_fixture(&root);
    let replacement = CodexProcess(
        std::process::Command::new("/bin/cat")
            .process_group(0)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut old = registry::Process::read(replacement.0.id() as i32).unwrap();
    // Model reuse of the numeric PID by the unrelated group leader above.
    old.start = old
        .start
        .checked_sub(1)
        .filter(|start| *start != 0)
        .unwrap();
    let record = fixture.record(old, exited(i32::MAX - 1));
    assert!(chat::runtime::codex_execution_abandoned(&record.holder, &record.root).unwrap());
    assert!(!chat::runtime::retained_actor_abandoned(&record.holder, &record.root).unwrap());
    assert_codex_resume_with_ended_holder(fixture, &root, &record);
}

#[cfg(target_os = "linux")]
#[test]
fn codex_picker_resume_with_ended_same_boot_console_record_starts() {
    let Some(root) = isolated("codex_picker_resume_with_ended_same_boot_console_record_starts")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            fixture.source.id,
            fixture.source.launch.recipe.clone(),
            None,
        )
        .session,
    ));
    let record = Record {
        version: 4,
        build: None,
        kind: Kind::Terminal,
        application: crate::instance::APPLICATION_ID.into(),
        boot: crate::daemon::read_boot_id().unwrap(),
        terminal: fixture.source.id,
        holder: exited(i32::MAX - 1),
        root: exited(i32::MAX - 2),
    };
    let directory = registry::directory(Kind::Terminal).unwrap();
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    record.create(&directory).unwrap();
    assert!(chat::runtime::codex_execution_abandoned(&record.holder, &record.root).unwrap());
    assert_codex_resume_with_ended_holder(fixture, &root, &record);
}

#[test]
fn codex_picker_resume_with_earlier_boot_console_evidence_starts() {
    let Some(root) = isolated("codex_picker_resume_with_earlier_boot_console_evidence_starts")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let mut proof = fixture.source.proof.clone().unwrap();
    proof.boot_id = crate::model::BootId::new("prior-boot");
    fixture.source.proof = Some(proof.clone());
    fixture
        .source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator = proof.clone();
    let console_id = fixture.source.id;
    let mut console = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        console_id,
        fixture.source.launch.recipe.clone(),
        None,
    )
    .session;
    console.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation,
    };
    fixture.source.terminal = Some(Box::new(console));
    let directory = registry::directory(Kind::Terminal).unwrap();
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    Record {
        version: 4,
        build: None,
        kind: Kind::Terminal,
        application: crate::instance::APPLICATION_ID.into(),
        boot: proof.boot_id,
        terminal: console_id,
        holder: current(),
        root: current(),
    }
    .create(&directory)
    .unwrap();
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .unwrap() else {
        panic!("expected a prepared resume");
    };
    fixture.source = session;
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_picker_reports_unreadable_console_evidence() {
    let Some(root) = isolated("codex_picker_reports_unreadable_console_evidence") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let console = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        fixture.source.id,
        fixture.source.launch.recipe.clone(),
        None,
    )
    .session;
    let directory = registry::directory(Kind::Terminal).unwrap();
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    let path = registry::socket(&directory, console.id).with_extension("json");
    std::fs::write(&path, "unreadable record").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    fixture.source.terminal = Some(Box::new(console));
    let failure = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .unwrap_err();
    assert!(
        failure.message.contains("Cannot read holder record"),
        "{}",
        failure.message
    );
    assert!(!root.join("started-argv").exists());
}

#[test]
fn codex_start_legacy_equals_endpoint_without_survivors_starts() {
    let Some(root) = isolated("codex_start_legacy_equals_endpoint_without_survivors_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.launch.recipe.arguments =
        vec![format!("--remote=unix://{}", fixture.socket().display())];
    fixture.source.owned_codex_listener = None;
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_picker_resume_of_an_ended_legacy_pane_starts() {
    let Some(root) = isolated("codex_picker_resume_of_an_ended_legacy_pane_starts") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.owned_codex_listener = None;
    // The legacy picker performs this transformation without PrepareResume.
    fixture.source.reset_owned_codex_listener();
    fixture.source.id = TerminalId::new();
    fixture.source.proof = None;
    fixture.source.terminal = None;
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_start_brand_new_conversation_needs_no_old_execution_evidence() {
    let Some(root) = isolated("codex_start_brand_new_conversation_needs_no_old_execution_evidence")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.source.launch.session_id = None;
    fixture.source.proof = None;
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_start_refuses_unreadable_listener_evidence() {
    let Some(root) = isolated("codex_start_refuses_unreadable_listener_evidence") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    // ELOOP is unreadable evidence, rather than a missing/ended listener.
    let looped = root.join("loop");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    let socket = looped
        .join(format!("cagents-codex-{}", fixture.source.id))
        .join("control.sock");
    fixture.source.launch.recipe.arguments[1] = format!("unix://{}", socket.display());
    fixture.source.owned_codex_listener.as_mut().unwrap().socket = socket;
    assert!(fixture.source.owns_codex_listener());
    let failure = codex_start(&fixture).unwrap_err();
    assert!(
        failure
            .message
            .contains("Cannot read Codex listener target"),
        "{}",
        failure.message
    );
    assert!(!root.join("started-argv").exists());
}

#[test]
fn codex_start_refuses_a_bound_unlinked_published_target() {
    let Some(root) = isolated("codex_start_refuses_a_bound_unlinked_published_target") else {
        return;
    };
    let fixture = codex_start_fixture(&root);
    let target = root.join("published.sock");
    let _server = crate::descriptor::bind(&target).unwrap();
    std::os::unix::fs::symlink(&target, fixture.socket()).unwrap();
    std::fs::remove_file(&target).unwrap();
    let failure = codex_start(&fixture).unwrap_err();
    #[cfg(target_os = "linux")]
    assert!(
        failure.message.ends_with(&format!(
            "Codex is still serving this conversation at {}. Stop that server, then try again.",
            target.display()
        )),
        "{}",
        failure.message
    );
    #[cfg(target_os = "macos")]
    assert!(
        failure
            .message
            .contains("previous Codex execution still has live processes"),
        "{}",
        failure.message
    );
    assert!(
        std::fs::symlink_metadata(fixture.socket())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!root.join("started-argv").exists());
}

#[test]
fn codex_start_joins_a_served_listener_without_launching() {
    let Some(root) = isolated("codex_start_joins_a_served_listener_without_launching") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let target = root.join("published.sock");
    let _server = crate::descriptor::bind(&target).unwrap();
    std::os::unix::fs::symlink(&target, fixture.socket()).unwrap();
    // Missing old ownership evidence must not block an existing attachment.
    fixture.source.owned_codex_listener = None;
    let response = codex_start(&fixture).unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    assert!(!root.join("started-argv").exists());
    assert!(
        std::fs::symlink_metadata(
            root.join(format!("cagents-codex-{}", fixture.source.id))
                .join("control.sock")
        )
        .is_ok()
    );
    let handle = fixture.host.lock().unwrap().chats[&fixture.source.id]
        .handle()
        .clone();
    handle.close().unwrap();
}

#[test]
fn codex_picker_resume_refuses_the_old_panes_surviving_marked_process() {
    let Some(root) = isolated("codex_picker_resume_refuses_the_old_panes_surviving_marked_process")
    else {
        return;
    };
    let fixture = codex_start_fixture(&root);
    let socket = fixture.socket().to_str().unwrap();
    let writer = CodexProcess::new(&root, &["app-server", "--listen", socket]);
    let failure = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    )
    .unwrap_err();
    assert!(
        failure.retryable,
        "the same saved source can retry after its writer exits"
    );
    assert!(
        failure.message.ends_with(&writer.refusal()),
        "{}",
        failure.message
    );
    assert!(!root.join("started-argv").exists());
    assert!(fixture.host.lock().unwrap().chat_spawning.is_empty());
    drop(writer);
    let retry = process_inner(
        &fixture.host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.source.clone(),
        },
    );
    let ServerResponse::ChatResumePrepared { session } = retry.unwrap() else {
        panic!("the old allocation was not prepared after its writer exited");
    };
    assert_ne!(session.id, fixture.source.id);
    assert_eq!(session.launch.session_id, fixture.source.launch.session_id);
    assert!(!root.join("started-argv").exists());
}

#[test]
fn codex_picker_resume_refuses_a_terminal_writer_by_thread_id() {
    let Some(root) = isolated("codex_picker_resume_refuses_a_terminal_writer_by_thread_id") else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    let writer = CodexProcess::new(
        &root,
        &[
            "resume",
            fixture.source.launch.session_id.as_deref().unwrap(),
        ],
    );
    // The legacy picker chooses a new pane and drops endpoint provenance. The
    // conversation ID still identifies the writer using the user's daemon.
    fixture.source.reset_owned_codex_listener();
    fixture.source.id = TerminalId::new();
    fixture.source.proof = None;
    let failure = codex_start(&fixture).unwrap_err();
    assert!(
        failure.message.ends_with(&writer.refusal()),
        "{}",
        failure.message
    );
    assert!(!root.join("started-argv").exists());
    assert!(fixture.host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn codex_picker_resume_refuses_a_live_terminals_recorded_conversation() {
    let Some(root) = isolated("codex_picker_resume_refuses_a_live_terminals_recorded_conversation")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.host.lock().unwrap().register_client(1);
    let terminal = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    )
    .session;
    let terminal_id = terminal.id;
    crate::host::state::spawn_terminal(&fixture.host, 1, terminal, Default::default()).unwrap();
    let handle = {
        let mut state = fixture.host.lock().unwrap();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        let mut recorded = fixture.source.launch.recipe.clone();
        recorded.arguments = vec![
            "resume".into(),
            fixture.source.launch.session_id.clone().unwrap(),
        ];
        terminal.session.resume_hint = crate::model::agent_recovery::hint_from_launch(&recorded);
        assert!(terminal.session.resume_hint.is_some());
        terminal.handle.clone()
    };
    // Close uses the same recorded terminal ownership evidence; otherwise it
    // could classify this conversation as lost while the CLI still owns it.
    close_retained_from_pane(&fixture.host, &fixture.source).unwrap_err();
    assert!(fixture.socket().parent().unwrap().exists());
    // The recorded launch can also be an interpreter, before its native
    // child publishes a marker. Exercise the recipe fallback without a hint.
    {
        let mut state = fixture.host.lock().unwrap();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.session.resume_hint = None;
        terminal.session.launch.program = "bun".into();
        terminal.session.launch.arguments = vec![
            "/path/codex.js".into(),
            "resume".into(),
            fixture.source.launch.session_id.clone().unwrap(),
        ];
    }
    fixture.source.reset_owned_codex_listener();
    fixture.source.id = TerminalId::new();
    fixture.source.proof = None;
    let failure = codex_start(&fixture).unwrap_err();
    assert!(
        failure.message.ends_with(&format!(
            "Codex is still running this conversation in terminal {terminal_id}. Close that terminal, then try again."
        )),
        "{}",
        failure.message
    );
    assert!(!root.join("started-argv").exists());
    assert!(fixture.host.lock().unwrap().chat_spawning.is_empty());
    handle.shutdown().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "the terminal did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_start_ignores_an_ordinary_process_merely_mentioning_the_listener() {
    let Some(root) =
        isolated("codex_start_ignores_an_ordinary_process_merely_mentioning_the_listener")
    else {
        return;
    };
    use std::io::Read;
    let fixture = codex_start_fixture(&root);
    let mut mention = CodexProcess(
        std::process::Command::new("/bin/bash")
            .args(["-c", "printf ready; IFS= read -r release"])
            .arg(fixture.socket())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = [0; 5];
    mention
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready");
    assert_codex_started(&fixture, &root);
    assert!(mention.0.try_wait().unwrap().is_none());
}

#[test]
fn codex_start_waits_for_a_live_paired_console_without_a_holder_record() {
    let Some(root) =
        isolated("codex_start_waits_for_a_live_paired_console_without_a_holder_record")
    else {
        return;
    };
    let mut fixture = codex_start_fixture(&root);
    fixture.host.lock().unwrap().register_client(1);
    let terminal = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        fixture.source.id,
        crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    )
    .session;
    let descriptor =
        crate::host::state::spawn_terminal(&fixture.host, 1, terminal, Default::default()).unwrap();
    fixture.source.terminal = Some(Box::new(descriptor.session));
    let id = fixture.source.id;
    let handle = fixture.host.lock().unwrap().terminals[&id].handle.clone();
    assert!(
        registry::execution_record(&registry::socket(
            &registry::directory(Kind::Terminal).unwrap(),
            id
        ))
        .unwrap()
        .is_none(),
        "the fixture must exercise an in-process console"
    );
    let failure = codex_start(&fixture).unwrap_err();
    assert!(
        failure
            .message
            .contains("The paired Codex console is still live"),
        "{}",
        failure.message
    );
    // The client descriptor can lag this daemon's live console, just as it
    // can lag an orphaned server. Its boot must not overrule the live handle.
    if let crate::model::TerminalContinuity::Live { boot_id, .. } =
        &mut fixture.source.terminal.as_mut().unwrap().continuity
    {
        *boot_id = crate::model::BootId::new("stale-console-boot");
    } else {
        panic!("spawned console must have live continuity");
    }
    let stale_failure = codex_start(&fixture).unwrap_err();
    assert!(
        stale_failure
            .message
            .contains("The paired Codex console is still live"),
        "{}",
        stale_failure.message
    );
    assert!(!root.join("started-argv").exists());
    assert!(fixture.socket().parent().unwrap().is_dir());
    assert!(
        registry::execution_record(&registry::socket(
            &registry::directory(Kind::Native).unwrap(),
            id
        ))
        .unwrap()
        .is_none()
    );
    {
        let state = fixture.host.lock().unwrap();
        assert!(state.chat_spawning.is_empty());
        assert!(state.chats.is_empty());
    }
    handle.shutdown().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "the paired console did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    fixture.host.lock().unwrap().terminals.remove(&id);
    assert_codex_started(&fixture, &root);
}

#[test]
fn codex_retained_processes_do_not_claim_an_unbound_socket_is_serving() {
    let Some(root) = isolated("codex_retained_processes_do_not_claim_an_unbound_socket_is_serving")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    fixture.record(current(), current());
    assert!(!fixture.socket().exists());
    let failure = require_ended_codex_execution(
        &fixture.host,
        &fixture.source,
        &crate::daemon::read_boot_id().unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "The previous Codex execution still has live processes. Wait for them to finish, then try again."
    );
}

/// A process still starting clears in a moment. Close says to try again
/// then, not to wait for a restart, as it does when nothing can tell.
#[test]
fn a_close_that_finds_a_process_starting_asks_to_try_again() {
    let session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Codex,
            session_id: None,
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: std::env::temp_dir(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let starting = lost_execution_refusal(&session, Holds::Starting);
    assert!(starting.contains("again in a moment"), "{starting}");
    assert!(!starting.contains("restart"), "{starting}");
    let unproved = lost_execution_refusal(&session, Holds::Unproved);
    assert!(unproved.contains("restarts"), "{unproved}");
}
