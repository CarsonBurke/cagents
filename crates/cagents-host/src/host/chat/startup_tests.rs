use super::*;
use crate::chat::protocol::{ExecutionContext, LaunchCleanup, LaunchOutcome};
use crate::model::{HostIncarnation, HostSessionId, LaunchRecipe};
use std::{
    cell::RefCell,
    os::unix::fs::PermissionsExt,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct StartupFailure {
    provider: Mutex<Option<Handle>>,
    attempts: AtomicUsize,
    ready: AtomicBool,
    before_cleanup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LaunchCleanup for StartupFailure {
    fn cleanup(&self) -> Result<LaunchOutcome, String> {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        let before_cleanup = self.before_cleanup.lock().unwrap().take();
        if let Some(before_cleanup) = before_cleanup {
            before_cleanup();
        }
        if self.ready.load(Ordering::Relaxed) {
            self.provider.lock().unwrap().as_ref().unwrap().cleanup()
        } else if attempt == 0 {
            Ok(LaunchOutcome::Uncertain)
        } else {
            Err("fixture cleanup has not settled".into())
        }
    }
}

thread_local! {
    static FAIL_AFTER_SPAWN: RefCell<Option<Arc<StartupFailure>>> = const { RefCell::new(None) };
}

pub(super) fn fail_managed_start_after_spawn(
    execution: &Option<Arc<ExecutionContext>>,
    handle: Result<Handle, String>,
) -> Result<Handle, String> {
    let Some(failure) = FAIL_AFTER_SPAWN.take() else {
        return handle;
    };
    let handle = handle?;
    assert!(
        handle.provider_process().is_some(),
        "fixture must spawn a provider"
    );
    *failure.provider.lock().unwrap() = Some(handle);
    execution.as_ref().unwrap().claim_owner(failure);
    Err("fixture startup failed after spawning".into())
}

struct FailedPane {
    host: SharedHost,
    source: Session,
    agent: crate::model::AgentId,
    failure: Arc<StartupFailure>,
    lease: crate::daemon::HostLease,
}

fn failed_managed_pane() -> FailedPane {
    use super::super::agent_execution;
    use crate::agent_execution::{HostedSession, Origin};
    use crate::daemon::holder_registry::{self, Kind};

    let (host, mut request, path) = agent_execution::tests::fixture();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, host.lock().unwrap().proof()).unwrap();
    crate::secure_file::prepare_private_directory(
        &holder_registry::directory(Kind::Native).unwrap(),
    )
    .unwrap();
    request.idempotency_key = uuid::Uuid::new_v4().to_string();
    let registry = agent_execution::registry(&host).unwrap();
    let agent = registry
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, 0)
        .unwrap()
        .agent;
    let mut source = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        agent.spec.target.directory,
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    assert!(source.proof.is_none(), "a fresh pane has no daemon proof");
    source.launch.recipe.program = path
        .parent()
        .unwrap()
        .join("bin/claude")
        .to_str()
        .unwrap()
        .into();
    registry
        .lock()
        .unwrap()
        .bind_agent(agent.id, None, HostedSession::Chat(source.clone()))
        .unwrap();
    let failure = Arc::new(StartupFailure::default());
    FAIL_AFTER_SPAWN.set(Some(failure.clone()));
    assert!(
        start(
            &host,
            1,
            source.clone(),
            None,
            false,
            None,
            Default::default()
        )
        .unwrap_err()
        .message
        .contains("fixture startup failed after spawning")
    );
    FailedPane {
        host,
        source,
        agent: agent.id,
        failure,
        lease,
    }
}

