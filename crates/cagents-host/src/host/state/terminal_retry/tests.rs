use super::*;
use crate::{
    host::{fixture_test, model::Registry, workspace},
    model::{
        BootId, CardKind, ChannelId, HostIncarnation, HostSessionId, LaunchRecipe, ProjectKind,
    },
    repository::CommandSpec,
    terminal::RenderStreamFixture,
    workspace_model::views::{CapturedTerminalSource, Pane},
};

struct Fixture {
    directory: tempfile::TempDir,
    host: SharedHost,
    request: TerminalRetryRequest,
    source: TerminalSession,
}

impl Fixture {
    fn new(continuity: impl FnOnce(&LaunchRecipe) -> TerminalContinuity) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut state = HostState::new(proof("current"));
        state.recovery_socket = Some(root.join("daemon.sock"));
        assert!(state.install_model(Registry::at(&root.join("model.sqlite3")).unwrap()));
        state.register_client(1);
        let host = Arc::new(HostLock::new(state));
        workspace::edit(
            &host,
            1,
            ModelEdit::OpenProject {
                repository: root.clone(),
                name: "Device".into(),
                kind: ProjectKind::Folder,
            },
        )
        .unwrap();
        let launch = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "printf 'fixture retry\n'; read line".into()],
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let source = TerminalSession {
            id: TerminalId::new(),
            continuity: continuity(&launch),
            launch,
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            predecessor: None,
            recovery_origin: None,
        };
        let scope = Scope::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        let model = workspace::edit(
            &host,
            1,
            ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: CardId::new(),
                    title: "Offline terminal".into(),
                    user_title: None,
                    scope: None,
                    kind: CardKind::Terminal(source.clone()),
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                }],
                closed: vec![],
            },
        )
        .unwrap();
        let request = TerminalRetryRequest {
            capture: CapturedTerminalSource {
                registry: model.identity,
                repository: root,
                scope,
                model_sequence: model.sequence,
                view_revision: model.views[0].revision,
                before: Box::new(model.views[0].panes[0].clone()),
            },
            operation: Uuid::new_v4(),
            options: TerminalSpawnOptions::default(),
        };
        Self {
            directory,
            host,
            request,
            source,
        }
    }

    fn retry(&self, request: &TerminalRetryRequest) -> Result<TerminalRetryResult, ProtocolError> {
        retry_with(&self.host, request, &|| false, &evidence())
    }

    fn competing_request(&self) -> TerminalRetryRequest {
        TerminalRetryRequest {
            operation: Uuid::new_v4(),
            ..self.request.clone()
        }
    }

    fn current(&self) -> TerminalSession {
        let (view, _) = workspace::view(&self.host, &self.request.capture.scope).unwrap();
        let CardKind::Terminal(session) = view.unwrap().panes.remove(0).kind else {
            panic!("terminal pane")
        };
        session
    }

    fn close(&self) -> ModelEdit {
        let capture = &self.request.capture;
        let basis = self
            .host
            .lock()
            .unwrap()
            .terminal_removal_basis(&self.source)
            .unwrap();
        ModelEdit::ChangeView {
            scope: capture.scope.clone(),
            expected_revision: capture.view_revision,
            operation: Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: capture.registry,
                repository: capture.repository.clone(),
                before: (*capture.before).clone(),
                terminal: Some(basis),
                capture: Some(capture.clone()),
            },
        }
    }
}

fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(incarnation),
        boot_id: BootId::new("device-fixture"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn proof_backed(proof: HostSessionProof) -> TerminalContinuity {
    TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    }
}

fn completed(_: &LaunchRecipe) -> TerminalContinuity {
    TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    }
}

fn evidence() -> ReplayEvidence<'static> {
    ReplayEvidence {
        owner: &|_, _| Ok(std::process::id()),
        holder: &|_, _| Ok(None),
        processes: &|_, _| Ok(()),
    }
}

/// Execute only this test in a child with its own transcript and account paths.
fn run_in_private_environment() -> bool {
    const CHILD: &str = "CAGENTS_DEVICE_RETRY_TEST";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let directory = fixture_test::root("device-retry-", &std::env::temp_dir());
    let name = thread::current().name().unwrap().to_owned();
    let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), &name);
    let command =
        fixture_test::private_paths(command, directory.path(), &directory.path().join("run"))
            .env(CHILD, "1")
            .env("PATH", "/usr/bin:/bin")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .timeout(Duration::from_secs(40));
    fixture_test::run(&command);
    true
}