#[test]
fn managed_pane_retries_the_original_cleanup_before_replacing_its_provider() {
    if super::super::agent_execution::tests::isolated(
        "host::chat::startup_tests::managed_pane_retries_the_original_cleanup_before_replacing_its_provider",
    )
    .is_some()
    {
        return;
    }
    let FailedPane {
        host,
        source,
        failure,
        lease: _lease,
        ..
    } = failed_managed_pane();
    let start = || {
        start(
            &host,
            1,
            source.clone(),
            None,
            false,
            None,
            Default::default(),
        )
    };
    assert!(
        start()
            .unwrap_err()
            .message
            .contains("fixture cleanup has not settled")
    );
    assert_eq!(failure.attempts.load(Ordering::Relaxed), 2);
    let original = failure.provider.lock().unwrap().as_ref().unwrap().clone();
    assert!(!original.is_completed());
    assert!(!host.lock().unwrap().chats.contains_key(&source.id));

    failure.ready.store(true, Ordering::Relaxed);
    let closing_host = host.clone();
    let closing_source = source.clone();
    *failure.before_cleanup.lock().unwrap() = Some(Box::new(move || {
        assert!(
            close_retained_from_pane(&closing_host, &closing_source)
                .unwrap_err()
                .contains("another transition is pending"),
            "Close must wait for the retry's exact cleanup claim",
        );
        assert!(
            closing_host
                .lock()
                .unwrap()
                .native_actor_startups
                .contains_key(&closing_source.id)
        );
    }));
    assert!(matches!(
        start().unwrap(),
        ServerResponse::ChatAttached { .. }
    ));
    assert!(original.is_completed());
    assert_eq!(failure.attempts.load(Ordering::Relaxed), 3);
    let state = host.lock().unwrap();
    assert!(state.native_actor_startups.is_empty());
    let replacement = state.chats[&source.id].handle();
    assert_ne!(original.provider_process(), replacement.provider_process());
    drop(state);
    replacement.close().unwrap();
}

#[test]
fn daemon_upgrade_keeps_the_unpublished_startup_cleanup_owner() {
    use super::super::state::LOCAL_STARTUP_CLEANUP_MESSAGE;
    use crate::terminal_ipc::{ClientRequest, SHUTDOWN_VERSION, ShutdownOperation};

    if super::super::agent_execution::tests::isolated(
        "host::chat::startup_tests::daemon_upgrade_keeps_the_unpublished_startup_cleanup_owner",
    )
    .is_some()
    {
        return;
    }
    let FailedPane {
        host,
        source,
        failure,
        lease: _lease,
        ..
    } = failed_managed_pane();
    let capability = {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        assert!(state.chat_spawning.is_empty());
        assert!(!state.chats.contains_key(&source.id));
        state.shutdown_preflight(Instant::now()).unwrap().capability
    };

    for request in [
        ClientRequest::UpgradeImpact {
            policy: crate::update::impact::Policy::Interrupt,
        },
        ClientRequest::Shutdown,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Confirm {
                capability: capability.clone(),
            },
        },
        ClientRequest::PrepareUpgrade {
            capability: capability.clone(),
            relaunch_agents: false,
        },
    ] {
        let error = super::super::client::process_request(&host, 1, request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(error.retryable);
        assert_eq!(error.message, LOCAL_STARTUP_CLEANUP_MESSAGE);
    }
    let error = super::super::state::prepare_upgrade(&host, capability, false).unwrap_err();
    assert_eq!(error.message, LOCAL_STARTUP_CLEANUP_MESSAGE);
    let state = host.lock().unwrap();
    assert!(!state.shutting_down());
    assert!(state.native_actor_startups.contains_key(&source.id));
    drop(state);
    assert!(
        !failure
            .provider
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_completed()
    );

    failure.ready.store(true, Ordering::Relaxed);
    close_retained_from_pane(&host, &source).unwrap();
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
    let (response, _, _) = super::super::client::process_request(
        &host,
        1,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::ShutdownPreflight(_)));
}

#[test]
fn both_close_paths_retire_a_failed_managed_pane_after_proving_cleanup() {
    use super::super::agent_execution;
    use crate::agent_execution::{Authority, Operation, Reply};

    if agent_execution::tests::isolated(
        "host::chat::startup_tests::both_close_paths_retire_a_failed_managed_pane_after_proving_cleanup",
    )
    .is_some()
    {
        return;
    }
    for from_pane in [true, false] {
        let FailedPane {
            host,
            source,
            agent: id,
            failure,
            lease: _lease,
        } = failed_managed_pane();
        let close = || {
            if from_pane {
                close_retained_from_pane(&host, &source)
            } else {
                match agent_execution::process(&host, Authority::default(), Operation::Close(id))? {
                    Reply::Closed(agent) if agent.closed => Ok(()),
                    reply => panic!("unexpected close response: {reply:?}"),
                }
            }
        };
        assert!(
            close()
                .unwrap_err()
                .contains("fixture cleanup has not settled")
        );
        assert!(
            host.lock()
                .unwrap()
                .native_actor_startups
                .contains_key(&source.id)
        );
        failure.ready.store(true, Ordering::Relaxed);
        close().unwrap();
        let registry = agent_execution::registry(&host).unwrap();
        assert!(registry.lock().unwrap().agent(id).unwrap().closed);
        assert!(
            !host
                .lock()
                .unwrap()
                .native_actor_startups
                .contains_key(&source.id)
        );
    }
}

#[test]
fn a_startup_receipt_cannot_retire_a_different_durable_source() {
    use super::super::agent_execution;
    use crate::agent_execution::HostedSession;

    if agent_execution::tests::isolated(
        "host::chat::startup_tests::a_startup_receipt_cannot_retire_a_different_durable_source",
    )
    .is_some()
    {
        return;
    }
    let FailedPane {
        host,
        source,
        agent: id,
        failure,
        lease: _lease,
    } = failed_managed_pane();
    let original = HostedSession::Chat(source.clone());
    let mut other = source.clone();
    other
        .launch
        .recipe
        .arguments
        .push("--another-launch".into());
    let other = HostedSession::Chat(other);
    let registry = agent_execution::registry(&host).unwrap();
    registry
        .lock()
        .unwrap()
        .bind_agent(id, Some(&original), other.clone())
        .unwrap();

    failure.ready.store(true, Ordering::Relaxed);
    assert!(
        close_retained_from_pane(&host, &source)
            .unwrap_err()
            .contains("another exact descriptor")
    );
    let mut store = registry.lock().unwrap();
    assert!(!store.agent(id).unwrap().closed);
    store.bind_agent(id, Some(&other), original).unwrap();
    drop(store);

    close_retained_from_pane(&host, &source).unwrap();
    assert!(registry.lock().unwrap().agent(id).unwrap().closed);
}