#[test]
fn repeats_attach_the_exact_live_worker_without_scanning_or_launching() {
    let fixture = Fixture::new(|_| proof_backed(proof("current")));
    let worker = RenderStreamFixture::new(|_| {});
    fixture
        .host
        .lock()
        .unwrap()
        .finish_spawn(1, fixture.source.clone(), worker.handle.clone(), false)
        .unwrap();
    let no_replay = ReplayEvidence {
        owner: &|_, _| panic!("existing worker needed no replay evidence"),
        ..evidence()
    };
    let first = retry_with(&fixture.host, &fixture.request, &|| false, &no_replay).unwrap();
    let repeated = retry_with(&fixture.host, &fixture.request, &|| false, &no_replay).unwrap();
    assert_eq!(first, repeated);
    assert_eq!(first.session.id, fixture.source.id);
    assert_eq!(first.worker, worker.handle.execution_instance());

    let mut another_capture = fixture.request.clone();
    another_capture.capture.model_sequence += 1;
    assert_eq!(
        fixture.retry(&another_capture).unwrap_err().code,
        ProtocolErrorCode::ViewConflict
    );

    let (view, sequence) = workspace::view(&fixture.host, &fixture.request.capture.scope).unwrap();
    let view = view.unwrap();
    let stale_worker = TerminalRetryRequest {
        capture: CapturedTerminalSource {
            model_sequence: sequence,
            view_revision: view.revision,
            before: Box::new(view.panes[0].clone()),
            ..fixture.request.capture.clone()
        },
        ..fixture.competing_request()
    };
    let substitute = RenderStreamFixture::new(|_| {});
    let mut state = fixture.host.lock().unwrap();
    state.retire_terminal(first.session.id).unwrap();
    state
        .finish_spawn(1, first.session, substitute.handle.clone(), false)
        .unwrap();
    drop(state);
    assert!(
        fixture
            .retry(&stale_worker)
            .unwrap_err()
            .message
            .contains("different worker")
    );
    assert!(fixture.retry(&fixture.request).is_err());
}

#[test]
fn a_lost_proof_or_completed_source_replays_once_and_publishes_its_replacement() {
    if run_in_private_environment() {
        return;
    }
    for continuity in [completed as fn(&LaunchRecipe) -> TerminalContinuity, |_| {
        proof_backed(proof("lost"))
    }] {
        let fixture = Fixture::new(continuity);
        let old_close = fixture.close();
        let first = fixture.retry(&fixture.request).unwrap();
        assert_ne!(first.session.id, fixture.source.id);
        assert_eq!(first.session.predecessor, Some(fixture.source.id));
        assert_eq!(fixture.current(), first.session);
        assert_eq!(fixture.retry(&fixture.request).unwrap(), first);
        assert!(fixture.retry(&fixture.competing_request()).is_err());
        assert!(workspace::edit(&fixture.host, 1, old_close).is_err());
        let state = fixture.host.lock().unwrap();
        assert_eq!(state.terminals.len(), 1);
        let worker = state.terminals[&first.session.id].handle.clone();
        drop(state);
        worker.shutdown().unwrap();
    }
}

#[test]
fn another_window_recovers_the_exact_accepted_worker_after_a_failed_save() {
    if run_in_private_environment() {
        return;
    }
    let fixture = Fixture::new(completed);
    let second = fixture.competing_request();
    crate::host::model::terminal_sources::FAIL_RETRY_SAVE.set(true);
    assert!(fixture.retry(&fixture.request).is_err());
    assert_eq!(fixture.current(), fixture.source);
    let replacement = replacement_id(&fixture.request, fixture.source.id);
    let worker = fixture.host.lock().unwrap().terminals[&replacement]
        .handle
        .clone();
    let repaired = fixture.retry(&second).unwrap();
    assert_eq!(repaired.session.id, replacement);
    assert_eq!(repaired.worker, worker.execution_instance());
    assert_eq!(fixture.retry(&fixture.request).unwrap(), repaired);
    assert_eq!(fixture.retry(&second).unwrap(), repaired);
    assert_eq!(fixture.current(), repaired.session);
    assert_eq!(fixture.host.lock().unwrap().terminals.len(), 1);
    worker.shutdown().unwrap();
}