#[test]
fn a_failed_codex_start_fences_its_terminal_and_cli_alias() {
    use crate::model::{TerminalContinuity, TerminalSession};

    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("managed-start"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    let mut source = chat::fresh_session(
        Provider::Codex,
        TerminalId::new(),
        "/var/tmp".into(),
        &crate::account::Account::system(Provider::Codex),
    )
    .unwrap();
    source.proof = Some(state.proof().clone());
    let thread = uuid::Uuid::new_v4().to_string();
    source.launch.session_id = Some(thread.clone());
    state.native_actor_startups.insert(
        source.id,
        retained_actor::Startup {
            local: true,
            owned_codex: None,
            source: source.clone(),
            requested: source.clone(),
            context: Arc::new(ExecutionContext::default()),
            failed_close: None,
        },
    );
    let mut terminal = TerminalSession {
        id: source.id,
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        resume_hint: None,
        transcript_path: None,
        continuity: TerminalContinuity::Live {
            host_session_id: state.proof().host_session_id.clone(),
            boot_id: state.proof().boot_id.clone(),
            host_incarnation: state.proof().host_incarnation.clone(),
        },
        launch: LaunchRecipe {
            program: "codex".into(),
            arguments: vec!["resume".into(), thread],
            working_directory: "/var/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
    };
    assert!(state.reserve_spawn_of(&terminal).is_err());
    terminal.id = TerminalId::new();
    assert!(state.reserve_spawn_of(&terminal).is_err());
    state.native_actor_startups.clear();
    // Nor beside another pane's claim on the conversation, unless that pane
    // only reads it.
    source.id = TerminalId::new();
    state.chat_spawning.insert(source.id, source.clone());
    assert!(state.reserve_spawn_of(&terminal).is_err());
    state
        .chat_spawning
        .hold(source.id, source.clone(), capacity::Holder::Reader);
    state.reserve_spawn_of(&terminal).unwrap();
}

/// The inventory lists a chat as soon as its start has reserved it. A window
/// that asks for it then is told to ask again, not that nothing has it.
#[test]
fn a_chat_that_is_still_starting_is_to_be_asked_for_again() {
    let host = super::super::service::test_host();
    for (provider, id) in [
        (Provider::Codex, "thread"),
        (
            Provider::Antigravity,
            "a0f1c1f4-3b1c-4f8a-9f43-0a2f1f0e7c11",
        ),
    ] {
        let starting = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider,
                recipe: LaunchRecipe {
                    program: "fixture".into(),
                    arguments: Vec::new(),
                    working_directory: "/var/tmp".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(id.into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let listed = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.chat_spawning.insert(starting.id, starting.clone());
            chat_list_inventory(&state)
                .into_iter()
                .find(|listed| listed.id == starting.id)
                .expect("the inventory lists it")
        };
        let refused = process(&host, 1, ClientRequest::ChatAttach { session: listed }).unwrap_err();
        assert!(
            refused.retryable && refused.message.starts_with(chat::OWNERSHIP_CHANGING),
            "{provider:?}: {refused:?}"
        );
    }
}

#[test]
fn managed_codex_start_releases_bundle_lease_before_provider_spawn() {
    const CHILD: &str = "CAGENTS_MANAGED_CODEX_START_TEST";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::chat::startup_tests::managed_codex_start_releases_bundle_lease_before_provider_spawn",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("TMPDIR", directory.path())
            .env("PATH", "/usr/bin:/bin")
            .spawn()
            .unwrap();
        // A nested flock waits forever. Keep the regression bounded and reap
        // its isolated process so it cannot strand an account lock in the suite.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "managed Codex startup fixture failed");
                return;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("managed Codex startup blocked on the account lifecycle lock");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    let homes = crate::account::home::Homes::installation().unwrap();
    let store = crate::account::registry::Store::installation().unwrap();
    let (_, home) = store
        .create_pending(&homes, Provider::Codex, 1, || {
            homes.create(Provider::Codex, None)
        })
        .unwrap();
    let directory = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    // Pass executable validation, but fail exec in the holder because the
    // interpreter is absent. This reaches both account leases without a CLI.
    let program = directory.join("codex");
    std::fs::write(&program, "#!/cagents-test-missing-interpreter\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let session = Session {
        id: TerminalId::new(),
        native_continuity: Default::default(),
        owned_codex_listener: None,
        proof: None,
        terminal: None,
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                program: program.to_str().unwrap().into(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: directory.clone(),
                environment: BTreeMap::from([("CODEX_HOME".into(), home.to_str().unwrap().into())]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        HostSessionProof {
            host_session_id: HostSessionId::new("managed-start"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
    )));
    let failure = start(&host, 1, session, None, false, None, Default::default()).unwrap_err();
    assert_eq!(
        failure.message,
        format!(
            "Native holder startup failed: {}",
            std::io::Error::from_raw_os_error(libc::ENOENT)
        ),
        "startup must reach the holder's provider-spawn attempt"
    );
    assert!(directory.join(".agents/skills/cagents/SKILL.md").is_file());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    // A failed native start must also leave the global lease available for
    // ordinary terminal starts and account operations.
    let environment = BTreeMap::from([("CODEX_HOME".into(), home.to_str().unwrap().into())]);
    assert!(
        crate::account::registry::authorize_spawn(&environment, None, "", &[])
            .unwrap()
            .is_some()
    );
}