#[test]
fn accepted_but_missing_result_after_a_daemon_failure_stays_unconfirmed() {
    let fixture = Fixture::new(completed);
    let writer = workspace::writer(&fixture.host).unwrap();
    let mut registry = writer.lock().unwrap();
    let sql = registry.source_admission().unwrap();
    let birth = sql.retry_source(&fixture.request.capture).unwrap().birth;
    sql.accept_retry(
        &RetryPublication {
            capture: fixture.request.capture.clone(),
            operation: fixture.request.operation,
            birth,
        },
        &crate::terminal::retry::device_replacement(
            &fixture.source,
            replacement_id(&fixture.request, fixture.source.id),
        )
        .unwrap(),
    )
    .unwrap();
    drop(registry);
    let no_replay = ReplayEvidence {
        owner: &|_, _| panic!("a durable acceptance cannot launch again"),
        ..evidence()
    };
    for request in [&fixture.request, &fixture.competing_request()] {
        let error = retry_with(&fixture.host, request, &|| false, &no_replay).unwrap_err();
        assert!(
            error.message.contains("cannot confirm its result"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_new_window_recovers_an_authenticated_completed_replacement_after_restart() {
    let fixture = Fixture::new(completed);
    let writer = workspace::writer(&fixture.host).unwrap();
    let mut registry = writer.lock().unwrap();
    let sql = registry.source_admission().unwrap();
    let birth = sql.retry_source(&fixture.request.capture).unwrap().birth;
    let launch = crate::terminal::retry::device_replacement(
        &fixture.source,
        replacement_id(&fixture.request, fixture.source.id),
    )
    .unwrap();
    sql.accept_retry(
        &RetryPublication {
            capture: fixture.request.capture.clone(),
            operation: fixture.request.operation,
            birth,
        },
        &launch,
    )
    .unwrap();
    drop(registry);

    let mut successor = HostState::new(proof("successor"));
    successor.recovery_socket = Some(fixture.directory.path().join("daemon.sock"));
    assert!(
        successor
            .install_model(Registry::at(&fixture.directory.path().join("model.sqlite3")).unwrap())
    );
    let worker = RenderStreamFixture::new(|_| {});
    let id = launch.id;
    let issued = TerminalSession {
        continuity: proof_backed(proof("current")),
        ..launch
    };
    successor
        .finish_spawn(1, issued.clone(), worker.handle.clone(), false)
        .unwrap();
    successor.adopt_upgrade_lineage(&issued, &[], &[]).unwrap();
    successor.terminals.get_mut(&id).unwrap().last_exit = Some(TerminalExit {
        code: Some(0),
        signal: None,
        occurred_at_unix_ms: 2,
    });
    worker.complete();
    let successor = Arc::new(HostLock::new(successor));
    let no_replay = ReplayEvidence {
        owner: &|_, _| panic!("the accepted replacement was recovered from its holder"),
        ..evidence()
    };
    let recovery = fixture.competing_request();
    let result = retry_with(&successor, &recovery, &|| false, &no_replay).unwrap();
    assert_eq!(result.session.id, id);
    assert!(ended(&result.session));
    assert_eq!(result.worker, worker.handle.execution_instance());
    assert_eq!(
        retry_with(&successor, &fixture.request, &|| false, &no_replay).unwrap(),
        result,
    );
    assert_eq!(
        retry_with(&successor, &recovery, &|| false, &no_replay).unwrap(),
        result
    );
}

#[test]
fn unconfirmed_owner_holder_process_and_startup_all_stop_replay() {
    let fixture = Fixture::new(|launch| TerminalContinuity::RelaunchAvailable {
        recipe: launch.clone(),
        last_exit: None,
    });
    assert!(
        fixture
            .retry(&fixture.request)
            .unwrap_err()
            .message
            .contains("ownership or exit")
    );
    let fixture = Fixture::new(completed);
    let retry = |evidence| {
        retry_with(&fixture.host, &fixture.request, &|| false, evidence)
            .unwrap_err()
            .message
    };
    assert!(
        retry(&ReplayEvidence {
            owner: &|_, _| Err("test owner".into()),
            ..evidence()
        })
        .contains("test owner")
    );
    assert!(
        retry(&ReplayEvidence {
            holder: &|_, _| Ok(Some(100)),
            ..evidence()
        })
        .contains("Process 100")
    );
    assert!(
        retry(&ReplayEvidence {
            holder: &|_, _| Err("test holder".into()),
            ..evidence()
        })
        .contains("test holder")
    );
    assert!(
        retry(&ReplayEvidence {
            processes: &|_, _| Err("test process".into()),
            ..evidence()
        })
        .contains("test process")
    );
    fixture
        .host
        .lock()
        .unwrap()
        .await_startup_for_test(TerminalId::new());
    assert!(
        fixture
            .retry(&fixture.request)
            .unwrap_err()
            .message
            .contains("still settling")
    );
    assert!(fixture.host.lock().unwrap().terminals.is_empty());
}

#[test]
fn competing_retry_move_and_close_cannot_pass_the_reserved_source() {
    let fixture = Fixture::new(completed);
    let close = fixture.close();
    let target = ChannelId::new();
    workspace::edit(
        &fixture.host,
        1,
        ModelEdit::CreateChannel {
            id: target,
            repository: fixture.request.capture.repository.clone(),
            title: "Destination".into(),
            title_source: crate::model::ChannelTitleSource::Manual,
            checkout: None,
        },
    )
    .unwrap();
    let abandoned = std::rc::Rc::new(Cell::new(false));
    let abandon = abandoned.clone();
    let host = fixture.host.clone();
    let other = fixture.competing_request();
    let pane = fixture.request.capture.before.id;
    AFTER_SPAWN_RESERVATION.with(|slot| {
        slot.replace(Some(Box::new(move || {
            assert!(workspace::edit(&host, 1, close).is_err());
            assert!(
                workspace::move_pane(
                    &host,
                    1,
                    Some(pane),
                    crate::workspace_model::PaneDestination::Channel(target),
                    Uuid::new_v4(),
                )
                .is_err()
            );
            assert!(
                retry_with(&host, &other, &|| false, &evidence())
                    .unwrap_err()
                    .message
                    .contains("reserve terminal recovery")
            );
            abandon.set(true);
        })))
    });
    let result = retry_with(
        &fixture.host,
        &fixture.request,
        &|| abandoned.get(),
        &evidence(),
    );
    assert_eq!(result.unwrap_err().code, ProtocolErrorCode::NotAdmitted);
    let state = fixture.host.lock().unwrap();
    assert!(state.terminals.is_empty());
    assert!(state.terminal_retry_sources.is_empty());
    assert!(state.spawning.is_empty());
    drop(state);
    let close_first = fixture.close();
    workspace::edit(&fixture.host, 1, close_first).unwrap();
    assert_eq!(
        fixture.retry(&fixture.request).unwrap_err().code,
        ProtocolErrorCode::ViewConflict
    );
    assert!(fixture.directory.path().is_dir());
}

#[test]
fn resident_history_does_not_block_retry_but_unknown_native_cleanup_does() {
    use crate::chat::runtime::Handle;
    let fixture = Fixture::new(completed);
    let replacement = crate::terminal::retry::device_replacement(
        &fixture.source,
        replacement_id(&fixture.request, fixture.source.id),
    )
    .unwrap();
    let id = fixture.source.id;
    let mut state = fixture.host.lock().unwrap();
    state.chats.insert(
        id,
        crate::host::chat::Record {
            execution_instance: Uuid::new_v4(),
            console_recipe: None,
            paired_terminal: None,
            session: crate::chat::Session {
                id,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: fixture.source.launch.clone(),
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor {
                    protocol: 2,
                },
            },
            handle: Handle::fixture_ended_remote(),
            source_process: None,
            subscribers: Default::default(),
            observations: Default::default(),
            completion_observed: true,
            returning_terminal: false,
        },
    );
    assert!(
        state
            .ensure_retry_conversation_available(&fixture.source, &replacement, None)
            .is_ok()
    );
    state.chats.get_mut(&id).unwrap().handle = Handle::fixture_failed_remote();
    assert!(
        state
            .ensure_retry_conversation_available(&fixture.source, &replacement, None)
            .is_err()
    );
}
