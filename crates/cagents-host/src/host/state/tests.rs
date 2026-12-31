use super::*;
use crate::model::{BootId, HostIncarnation, HostSessionId};

fn test_host_with_incarnation(incarnation: &str) -> HostState {
    HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("test-session"),
        boot_id: BootId::new("test-boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    })
}

fn test_host() -> HostState {
    test_host_with_incarnation("test-incarnation")
}

#[test]
fn ready_deferral_requires_an_unopened_pane_even_without_a_managed_agent() {
    use crate::{
        agent::Provider,
        agent_execution::Destination,
        model::CardId,
        upgrade::handoff::Chat,
        workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        },
    };

    if super::super::agent_execution::tests::isolated(
        "host::state::tests::ready_deferral_requires_an_unopened_pane_even_without_a_managed_agent",
    )
    .is_some()
    {
        return;
    }
    let (host, request, _) = super::super::agent_execution::tests::fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!();
    };
    let mut source = crate::chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        spec.target.directory.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(host.lock().unwrap().proof().clone());
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut launch = source.launch.clone();
    crate::chat::protocol::align_resume_identity(&mut launch).unwrap();
    let checkpoint = Chat {
        source: source.clone(),
        previous_sources: vec![],
        launch,
    };
    assert!(defer_idle_upgrade_restart(&host, &checkpoint, &BTreeSet::new()).unwrap());

    let registry = super::super::agent_execution::registry(&host).unwrap();
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: Scope::Worktree {
                repository: spec.target.repository,
                path: spec.target.directory,
            },
            panes: vec![Pane {
                id: CardId::new(),
                title: "Still open".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: crate::model::CardKind::Chat(source),
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
    assert!(!defer_idle_upgrade_restart(&host, &checkpoint, &BTreeSet::new()).unwrap());
}

/// The review reports what would make preparing refuse whatever the update
/// carries, so the update takes a service stop before it interrupts anything:
/// an earlier update's unresolved checkpoint, which the stop archives, and a
/// preservation directory that cannot be made. This daemon's own Prepared
/// checkpoint is prepared again and holds nothing back.
#[test]
fn an_update_review_reports_what_keeps_preparation_from_starting() {
    use crate::host::fixture_test;
    use crate::process::CommandSpec;
    use crate::update::impact::Policy;
    use crate::upgrade::handoff::{Checkpoint, Phase, Store};

    const MODE: &str = "CAGENTS_UPDATE_REVIEW_PREPARATION_TEST";
    let test = std::thread::current().name().unwrap().to_owned();
    if std::env::var(MODE).as_deref() != Ok(test.as_str()) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let command = fixture_test::retain_env(
            CommandSpec::new(std::env::current_exe().unwrap()),
            &["PATH"],
        );
        let command = fixture_test::private_paths(command, root, &root.join("run"));
        let command = fixture_test::exact(command, &test)
            .env(MODE, &test)
            .timeout(Duration::from_secs(60));
        fixture_test::run(&command);
        return;
    }
    let host = Arc::new(HostLock::new(test_host_with_incarnation("own")));
    let blockers = || {
        update::inspect(&host, Policy::Interrupt, false)
            .unwrap()
            .blockers
    };
    let unresolved =
        |blockers: &[String]| blockers == [crate::update::impact::UNRESOLVED_CHECKPOINT.to_owned()];
    assert_eq!(blockers(), Vec::<String>::new());

    let store = Store::discover().unwrap();
    let own = host.lock().unwrap().proof().clone();
    let mut checkpoint = Checkpoint::new(own, Vec::new(), Vec::new(), Vec::new());
    checkpoint.phase = Phase::Prepared;
    store.save(&checkpoint).unwrap();
    assert_eq!(blockers(), Vec::<String>::new());
    checkpoint.phase = Phase::Ready;
    store.save(&checkpoint).unwrap();
    assert!(unresolved(&blockers()), "{:?}", blockers());
    let other = test_host_with_incarnation("other").proof().clone();
    store
        .save(&Checkpoint::new(other, Vec::new(), Vec::new(), Vec::new()))
        .unwrap();
    assert!(unresolved(&blockers()), "{:?}", blockers());
    std::fs::remove_file(&store.path).unwrap();

    let holders = crate::terminal::holder::directory().unwrap();
    // Each review made it, as preparing would; something else takes its place.
    std::fs::remove_dir(&holders).unwrap();
    std::fs::write(&holders, b"").unwrap();
    assert_eq!(
        blockers(),
        [crate::update::impact::PRESERVATION_UNAVAILABLE.to_owned()]
    );
}

#[test]
fn restore_keeps_the_checkpoint_until_ready_publication_is_finalized() {
    use crate::upgrade::handoff::{Checkpoint, Phase, Store};

    let directory = tempfile::tempdir().unwrap();
    let host = Arc::new(HostLock::new(test_host_with_incarnation("successor")));
    let source = test_host_with_incarnation("source").proof().clone();
    let mut checkpoint = Checkpoint::new(source, Vec::new(), Vec::new(), Vec::new());
    checkpoint.phase = Phase::Ready;
    let store = Store::open(directory.path()).unwrap();
    let path = store.path.clone();
    store.save(&checkpoint).unwrap();
    let restore = |store: Store| {
        let saved = store.load_for_restore_with_digest(None).unwrap();
        restore_upgrade_checkpoint(&host, store, saved, directory.path(), None, false).unwrap()
    };
    let interrupted = restore(store);
    let evidence = std::fs::read(&path).unwrap();
    drop(interrupted);
    assert_eq!(std::fs::read(&path).unwrap(), evidence);
    let store = Store::open(directory.path()).unwrap();
    assert_eq!(store.load().unwrap().unwrap().phase, Phase::Restoring);

    // Simulate a fresh startup from another acknowledged Ready checkpoint.
    store.save(&checkpoint).unwrap();
    let mut restored = restore(store);
    restored.finish(&host).unwrap();
    assert!(!path.exists());
    assert!(host.lock().unwrap().retained_startup_checkpoint().is_none());

    let store = Store::open(directory.path()).unwrap();
    store.save(&checkpoint).unwrap();
    let mut restored = restore(store);
    // A failed retirement must keep the original identities protected even
    // if the canonical name is already gone or can no longer be read.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(restored.finish(&host).is_err());
    let state = host.lock().unwrap();
    let retained = state.retained_startup_checkpoint().unwrap();
    assert_eq!(retained.proof, checkpoint.proof);
    assert_eq!(retained.phase, Phase::Restoring);
    assert!(state.startup_recovery().is_some());
}

#[test]
fn startup_state_is_answered_while_startup_recovery_refuses_other_requests() {
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    let host = Arc::new(HostLock::new(test_host()));
    let inspect =
        || match crate::host::client::process_request(&host, 0, ClientRequest::StartupState)
            .unwrap()
            .0
        {
            ServerResponse::StartupState(state) => state,
            response => panic!("unexpected startup state response: {response:?}"),
        };
    let set_capacity = || {
        let request = ClientRequest::ChatCapacitySet { limit: 1 };
        crate::host::client::process_request(&host, 0, request).map(drop)
    };
    let assert_recovery_hold = || {
        let refusal = set_capacity().unwrap_err();
        assert_eq!(refusal.code, ProtocolErrorCode::StartupRecoveryHeld);
        assert!(!refusal.retryable);
    };
    assert_eq!(inspect(), StartupState::Ready);

    let custody = TerminalId::new();
    host.lock().unwrap().startup_custody.insert(custody);
    assert_eq!(inspect(), StartupState::Restoring { awaiting: 1 });
    // That ends by itself, so whoever asks may ask again.
    let refusal = set_capacity().unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(refusal.retryable);

    let detail = "Upgrade restore retained original ownership: fixture restore failed";
    host.lock().unwrap().retain_startup_recovery(detail.into());
    let retained = StartupState::Retained {
        detail: detail.into(),
    };
    assert_eq!(inspect(), retained);
    // Custody settling afterwards does not end a retained recovery, and a
    // later failure does not replace the original reason.
    host.lock().unwrap().startup_custody.remove(&custody);
    host.lock()
        .unwrap()
        .retain_startup_recovery("a later failure".into());
    assert_eq!(inspect(), retained);
    assert_recovery_hold();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn local_startup_reports_ready_only_after_public_selection() {
    let host = Arc::new(HostLock::new(test_host()));
    let mut state = host.lock().unwrap();
    state.set_publishing_startup(true);
    assert_eq!(
        state.startup_state_before_publication(),
        StartupState::Ready
    );
    assert_eq!(
        state.startup_state(),
        StartupState::Restoring { awaiting: 0 }
    );
    assert_eq!(state.startup_recovery(), None);
    assert!(state.startup_blocks_shutdown());
    drop(state);
    assert_eq!(
        crate::host::recovery_admission::admit(
            &host,
            &crate::terminal_ipc::ClientRequest::ChatCapacitySet { limit: 1 },
        )
        .unwrap_err()
        .code,
        crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable
    );
    let mut state = host.lock().unwrap();
    state.set_publishing_startup(false);
    assert_eq!(state.startup_state(), StartupState::Ready);
    assert!(!state.startup_blocks_shutdown());
    state.set_publishing_startup(true);
    state.retain_startup_recovery("Original work remains retained".into());
    let retained = StartupState::Retained {
        detail: "Original work remains retained".into(),
    };
    assert_eq!(state.startup_state(), retained);
    state.set_publishing_startup(false);
    assert_eq!(state.startup_state(), retained);
}

#[test]
fn startup_state_daemon_status_and_recovery_admission_do_not_block_on_host_mutex() {
    use crate::terminal_ipc::{ClientRequest, ServerResponse, ShutdownState};

    let host = Arc::new(HostLock::new(test_host()));
    let client = 1;
    host.lock().unwrap().register_client(client);

    // Hold HostMutex<HostState> while serving StartupState, DaemonStatus, and
    // recovery_admission::admit in steady state.
    let mut guard = host.lock().unwrap();
    assert_eq!(host.startup_state(), StartupState::Ready);
    assert_eq!(host.shutdown_state(), ShutdownState::Running);
    crate::host::recovery_admission::admit(&host, &ClientRequest::ChatCapacitySet { limit: 4 })
        .expect("steady-state recovery admission must not acquire HostMutex");

    let (startup_resp, _, _) =
        crate::host::client::process_request(&host, client, ClientRequest::StartupState)
            .expect("StartupState must not acquire HostMutex");
    assert_eq!(
        startup_resp,
        ServerResponse::StartupState(StartupState::Ready)
    );

    let (status_resp, _, _) =
        crate::host::client::process_request(&host, client, ClientRequest::DaemonStatus)
            .expect("DaemonStatus must not acquire HostMutex");
    let ServerResponse::DaemonStatus(status) = status_resp else {
        panic!("expected DaemonStatus response");
    };
    assert_eq!(status.startup, StartupState::Ready);
    assert_eq!(status.shutdown, Some(ShutdownState::Running));

    // Mutate lifecycle under the held lock and confirm HostLock observes it immediately.
    let custody = TerminalId::new();
    guard.startup_custody.insert(custody);
    assert_eq!(
        host.startup_state(),
        StartupState::Restoring { awaiting: 1 }
    );
    guard.fail_ordinary_exit_cleanup(3);
    assert_eq!(
        host.shutdown_state(),
        ShutdownState::CleanupFailed { failed_attempts: 3 }
    );
    guard.begin_ordinary_exit_cleanup_attempt();
    guard.set_shutting_down(true);
    assert_eq!(host.shutdown_state(), ShutdownState::Draining);
    guard.startup_custody.remove(&custody);
    assert_eq!(host.startup_state(), StartupState::Ready);
}

#[test]
fn terminal_spawn_accepts_byte_budgets_and_refuses_over_limit_before_spawn() {
    assert_eq!(
        TerminalSpawnOptions::default().max_scrollback_bytes,
        16 * 1024 * 1024
    );
    for bytes in [0, 16 * 1024 * 1024, TerminalConfig::MAX_SCROLLBACK_BYTES] {
        let options = TerminalSpawnOptions {
            max_scrollback_bytes: bytes,
            ..Default::default()
        };
        validate_spawn_options(&options).unwrap();
    }
    let error = validate_spawn_options(&TerminalSpawnOptions {
        max_scrollback_bytes: TerminalConfig::MAX_SCROLLBACK_BYTES + 1,
        ..Default::default()
    })
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(!error.retryable);
    // A byte budget does not relax any independent dimension guard.
    assert!(
        validate_spawn_options(&TerminalSpawnOptions {
            columns: 0,
            ..Default::default()
        })
        .is_err()
    );
}

#[test]
fn channel_title_admission_rejects_delayed_names_from_the_same_resident_actor() {
    use crate::{
        chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec},
        chat::{self, Command, Event},
        model::{CardId, CardKind, ChannelId, ChannelTitleSource, LaunchRecipe},
        workspace_model::views::{Pane, Scope},
    };
    const SESSION: &str = "12345678-1234-4234-8234-123456789abc";
    struct Names(usize);
    impl Adapter for Names {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Session {
                        id: SESSION.into(),
                        title: Some("Initial bundle audit".into()),
                    },
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            Ok(Step {
                events: vec![Event::Session {
                    id: SESSION.into(),
                    title: Some(
                        if self.0 == 1 {
                            "Encryption performance review"
                        } else {
                            "Final encryption audit"
                        }
                        .into(),
                    ),
                }],
                ..Default::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut state = test_host();
    state.install_model(
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    );
    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut spec = ProcessSpec::from(&recipe);
    spec.transport = TransportSpec::History;
    let mut adapter = Names(0);
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle =
        chat::runtime::Handle::start(spec, Box::new(adapter), initial, store, None, |_| {})
            .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle
        .conversation_title()
        .ok()
        .and_then(|(session, _)| session)
        .as_deref()
        != Some(SESSION)
    {
        assert!(
            Instant::now() < deadline,
            "history worker did not publish its exact session"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let session = chat::Session {
        id: TerminalId::new(),
        proof: Some(state.proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: Some(SESSION.into()),
            draft_model: None,
        },
    };
    state.chats.insert(session.id, {
        let __exec_instance = uuid::Uuid::new_v4();
        let __session = session.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        super::super::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let id = ChannelId::new();
    let card = CardId::new();
    state
        .edit_model(
            1,
            ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "project".into(),
                kind: Default::default(),
            },
        )
        .unwrap();
    state
        .edit_model(
            1,
            ModelEdit::CreateChannel {
                id,
                repository: directory.path().into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
        )
        .unwrap();
    let model = state
        .edit_model(
            1,
            ModelEdit::SeedView {
                scope: Scope::Channel(id),
                closed: Vec::new(),
                panes: vec![Pane {
                    id: card,
                    title: "Chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.,
                    scope: Some(directory.path().into()),
                    kind: CardKind::Chat(session),
                }],
            },
        )
        .unwrap();
    let revision = model.views[0].revision;
    let suggest = |name: &str| ModelEdit::SuggestConversationTitle {
        id,
        card,
        expected_revision: revision,
        title: name.into(),
        source: ChannelTitleSource::Provider,
    };
    let apply = |state: &mut HostState, origin, edit: ModelEdit| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match state.edit_model(origin, edit.clone()) {
                Err(error) if error.retryable && error.code == ProtocolErrorCode::QueueFull => {
                    assert!(Instant::now() < deadline, "resident metadata remained busy");
                    std::thread::yield_now();
                }
                result => break result,
            }
        }
    };
    apply(&mut state, 1, suggest("Initial bundle audit")).unwrap();
    handle.command(Command::Compact).unwrap();
    apply(&mut state, 2, suggest("Encryption performance review")).unwrap();
    assert!(
        apply(&mut state, 1, suggest("Initial bundle audit")).is_err(),
        "delayed A must not replace accepted B at the same view revision"
    );
    assert_eq!(
        state.read_model().unwrap().channels[0].title,
        "Encryption performance review"
    );
    handle.command(Command::Compact).unwrap();
    apply(&mut state, 1, suggest("Final encryption audit")).unwrap();
    assert_eq!(
        state.read_model().unwrap().channels[0].title,
        "Final encryption audit"
    );
    handle.close().unwrap();
}

#[test]
fn a_pane_that_has_not_recorded_its_conversation_takes_its_first_prompt_name() {
    use crate::{
        chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec},
        chat::{self, Command, Event},
        model::{CardId, CardKind, ChannelId, ChannelTitleSource, LaunchRecipe},
        workspace_model::views::{Pane, Scope},
    };
    const SESSION: &str = "12345678-1234-4234-8234-123456789abc";
    // A provider that has reported its conversation, with or without a
    // title, or that has not reported one yet, as Claude before it reads
    // a first prompt.
    struct Reports(Option<&'static str>, Option<&'static str>);
    impl Adapter for Reports {
        fn initialize(&mut self) -> Result<Step, String> {
            let session = self.0.map(|id| Event::Session {
                id: id.into(),
                title: self.1.map(str::to_owned),
            });
            Ok(Step {
                events: session.into_iter().chain([Event::Ready(true)]).collect(),
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut state = test_host();
    state.install_model(
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    );
    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let start = |session: Option<&'static str>, title: Option<&'static str>| {
        let mut spec = ProcessSpec::from(&recipe);
        spec.transport = TransportSpec::History;
        let mut adapter = Reports(session, title);
        let mut initial = adapter.initialize().unwrap();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle =
            chat::runtime::Handle::start(spec, Box::new(adapter), initial, store, None, |_| {})
                .unwrap();
        let expected = Some((session.map(str::to_owned), title.map(str::to_owned)));
        crate::test_timing::wait_for("the history worker to publish its exact session", || {
            (handle.conversation_title().ok() == expected).then_some(())
        });
        handle
    };
    let reported = start(Some(SESSION), None);
    let unreported = start(None, None);
    let titled = start(Some(SESSION), Some("Roadmap review"));
    // The window shows the chat as it started: before its provider
    // reported the conversation the daemon's chat now holds.
    let session = chat::Session {
        id: TerminalId::new(),
        proof: Some(state.proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: None,
            draft_model: None,
        },
    };
    state
        .edit_model(
            1,
            ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "project".into(),
                kind: Default::default(),
            },
        )
        .unwrap();
    let pane = |card, session: chat::Session| Pane {
        id: card,
        title: "Chat".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.,
        scope: Some(directory.path().into()),
        kind: CardKind::Chat(session),
    };
    // Each channel's pane shows its own resident chat of the same
    // conversation.
    let channel =
        |state: &mut HostState, handle: &chat::runtime::Handle, mut session: chat::Session| {
            session.id = TerminalId::new();
            state.chats.insert(session.id, {
                let __exec_instance = uuid::Uuid::new_v4();
                let __session = session.clone();
                let __handle = handle.clone();
                let __stream = crate::host::chat::presentation::ChatStream::shared(
                    __handle.clone(),
                    __exec_instance,
                    &__session,
                    BTreeMap::new(),
                    BTreeMap::new(),
                );
                super::super::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream: __stream,
                }
            });
            let id = ChannelId::new();
            let card = CardId::new();
            state
                .edit_model(
                    1,
                    ModelEdit::CreateChannel {
                        id,
                        repository: directory.path().into(),
                        title: String::new(),
                        title_source: Default::default(),
                        checkout: None,
                    },
                )
                .unwrap();
            let model = state
                .edit_model(
                    1,
                    ModelEdit::SeedView {
                        scope: Scope::Channel(id),
                        closed: Vec::new(),
                        panes: vec![pane(card, session)],
                    },
                )
                .unwrap();
            let revision = model
                .views
                .iter()
                .find(|view| view.scope == Scope::Channel(id))
                .unwrap()
                .revision;
            (id, card, revision)
        };
    let suggest_as = |(id, card, revision): (ChannelId, CardId, u64), title: &str, source| {
        ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision: revision,
            title: title.into(),
            source,
        }
    };
    let suggest = |channel| {
        suggest_as(
            channel,
            "Plan the quarterly roadmap review",
            ChannelTitleSource::Prompt,
        )
    };
    let title = |state: &HostState, id| {
        state
            .read_model()
            .unwrap()
            .channels
            .into_iter()
            .find(|channel| channel.id == id)
            .unwrap()
            .title
    };

    let unrecorded = channel(&mut state, &reported, session.clone());
    state.edit_model(1, suggest(unrecorded)).unwrap();
    assert_eq!(
        title(&state, unrecorded.0),
        "Plan the quarterly roadmap review"
    );
    // Nor does the provider need to have reported the conversation.
    let unreported_channel = channel(&mut state, &unreported, session.clone());
    state.edit_model(1, suggest(unreported_channel)).unwrap();
    assert_eq!(
        title(&state, unreported_channel.0),
        "Plan the quarterly roadmap review"
    );

    // The title rules still hold for such a pane: once the provider has
    // titled the conversation, a first-prompt name and any other name
    // than the provider's are refused, and the provider's is accepted.
    for (name, source) in [
        (
            "Plan the quarterly roadmap review",
            ChannelTitleSource::Prompt,
        ),
        ("Encryption audit", ChannelTitleSource::Provider),
    ] {
        let refused = channel(&mut state, &titled, session.clone());
        let error = state
            .edit_model(1, suggest_as(refused, name, source))
            .unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert_eq!(title(&state, refused.0), "");
    }
    let provider = channel(&mut state, &titled, session.clone());
    state
        .edit_model(
            1,
            suggest_as(provider, "Roadmap review", ChannelTitleSource::Provider),
        )
        .unwrap();
    assert_eq!(title(&state, provider.0), "Roadmap review");

    // A pane that recorded another conversation is still refused, and so
    // is one whose provider has not confirmed the recorded one.
    let mut other = session.clone();
    other.launch.session_id = Some("87654321-4321-4321-8321-cba987654321".into());
    let mut recorded = session;
    recorded.launch.session_id = Some(SESSION.into());
    for (handle, pane) in [(&reported, other), (&unreported, recorded.clone())] {
        let refused = channel(&mut state, handle, pane);
        let error = state.edit_model(1, suggest(refused)).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert_eq!(title(&state, refused.0), "");
    }

    // The recorded conversation itself is accepted, as before.
    let recorded = channel(&mut state, &reported, recorded);
    state.edit_model(1, suggest(recorded)).unwrap();
    assert_eq!(
        title(&state, recorded.0),
        "Plan the quarterly roadmap review"
    );
    reported.close().unwrap();
    unreported.close().unwrap();
    titled.close().unwrap();
}

#[test]
fn failed_shutdown_keeps_terminal_owned_and_forbids_fresh_replacement() {
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "trap '' HUP; while :; do sleep 1; done".into()],
        working_directory: PathBuf::from("/"),
        environment: Default::default(),
    };
    let session = TerminalSession {
        id: TerminalId::new(),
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
    };
    let id = session.id;
    let handle = TerminalHandle::spawn_with_missing_exit_report_for_test(session.clone());
    let mut host = test_host();
    host.finish_spawn(0, session, handle.clone(), true).unwrap();
    assert!(handle.shutdown().is_err());
    assert!(
        !handle.is_completed(),
        "joining a stopped parser is not root-exit confirmation"
    );
    assert_eq!(host.inventory_count(), 1);
    assert!(!host.terminals[&id].completion_observed);
    assert!(matches!(
        host.descriptor(0, id).unwrap().session.continuity,
        TerminalContinuity::Live { .. }
    ));
    assert!(
        !handle
            .events()
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Completed { .. }))
    );
}

#[test]
fn pending_terminal_completion_is_idempotent_and_fenced_by_its_pane() {
    use crate::workspace_model::views::{Change, Pane, Scope};
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().to_owned();
    let mut registry =
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "test".into(),
            kind: Default::default(),
        })
        .unwrap();
    let scope = Scope::Worktree {
        repository: repository.clone(),
        path: repository.clone(),
    };
    let launch = crate::model::LaunchRecipe::shell(repository).unwrap();
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let pane = Pane {
        id: crate::model::CardId::new(),
        title: "terminal".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: true,
        width_fraction: 0.5,
        scope: None,
        kind: crate::model::CardKind::Terminal(session.clone()),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let mut state = test_host();
    state.install_model(registry);
    state.register_client(1);
    state.register_client(2);
    let host = Arc::new(HostLock::new(state));
    let recording = directory.path().join("device-transcript.log");
    let other_recording = directory.path().join("other-transcript.log");
    // Both clients observed the reservation before either actor existed.
    let first = spawn_pending_terminal(
        &host,
        1,
        pane.id,
        session.id,
        TerminalSpawnOptions::default(),
        Some(&recording),
    )
    .unwrap();
    let second = spawn_pending_terminal(
        &host,
        2,
        pane.id,
        session.id,
        TerminalSpawnOptions::default(),
        Some(&other_recording),
    )
    .unwrap();
    assert_eq!(first.session.id, second.session.id);
    assert_eq!(
        first.session.transcript_path.as_deref(),
        Some(recording.as_path())
    );
    assert_eq!(
        second.session.transcript_path,
        first.session.transcript_path
    );
    assert!(!other_recording.exists());
    let handle = {
        // This test writes the host's own registry while holding the host.
        let turn = host.lock().unwrap().model.as_ref().unwrap().write_turn();
        let _turn = turn.take(std::time::Duration::from_secs(5));
        let mut state = host.lock().unwrap();
        assert_eq!(state.terminals.len(), 1);
        let view = state.read_model().unwrap().views.pop().unwrap();
        assert!(!view.panes[0].pending_terminal_start);
        let crate::model::CardKind::Terminal(saved) = &view.panes[0].kind else {
            panic!("the reservation must publish its terminal");
        };
        assert_eq!(saved.transcript_path, first.session.transcript_path);
        state
            .model
            .as_mut()
            .unwrap()
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane.id },
            })
            .unwrap();
        state.terminals[&session.id].handle.clone()
    };
    let error = spawn_pending_terminal(
        &host,
        2,
        pane.id,
        session.id,
        TerminalSpawnOptions::default(),
        None,
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalNotFound);
    handle.shutdown().unwrap();
}

#[test]
fn browser_login_claim_is_atomic_across_windows_and_released_after_failed_spawn() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let attempts: Vec<_> = (0..2)
        .map(|_| {
            let shared = shared.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let id = TerminalId::new();
                barrier.wait();
                let mut state = shared.lock().unwrap();
                state.reserve_spawn(id).unwrap();
                match state.reserve_browser_login(id) {
                    Ok(()) => Some(id),
                    Err(error) => {
                        assert_eq!(error.message, crate::account::login::BUSY);
                        state.cancel_spawn(id);
                        None
                    }
                }
            })
        })
        .collect();
    let winners: Vec<_> = attempts
        .into_iter()
        .filter_map(|attempt| attempt.join().unwrap())
        .collect();
    assert_eq!(winners.len(), 1);
    let mut state = shared.lock().unwrap();
    state.cancel_spawn(winners[0]);
    assert!(state.reserve_browser_login(TerminalId::new()).is_ok());
}

#[test]
fn browser_login_claim_survives_ui_disconnect_until_actual_worker_teardown() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("codex");
    fs::write(&program, "#!/bin/sh\nexec /bin/cat\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
    recipe.program = program.to_str().unwrap().into();
    recipe.arguments = vec!["login".into()];
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let mut state = test_host();
    state.register_client(1);
    state.reserve_spawn(session.id).unwrap();
    state.reserve_browser_login(session.id).unwrap();
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    state
        .finish_spawn(1, session, handle.clone(), true)
        .unwrap();
    state.unregister_client(1);
    state.register_client(2);
    let blocked = state.reserve_browser_login(TerminalId::new()).is_err();
    handle.shutdown().unwrap();
    assert!(blocked, "a UI restart must not release its running login");
    assert!(handle.is_completed());
    assert!(state.reserve_browser_login(TerminalId::new()).is_ok());
}

#[test]
fn browser_callback_failure_survives_hidden_terminal_completion() {
    let mut recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
    recipe.program = "/bin/sh".into();
    recipe.arguments = vec![
        "-c".into(),
        "printf '%s\\n' 'Error: Port 127.0.0.1:1455 is already in use' >&2; exit 1".into(),
    ];
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let handle = TerminalHandle::spawn(
        session,
        TerminalConfig {
            initially_visible: false,
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if !handle.is_completed() {
        let _ = handle.shutdown();
        panic!("fixture login did not finish");
    }
    let text = handle
        .snapshot()
        .lines
        .iter()
        .map(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        crate::account::login::callback_failed(&text),
        "a hibernated login must retain its callback failure"
    );
}

#[test]
fn notification_activation_prefers_the_focused_owner_and_restores_closed_window_routes() {
    use crate::notifications::Presence;
    let session = TerminalId::new();
    let mut host = test_host();
    let focused = host.register_client(1);
    host.register_client(2);
    host.watch_notifications(
        1,
        Presence {
            window: "primary".into(),
            application: Default::default(),
            focused_target: None,
            sessions: vec![session],
            focused: Some(session),
        },
    );
    host.watch_notifications(
        2,
        Presence {
            window: "second".into(),
            application: Default::default(),
            focused_target: None,
            sessions: vec![session],
            focused: None,
        },
    );
    assert_eq!(
        host.activate_notification(
            crate::notifications::Target::Session(session),
            Some(session),
            Some("second")
        ),
        "primary"
    );
    assert!(
        matches!(focused.pop().unwrap().into_message(), ServerMessage::NotificationActivated { target: found } if found == crate::notifications::Target::Session(session))
    );
    drop(host.unregister_client(1));
    drop(host.unregister_client(2));
    assert_eq!(
        host.activate_notification(
            crate::notifications::Target::Session(session),
            Some(session),
            Some("second")
        ),
        "second"
    );
    host.register_client(3);
    let presence = Presence {
        window: "second".into(),
        application: Default::default(),
        focused_target: None,
        sessions: vec![session],
        focused: None,
    };
    assert_eq!(
        host.watch_notifications(3, presence.clone()),
        Some(crate::notifications::Target::Session(session))
    );
    assert_eq!(host.watch_notifications(3, presence), None);
}

#[test]
fn mobile_watches_are_scoped_coalesced_and_do_not_register_window_presence() {
    use crate::terminal_ipc::MobileWatch;
    let mut host = test_host();
    let sessions = host.register_client(1);
    let notifications = host.register_client(2);
    let other = host.register_client(3);
    host.watch_mobile(1, MobileWatch::Sessions).unwrap();
    host.watch_mobile(2, MobileWatch::Notifications).unwrap();
    assert!(host.watchers_state.notification_watchers_empty());
    assert_eq!(
        host.watch_mobile(3, MobileWatch::Conversation(TerminalId::new()))
            .unwrap_err()
            .code,
        ProtocolErrorCode::TerminalNotFound,
    );
    host.inventory_changed();
    host.inventory_changed();
    assert!(host.watchers_state.mobile_pending(1));
    host.mobile_snapshot_started(1, MobileWatch::Notifications);
    assert!(host.watchers_state.mobile_pending(1));
    host.mobile_snapshot_started(1, MobileWatch::Sessions);
    assert!(!host.watchers_state.mobile_pending(1));
    host.inventory_changed();
    host.notifications_changed();
    host.unregister_client(2);
    host.notifications_changed();
    assert!(!host.watchers_state.has_mobile_watcher(2));
    for (delivery, topic) in [
        (&sessions, MobileWatch::Sessions),
        (&notifications, MobileWatch::Notifications),
    ] {
        delivery.close_after_drain();
        assert!(matches!(
            delivery.pop().unwrap().into_message(),
            ServerMessage::MobileChanged { topic: actual } if actual == topic
        ));
        assert!(delivery.pop().is_none());
    }
    other.close_after_drain();
    assert!(other.pop().is_none());
}

#[test]
fn phone_presence_belongs_only_to_the_registered_control_connection() {
    let mut host = test_host();
    let observer = 1;
    let bridge = 2;
    let auxiliary_watch = 3;
    let replacement = 4;
    let delivery = host.register_client(observer);
    host.register_client(bridge);
    host.register_client(auxiliary_watch);
    host.watch_mobile(observer, MobileWatch::BridgePresence)
        .unwrap();
    host.watch_mobile(auxiliary_watch, MobileWatch::Sessions)
        .unwrap();
    let endpoints = MobileBridgeEndpoints {
        from: "100.101.102.103".parse().unwrap(),
        to: "100.101.102.104".parse().unwrap(),
    };

    assert_eq!(host.mobile_bridges(observer, false), (0, vec![]));
    assert!(!host.watchers_state.mobile_pending(observer));
    host.register_mobile_bridge(bridge, endpoints);
    assert!(host.watchers_state.mobile_pending(observer));
    assert_eq!(host.mobile_bridges(observer, false), (1, vec![]));
    assert_eq!(host.mobile_bridges(observer, true), (1, vec![endpoints]));

    host.register_mobile_bridge(bridge, endpoints);
    host.unregister_client(auxiliary_watch);
    assert!(!host.watchers_state.mobile_pending(observer));
    assert_eq!(host.mobile_bridges(observer, false).0, 1);

    host.unregister_client(bridge);
    assert!(host.watchers_state.mobile_pending(observer));
    assert_eq!(host.mobile_bridges(observer, false).0, 0);
    host.register_client(replacement);
    host.register_mobile_bridge(replacement, endpoints);
    assert!(host.watchers_state.mobile_pending(observer));
    assert_eq!(host.mobile_bridges(observer, false).0, 1);
    host.forget_client_delivery(replacement);
    assert!(host.watchers_state.mobile_pending(observer));
    assert_eq!(host.mobile_bridges(observer, false).0, 0);
    host.unregister_client(replacement);
    assert!(!host.watchers_state.mobile_pending(observer));
    assert_eq!(test_host().mobile_bridges(observer, false).0, 0);

    // Edges still in the delivery slot coalesce until the observer reads it.
    delivery.close_after_drain();
    assert!(matches!(
        delivery.pop().unwrap().into_message(),
        ServerMessage::MobileChanged {
            topic: MobileWatch::BridgePresence
        }
    ));
    assert!(delivery.pop().is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn a_phone_can_register_its_bridge_while_the_update_restores_terminals() {
    use crate::{
        host::client::process_request,
        terminal_ipc::{ClientRequest, ServerResponse},
    };

    let mut state = test_host();
    state.set_parked_update(ParkedUpdate {
        expected: BTreeSet::new(),
        promotions: BTreeMap::new(),
    });
    state.set_publishing_startup(true);
    let bridge = 1;
    let observer = 2;
    state.register_client(bridge);
    state.register_client(observer);
    let host = Arc::new(HostLock::new(state));
    let endpoints = MobileBridgeEndpoints {
        from: "100.101.102.103".parse().unwrap(),
        to: "100.101.102.104".parse().unwrap(),
    };

    let (response, _, _) = process_request(
        &host,
        bridge,
        ClientRequest::RegisterMobileBridge(endpoints),
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::Accepted));

    let (response, _, _) = process_request(
        &host,
        observer,
        ClientRequest::ReadMobileBridges {
            include_endpoints: true,
        },
    )
    .unwrap();
    assert!(matches!(
        response,
        ServerResponse::MobileBridges {
            count: 1,
            endpoints: registered,
        } if registered == [endpoints]
    ));

    let refusal = process_request(
        &host,
        bridge,
        ClientRequest::WatchMobile {
            topic: MobileWatch::Sessions,
        },
    )
    .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(refusal.retryable);
}

#[test]
fn run_notification_routes_only_to_a_cagents_window_without_a_provider_pane() {
    let mut host = test_host();
    let delivery = host.register_client(1);
    host.watch_notifications(
        1,
        crate::notifications::Presence {
            window: "primary".into(),
            ..Default::default()
        },
    );
    let editor = host.register_client(2);
    host.watch_notifications(
        2,
        crate::notifications::Presence {
            window: "primary".into(),
            application: crate::notifications::Application::Ceditor,
            ..Default::default()
        },
    );
    let target = crate::notifications::Target::AgentRun(crate::model::RunId::new());
    assert_eq!(
        host.activate_notification(target.clone(), None, None),
        "primary"
    );
    delivery.close_after_drain();
    editor.close_after_drain();
    assert!(matches!(delivery.pop().unwrap().into_message(),
        ServerMessage::NotificationActivated { target: actual } if actual == target));
    assert!(editor.pop().is_none());
}

#[test]
fn automation_notification_routes_to_cagents_without_a_provider_and_reconnects_once() {
    use crate::notifications::{Application, Presence, Target};
    let mut host = test_host();
    let agents = host.register_client(1);
    host.watch_notifications(
        1,
        Presence {
            window: "primary".into(),
            ..Default::default()
        },
    );
    let editor = host.register_client(2);
    host.watch_notifications(
        2,
        Presence {
            window: "primary".into(),
            application: Application::Ceditor,
            ..Default::default()
        },
    );
    let id = uuid::Uuid::new_v4();
    let first = Target::Automation { id, sequence: 41 };
    let destination = host.activate_notification_destination(first.clone(), None, None, None);
    assert_eq!(destination.application, Application::Cagents);
    assert_eq!(destination.window, "primary");
    assert!(matches!(agents.pop().unwrap().into_message(),
        ServerMessage::NotificationActivated { target } if target == first));
    drop(host.unregister_client(1));
    let replacement = Target::Automation { id, sequence: 42 };
    let cold = host.activate_notification_destination(replacement.clone(), None, None, None);
    assert_eq!(cold.application, Application::Cagents);
    assert_eq!(cold.window, "primary");
    // A same-window editor does not receive or consume Cagents attention.
    let editor_presence = Presence {
        window: "primary".into(),
        application: Application::Ceditor,
        ..Default::default()
    };
    assert_eq!(host.watch_notifications(2, editor_presence), None);
    editor.close_after_drain();
    assert!(editor.pop().is_none());
    host.register_client(3);
    let returned = Presence {
        window: "primary".into(),
        ..Default::default()
    };
    assert_eq!(
        host.watch_notifications(3, returned.clone()),
        Some(replacement)
    );
    assert_eq!(host.watch_notifications(3, returned), None);
}

#[test]
fn review_activation_survives_cold_editor_reconnect_without_crossing_shells() {
    use crate::notifications::{Application, Destination, Presence, Target, review::ReviewRequest};
    let mut host = test_host();
    let target = Target::PullRequest(ReviewRequest {
        host: "github.com".into(),
        port: None,
        owner: "o".into(),
        repository: "r".into(),
        number: 51,
        viewer: "viewer".into(),
        request: "request".into(),
    });
    let destination = Destination {
        application: Application::Ceditor,
        window: "shared-slot".into(),
    };
    host.register_client(1);
    let agents = Presence {
        window: destination.window.clone(),
        ..Default::default()
    };
    host.watch_notifications(1, agents.clone());
    assert_eq!(
        host.activate_notification_destination(target.clone(), None, None, Some(&destination)),
        destination
    );
    assert_eq!(
        host.watch_notifications(1, agents),
        None,
        "same slot in Cagents has no editor authority"
    );
    host.register_client(2);
    let editor = Presence {
        window: destination.window.clone(),
        application: Application::Ceditor,
        ..Default::default()
    };
    assert_eq!(host.watch_notifications(2, editor.clone()), Some(target));
    assert_eq!(
        host.watch_notifications(2, editor),
        None,
        "activation is consumed once"
    );
}

#[test]
fn explicit_close_fences_attention_without_discarding_completed_history() {
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exit 0".into()],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let id = TerminalId::new();
    let session = TerminalSession {
        id,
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
    };
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let mut host = test_host();
    host.register_client(1);
    host.reserve_spawn(id).unwrap();
    host.finish_spawn(1, session.clone(), handle.clone(), false)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "fixture did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !host.presentation.is_notification_closed(id),
        "natural completion retains attention"
    );
    host.presentation
        .close_terminal_attention_fence(id, Some(&handle));
    assert!(host.presentation.is_notification_closed(id));
    assert!(
        host.terminals.contains_key(&id),
        "completed history remains readable"
    );
    host.retire_terminal(id);
    assert!(
        !host.presentation.is_notification_closed(id),
        "fence storage follows record lifetime"
    );
    let replacement =
        TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    host.reserve_spawn(id).unwrap();
    host.finish_spawn(1, session, replacement.clone(), false)
        .unwrap();
    host.presentation
        .close_terminal_attention_fence(id, Some(&handle));
    host.presentation.close_terminal_attention_fence(id, None);
    assert!(
        !host.presentation.is_notification_closed(id),
        "stale closure must not fence a replacement worker"
    );
    replacement.shutdown().unwrap();
    host.presentation
        .close_terminal_attention_fence(id, Some(&replacement));
    assert!(host.presentation.is_notification_closed(id));
}

#[test]
fn close_terminal_attention_does_not_block_on_host_mutex() {
    let host = crate::host::service::test_host();
    let id = TerminalId::new();
    let fixture = crate::terminal::RenderStreamFixture::new(|_| {});
    let recipe = crate::model::LaunchRecipe::shell("/tmp".into()).unwrap();
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(
                1,
                TerminalDescriptor::relaunchable(id, recipe, None).session,
                fixture.handle.clone(),
                false,
            )
            .unwrap();
    }

    let _host_guard = host.lock().unwrap();
    host.close_terminal_attention(id, Some(&fixture.handle));
    assert!(host.presentation().is_notification_closed(id));
}

#[cfg(target_os = "macos")]
const UPGRADE_FIXTURE_CAT_MARKER: &str = "CAGENTS_TEST_UPGRADE_FIXTURE_CAT";

#[cfg(target_os = "macos")]
extern "C" fn hold_upgrade_fixture_cat() {
    if std::env::var_os(UPGRADE_FIXTURE_CAT_MARKER).is_none() {
        return;
    }
    use std::io::Read;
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
static UPGRADE_FIXTURE_CAT: extern "C" fn() = hold_upgrade_fixture_cat;

#[test]
pub(super) fn upgrade_agent_relaunch_requires_opt_in_and_survives_repeated_restore() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::upgrade::handoff::Store;
    let directory = tempfile::tempdir().unwrap();
    // A real foreground process, recognized by its provider argv. Its
    // executable is deliberately different from the recovery command, and
    // it ignores the resume picker selector a relaunch adds.
    let cwd = directory.path().canonicalize().unwrap();
    let executable = cwd.join("claude");
    #[cfg(target_os = "linux")]
    let body = "#!/bin/bash\nexec -a \"$0\" /bin/cat\n";
    #[cfg(target_os = "macos")]
    let body = {
        std::hint::black_box(hold_upgrade_fixture_cat as extern "C" fn());
        // The system cat's protected environment cannot establish the
        // provider account, and ad-hoc re-signing an arm64e copy is killed
        // by AMFI on Apple Silicon. Copy the arm64 test binary instead.
        let reader = cwd.join("fixture-cat");
        fs::copy(std::env::current_exe().unwrap(), &reader).unwrap();
        format!(
            "#!/bin/bash\nexport {UPGRADE_FIXTURE_CAT_MARKER}=1\nexec -a \"$0\" ./fixture-cat\n"
        )
    };
    fs::write(&executable, body).unwrap();
    fs::set_permissions(
        &executable,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_string_lossy().into_owned(),
        arguments: Vec::new(),
        working_directory: cwd.clone(),
        environment: BTreeMap::from([
            ("HOME".into(), cwd.to_string_lossy().into_owned()),
            // Keep Claude's account state in this fixture, not the real home.
            (
                "CLAUDE_CONFIG_DIR".into(),
                cwd.join(".claude").to_string_lossy().into_owned(),
            ),
        ]),
    };
    let source = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let mut host = Arc::new(crate::host::state::HostLock::new(test_host()));
    spawn_terminal(&host, 0, source.clone(), TerminalSpawnOptions::default()).unwrap();
    let empty_proc = directory.path().join("proc");
    fs::create_dir(&empty_proc).unwrap();
    for incarnation in ["second", "third"] {
        let handle = host.lock().unwrap().terminals[&source.id].handle.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.observe_agent_process().is_none() {
            assert!(Instant::now() < deadline, "agent never became foreground");
            thread::sleep(Duration::from_millis(10));
        }
        // Settle the worker's hint and its inventory event before taking the
        // capability. Discovering the process alone does not publish the hint.
        let _ = handle.observe_agent().unwrap();
        crate::terminal::flush_archived_notices();
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        let refusal = prepare_upgrade_with_policy(&host, capability, false, None, || {
            Store::open(directory.path())
        })
        .unwrap_err();
        assert!(
            refusal
                .message
                .contains("These active terminals cannot be checkpointed automatically"),
            "{refusal:?}"
        );
        assert!(!handle.is_completed(), "refusal must preserve the agent");
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        assert_eq!(
            prepare_upgrade_with_policy(&host, capability, true, None, || Store::open(
                directory.path()
            ))
            .unwrap(),
            (1, 0)
        );
        finish_upgrade(&host).unwrap();
        let saved = Store::open(directory.path())
            .unwrap()
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.terminals[0].recipe.program,
            executable.to_string_lossy()
        );
        assert!(!saved.terminals[0].relaunches.is_empty());
        // With no conversation identified, the agent reopens its picker.
        assert_eq!(saved.terminals[0].recipe.arguments, ["--resume"]);
        host = Arc::new(crate::host::state::HostLock::new(
            test_host_with_incarnation(incarnation),
        ));
        restore_upgrade_from(
            &host,
            Store::open(directory.path()).unwrap(),
            &empty_proc,
            None,
        )
        .unwrap();
        let descriptor = host
            .lock()
            .unwrap()
            .descriptor_with_lineage(0, source.id)
            .unwrap();
        assert!(!descriptor.upgrade_relaunches.is_empty());
    }
    let handle = host.lock().unwrap().terminals[&source.id].handle.clone();
    assert_eq!(
        handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
}

/// The real CLI names its session only on the frames of a turn, and a
/// provider can stop on its own. Neither an idle resumed conversation nor
/// one that already ended may hold an update hostage.
fn wait_for_local_fixture_identity(
    handle: &crate::chat::runtime::Handle,
    expected: &str,
    trace: &std::path::Path,
) {
    #[cfg(target_os = "linux")]
    let timeout = Duration::from_secs(5);
    #[cfg(target_os = "macos")]
    let timeout = Duration::from_secs(15);
    let deadline = Instant::now() + timeout;
    loop {
        let confirmed = handle.confirmed_session_id();
        if confirmed.as_deref() == Some(expected) {
            return;
        }
        if handle.is_completed() || Instant::now() >= deadline {
            let snapshot_error = handle.snapshot(None).and_then(|snapshot| snapshot.error);
            panic!(
                "local provider failed to confirm {expected}; confirmed {confirmed:?}; failure {:?}; snapshot error {snapshot_error:?}; fixture trace {:?}",
                handle.failure(),
                fs::read_to_string(trace)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
pub(super) fn idle_and_ended_claude_conversations_do_not_block_an_upgrade() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::{
        agent::Provider,
        chat::{Command, Launch, Session},
        model::LaunchRecipe,
        terminal_ipc::ClientRequest,
        update::impact::{Disposition, Policy},
        upgrade::handoff::Store,
    };
    use std::os::unix::fs::PermissionsExt;
    const IDLE: &str = "12345678-1234-4234-8234-123456789abc";
    const ENDED: &str = "98765432-1234-4234-8234-123456789abc";
    const OTHER: &str = "aaaaaaaa-1234-4234-8234-123456789abc";
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let executable = cwd.join("claude");
    // Silent until asked, like the CLI. An interrupt makes it claim a
    // different conversation, which the adapter refuses as a failure.
    fs::write(&executable, r#"#!/usr/bin/python3
import json, os, sys
def trace(event):
    with open(__file__ + ".trace", "a") as out:
        out.write(str(os.getpid()) + " " + event + "\n")
trace("started")
for line in sys.stdin:
    request = json.loads(line)
    if request["request"]["subtype"] == "initialize":
        trace("received initialize")
    if request["request"]["subtype"] == "interrupt":
        print(json.dumps({"type": "system", "subtype": "init", "session_id": os.environ["OTHER_SESSION"]}), flush=True)
    print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": request["request_id"], "response": {}}}), flush=True)
"#).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let config = cwd.join("config");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = config.join("projects").join(project);
    fs::create_dir_all(&history).unwrap();
    for id in [IDLE, ENDED] {
        fs::write(history.join(format!("{id}.jsonl")), "").unwrap();
    }
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let start = |id: &str| {
        let session = Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    unset_environment: Default::default(),
                    program: executable.to_string_lossy().into_owned(),
                    arguments: vec!["--resume".into(), id.into()],
                    working_directory: cwd.clone(),
                    environment: BTreeMap::from([
                        (
                            "CLAUDE_CONFIG_DIR".into(),
                            config.to_string_lossy().into_owned(),
                        ),
                        ("OTHER_SESSION".into(), OTHER.into()),
                    ]),
                },
                session_id: Some(id.into()),
                draft_model: None,
            },
            proof: Some(
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .proof()
                    .clone(),
            ),
            terminal: None,
        };
        super::super::chat::process(
            &host,
            1,
            ClientRequest::ChatStart {
                session: session.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap();
        let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&session.id]
            .handle()
            .clone();
        (session, handle)
    };
    let wait = |condition: &dyn Fn() -> bool, failure: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "{failure}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let (idle, idle_handle) = start(IDLE);
    let (ended, ended_handle) = start(ENDED);
    let trace = executable.with_extension("trace");
    for (handle, id) in [(&idle_handle, IDLE), (&ended_handle, ENDED)] {
        wait_for_local_fixture_identity(handle, id, &trace);
    }
    ended_handle.command(Command::Interrupt).unwrap();
    wait(
        &|| ended_handle.is_completed() && ended_handle.failure().is_some(),
        "the provider did not end with a failure",
    );
    assert!(ended_handle.owns_work());

    let impact = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_impact(Policy::WhenIdle)
        .unwrap();
    for session in &impact.sessions {
        assert_eq!(
            session.disposition,
            Disposition::Resumes,
            "{}",
            session.reason
        );
    }
    assert_eq!(impact.sessions.len(), 2);
    assert!(impact.ready());
    // The confirmed path fences live actors; one that stopped has none.
    assert!(
        update::inspect(&host, Policy::WhenIdle, true)
            .unwrap()
            .ready()
    );

    let owners = crate::upgrade::recovery::checkpointed_owners(&impact);
    let store = Store::open(&cwd.join("checkpoint")).unwrap();
    prepare_upgrade_with(&host, impact.capability, || Ok(store)).unwrap();
    finish_upgrade(&host).unwrap();
    let store = Store::open(&cwd.join("checkpoint")).unwrap();
    let saved = store.load().unwrap().unwrap();
    saved.require_ready().unwrap();
    // Only the live conversation is the successor's to restart; the
    // window reopens the ended one from its saved descriptor.
    assert_eq!(saved.chats.len(), 1);
    assert_eq!(saved.chats[0].source, idle);
    // The update worker refuses a checkpoint that omits an owner it
    // requires. The ended conversation is reviewed but not carried, so the
    // worker must require only what this checkpoint names.
    use crate::update::impact::SessionKind;
    let named: BTreeSet<_> = (saved
        .chats
        .iter()
        .map(|chat| (SessionKind::NativeChat, chat.source.id)))
    .chain(
        saved
            .terminals
            .iter()
            .map(|terminal| (SessionKind::Terminal, terminal.source.id)),
    )
    .chain(
        saved
            .carried
            .iter()
            .map(|terminal| (SessionKind::Terminal, terminal.source.id)),
    )
    .collect();
    assert!(
        owners.iter().all(|owner| named.contains(owner)),
        "the worker requires {owners:?}, but the checkpoint names only {named:?}"
    );
    assert!(!owners.iter().any(|(_, id)| *id == ended.id));
    let empty_proc = cwd.join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let replacement = Arc::new(crate::host::state::HostLock::new(
        test_host_with_incarnation("replacement-incarnation"),
    ));
    // Restoring waits for the provider's confirmation, with no prompt.
    restore_upgrade_from(&replacement, store, &empty_proc, None).unwrap();
    let restored = super::super::chat::resolve_upgrade(&replacement, &idle).unwrap();
    assert_eq!(restored.launch.session_id.as_deref(), Some(IDLE));
    assert!(super::super::chat::resolve_upgrade(&replacement, &ended).is_err());
}

#[test]
pub(super) fn native_upgrade_retains_hidden_lineage_and_restarts_final_claude_conversation_once() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::{
        agent::Provider,
        chat::{Command, Launch, Session},
        model::LaunchRecipe,
        terminal_ipc::ClientRequest,
        upgrade::handoff::{ChatSource, Store, restored_chat},
    };
    use std::os::unix::fs::PermissionsExt;
    const A: &str = "12345678-1234-4234-8234-123456789abc";
    const B: &str = "98765432-1234-4234-8234-123456789abc";
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let executable = cwd.join("claude");
    let log = cwd.join("launches");
    fs::write(&executable, r#"#!/usr/bin/python3
import json, os, sys
def trace(event):
    with open(__file__ + ".trace", "a") as out:
        out.write(str(os.getpid()) + " " + event + "\n")
trace("started")
identity = next(arg.split("=", 1)[1] for arg in sys.argv if arg.startswith("--resume="))
with open(os.environ["LAUNCH_LOG"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\n")
print(json.dumps({"type": "system", "subtype": "init", "session_id": identity}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if request["request"]["subtype"] == "initialize":
        trace("received initialize")
    if request["request"]["subtype"] == "interrupt":
        print(json.dumps({"type": "conversation_reset", "session_id": identity}), flush=True)
        identity = os.environ["NEXT_SESSION"]
        print(json.dumps({"type": "system", "subtype": "init", "session_id": identity}), flush=True)
    print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": request["request_id"], "response": {}}}), flush=True)
"#).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let config = cwd.join("config");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = config.join("projects").join(project);
    fs::create_dir_all(&history).unwrap();
    for id in [A, B] {
        fs::write(history.join(format!("{id}.jsonl")), "").unwrap();
    }
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let source = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: executable.to_string_lossy().into_owned(),
                arguments: vec!["--resume".into(), A.into()],
                working_directory: cwd.clone(),
                environment: BTreeMap::from([
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        config.to_string_lossy().into_owned(),
                    ),
                    ("LAUNCH_LOG".into(), log.to_string_lossy().into_owned()),
                    ("NEXT_SESSION".into(), B.into()),
                ]),
            },
            session_id: Some(A.into()),
            draft_model: None,
        },
        proof: Some(
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .clone(),
        ),
        terminal: None,
    };
    super::super::chat::process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: source.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&source.id]
        .handle()
        .clone();
    let trace = executable.with_extension("trace");
    wait_for_local_fixture_identity(&handle, A, &trace);
    // The hidden actor changes conversations without a presentation read
    // refreshing its persisted card's original launch or cached identity.
    handle.command(Command::Interrupt).unwrap();
    wait_for_local_fixture_identity(&handle, B, &trace);
    let store = Store::open(&cwd.join("checkpoint")).unwrap();
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    prepare_upgrade_with(&host, capability, || Ok(store)).unwrap();
    finish_upgrade(&host).unwrap();
    let store = Store::open(&cwd.join("checkpoint")).unwrap();
    let saved = store.load().unwrap().unwrap();
    saved.require_ready().unwrap();
    assert_eq!(saved.chats[0].source, source);
    assert_eq!(saved.chats[0].launch.session_id.as_deref(), Some(B));
    let confirmed = restored_chat(&saved.chats[0].source, &saved.chats[0].launch).unwrap();
    let empty_proc = cwd.join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let replacement = test_host_with_incarnation("replacement-incarnation");
    let replacement = Arc::new(HostLock::new(replacement));
    restore_upgrade_from(&replacement, store, &empty_proc, None).unwrap();
    let restored = super::super::chat::resolve_upgrade(&replacement, &confirmed).unwrap();
    assert_eq!(restored.launch.session_id.as_deref(), Some(B));
    assert_ne!(restored.proof, source.proof);
    assert!(
        super::super::chat::resolve_upgrade(&replacement, &source).is_err(),
        "the former thread must not resolve to the confirmed conversation"
    );
    let mut hidden = confirmed.clone();
    hidden.launch.session_id = None;
    assert!(
        super::super::chat::resolve_upgrade(&replacement, &hidden).is_err(),
        "a known issued source cannot manufacture an unissued pre-ID alias"
    );
    let mut changed = confirmed.clone();
    changed.launch.recipe.arguments = vec!["--resume".into(), B.into()];
    assert!(super::super::chat::resolve_upgrade(&replacement, &changed).is_err());
    let mut unissued = confirmed.clone();
    unissued.proof.as_mut().unwrap().host_incarnation =
        HostIncarnation::new("unissued-incarnation");
    assert!(super::super::chat::resolve_upgrade(&replacement, &unissued).is_err());
    changed = confirmed.clone();
    changed.id = TerminalId::new();
    assert!(super::super::chat::resolve_upgrade(&replacement, &changed).is_err());
    changed = confirmed.clone();
    changed.terminal = Some(Box::new(TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: source.id,
        launch: source.launch.recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: source.launch.recipe.clone(),
            last_exit: None,
        },
    }));
    assert!(super::super::chat::resolve_upgrade(&replacement, &changed).is_err());
    restore_upgrade_from(
        &replacement,
        Store::open(&cwd.join("checkpoint")).unwrap(),
        &empty_proc,
        None,
    )
    .unwrap();
    // A second full handoff must still prove the confirmed P1 descriptor,
    // which may already be recorded outside the checkpoint.
    let capability = replacement
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    prepare_upgrade_with(&replacement, capability, || {
        Store::open(&cwd.join("checkpoint"))
    })
    .unwrap();
    finish_upgrade(&replacement).unwrap();
    let store = Store::open(&cwd.join("checkpoint")).unwrap();
    let second = store.load().unwrap().unwrap();
    assert_eq!(second.chats[0].source, restored);
    assert_eq!(second.chats[0].launch.session_id.as_deref(), Some(B));
    let mut inline = second.clone();
    inline.chats[0].previous_sources = vec![ChatSource {
        source: confirmed.clone(),
        launch: saved.chats[0].launch.clone(),
    }];
    inline.validate().unwrap();
    let mut forged = inline.clone();
    forged.chats[0].previous_sources[0].source.id = TerminalId::new();
    assert!(forged.validate().is_err());
    let mut forged = inline.clone();
    forged.chats[0].previous_sources[0]
        .source
        .launch
        .recipe
        .environment
        .insert("UNRELATED".into(), "1".into());
    assert!(forged.validate().is_err());
    let mut forged = inline;
    forged.chats[0].previous_sources[0].source.proof = second.chats[0].source.proof.clone();
    assert!(forged.validate().is_err());
    let third = test_host_with_incarnation("third-incarnation");
    let replacement = Arc::new(HostLock::new(third));
    restore_upgrade_from(&replacement, store, &empty_proc, None).unwrap();
    let third = super::super::chat::resolve_upgrade(&replacement, &confirmed).unwrap();
    assert_eq!(third.launch.session_id.as_deref(), Some(B));
    assert_ne!(third.proof, restored.proof);
    assert!(super::super::chat::resolve_upgrade(&replacement, &source).is_err());
    assert!(
        super::super::chat::resolve_upgrade(&replacement, &hidden).is_err(),
        "another daemon generation cannot legitimize an unissued pre-ID alias"
    );
    assert_eq!(
        super::super::chat::resolve_upgrade(&replacement, &restored).unwrap(),
        third
    );
    assert!(super::super::chat::resolve_upgrade(&replacement, &changed).is_err());
    assert!(super::super::chat::resolve_upgrade(&replacement, &unissued).is_err());
    let mut unrelated = confirmed.clone();
    unrelated.launch.recipe.arguments = vec!["--resume".into(), B.into()];
    assert!(super::super::chat::resolve_upgrade(&replacement, &unrelated).is_err());
    restore_upgrade_from(
        &replacement,
        Store::open(&cwd.join("checkpoint")).unwrap(),
        &empty_proc,
        None,
    )
    .unwrap();
    let launches: Vec<Vec<String>> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        launches.len(),
        3,
        "consumed checkpoint spawned another writer"
    );
    assert!(launches[0].contains(&format!("--resume={A}")));
    assert!(launches[1].contains(&format!("--resume={B}")));
    assert!(!launches[1].iter().any(|arg| arg.contains(A)));
    assert!(launches[2].contains(&format!("--resume={B}")));
    assert!(!launches[2].iter().any(|arg| arg.contains(A)));
    let restored_handle = replacement.lock().unwrap_or_else(|p| p.into_inner()).chats[&source.id]
        .handle()
        .clone();
    restored_handle.close().unwrap();
}

/// The pane's launch is a shell, so nothing saved says which conversation the
/// agent typed into it was started on. Its arguments do, and would stop the
/// restore after the update had already ended the old daemon.
#[test]
#[cfg(target_os = "linux")]
fn an_agent_typed_into_a_shell_refuses_an_update_that_restarts_its_first_conversation() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::{
        agent::Provider,
        chat::{Launch, Session},
        model::LaunchRecipe,
        terminal_ipc::ClientRequest,
        upgrade::handoff::Store,
    };
    const LEFT: &str = "12345678-1234-4234-8234-123456789abc";
    const OTHER: &str = "98765432-1234-4234-8234-123456789abc";
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let executable = cwd.join("claude");
    fs::write(
        &executable,
        r#"#!/usr/bin/python3
import json, sys
identity = next(arg.split("=", 1)[1] for arg in sys.argv if arg.startswith("--resume="))
print(json.dumps({"type": "system", "subtype": "init", "session_id": identity}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": request["request_id"], "response": {}}}), flush=True)
"#,
    )
    .unwrap();
    fs::set_permissions(
        &executable,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let config = cwd.join("config");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = config.join("projects").join(project);
    fs::create_dir_all(&history).unwrap();
    fs::write(history.join(format!("{LEFT}.jsonl")), "").unwrap();
    let mut environment: BTreeMap<String, String> = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".into(),
        config.to_string_lossy().into_owned(),
    )]);
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));

    // A chat this update has to restart.
    let chat = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: executable.to_string_lossy().into_owned(),
                arguments: vec!["--resume".into(), LEFT.into()],
                working_directory: cwd.clone(),
                environment: environment.clone(),
            },
            session_id: Some(LEFT.into()),
            draft_model: None,
        },
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
    };
    super::super::chat::process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: chat.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    let conversation = host.lock().unwrap().chats[&chat.id].handle().clone();
    wait_for_local_fixture_identity(&conversation, LEFT, &executable);

    // An agent whose arguments name the same conversation, with nothing to
    // confirm it is still in it, as after `/clear`.
    environment.insert("HOME".into(), cwd.to_string_lossy().into_owned());
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/bash".into(),
        arguments: vec![
            "-c".into(),
            format!("exec -a claude /bin/bash -c 'read -r _' --resume {LEFT}"),
        ],
        working_directory: cwd.clone(),
        environment,
    };
    let typed = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    spawn_terminal(&host, 0, typed.clone(), TerminalSpawnOptions::default()).unwrap();
    let pane = host.lock().unwrap().terminals[&typed.id].handle.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    let agent = loop {
        if let Some(agent) = pane.observe_agent_process() {
            break agent;
        }
        assert!(Instant::now() < deadline, "agent never became foreground");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(agent.launched_into(uuid::Uuid::parse_str(LEFT).unwrap()));
    assert!(!agent.launched_into(uuid::Uuid::parse_str(OTHER).unwrap()));

    // Settle the pane's hint and its inventory event before the capability.
    let _ = pane.observe_agent().unwrap();
    crate::terminal::flush_archived_notices();
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let refusal =
        prepare_upgrade_with_policy(&host, capability, false, Some(&cwd.join("holders")), || {
            Store::open(&cwd)
        })
        .unwrap_err();
    assert!(
        refusal.message.contains(&typed.id.to_string())
            && refusal.message.contains("open elsewhere")
            && refusal.message.contains("The update was not carried out.")
            && refusal
                .message
                .contains("Quit that agent or close the other conversation"),
        "{refusal:?}"
    );
    assert!(Store::open(&cwd).unwrap().load().unwrap().is_none());
    assert!(!pane.is_completed() && !conversation.is_completed());

    conversation.close().unwrap();
    assert_eq!(
        pane.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
}

pub(in crate::host) fn upgrade_fixture_in_fresh_process() -> bool {
    // Capability validation consults process-global retained child custody,
    // and any terminal test may legitimately hold some. These fixtures need
    // a fresh service. Preserve the caller's environment, but give each
    // child its own storage: update inspection reads the real data store.
    const SELECTOR_ENV: &str = "CAGENTS_UPGRADE_STATE_FIXTURE_SELECTOR";
    let current = std::thread::current();
    let selector = current.name().expect("named test thread");
    match std::env::var_os(SELECTOR_ENV) {
        Some(value) => {
            assert_eq!(value, selector, "unexpected fixture selector");
            true
        }
        None => {
            struct OriginalChild(std::process::Child);
            impl Drop for OriginalChild {
                fn drop(&mut self) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
            let output = crate::test_fixture::KeptOnFailure::new(tempfile::tempdir().unwrap());
            let runtime = output.path().canonicalize().unwrap().join("run");
            crate::secure_file::prepare_private_directory(&runtime).unwrap();
            let stdout_path = output.path().join("stdout");
            let stderr_path = output.path().join("stderr");
            let cache = output.path().join("cache");
            crate::test_fixture::settle_fish(&cache).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            crate::test_fixture::isolate_update(&mut command, output.path()).unwrap();
            let mut child = OriginalChild(
                command
                    .args([
                        "--exact",
                        selector,
                        "--nocapture",
                        "--test-threads=1",
                        "--color=never",
                    ])
                    .env(SELECTOR_ENV, selector)
                    .env("XDG_DATA_HOME", output.path().join("data"))
                    .env("XDG_CONFIG_HOME", output.path().join("config"))
                    .env("XDG_CACHE_HOME", &cache)
                    .env("XDG_RUNTIME_DIR", &runtime)
                    .stdout(fs::File::create(&stdout_path).unwrap())
                    .stderr(fs::File::create(&stderr_path).unwrap())
                    .spawn()
                    .unwrap(),
            );
            // Generous on purpose: the limit exists to report a hang, and a
            // loaded broad run must not turn slowness into a failure.
            let deadline = Instant::now() + Duration::from_secs(180);
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.0.kill();
                    let _ = child.0.wait();
                    panic!(
                        "upgrade fixture timed out; retained at {}; stdout: {}; stderr: {}",
                        output.path().display(),
                        fs::read_to_string(&stdout_path).unwrap_or_default(),
                        fs::read_to_string(&stderr_path).unwrap_or_default()
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            let stdout = fs::read_to_string(stdout_path).unwrap();
            let stderr = fs::read_to_string(stderr_path).unwrap();
            let named = stdout
                .lines()
                .filter(|line| *line == format!("test {selector} ... ok"))
                .count()
                == 1;
            let summaries = stdout
                .lines()
                .filter(|line| line.starts_with("test result:"))
                .collect::<Vec<_>>();
            let qualified = summaries.len() == 1
                && summaries[0].starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;");
            if !status.success() || !named || !qualified {
                panic!(
                    "upgrade fixture child failed: {status}; retained at {}; stdout: {stdout}; stderr: {stderr}",
                    output.path().display()
                );
            }
            output.close().unwrap();
            false
        }
    }
}

#[test]
pub(super) fn upgrade_commit_failure_preserves_live_control_authority() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let store = crate::upgrade::handoff::Store::open(directory.path()).unwrap();
    // An open directory descriptor is retained but cannot create files after
    // unlink. This fails the real persistence operation, not a mock echo.
    fs::remove_dir(directory.path()).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let error = prepare_upgrade_with(&host, capability, || Ok(store)).unwrap_err();
    assert_ne!(error.message, RETAINED_CHILD_CLEANUP_MESSAGE);
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    assert!(!state.is_shutting_down());
    assert!(state.reserve_spawn(TerminalId::new()).is_ok());
}

#[test]
pub(super) fn upgrade_rejects_stale_inventory_and_pending_reservations_without_shutdown() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    let mut state = test_host();
    let now = Instant::now();
    let stale = state.shutdown_preflight(now).unwrap().capability;
    let id = TerminalId::new();
    state.reserve_spawn(id).unwrap();
    assert!(state.validate_upgrade_capability(&stale, now).is_err());
    let pending = state.shutdown_preflight(now).unwrap().capability;
    assert!(state.validate_upgrade_capability(&pending, now).is_err());
    state.cancel_spawn(id);
    let current = state.shutdown_preflight(now).unwrap().capability;
    assert!(state.validate_upgrade_capability(&current, now).is_ok());
    assert!(!state.shutting_down());
}

#[test]
pub(super) fn restore_does_not_relaunch_beside_a_process_in_the_saved_unit() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let store = crate::upgrade::handoff::Store::open(directory.path()).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    prepare_upgrade_with(&host, capability, || Ok(store)).unwrap();
    finish_upgrade(&host).unwrap();

    let store = crate::upgrade::handoff::Store::open(directory.path()).unwrap();
    let mut checkpoint = store.load().unwrap().unwrap();
    let conversation = "aaaaaaaa-1111-4222-8333-444444444444";
    let mut recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    recipe.program = "claude".into();
    recipe.arguments = vec!["--resume".into(), conversation.into()];
    let mut launch = recipe.clone();
    launch.program = "/usr/bin/systemd-run".into();
    launch.arguments = vec![
        "--user".into(),
        "--scope".into(),
        "--unit=saved-unit".into(),
        "claude".into(),
        "--resume".into(),
        conversation.into(),
    ];
    checkpoint
        .terminals
        .push(crate::upgrade::handoff::Terminal {
            source: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch,
                transcript_path: None,
                resume_hint: crate::model::agent_recovery::hint_from_launch(&recipe),
                continuity: TerminalContinuity::DetachedSameBoot {
                    host_session_id: checkpoint.proof.host_session_id.clone(),
                    boot_id: checkpoint.proof.boot_id.clone(),
                    host_incarnation: checkpoint.proof.host_incarnation.clone(),
                },
            },
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            recipe,
            options: TerminalSpawnOptions::default(),
        });
    store.save(&checkpoint).unwrap();

    // Its environment was cleared, so only the unit ties it to the terminal.
    let process = directory.path().join("proc/43");
    fs::create_dir_all(&process).unwrap();
    fs::write(process.join("stat"), "43 (sleep) S 1").unwrap();
    fs::write(process.join("cmdline"), b"sleep\x001800\0").unwrap();
    fs::write(process.join("environ"), b"").unwrap();
    fs::write(
        process.join("cgroup"),
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/saved-unit.scope\n",
    )
    .unwrap();

    let replacement = Arc::new(crate::host::state::HostLock::new(test_host()));
    let refusal = restore_upgrade_from(&replacement, store, &directory.path().join("proc"), None)
        .unwrap_err();
    assert!(
        refusal.contains("may still have a live process (43)"),
        "{refusal}"
    );
    assert!(refusal.contains("saved-unit"), "{refusal}");
    assert!(
        replacement
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .is_empty(),
        "nothing may relaunch beside it"
    );
}

#[test]
pub(super) fn committed_upgrade_fences_control_and_retains_checkpoint_until_close() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let store = crate::upgrade::handoff::Store::open(directory.path()).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    assert_eq!(
        prepare_upgrade_with(&host, capability, || Ok(store)).unwrap(),
        (0, 0)
    );
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserve_spawn(TerminalId::new())
            .is_err()
    );
    let checkpoint = crate::upgrade::handoff::Store::open(directory.path())
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    assert!(checkpoint.require_ready().is_err());
    finish_upgrade(&host).unwrap();
    crate::upgrade::handoff::Store::open(directory.path())
        .unwrap()
        .load()
        .unwrap()
        .unwrap()
        .require_ready()
        .unwrap();
}

/// A daemon that failed after preparing never proved that its chats' agents
/// ended. The next one starts none of them again, and says what to do.
#[test]
fn the_next_daemon_reopens_no_chat_from_an_update_that_was_not_finished() {
    use crate::upgrade::handoff::{Chat, Checkpoint, Phase, Store};
    let directory = tempfile::tempdir().unwrap();
    let old = test_host_with_incarnation("old").proof().clone();
    let source = crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe: crate::model::LaunchRecipe {
                unset_environment: Default::default(),
                program: "omp".into(),
                arguments: Vec::new(),
                working_directory: directory.path().to_owned(),
                environment: BTreeMap::new(),
            },
            session_id: Some("12345678-1234-4234-8234-123456789abc".into()),
            draft_model: None,
        },
        proof: Some(old.clone()),
        terminal: None,
    };
    let mut launch = source.launch.clone();
    launch.recipe = launch.terminal_recipe().unwrap();
    let chat = Chat {
        source,
        previous_sources: Vec::new(),
        launch,
    };
    let store = Store::open(directory.path()).unwrap();
    store
        .save(&Checkpoint::new(old, Vec::new(), Vec::new(), vec![chat]))
        .unwrap();
    let saved = store.load_for_restore_with_digest(None).unwrap();
    let next = Arc::new(crate::host::state::HostLock::new(
        test_host_with_incarnation("next"),
    ));
    let refusal = restore_upgrade_checkpoint(&next, store, saved, directory.path(), None, false)
        .err()
        .expect("an unfinished update's chats are not reopened");
    assert!(refusal.contains("abandon-upgrade --yes"), "{refusal}");
    assert!(next.lock().unwrap().chats.is_empty());
    let kept = Store::open(directory.path()).unwrap().load().unwrap();
    assert_eq!(kept.unwrap().phase, Phase::Prepared);
}

#[test]
pub(super) fn a_handoff_no_window_can_still_save_stops_refusing_the_upgrade() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::{
        agent::Provider,
        chat::{Launch, Session},
        model::LaunchRecipe,
        upgrade::handoff::Store,
    };
    let directory = tempfile::tempdir().unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "omp".into(),
        arguments: Vec::new(),
        working_directory: directory.path().to_owned(),
        environment: BTreeMap::new(),
    };
    let source = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Omp,
            recipe: recipe.clone(),
            session_id: Some("12345678-1234-4234-8234-123456789abc".into()),
            draft_model: None,
        },
        proof: Some(
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .clone(),
        ),
        terminal: None,
    };
    let replacement = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let chat = source.id;
    let retain = |deadline| {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.chat_handoffs.insert(
            chat,
            crate::host::chat::TerminalHandoff::new(
                source.clone(),
                replacement.clone(),
                1,
                BTreeMap::new(),
                deadline,
            ),
        );
        state.shutdown_preflight(Instant::now()).unwrap().capability
    };
    let live = retain(Instant::now() + Duration::from_secs(3600));
    let failure = prepare_upgrade_with(&host, live, || Store::open(directory.path())).unwrap_err();
    assert!(
        failure.message.contains("not durably acknowledged"),
        "expected the live receipt to block upgrade; actual error: {failure:?}"
    );
    // Nothing is destroyed by a refused upgrade: the window this receipt
    // belongs to can still replay its replacement afterwards.
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoffs
            .contains_key(&chat)
    );
    let expired = retain(Instant::now());
    assert_eq!(
        prepare_upgrade_with(&host, expired, || Store::open(directory.path())).unwrap(),
        (0, 0)
    );
    Store::open(directory.path())
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
}

#[test]
pub(super) fn a_carried_terminal_keeps_its_process_across_an_upgrade() {
    if upgrade_fixture_in_fresh_process() {
        carried_terminal_across_upgrade(false);
    }
}

/// Recovery failure retains the live original instead of authorizing replay.
#[test]
pub(super) fn a_carried_terminal_survives_a_failed_recovery_after_adoption() {
    if upgrade_fixture_in_fresh_process() {
        carried_terminal_across_upgrade(true);
    }
}

// One process per case: an earlier case's original can still be settling in
// the process-wide custody that the next case's preparation refuses on.
fn carried_terminal_across_upgrade(invalid_successor: bool) {
    use crate::upgrade::handoff::{Phase, Store};
    use std::os::fd::AsRawFd;
    // Every case ends by closing the detached terminal, so a pass leaves
    // nothing that uses its sockets and checkpoint.
    let directory = crate::test_fixture::KeptOnFailure::new(tempfile::tempdir().unwrap());
    let holders = directory.path().join("holders");
    let empty_proc = directory.path().join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let pid_file = directory.path().join("pid");
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            format!("echo $$ > '{}'; exec sleep 1000", pid_file.display()),
        ],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let source = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    spawn_terminal(&host, 0, source.clone(), TerminalSpawnOptions::default()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "the shell never started");
        thread::sleep(Duration::from_millis(10));
    };
    let original_root = crate::terminal::holder::Process::read(pid).unwrap();
    let root_pin = |handle: &crate::terminal::TerminalHandle| {
        let descriptor = handle.original_root_pidfd_for_test().unwrap();
        #[cfg(target_os = "linux")]
        {
            let fdinfo =
                fs::read_to_string(format!("/proc/self/fdinfo/{}", descriptor.as_raw_fd()))
                    .unwrap();
            let pinned_pid = fdinfo
                .lines()
                .find_map(|line| line.strip_prefix("Pid:"))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap();
            assert_eq!(pinned_pid, original_root.pid);
        }
        #[cfg(target_os = "macos")]
        assert_eq!(
            handle.original_root_pid_for_test(),
            Some(original_root.pid as u32)
        );
        descriptor
    };
    let assert_pin_readiness = |descriptor: &fs::File, ready: bool| {
        let mut readiness = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the same owned exit descriptor stays live across both polls.
        assert_eq!(
            unsafe { libc::poll(&mut readiness, 1, 0) },
            i32::from(ready)
        );
        if ready {
            assert_ne!(readiness.revents & libc::POLLIN, 0);
        }
    };
    let assert_sleep = || {
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .unwrap()
                .trim(),
            "sleep"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            crate::process::program_of(pid as u32)
                .unwrap()
                .0
                .file_name(),
            Some(std::ffi::OsStr::new("sleep"))
        );
    };
    let old = host.lock().unwrap().terminals[&source.id].handle.clone();
    let carried_source = host
        .lock()
        .unwrap()
        .descriptor(0, source.id)
        .unwrap()
        .session;
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    // Its job keeps running, so no relaunch has to be accepted for it.
    assert_eq!(
        prepare_upgrade_with_policy(&host, capability, false, Some(&holders), || {
            Store::open(directory.path())
        })
        .unwrap(),
        (1, 0)
    );
    finish_upgrade(&host).unwrap();
    assert!(old.is_completed());
    let saved = Store::open(directory.path())
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    assert!(saved.terminals.is_empty());
    assert_eq!(saved.carried[0].source, carried_source);
    // An anonymous carry listens until a successor adopts it. Verify
    // the real handoff endpoint before either restore consumes it.
    assert!(holders.join(source.id.to_string()).exists());

    if invalid_successor {
        // Preserve the malformed successor as the real post-adoption failure.
        let store = Store::open(directory.path()).unwrap();
        let mut failing = store.load().unwrap().unwrap();
        let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
        failing.terminals.push(crate::upgrade::handoff::Terminal {
            source: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::DetachedSameBoot {
                    host_session_id: failing.proof.host_session_id.clone(),
                    boot_id: failing.proof.boot_id.clone(),
                    host_incarnation: failing.proof.host_incarnation.clone(),
                },
            },
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            recipe,
            // No terminal can start at this size.
            options: TerminalSpawnOptions {
                columns: 0,
                ..TerminalSpawnOptions::default()
            },
        });
        store.save(&failing).unwrap();
        let mut expected_retained: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        let failed = Arc::new(crate::host::state::HostLock::new(
            test_host_with_incarnation("failed"),
        ));
        failed.lock().unwrap().install_model(
            crate::host::model::Registry::at(&directory.path().join("failed-model.sqlite3"))
                .unwrap(),
        );
        let failure =
            restore_upgrade_from(&failed, store, &empty_proc, Some(&holders)).unwrap_err();
        assert!(
            failure.starts_with("Upgrade restore retained original ownership:"),
            "{failure}"
        );
        assert!(
            failure.contains("terminal dimensions or scrollback are outside supported bounds"),
            "{failure}"
        );
        let handle = {
            let state = failed.lock().unwrap();
            assert_eq!(state.terminals.len(), 1);
            assert_eq!(state.startup_recovery(), Some(failure.as_str()));
            assert_eq!(
                state.startup_state(),
                StartupState::Retained {
                    detail: failure.clone()
                }
            );
            let descriptor = state.descriptor_with_lineage(0, source.id).unwrap();
            assert_eq!(descriptor.upgrade_sources, vec![carried_source]);
            assert_eq!(descriptor.session.launch, source.launch);
            state.terminals[&source.id].handle.clone()
        };
        assert!(!handle.is_completed());
        let descriptor = root_pin(&handle);
        assert_pin_readiness(&descriptor, false);
        assert!(original_root.is_current());
        // Anonymous adoption intentionally unlinks its old listener;
        // the retained current worker is the reachable Close surface.
        handle.observe_agent().unwrap();
        let retained_store = Store::open(directory.path()).unwrap();
        assert_eq!(
            retained_store.load().unwrap().unwrap().phase,
            Phase::Restoring
        );
        expected_retained["phase"] = serde_json::to_value(Phase::Restoring).unwrap();
        let actual_retained: serde_json::Value =
            serde_json::from_slice(&fs::read(&retained_store.path).unwrap()).unwrap();
        assert_eq!(actual_retained, expected_retained);
        assert_sleep();
        assert_eq!(
            handle.close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Closed
        );
        assert!(!original_root.is_current());
        assert_pin_readiness(&descriptor, true);
        return;
    }

    let replacement = Arc::new(crate::host::state::HostLock::new(
        test_host_with_incarnation("second"),
    ));
    replacement.lock().unwrap().install_model(
        crate::host::model::Registry::at(&directory.path().join("replacement-model.sqlite3"))
            .unwrap(),
    );
    restore_upgrade_from(
        &replacement,
        Store::open(directory.path()).unwrap(),
        &empty_proc,
        Some(&holders),
    )
    .unwrap();
    assert!(
        Store::open(directory.path())
            .unwrap()
            .load()
            .unwrap()
            .is_none()
    );
    let descriptor = replacement
        .lock()
        .unwrap()
        .descriptor_with_lineage(0, source.id)
        .unwrap();
    assert_eq!(descriptor.upgrade_sources, vec![carried_source]);
    assert_eq!(descriptor.session.launch, source.launch);
    assert_sleep();
    let handle = replacement.lock().unwrap().terminals[&source.id]
        .handle
        .clone();
    assert!(!handle.is_completed());
    let original_exit = root_pin(&handle);
    assert_pin_readiness(&original_exit, false);
    assert!(original_root.is_current());
    assert_eq!(
        handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    assert!(!original_root.is_current());
    assert_pin_readiness(&original_exit, true);
}

#[test]
fn a_carried_terminal_whose_holder_is_gone_restarts_from_its_recipe() {
    use crate::upgrade::handoff::{Carried, Checkpoint, Phase, Store};
    let directory = tempfile::tempdir().unwrap();
    let empty_proc = directory.path().join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let old = test_host().proof().clone();
    let source = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: old.host_session_id.clone(),
            boot_id: old.boot_id.clone(),
            host_incarnation: old.host_incarnation.clone(),
        },
    };
    let mut checkpoint = Checkpoint::new(
        old,
        Vec::new(),
        vec![Carried {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: TerminalSpawnOptions::default(),
        }],
        Vec::new(),
    );
    checkpoint.phase = Phase::Ready;
    let store = Store::open(directory.path()).unwrap();
    store.save(&checkpoint).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(
        test_host_with_incarnation("second"),
    ));
    restore_upgrade_from(
        &host,
        store,
        &empty_proc,
        Some(&directory.path().join("holders")),
    )
    .unwrap();
    let descriptor = host
        .lock()
        .unwrap()
        .descriptor_with_lineage(0, source.id)
        .unwrap();
    assert_eq!(descriptor.upgrade_sources, vec![source]);
    let handle = host.lock().unwrap().terminals[&descriptor.session.id]
        .handle
        .clone();
    assert!(!handle.is_completed());
    assert_eq!(
        handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
}

/// Only a restarted computer, or a holder and program recorded as gone, show
/// that a terminal carried across a confirmed update ended. Startup then goes
/// on without it. Anything less keeps the checkpoint and says how to leave it.
/// Nothing is ever run again.
#[test]
fn a_carried_terminal_that_certainly_ended_does_not_stop_startup() {
    use crate::daemon::holder_registry::{Kind, Process, Record};
    use crate::upgrade::handoff::{AbandonedArchive, Carried, Checkpoint, Phase, Store};

    let live = Process::read(std::process::id() as i32).unwrap();
    let mut dead = live.clone();
    dead.start += 1;
    for (case, saved_boot, processes, ended) in [
        ("restarted", "earlier-boot", None, true),
        ("both gone", "test-boot", Some((&dead, &dead)), true),
        ("no record", "test-boot", None, false),
        ("program runs", "test-boot", Some((&dead, &live)), false),
        ("holder runs", "test-boot", Some((&live, &dead)), false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let empty_proc = directory.path().join("proc");
        fs::create_dir(&empty_proc).unwrap();
        let holders = directory.path().join("holders");
        crate::secure_file::prepare_private_directory(&holders).unwrap();
        let mut old = test_host().proof().clone();
        old.boot_id = BootId::new(saved_boot);
        let source = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: old.host_session_id.clone(),
                boot_id: old.boot_id.clone(),
                host_incarnation: old.host_incarnation.clone(),
            },
        };
        let id = source.id;
        if let Some((holder, root)) = processes {
            Record {
                version: 4,
                build: None,
                kind: Kind::Terminal,
                application: crate::instance::APPLICATION_ID.into(),
                boot: crate::daemon::read_boot_id().unwrap(),
                terminal: id,
                holder: holder.clone(),
                root: root.clone(),
            }
            .create(&holders)
            .unwrap();
        }
        let mut checkpoint = Checkpoint::new(
            old,
            Vec::new(),
            vec![Carried {
                source,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: TerminalSpawnOptions::default(),
            }],
            Vec::new(),
        );
        checkpoint.phase = Phase::Ready;
        checkpoint.preserve_carried = true;
        let store = Store::open(directory.path()).unwrap();
        store.save(&checkpoint).unwrap();
        let host = Arc::new(crate::host::state::HostLock::new(
            test_host_with_incarnation("second"),
        ));
        let restored = restore_upgrade_from(&host, store, &empty_proc, Some(&holders));
        assert!(host.lock().unwrap().terminals.is_empty(), "{case}");
        let store = Store::open(directory.path()).unwrap();
        let kept = store.load().unwrap();
        // What the next start saves conversation IDs from.
        let archived: Vec<_> = store
            .abandoned_checkpoints()
            .unwrap()
            .flat_map(|saved| match saved.unwrap() {
                AbandonedArchive::Read(checkpoint) => checkpoint.carried,
                undecodable => panic!("{case}: {undecodable:?}"),
            })
            .map(|carried| carried.source.id)
            .collect();
        if ended {
            assert_eq!(restored, Ok(Vec::new()), "{case}");
            assert!(kept.is_none(), "{case}");
            assert_eq!(archived, [id], "{case}: the evidence is kept");
        } else {
            let refusal = restored.unwrap_err();
            assert!(
                refusal.contains("cagents daemon abandon-upgrade --yes"),
                "{case}: {refusal}"
            );
            assert_eq!(kept.unwrap().phase, Phase::Ready, "{case}");
            assert!(archived.is_empty(), "{case}");
        }
    }
}

/// The processes of a terminal's session, one to a line, for a failure to name
/// what kept the terminal busy.
#[cfg(target_os = "linux")]
fn session_processes(session: i32) -> String {
    use crate::process::stat::{process_stat_fields, read_lossy};
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        // A process may end between any two of these reads.
        let Ok(stat) = fs::read(entry.path().join("stat")) else {
            continue;
        };
        let Some(fields) = process_stat_fields(&stat) else {
            continue;
        };
        let [state, parent, group, of] = fields.take(4).collect::<Vec<_>>()[..] else {
            continue;
        };
        if of != session.to_string() {
            continue;
        }
        let command = read_lossy(entry.path().join("cmdline")).unwrap_or_default();
        found.push(format!(
            "{} {state}, parent {parent}, group {group}: {}",
            entry.file_name().to_string_lossy(),
            command.replace('\0', " ").trim_end()
        ));
    }
    found.join("\n")
}

#[test]
pub(super) fn restored_shell_links_exact_old_source_and_does_not_replay_consumed_checkpoint() {
    if !upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::upgrade::handoff::{Checkpoint, Phase, Store, Terminal};
    let directory = tempfile::tempdir().unwrap();
    let empty_proc = directory.path().join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let old = test_host().proof().clone();
    let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    let source = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: Some(directory.path().join("shell.log")),
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: old.host_session_id.clone(),
            boot_id: old.boot_id.clone(),
            host_incarnation: old.host_incarnation.clone(),
        },
    };
    let mut checkpoint = Checkpoint::new(
        old,
        vec![Terminal {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            recipe,
            options: TerminalSpawnOptions::default(),
        }],
        Vec::new(),
        Vec::new(),
    );
    checkpoint.phase = Phase::Ready;
    let store = Store::open(directory.path()).unwrap();
    store.save(&checkpoint).unwrap();
    let replacement = test_host_with_incarnation("replacement-incarnation");
    let expected = (*replacement.proof).clone();
    let host = Arc::new(HostLock::new(replacement));
    restore_upgrade_from(&host, store, &empty_proc, None).unwrap();
    let descriptor = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .descriptor_with_lineage(0, source.id)
        .unwrap();
    assert_eq!(descriptor.upgrade_sources, vec![source.clone()]);
    assert_eq!(descriptor.session.continuity.live_proof(), Some(expected));
    assert_eq!(descriptor.session.transcript_path, source.transcript_path);
    let restored = host.lock().unwrap().terminals[&source.id].handle.clone();
    restore_upgrade_from(
        &host,
        Store::open(directory.path()).unwrap(),
        &empty_proc,
        None,
    )
    .unwrap();
    // Restore enqueues startup visibility controls; a descriptor and an
    // empty checkpoint read do not acknowledge their worker-side completion.
    // This existing synchronous observation follows them on the same FIFO.
    restored.observe_agent().unwrap();
    {
        let state = host.lock().unwrap();
        assert_eq!(state.terminals.len(), 1);
        assert!(state.terminals[&source.id].handle.same_worker(&restored));
    }
    #[cfg(target_os = "macos")]
    {
        // Darwin can restore the checkpoint's authorized recipe. Repeating
        // automatic shell retirement requires the mapped executable proof
        // that the Linux implementation obtains from /proc/PID/exe.
        assert_eq!(
            restored.close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Closed
        );
    }
    #[cfg(target_os = "linux")]
    {
        // A separate idle probe can resume the shell before host preparation
        // observes it again. Retry only this exact fixture's active-shell
        // refusal; success keeps the actual preparation snapshot frozen.
        let expected_active = upgrade_error(upgrade_blockers_message(
            &[describe_upgrade_blocker(&descriptor.session)],
            false,
        ));
        let prepare_started = Instant::now();
        let mut prepare_attempts = 0;
        loop {
            assert!(
                // This waits on the passwd shell's own startup in a fresh HOME.
                prepare_started.elapsed() < Duration::from_secs(60),
                "restored shell never became eligible after {prepare_attempts} preparation attempts; its session runs:\n{}",
                session_processes(restored.holder_identity().unwrap().root.pid)
            );
            prepare_attempts += 1;
            let capability = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                assert_eq!(state.terminals.len(), 1);
                assert!(state.chats.is_empty());
                assert!(state.terminals[&source.id].handle.same_worker(&restored));
                state.shutdown_preflight(Instant::now()).unwrap().capability
            };
            match prepare_upgrade_with(&host, capability, || Store::open(directory.path())) {
                Ok(counts) => {
                    assert_eq!(counts, (1, 0));
                    break;
                }
                Err(error) if error == expected_active => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!(
                    "unexpected restored-shell preparation failure after {prepare_attempts} attempts: {error:?}"
                ),
            }
        }
        finish_upgrade(&host).unwrap();
        let store = Store::open(directory.path()).unwrap();
        let second = store.load().unwrap().unwrap();
        let mut forged = second.clone();
        forged.terminals[0].previous_sources[0].id = TerminalId::new();
        assert!(forged.validate().is_err());
        let mut forged = second.clone();
        forged.terminals[0].previous_sources[0]
            .launch
            .environment
            .insert("UNRELATED".into(), "1".into());
        assert!(forged.validate().is_err());
        let mut forged = second.clone();
        forged.terminals[0].previous_sources[0].continuity =
            second.terminals[0].source.continuity.clone();
        assert!(forged.validate().is_err());
        let third = test_host_with_incarnation("third-incarnation");
        let host = Arc::new(HostLock::new(third));
        restore_upgrade_from(&host, store, &empty_proc, None).unwrap();
        let third = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .descriptor_with_lineage(0, source.id)
            .unwrap();
        assert_eq!(
            third.upgrade_sources,
            vec![source.clone(), second.terminals[0].source.clone()]
        );
        assert_ne!(
            third.session.continuity.live_proof(),
            descriptor.session.continuity.live_proof()
        );
        let handle = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(state.terminals.len(), 1);
            state.terminals[&source.id].handle.clone()
        };
        assert_eq!(
            handle.close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Closed
        );
    }
}

#[test]
fn hidden_output_is_per_subscriber_and_rearms_without_revealing() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::path::PathBuf::from("/tmp"),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let handle = TerminalHandle::spawn(
        session.clone(),
        TerminalConfig {
            initially_visible: false,
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    let (first, second) = {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        let deliveries = (state.register_client(1), state.register_client(2));
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session, handle.clone(), false)
            .unwrap();
        state.attach(2, id).unwrap();
        state
            .set_visibility(2, id, TerminalVisibility::Visible)
            .unwrap();
        deliveries
    };
    let weak = Arc::downgrade(&shared);
    broadcast_output(&weak, id, 1);
    broadcast_output(&weak, id, 2);
    {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        state
            .set_visibility(1, id, TerminalVisibility::Hibernated)
            .unwrap();
    }
    broadcast_output(&weak, id, 3); // Hibernation is not a new hidden epoch.
    {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        state.acknowledge_output(1, id, 1).unwrap();
        assert_eq!(
            state.presentation.lock().subscriptions.by_client[&1][&id],
            TerminalVisibility::Hibernated
        );
        state
            .set_visibility(2, id, TerminalVisibility::Hidden)
            .unwrap();
    }
    broadcast_output(&weak, TerminalId::new(), 4); // A stale identity has no subscribers.
    broadcast_output(&weak, id, 4);
    broadcast_output(&weak, id, 5);
    {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        // A late acknowledgement from an earlier scope cannot erase a newer one.
        state.acknowledge_output(1, id, 0).unwrap();
        state.acknowledge_output(1, id, 1).unwrap();
    }
    broadcast_output(&weak, id, 6);
    for (delivery, expected) in [(first, vec![0, 1]), (second, vec![0])] {
        delivery.close_after_drain();
        let mut epochs = Vec::new();
        while let Some(envelope) = delivery.pop() {
            if let ServerMessage::TerminalObserved { terminal_id, epoch } = envelope.into_message()
            {
                assert_eq!(terminal_id, id);
                epochs.push(epoch);
            }
        }
        assert_eq!(epochs, expected);
    }
    handle.shutdown().unwrap();
}

#[test]
fn disconnected_ui_reattaches_the_same_shell_without_relaunching() {
    let directory = tempfile::tempdir().unwrap();
    let starts = directory.path().join("starts");
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "printf '%s\\n' \"$$\" >> \"$1\"; while IFS= read -r line; do printf '\\033]2;reply:%s:%s\\007' \"$$\" \"$line\"; done".into(),
            "continuity-test".into(),
            starts.to_str().unwrap().into(),
        ],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let mut host = test_host();
    host.register_client(1);
    host.reserve_spawn(id).unwrap();
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let events = handle.events();
    host.finish_spawn(1, session, handle.clone(), false)
        .unwrap();
    let reply = |value: &str| {
        handle.input(format!("{value}\n").into_bytes()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if let TerminalEvent::TitleChanged(title) = event
                && title.ends_with(&format!(":{value}"))
            {
                break title;
            }
        }
    };
    let before = reply("before");
    let proof = host
        .descriptor(1, id)
        .unwrap()
        .session
        .continuity
        .live_proof()
        .unwrap();
    drop(host.unregister_client(1));
    host.register_client(2);
    let inventory = host.list(2);
    assert_eq!(
        inventory
            .iter()
            .map(|terminal| terminal.session.id)
            .collect::<Vec<_>>(),
        [id]
    );
    let reattached = host.attach(2, id).unwrap();
    assert!(reattached.session.continuity.can_resume_live(&proof));
    assert!(
        host.reserve_spawn(id).is_err(),
        "reopening cannot duplicate a live terminal"
    );
    let after = reply("after");
    assert_eq!(
        before.trim_end_matches(":before"),
        after.trim_end_matches(":after")
    );
    let pids = fs::read_to_string(starts).unwrap();
    assert_eq!(
        pids.lines().count(),
        1,
        "the launch recipe ran exactly once"
    );
    assert_eq!(before, format!("reply:{}:before", pids.trim()));
    handle.shutdown().unwrap();
}

#[test]
fn redraw_delivery_excludes_hidden_and_hibernated_subscribers() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let terminal_id = TerminalId::new();
    let stream = crate::terminal::RenderStreamFixture::new(|_| {});
    let deliveries = {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        let deliveries = [
            TerminalVisibility::Visible,
            TerminalVisibility::Hidden,
            TerminalVisibility::Hibernated,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, visibility)| {
            let client_id = index as u64 + 1;
            let delivery = state.register_client(client_id);
            state
                .presentation
                .lock()
                .subscriptions
                .attach(client_id, terminal_id, visibility);
            delivery
        })
        .collect::<Vec<_>>();
        state.reserve_spawn(terminal_id).unwrap();
        state
            .finish_spawn(
                1,
                redraw_identity_tests::session(terminal_id),
                stream.handle.clone(),
                true,
            )
            .unwrap();
        deliveries
    };

    broadcast_redraw(&Arc::downgrade(&shared), terminal_id, 7, &stream.handle);
    for delivery in &deliveries {
        delivery.close_after_drain();
    }
    // The spawning client first learns which worker it started.
    assert!(matches!(
        deliveries[0].pop().unwrap().into_message(),
        ServerMessage::TerminalWorker { terminal_id: id, instance }
            if id == terminal_id && instance == stream.handle.execution_instance()
    ));
    assert!(matches!(
        deliveries[0].pop().unwrap().into_message(),
        ServerMessage::Snapshot { snapshot, .. } if snapshot.generation == 7
    ));
    assert!(deliveries[0].pop().is_none());
    assert!(deliveries[1].pop().is_none());
    assert!(deliveries[2].pop().is_none());
}

/// A visible subscriber whose delta base the daemon already recorded must
/// receive the repaint itself. Sending `Redraw` made the client request the
/// very base the daemon had just diffed against, which cost a socket round
/// trip on every frame.
#[test]
fn a_recorded_base_turns_a_redraw_edge_into_a_pushed_repaint() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let (delivery, handle, base) = {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        let delivery = state.register_client(1);
        state.reserve_spawn(id).unwrap();
        let handle = TerminalHandle::spawn(
            session.clone(),
            TerminalConfig {
                initially_visible: true,
                ..TerminalConfig::default()
            },
            |_| {},
        )
        .unwrap();
        state
            .finish_spawn(1, session, handle.clone(), true)
            .unwrap();
        // Stand in for the request path that delivered this capture.
        let base = handle.snapshot();
        state
            .presentation
            .lock()
            .subscriptions
            .record_sent(1, id, Arc::clone(&base), true);
        // ... which the client has drawn and acknowledged.
        state.presentation_observed(1, id, base.generation);
        state
            .presentation
            .lock()
            .subscriptions
            .viewports
            .get_mut(&(1, id))
            .unwrap()
            .acknowledged = base.generation;
        (delivery, handle, base)
    };
    // The shell's prompt repaints it, however long a busy host takes to
    // start the shell.
    crate::test_timing::eventually("the terminal's repaint", || {
        // The worker withholds the next capture until the presented
        // generation is acknowledged; the UI does this after drawing.
        let generation = handle.generation();
        if generation > base.generation {
            return true;
        }
        handle.acknowledge_redraw(generation);
        false
    });

    broadcast_redraw(&Arc::downgrade(&shared), id, handle.generation(), &handle);
    delivery.close_after_drain();
    let mut pushed = None;
    while let Some(message) = delivery.pop() {
        if let ServerMessage::Snapshot {
            terminal_id,
            snapshot,
        } = message.into_message()
            && terminal_id == id
        {
            pushed = Some(snapshot);
        }
    }
    let pushed = pushed.expect("the redraw edge did not carry the repaint");
    assert!(pushed.generation > base.generation);
    // Whatever encoding was chosen must resolve against the recorded base,
    // or the saved round trip would cost a full repaint instead.
    cagents_terminal_client::apply_snapshot(pushed, Some(&base)).unwrap();
    handle.shutdown().unwrap();
}

fn empty_stop() -> ShutdownOperation {
    ShutdownOperation::Stop {
        require_empty: true,
        expected_generation: None,
    }
}

/// A plain `cagents daemon stop` that native work refuses must say what it
/// actually wants — a confirmed stop — instead of reporting the
/// `require_empty` demand the caller never made.
#[test]
fn a_stop_refused_for_native_work_names_confirmation_unless_emptiness_was_demanded() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    for (require_empty, expected) in [
        (
            false,
            ShutdownOutcome::ConfirmationRequired { current_count: 1 },
        ),
        (true, ShutdownOutcome::EmptyRequired { current_count: 1 }),
    ] {
        let mut state = test_host();
        let id = TerminalId::new();
        state.chat_spawning.insert(
            id,
            crate::chat::Session {
                id,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: recipe.clone(),
                    session_id: None,
                    draft_model: None,
                },
                native_continuity: Default::default(),
                owned_codex_listener: None,
                proof: Some(state.proof().clone()),
                terminal: None,
            },
        );
        assert_eq!(
            state.shutdown(
                ShutdownOperation::Stop {
                    require_empty,
                    expected_generation: None,
                },
                Instant::now()
            ),
            expected
        );
        assert!(!state.shutting_down());
    }
}

/// A page being opened to read takes no chat slot, but stopping or updating
/// the daemon would still cut it off.
#[test]
fn an_opening_reader_holds_back_a_stop_and_an_update() {
    use crate::update::impact::Policy;

    let mut state = test_host();
    let reader = crate::chat::fresh_session(
        crate::agent::Provider::Claude,
        TerminalId::new(),
        "/var/tmp".into(),
        &crate::account::Account::system(crate::agent::Provider::Claude),
    )
    .unwrap();
    state.chat_spawning.hold(
        reader.id,
        reader.clone(),
        crate::host::chat::capacity::Holder::Reader,
    );
    assert_eq!(
        state.shutdown(
            ShutdownOperation::Stop {
                require_empty: false,
                expected_generation: None,
            },
            Instant::now()
        ),
        ShutdownOutcome::ConfirmationRequired { current_count: 1 }
    );
    assert_eq!(
        state.shutdown(empty_stop(), Instant::now()),
        ShutdownOutcome::EmptyRequired { current_count: 1 }
    );
    assert!(!state.shutting_down());

    let waits = |impact: &crate::update::impact::DaemonImpact| {
        impact
            .blockers
            .iter()
            .any(|blocker| blocker.contains("starting sessions"))
    };
    let impact = state.upgrade_impact(Policy::WhenIdle).unwrap();
    assert!(waits(&impact), "{impact:?}");
    // Still open when the update commits, the page holds that back too.
    let refused = state
        .validate_upgrade_capability(&impact.capability, Instant::now())
        .unwrap_err();
    assert!(refused.contains("still starting"), "{refused}");

    state.chat_spawning.remove(&reader.id);
    let impact = state.upgrade_impact(Policy::WhenIdle).unwrap();
    assert!(!waits(&impact), "{impact:?}");
}

#[test]
fn completed_terminal_history_routes_queries_after_the_event_forwarder_finishes() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let (first, second) = {
        let mut state = shared.lock().unwrap();
        (state.register_client(1), state.register_client(2))
    };
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "printf 'retained hit\\r\\n'; exit 0".into()],
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    spawn_terminal(&shared, 1, session, TerminalSpawnOptions::default()).unwrap();
    let handle = {
        let mut state = shared.lock().unwrap();
        state.attach(2, id).unwrap();
        state.terminals[&id].handle.clone()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed()
        || !shared.lock().unwrap().terminals[&id]
            .events
            .iter()
            .any(|(_, event)| matches!(event, WireTerminalEvent::Completed { .. }))
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    {
        let mut state = shared.lock().unwrap();
        assert!(state.surface_handle(1, id).is_err());
        assert!(state.history_handle(1, id).is_ok());
        assert!(state.history_handle(3, id).is_err());
        state
            .set_visibility(1, id, TerminalVisibility::Hidden)
            .unwrap();
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
    }
    handle.search_for(Some(2), 9, "hit".into(), true).unwrap();
    crate::terminal::flush_archived_notices();
    for (delivery, expected) in [(first, 0), (second, 1)] {
        delivery.close_after_drain();
        let mut results = 0;
        while let Some(envelope) = delivery.pop() {
            if let ServerMessage::Event {
                event:
                    WireTerminalEvent::SearchResults {
                        request: 9,
                        matches,
                        ..
                    },
                ..
            } = envelope.into_message()
            {
                assert_eq!(matches.len(), 1);
                results += 1;
            }
        }
        assert_eq!(results, expected);
    }
    assert!(
        !shared
            .lock()
            .unwrap()
            .replay_events(id, 0)
            .unwrap()
            .iter()
            .any(|event| matches!(event.1, WireTerminalEvent::SearchResults { .. }))
    );
    handle.shutdown().unwrap();
}

#[test]
fn search_results_reach_only_the_requesting_window_and_neither_they_nor_copies_are_replayed() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        recovery_origin: None,
        predecessor: None,
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let (first, second) = {
        let mut state = shared.lock().unwrap();
        let deliveries = (state.register_client(1), state.register_client(2));
        state
            .finish_spawn(1, session, handle.clone(), false)
            .unwrap();
        state.attach(2, id).unwrap();
        deliveries
    };
    record_event(
        &Arc::downgrade(&shared),
        id,
        TerminalEvent::SearchResults {
            owner: Some(1),
            request: 1,
            query: "hit".into(),
            matches: Vec::new(),
            truncated: false,
        },
    );
    record_event(
        &Arc::downgrade(&shared),
        id,
        TerminalEvent::ClipboardWrite {
            clipboard: crate::terminal::ProgramClipboard::Standard,
            text: "copied once".into(),
        },
    );
    assert!(
        shared
            .lock()
            .unwrap()
            .replay_events(id, 0)
            .unwrap()
            .is_empty()
    );
    for (delivery, expected) in [(first, 1), (second, 0)] {
        delivery.close_after_drain();
        let mut count = 0;
        while let Some(envelope) = delivery.pop() {
            if matches!(
                envelope.into_message(),
                ServerMessage::Event {
                    event: WireTerminalEvent::SearchResults { request: 1, .. },
                    ..
                }
            ) {
                count += 1;
            }
        }
        assert_eq!(count, expected);
    }
    handle.shutdown().unwrap();
}

#[test]
fn the_phone_hears_a_terminal_agent_renamed_by_its_title_but_not_each_spinner_frame() {
    use crate::terminal_ipc::MobileWatch;
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let id = TerminalId::new();
    let stream = crate::terminal::RenderStreamFixture::new(|_| {});
    {
        let mut state = shared.lock().unwrap();
        state.register_client(1);
        state.reserve_spawn(id).unwrap();
        let recipe = crate::model::LaunchRecipe::shell("/repo/journal".into()).unwrap();
        state
            .finish_spawn(
                1,
                crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe, None).session,
                stream.handle.clone(),
                false,
            )
            .unwrap();
        state.register_client(2);
        state.watch_mobile(2, MobileWatch::Sessions).unwrap();
    }
    let weak = Arc::downgrade(&shared);
    // Whether the phone was told the session list changed since last asked.
    let told = || {
        let told = shared.watchers().mobile_pending(2);
        shared
            .watchers()
            .mobile_snapshot_started(2, MobileWatch::Sessions);
        told
    };
    let title = |title: &str| {
        record_event(&weak, id, TerminalEvent::TitleChanged(title.into()));
        told()
    };

    // fish titles the command it starts, before the agent sets a title.
    assert!(!title("claude ~/repo/journal"));
    record_event(
        &weak,
        id,
        TerminalEvent::AgentActivityChanged(Some(crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Working,
        ))),
    );
    assert!(told());
    assert!(!title("✳ Claude Code"), "the default title names nothing");
    assert!(title("⠂ Offline-mode cleanup"));
    assert!(!title("⠐ Offline-mode cleanup"));
    assert!(!title("✳ Offline-mode cleanup"));
    assert!(title("✳ Offline-mode sync"));
}

#[test]
fn terminal_descriptor_retains_only_native_display_title_after_event_eviction() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let id = TerminalId::new();
    let session = TerminalSession {
        id,
        recovery_origin: None,
        predecessor: None,
        owned_codex_listener: None,
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    shared
        .lock()
        .unwrap()
        .finish_spawn(1, session, handle.clone(), false)
        .unwrap();
    let weak = Arc::downgrade(&shared);
    let observations = (|| -> Result<_, ProtocolError> {
        let initial = shared.lock().unwrap().descriptor(1, id)?.title;
        record_event(
            &weak,
            id,
            TerminalEvent::ConversationTitleChanged("Provider conversation".into()),
        );
        let provider_only = shared.lock().unwrap().descriptor(1, id)?.title;
        record_event_from(
            &weak,
            id,
            TerminalEvent::TitleChanged("界".repeat(300)),
            Some(&handle),
        );
        for _ in 0..EVENT_REPLAY_CAPACITY {
            record_event(&weak, id, TerminalEvent::Bell);
        }
        let (retained, evicted) = {
            let state = shared.lock().unwrap();
            (
                state
                    .list(1)
                    .into_iter()
                    .find(|row| row.session.id == id)
                    .unwrap()
                    .title,
                state
                    .replay_events(id, 0)?
                    .iter()
                    .all(|(_, event)| !matches!(event, WireTerminalEvent::TitleChanged { .. })),
            )
        };
        record_event_from(
            &weak,
            id,
            TerminalEvent::TitleChanged(String::new()),
            Some(&handle),
        );
        let cleared = shared.lock().unwrap().descriptor(1, id)?.title;
        Ok((initial, provider_only, retained, evicted, cleared))
    })();
    handle.shutdown().unwrap();
    let (initial, provider_only, retained, evicted, cleared) = observations.unwrap();
    assert_eq!(initial, None);
    assert_eq!(
        provider_only, None,
        "provider conversation titles are a different observation"
    );
    assert_eq!(retained, Some("界".repeat(256)));
    assert!(evicted, "the title must survive actual transition eviction");
    assert_eq!(cleared, Some(String::new()));
}

#[test]
fn terminal_descriptor_title_comes_from_an_actual_pty_osc_event() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "printf '\\033]2;Native terminal title\\007'; exec /bin/cat".into(),
        ],
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let id = TerminalId::new();
    let session = TerminalSession {
        id,
        recovery_origin: None,
        predecessor: None,
        owned_codex_listener: None,
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let (_, handle) = spawn_terminal_view_owned(
        &shared,
        1,
        session,
        TerminalSpawnOptions::default(),
        None,
        false,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let observation = (|| -> Result<_, String> {
        loop {
            let title = shared
                .lock()
                .unwrap()
                .descriptor(1, id)
                .map_err(|error| error.message)?
                .title;
            if title.as_deref() == Some("Native terminal title") {
                return Ok(title);
            }
            if Instant::now() >= deadline {
                return Err("production event observer did not publish the PTY title".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    handle.shutdown().unwrap();
    assert_eq!(observation.unwrap(), Some("Native terminal title".into()));
}

#[test]
fn stable_conversation_title_survives_replay_eviction_without_duplicate_edges() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        recovery_origin: None,
        predecessor: None,
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    shared
        .lock()
        .unwrap()
        .finish_spawn(1, session, handle.clone(), false)
        .unwrap();
    let weak = Arc::downgrade(&shared);
    record_event(
        &weak,
        id,
        TerminalEvent::ConversationTitleChanged("Stable title".into()),
    );
    assert_eq!(
        shared.lock().unwrap().replay_events(id, 0).unwrap().len(),
        1
    );
    for _ in 0..EVENT_REPLAY_CAPACITY {
        record_event(&weak, id, TerminalEvent::Bell);
    }
    let replay = shared.lock().unwrap().replay_events(id, 0).unwrap();
    assert_eq!(replay.len(), EVENT_REPLAY_CAPACITY + 1);
    assert!(
        matches!(&replay[0], (1, WireTerminalEvent::ConversationTitleChanged { title }) if title == "Stable title")
    );
    assert_eq!(
        shared.lock().unwrap().replay_events(id, 1).unwrap().len(),
        EVENT_REPLAY_CAPACITY
    );
    record_event(
        &weak,
        id,
        TerminalEvent::ConversationTitleChanged("Renamed".into()),
    );
    let replay = shared.lock().unwrap().replay_events(id, 0).unwrap();
    assert_eq!(
        replay
            .iter()
            .filter(|(_, event)| matches!(
                event,
                WireTerminalEvent::ConversationTitleChanged { .. }
            ))
            .count(),
        1
    );
    let _ = handle.shutdown();
}

#[test]
fn leader_exit_preserves_consumption_credit_but_not_process_authority() {
    let shared = Arc::new(crate::host::state::HostLock::new(test_host()));
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::path::PathBuf::from("/tmp"),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = session.id;
    let handle = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session, handle.clone(), false)
            .unwrap();
    }
    // The shell-exit event can precede PTY EOF while a descendant owns it.
    record_event(
        &Arc::downgrade(&shared),
        id,
        TerminalEvent::Exited {
            exit_code: 0,
            signal: None,
            intentional: false,
        },
    );
    let capability = {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
        let generation = handle.generation();
        assert!(state.redraw_ack_handle(1, id, generation).is_ok());
        assert!(state.focus_handle(1, id).unwrap().is_some());
        assert!(
            state.surface_handle(1, id).is_ok(),
            "a descendant's live PTY retains input and scrolling"
        );
        assert!(
            state
                .descriptor(1, id)
                .unwrap()
                .session
                .continuity
                .live_proof()
                .is_some()
        );
        assert_eq!(
            state.focus_handle(2, id).err().unwrap().code,
            ProtocolErrorCode::PermissionDenied
        );
        assert_eq!(
            state.handle(1, id).err().unwrap().code,
            ProtocolErrorCode::TerminalUnavailable
        );
        assert_eq!(
            state
                .redraw_ack_handle(2, id, generation)
                .err()
                .unwrap()
                .code,
            ProtocolErrorCode::PermissionDenied
        );
        assert_eq!(
            state.redraw_ack_handle(1, id, u64::MAX).err().unwrap().code,
            ProtocolErrorCode::InvalidRequest
        );
        assert_eq!(
            state.shutdown(empty_stop(), Instant::now()),
            ShutdownOutcome::EmptyRequired { current_count: 1 }
        );
        state.shutdown_preflight(Instant::now()).unwrap().capability
    };
    handle.shutdown().unwrap();
    let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
    state
        .set_visibility(1, id, TerminalVisibility::Hidden)
        .unwrap();
    state
        .set_visibility(1, id, TerminalVisibility::Visible)
        .unwrap();
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, Instant::now()),
        ShutdownOutcome::InventoryChanged { current_count: 0 }
    );
    assert_eq!(
        state.terminals.len(),
        1,
        "completed descriptors remain available as history"
    );
    assert_eq!(
        state.shutdown(empty_stop(), Instant::now()),
        ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            termination_requested: true
        }
    );
}

#[test]
fn established_terminals_require_confirmation_and_pending_finish_is_rejected() {
    let now = Instant::now();
    let mut state = test_host();
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::path::PathBuf::from("/tmp"),
        environment: BTreeMap::new(),
    };
    let mut handles = Vec::new();
    for count in 1..=3 {
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
        };
        state.reserve_spawn(session.id).unwrap();
        let handle =
            TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
        handles.push(handle.clone());
        state.finish_spawn(1, session, handle, false).unwrap();
        assert_eq!(
            state.shutdown(empty_stop(), now),
            ShutdownOutcome::EmptyRequired {
                current_count: count
            }
        );
    }
    let pending = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    state.reserve_spawn(pending.id).unwrap();
    let capability = state.shutdown_preflight(now).unwrap().capability;
    assert_eq!(capability.live_terminals, 4);
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, now),
        ShutdownOutcome::Accepted {
            live_terminals_before: 4,
            termination_requested: true
        }
    );
    let pending_handle =
        TerminalHandle::spawn(pending.clone(), TerminalConfig::default(), |_| {}).unwrap();
    assert!(
        state
            .finish_spawn(1, pending, pending_handle.clone(), false)
            .is_err()
    );
    assert_eq!(state.terminals.len(), 3);
    pending_handle.shutdown().unwrap();
    for handle in handles {
        handle.shutdown().unwrap();
    }
}

#[test]
fn shutdown_reaches_existing_readers_even_if_recovery_reopens_before_their_first_poll() {
    let mut state = test_host();
    let original = state.watch_shutdown().unwrap();
    state.request_shutdown();
    assert_eq!(
        state.watch_shutdown().unwrap_err().code,
        ProtocolErrorCode::DaemonShutdownCommitted
    );
    state.retain_startup_recovery("pending recovery".into());
    assert!(original.has_changed().unwrap());
    assert!(!state.watch_shutdown().unwrap().has_changed().unwrap());
}

#[test]
fn shutdown_reservations_and_spawn_fence_are_atomic() {
    let now = Instant::now();
    let mut empty = test_host();
    assert_eq!(
        empty.shutdown(empty_stop(), now),
        ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            termination_requested: true
        }
    );
    assert!(empty.reserve_spawn(TerminalId::new()).is_err());
    assert_eq!(
        empty.shutdown(empty_stop(), now),
        ShutdownOutcome::AlreadyShuttingDown
    );
    for count in [1, 7] {
        let mut state = test_host();
        for _ in 0..count {
            state.reserve_spawn(TerminalId::new()).unwrap();
        }
        assert_eq!(
            state.shutdown(empty_stop(), now),
            ShutdownOutcome::EmptyRequired {
                current_count: count
            }
        );
        assert!(!state.shutting_down());
    }
}

#[test]
fn background_task_replacement_invalidates_stop_and_update_consent() {
    use crate::{
        agent::Provider,
        chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec},
        chat::{self, Command, Event, ToolStatus},
        model::LaunchRecipe,
        update::impact::{Disposition, Policy},
    };
    const CONVERSATION: &str = "12345678-1234-4234-8234-123456789abc";
    struct BackgroundAdapter;
    impl BackgroundAdapter {
        fn task(id: &str, status: ToolStatus) -> Event {
            Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: id.into(),
                // The Claude adapter resolves `kind` to the label a person
                // reads: the agent's name, else its task, else its type.
                kind: id.into(),
                description: id.into(),
                status: Some(status),
                background: Some(true),
            }
        }
    }
    impl Adapter for BackgroundAdapter {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                writes: vec![serde_json::json!({})],
                events: vec![
                    Event::Session {
                        id: CONVERSATION.into(),
                        title: None,
                    },
                    Event::Ready(true),
                    // As Claude's: its interrupt takes background tasks,
                    // and it stops each one on its own.
                    Event::Capabilities(chat::Capabilities {
                        interrupt_stops_background: true,
                        stop_subagent: true,
                        ..Default::default()
                    }),
                    Self::task("first", ToolStatus::Running),
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let events = match command {
                Command::Compact => vec![
                    Self::task("first", ToolStatus::Succeeded),
                    Self::task("replacement", ToolStatus::Running),
                ],
                Command::Interrupt => vec![Self::task("replacement", ToolStatus::Stopped)],
                _ => vec![],
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Session {
                    id: CONVERSATION.into(),
                    title: None,
                }],
                ..Default::default()
            })
        }
    }
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    let config = directory.path().join("claude-config");
    let project: String = directory
        .path()
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = config
        .join("projects")
        .join(project)
        .join(format!("{CONVERSATION}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(transcript, "").unwrap();
    let selected = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".into(),
        config.to_string_lossy().into_owned(),
    )]);
    let mut environment =
        crate::model::agent_recovery::fresh_native_environment(Provider::Claude, false);
    environment.extend(selected.clone());
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment,
    };
    let mut adapter = BackgroundAdapter;
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle =
        chat::runtime::Handle::start(spec, Box::new(adapter), initial, store, None, |_| {})
            .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.confirmed_session_id().as_deref() != Some(CONVERSATION) {
        assert!(
            Instant::now() < deadline,
            "provider identity was not confirmed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        chat::runtime::UpdateReadiness::Busy
    );
    let host = Arc::new(HostLock::new(test_host()));
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let session = chat::Session {
        id: TerminalId::new(),
        native_continuity: Default::default(),
        owned_codex_listener: None,
        terminal: None,
        proof: Some(state.proof().clone()),
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: Some(CONVERSATION.into()),
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: "claude".into(),
                arguments: vec!["--resume".into(), CONVERSATION.into()],
                working_directory: directory.path().into(),
                environment: selected,
            },
            draft_model: None,
        },
    };
    state.chats.insert(session.id, {
        let __exec_instance = uuid::Uuid::new_v4();
        let __session = session;
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        super::super::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let waiting = state.upgrade_impact(Policy::WhenIdle).unwrap();
    assert_eq!(
        waiting.sessions[0].disposition,
        Disposition::WaitsForIdle,
        "{}",
        waiting.sessions[0].reason
    );
    assert!(waiting.sessions[0].interrupted_subagents.is_empty());
    let interrupt = state.upgrade_impact(Policy::Interrupt).unwrap();
    assert_eq!(interrupt.sessions[0].disposition, Disposition::Interrupted);
    assert_eq!(interrupt.sessions[0].interrupted_subagents, ["first"]);
    assert!(
        interrupt.sessions[0].reason.as_str().starts_with(
            "The update will stop 1 running background subagent (\u{201c}first\u{201d})"
        ),
        "only a turn under way is called the active turn: {}",
        interrupt.sessions[0].reason
    );
    assert!(
        waiting.sessions[0]
            .reason
            .as_str()
            .contains("Background subagent \u{201c}first\u{201d} is still running"),
        "{}",
        waiting.sessions[0].reason
    );
    let now = Instant::now();
    // Another session opening or closing elsewhere is not a change to this
    // conversation's owner, so it cannot revoke a review of it.
    state.inventory_generation += 1;
    let elsewhere = state.upgrade_impact(Policy::Interrupt).unwrap();
    assert_eq!(
        elsewhere.sessions[0].identity,
        interrupt.sessions[0].identity
    );
    assert!(interrupt.preserves_consent(&elsewhere));
    // A busy lead holds its team's messages queued unsent until its turn
    // ends. They are durable and the successor's courier delivers them, so
    // they hold nothing: interruption updates now, and an idle wait waits
    // only for the turn, not for deliveries that start another one.
    {
        use crate::agent_execution::{
            Destination, HostedSession, Origin, Spec, Submit, Surface, Target, Update,
        };
        let hosted = HostedSession::Chat(state.chats[&interrupt.sessions[0].id].session());
        // The registry is written outside the host, as the daemon does.
        drop(state);
        let mut registry =
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repository = directory.path().to_owned();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let submit = |destination, key: &str| Submit {
            name: None,
            destination,
            prompt: "fixture".into(),
            idempotency_key: key.into(),
        };
        let lead = registry
            .submit_agent(
                &Origin::User,
                &submit(
                    Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: repository.clone(),
                            directory: repository,
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    "lead",
                ),
                1,
            )
            .unwrap();
        registry
            .reserve_agent_launch(lead.agent.id, &hosted)
            .unwrap();
        registry.bind_agent(lead.agent.id, None, hosted).unwrap();
        registry
            .update_agent_run(
                lead.run.id,
                lead.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        let message = registry
            .submit_agent(
                &Origin::User,
                &submit(Destination::Existing(lead.agent.id), "from-a-child"),
                3,
            )
            .unwrap();
        assert!(registry.agent_run_is_queued(message.run.id).unwrap());
        host.lock().unwrap().install_model(registry);
    }
    for (policy, disposition) in [
        (Policy::Interrupt, Disposition::Interrupted),
        (Policy::WhenIdle, Disposition::WaitsForIdle),
    ] {
        let impact = update::inspect(&host, policy, false).unwrap();
        // This runs in this machine's own runtime and data directories, where
        // only a service stop may be able to install an update.
        assert!(
            impact.blockers.iter().all(|blocker| [
                crate::update::impact::UNRESOLVED_CHECKPOINT,
                crate::update::impact::PRESERVATION_UNAVAILABLE,
            ]
            .contains(&blocker.as_str())),
            "{:?}",
            impact.blockers
        );
        assert_eq!(impact.sessions[0].disposition, disposition);
        assert_eq!(
            impact.sessions[0].reason,
            crate::update::impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: crate::update::impact::QueuedPrompts::ContinuesWithQueue
            }
        );
        if policy == Policy::Interrupt {
            let row = &impact.sessions[0];
            let generation = impact.capability.inventory_generation;
            let scoped = update::inspect_interruption(&host, row.id, generation)
                .unwrap()
                .expect("an unchanged inventory can check the exact conversation");
            assert_eq!(scoped.paired_input_pending, row.paired_input_pending);
            assert_eq!(&scoped.session, row);
            assert!(
                update::inspect_interruption(&host, row.id, generation - 1)
                    .unwrap()
                    .is_none()
            );
        }
        let reason = impact.sessions[0].review().reason;
        assert!(
            reason.contains("stops this agent’s current turn"),
            "{reason}"
        );
        assert!(
            reason.contains(
                "after the update it carries on from where it stopped, where its chat can, then takes the prompts queued behind it, in order"
            ),
            "{reason}"
        );
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    // A delivery already in flight is never redispatched after a restart:
    // the update waits for it under either policy, attributed to this
    // conversation rather than to an anonymous blocker.
    for policy in [Policy::WhenIdle, Policy::Interrupt] {
        let queued = state
            .upgrade_impact_with_agent_work(
                policy,
                &BTreeSet::from([interrupt.sessions[0].id]),
                &BTreeMap::new(),
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap();
        assert!(queued.blockers.is_empty());
        assert_eq!(queued.sessions[0].disposition, Disposition::WaitsForIdle);
        assert!(queued.sessions[0].interrupted_subagents.is_empty());
        // The review shows why it waits, not that it is finishing a turn.
        let shown = queued.sessions[0].review().reason;
        assert!(shown.contains("still being delivered"), "{shown}");
    }
    let capability = state.shutdown_preflight(now).unwrap().capability;
    assert_eq!(capability.background_subagents, 1);
    handle.command(Command::Compact).unwrap();
    let changed = state.upgrade_impact(Policy::Interrupt).unwrap();
    assert!(!interrupt.preserves_consent(&changed));
    assert_eq!(changed.capability.background_subagents, 1);
    assert_ne!(
        changed.capability.background_identity,
        capability.background_identity
    );
    assert!(
        state
            .validate_upgrade_capability(&capability, now)
            .unwrap_err()
            .contains("inventory changed")
    );
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, now),
        ShutdownOutcome::InventoryChanged { current_count: 1 }
    );
    assert!(!state.shutting_down());
    let capability = state.shutdown_preflight(now).unwrap().capability;
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, now),
        ShutdownOutcome::Accepted {
            live_terminals_before: 1,
            termination_requested: true
        }
    );
    handle.interrupt_owned(None, true, None).unwrap();
    handle.close().unwrap();
}

#[test]
fn shutdown_capabilities_detect_inventory_aba_expiry_tampering_and_restart() {
    let now = Instant::now();
    let mut state = test_host();
    let capability = state.shutdown_preflight(now).unwrap().capability;
    let terminal_id = TerminalId::new();
    state.reserve_spawn(terminal_id).unwrap();
    state.cancel_spawn(terminal_id);
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, now),
        ShutdownOutcome::InventoryChanged { current_count: 0 }
    );
    let capability = state.shutdown_preflight(now).unwrap().capability;
    assert_eq!(
        state.shutdown(
            ShutdownOperation::Confirm {
                capability: capability.clone()
            },
            now + SHUTDOWN_CONFIRMATION_TTL
        ),
        ShutdownOutcome::Expired
    );
    let mut tampered = capability.clone();
    tampered.live_terminals = 500;
    assert_eq!(
        state.shutdown(
            ShutdownOperation::Confirm {
                capability: tampered
            },
            now
        ),
        ShutdownOutcome::InvalidCapability
    );
    let mut restarted = test_host_with_incarnation("new-incarnation");
    assert_eq!(
        restarted.shutdown(
            ShutdownOperation::Confirm {
                capability: capability.clone()
            },
            now
        ),
        ShutdownOutcome::DaemonRestarted
    );
    assert!(matches!(
        state.shutdown(
            ShutdownOperation::Confirm {
                capability: capability.clone()
            },
            now
        ),
        ShutdownOutcome::Accepted { .. }
    ));
    assert_eq!(
        state.shutdown(ShutdownOperation::Confirm { capability }, now),
        ShutdownOutcome::AlreadyShuttingDown
    );
}

#[test]
fn concurrent_reservation_and_empty_stop_have_only_safe_orderings() {
    for spawn_first in [false, true] {
        let host = Arc::new(crate::host::state::HostLock::new(test_host()));
        let (release, wait) = std::sync::mpsc::channel();
        let other = Arc::clone(&host);
        let worker = thread::spawn(move || {
            wait.recv().unwrap();
            other.lock().unwrap().reserve_spawn(TerminalId::new())
        });
        if spawn_first {
            release.send(()).unwrap();
            worker.join().unwrap().unwrap();
            assert_eq!(
                host.lock().unwrap().shutdown(empty_stop(), Instant::now()),
                ShutdownOutcome::EmptyRequired { current_count: 1 }
            );
        } else {
            let outcome = host.lock().unwrap().shutdown(empty_stop(), Instant::now());
            release.send(()).unwrap();
            assert!(matches!(outcome, ShutdownOutcome::Accepted { .. }));
            assert!(worker.join().unwrap().is_err());
        }
    }
}

#[test]
fn disconnect_drops_only_attachments_and_allows_reconnect() {
    let terminal_id = TerminalId::new();
    let mut subscriptions = Subscriptions::default();
    subscriptions.attach(1, terminal_id, TerminalVisibility::Visible);
    assert!(subscriptions.attached(1, terminal_id));

    subscriptions.disconnect(1);
    assert!(!subscriptions.attached(1, terminal_id));
    assert!(subscriptions.clients(terminal_id).is_empty());

    subscriptions.attach(2, terminal_id, TerminalVisibility::Hidden);
    assert!(subscriptions.attached(2, terminal_id));
    assert_eq!(subscriptions.clients(terminal_id), vec![2]);
}

#[test]
fn visibility_is_aggregated_and_empty_terminals_stay_hidden() {
    let terminal_id = TerminalId::new();
    let mut subscriptions = Subscriptions::default();
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hidden
    );

    subscriptions.attach(1, terminal_id, TerminalVisibility::Hibernated);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hibernated
    );
    subscriptions.attach(2, terminal_id, TerminalVisibility::Hidden);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hidden
    );
    subscriptions.attach(3, terminal_id, TerminalVisibility::Visible);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Visible
    );

    subscriptions.detach(3, terminal_id);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hidden
    );
    subscriptions.disconnect(2);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hibernated
    );
    subscriptions.detach(1, terminal_id);
    assert_eq!(
        subscriptions.visibility(terminal_id),
        TerminalVisibility::Hidden
    );
}

/// The daemon creates a channel in a worktree of its own repository and
/// reports that checkout back; it refuses one that is not a worktree of the
/// repository, changing nothing, and keeps a main-checkout channel's absent.
#[test]
fn the_daemon_validates_and_reports_a_channels_checkout() {
    let fixture = crate::workspace_model::CheckoutFixture::new();
    let directory = tempfile::tempdir().unwrap();
    let mut state = test_host();
    state.install_model(
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    );
    state
        .edit_model(
            1,
            ModelEdit::OpenProject {
                repository: fixture.repository.clone(),
                name: "repo".into(),
                kind: Default::default(),
            },
        )
        .unwrap();
    let create = |checkout: &std::path::Path| ModelEdit::CreateChannel {
        id: crate::model::ChannelId::new(),
        repository: fixture.repository.clone(),
        title: "Feature".into(),
        title_source: Default::default(),
        checkout: Some(checkout.to_path_buf()),
    };
    let elsewhere = tempfile::tempdir().unwrap();
    let refused = state.edit_model(1, create(elsewhere.path())).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::InvalidRequest);
    assert!(
        refused.message.contains("is not a worktree of"),
        "{}",
        refused.message
    );
    assert!(
        state
            .registry()
            .unwrap()
            .model()
            .unwrap()
            .channels
            .is_empty()
    );
    let relative = state
        .edit_model(1, create(std::path::Path::new("feature")))
        .unwrap_err();
    assert_eq!(relative.code, ProtocolErrorCode::InvalidRequest);

    let model = state.edit_model(1, create(&fixture.linked)).unwrap();
    assert_eq!(model.channels[0].checkout, Some(fixture.linked.clone()));
    let model = state.edit_model(1, create(&fixture.main)).unwrap();
    assert_eq!(
        model
            .channels
            .iter()
            .map(|channel| channel.checkout.clone())
            .collect::<Vec<_>>(),
        [Some(fixture.linked.clone()), None],
        "the main checkout is recorded as no checkout"
    );
}

#[test]
fn a_terminal_relaunch_uses_its_predecessor_agents_project() {
    use crate::agent_execution::{HostedSession, Origin};
    use crate::host::agent_execution::{self, tests::fixture};
    const NAME: &str =
        "host::state::tests::a_terminal_relaunch_uses_its_predecessor_agents_project";
    if agent_execution::tests::isolated(NAME).is_some() {
        return;
    }
    let (host, request, registry_path) = fixture();
    let project = registry_path.parent().unwrap().join("project");
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "pwd > starting && mv starting launched; read line".into(),
        ],
        working_directory: project.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let proof = host.lock().unwrap().proof().clone();
    let source = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    };
    let registry = agent_execution::registry(&host).unwrap();
    {
        let mut store = registry.lock().unwrap();
        let accepted = store.submit_agent(&Origin::User, &request, 1).unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Terminal(source.clone()),
            )
            .unwrap();
    }
    let next = |working_directory| {
        let mut recipe = recipe.clone();
        recipe.working_directory = working_directory;
        TerminalSession {
            id: TerminalId::new(),
            predecessor: Some(source.id),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
            launch: recipe,
            ..source.clone()
        }
    };
    let outside = registry_path.parent().unwrap();
    let request = next(outside.to_owned());
    let error =
        spawn_terminal(&host, 0, request.clone(), TerminalSpawnOptions::default()).unwrap_err();
    assert!(error.message.contains("is not in the project"), "{error:?}");
    assert!(!host.lock().unwrap().terminals.contains_key(&request.id));
    assert!(!outside.join("launched").exists());

    let started = spawn_terminal(
        &host,
        0,
        next(project.clone()),
        TerminalSpawnOptions::default(),
    )
    .unwrap();
    let handle = host.lock().unwrap().terminals[&started.session.id]
        .handle
        .clone();
    let marker = project.join("launched");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !marker.is_file() {
        assert!(
            Instant::now() < deadline,
            "managed terminal never started in its project"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    handle.shutdown().unwrap();
    assert_eq!(
        std::fs::read_to_string(marker).unwrap().trim(),
        project.to_str().unwrap()
    );
}

#[test]
fn terminal_lineage_does_not_fill_an_inventory_frame() {
    use crate::terminal_ipc::{
        FrameError, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, ServerResponse,
        UpgradeRelaunch, write_frame,
    };

    let mut host = test_host();
    host.register_client(1);
    let launch = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment: [("SYNTHETIC".into(), "x".repeat(64 * 1024))].into(),
        unset_environment: Default::default(),
    };
    let id = TerminalId::new();
    let source = |generation: usize| TerminalSession {
        id,
        launch: launch.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("test-session"),
            boot_id: BootId::new("test-boot"),
            host_incarnation: HostIncarnation::new(format!("former-{generation:03}")),
        },
    };
    let current = source(128);
    let handle = TerminalHandle::spawn_with_missing_exit_report_for_test(current.clone());
    host.finish_spawn(1, current, handle, false).unwrap();

    let envelope = |version, descriptor| ServerEnvelope {
        version,
        request_id: Some(1),
        proof: host.proof().clone(),
        message: ServerMessage::Response {
            response: ServerResponse::ListedPage {
                terminals: vec![descriptor],
                complete: true,
            },
        },
    };
    let mut old = host.descriptor(1, id).unwrap();
    old.upgrade_sources.extend((0..126).map(source));
    let measure = |reply: &ServerEnvelope| postcard::experimental::serialized_size(reply).unwrap();
    let before_126 = envelope(243, old.clone());
    write_frame(&mut std::io::sink(), &before_126).unwrap();
    old.upgrade_sources.push(source(126));
    let before_127 = envelope(243, old);
    assert!(matches!(
        write_frame(&mut std::io::sink(), &before_127),
        Err(FrameError::InvalidLength { .. })
    ));
    let (before_126, before_127) = (measure(&before_126), measure(&before_127));

    let oldest = source(0);
    let previous = (0..126).map(source).collect::<Vec<_>>();
    let accepted = UpgradeRelaunch {
        source: oldest.clone(),
        recipe: launch.clone(),
    };
    host.adopt_upgrade_lineage(&source(126), &previous, std::slice::from_ref(&accepted))
        .unwrap();
    let host = Arc::new(HostLock::new(host));
    let (mut page, complete) =
        inventory::next_page(&host, 1, None, crate::terminal_ipc::LIST_PAGE_BYTES).unwrap();
    let mut host = host.lock().unwrap();
    assert!(complete);
    let current = page.pop().unwrap();
    assert!(page.is_empty());
    assert!(current.upgrade_sources.is_empty() && current.upgrade_relaunches.is_empty());
    let lineage = current.lineage.unwrap();
    assert!(lineage.relaunched);
    let compact = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(1),
        proof: host.proof().clone(),
        message: ServerMessage::Response {
            response: ServerResponse::ListedPage {
                terminals: vec![current.clone()],
                complete: true,
            },
        },
    };
    write_frame(&mut std::io::sink(), &compact).unwrap();
    let after = measure(&compact);
    assert!(after < 67 * 1024);
    println!(
        "Terminal inventory payload bytes: legacy 126={before_126}, legacy 127={before_127}, compact 127={after}"
    );

    let evidence = host.terminal_lineage(lineage.token, &oldest).unwrap();
    assert_eq!(evidence.source.as_ref(), Some(&oldest));
    assert_eq!(evidence.relaunch.as_ref(), Some(&accepted));
    let mut current = current;
    assert!(evidence.apply(&mut current, &oldest));
    assert_eq!(current.upgrade_sources, vec![oldest.clone()]);

    let mut forged = oldest;
    forged
        .launch
        .environment
        .insert("SYNTHETIC".into(), "changed".into());
    let evidence = host.terminal_lineage(lineage.token, &forged).unwrap();
    assert!(evidence.source.is_none() && evidence.relaunch.is_none());
    let mut changed_acceptance = accepted;
    changed_acceptance
        .recipe
        .arguments
        .push("different launch".into());
    host.adopt_upgrade_lineage(&source(126), &previous, &[changed_acceptance])
        .unwrap();
    let oldest = source(0);
    assert!(host.terminal_lineage(lineage.token, &oldest).is_err());
    let updated = host.descriptor(1, id).unwrap().lineage.unwrap();
    let evidence = host.terminal_lineage(updated.token, &oldest).unwrap();
    assert_eq!(evidence.source, Some(oldest));
    assert!(evidence.relaunch.is_none());
}

/// The confirmed preparation mints its capability in the same request, so an
/// inventory that moved since is busy, and the update asks again with a fresh
/// one; any other refusal stays as it was (#5767).
#[test]
fn a_confirmed_preparation_retries_an_inventory_that_moved() {
    let moved =
        super::confirmed_preparation_refusal(super::upgrade_error(super::INVENTORY_CHANGED));
    assert_eq!(moved, ProtocolError::daemon_busy());
    let refused = super::upgrade_error("Daemon is already shutting down");
    assert_eq!(
        super::confirmed_preparation_refusal(refused.clone()),
        refused
    );
}

#[test]
fn held_followups_queries_do_not_block_on_host_state_mutex() {
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let chat = TerminalId::new();
    let other_chat = TerminalId::new();
    assert!(!host.held_followups().is_held(chat));
    assert!(host.held_followups().held_chats().is_empty());

    // Hold HostMutex<HostState> on this thread and exercise SharedHeldFollowups
    // concurrently from another thread to prove leaf-lock independence.
    let guard = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let handle = std::thread::spawn(move || {
        assert!(worker_host.held_followups().set_held(chat, 11, true));
        assert!(!worker_host.held_followups().set_held(chat, 11, true));
        assert!(worker_host.held_followups().set_held(chat, 12, true));
        assert!(worker_host.held_followups().set_held(other_chat, 11, true));
        assert!(worker_host.held_followups().is_held(chat));
        assert!(worker_host.held_followups().has_client(11));
        assert_eq!(worker_host.held_followups().held_chats().len(), 2);
        assert!(worker_host.held_followups().set_held(chat, 12, false));
        assert!(worker_host.held_followups().is_held(chat));
    });
    handle.join().unwrap();
    drop(guard);

    // Unregistering client 11 clears its holds across every chat atomically.
    let mut state = host.lock().unwrap();
    assert!(state.held_followups.has_client(11));
    drop(state.unregister_client(11));
    drop(state);

    assert!(!host.held_followups().is_held(chat));
    assert!(!host.held_followups().is_held(other_chat));
    assert!(!host.held_followups().has_client(11));
    assert!(host.held_followups().held_chats().is_empty());
}

#[test]
fn follow_ups_are_lined_up_until_the_last_window_has_sent_them() {
    use crate::host::agent_execution::EXECUTION_CLIENT;
    let host = HostLock::new(test_host());
    let held = host.held_followups();
    let [chat, next] = [(); 2].map(|()| TerminalId::new());
    // The daemon holds mail back with this, not a person.
    held.set_held(chat, EXECUTION_CLIENT, true);
    assert_eq!(held.lined_up(chat), LinedUp::No);
    held.set_held(chat, 11, true);
    held.set_held(chat, 12, true);
    held.set_held(chat, 12, false);
    assert_eq!(held.lined_up(chat), LinedUp::Held);
    held.set_held(chat, 11, false);
    assert!(matches!(held.lined_up(chat), LinedUp::Coming(_)));
    assert!(
        !held.expects(chat),
        "a window that holds more wrote it since"
    );
    held.set_held(chat, EXECUTION_CLIENT, false);
    assert!(matches!(held.lined_up(chat), LinedUp::Coming(_)));

    held.expect(next, Duration::from_secs(60));
    assert!(held.expects(next));
    assert!(matches!(held.lined_up(next), LinedUp::Coming(_)));
    held.expect(next, Duration::ZERO);
    assert!(!held.expects(next));
    assert_eq!(held.lined_up(next), LinedUp::No);
}

#[test]
fn a_window_that_goes_away_keeps_its_follow_ups_lined_up_until_it_is_back() {
    let host = HostLock::new(test_host());
    let held = host.held_followups();
    let [chat, next] = [(); 2].map(|()| TerminalId::new());
    held.set_held(chat, 11, true);
    held.set_held(chat, 12, true);
    assert!(held.release_client(12, 12));
    assert_eq!(held.lined_up(chat), LinedUp::Held, "another holds some");
    // That one was there all along, so what it lets go or sends is its own.
    held.set_held(chat, 11, false);
    held.sent(chat, 11);
    assert!(!held.is_held(chat), "messages needn't wait for it");
    assert_eq!(held.lined_up(chat), LinedUp::Away);

    // Also where the conversation goes on in another process.
    held.carry_over(chat, next);
    assert_eq!(held.lined_up(chat), LinedUp::No);
    assert_eq!(held.lined_up(next), LinedUp::Away);
    held.carry_over(chat, next);
    held.carry_over(next, next);
    assert_eq!(held.lined_up(next), LinedUp::Away);

    // Back, it can hold something new.
    held.set_held(next, 13, true);
    assert_eq!(held.lined_up(next), LinedUp::Held);
    assert!(!held.expects(next));
    held.set_held(next, 13, false);
    assert!(matches!(held.lined_up(next), LinedUp::Coming(_)));

    // One that holds nothing leaves nothing behind.
    assert!(!held.release_client(13, 13));
    assert!(matches!(held.lined_up(next), LinedUp::Coming(_)));
}

#[test]
fn each_window_that_went_away_comes_back_for_itself() {
    let host = HostLock::new(test_host());
    let held = host.held_followups();
    let chat = TerminalId::new();
    held.set_held(chat, 11, true);
    held.set_held(chat, 12, true);
    held.release_client(11, 12);
    held.release_client(12, 12);
    // One is back with nothing held, and sends what it had as a draft.
    held.sent(chat, 13);
    held.sent(chat, 13);
    assert_eq!(held.lined_up(chat), LinedUp::Away, "the other isn't back");
    held.sent(chat, 14);
    assert_eq!(held.lined_up(chat), LinedUp::No);
}

#[test]
fn a_chat_closed_for_good_has_nothing_lined_up() {
    let host = HostLock::new(test_host());
    let held = host.held_followups();
    let chat = TerminalId::new();
    held.set_held(chat, 11, true);
    held.set_held(chat, 12, true);
    held.release_client(11, 12);
    held.closed(chat);
    assert_eq!(held.lined_up(chat), LinedUp::No);
    // Its window goes away only after that.
    assert!(!held.release_client(12, 12));
    assert_eq!(held.lined_up(chat), LinedUp::No);
}

#[test]
fn shared_watchers_do_not_block_on_host_mutex() {
    use crate::notifications::{Application, Presence, Target};
    use crate::terminal_ipc::MobileWatch;

    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let (window_delivery, mobile_delivery) = {
        let mut state = host.lock().unwrap();
        let w = state.register_client(1);
        let m = state.register_client(2);
        state.register_client(3);
        (w, m)
    };
    let session = TerminalId::new();
    let presence = Presence {
        application: Application::Cagents,
        window: crate::instance::PRIMARY_WINDOW.into(),
        sessions: vec![session],
        focused: Some(session),
        focused_target: None,
    };
    let endpoints = MobileBridgeEndpoints {
        from: "100.64.0.1".parse().unwrap(),
        to: "100.64.0.2".parse().unwrap(),
    };

    // Hold HostMutex<HostState> on this thread while another thread exercises
    // notification watchers, broadcasts, activation routing, and mobile bridge
    // operations on HostLock without acquiring HostMutex<HostState>.
    let guard = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let presence_for_worker = presence.clone();
    let handle = std::thread::spawn(move || {
        let (prev, activation) =
            worker_host
                .watchers()
                .watch_notifications(1, presence_for_worker.clone(), None);
        assert!(prev.is_none());
        assert!(activation.is_none());
        assert!(worker_host.watchers().command_window_open());
        assert!(worker_host.watchers().window_claims_session(session));

        let dropped = worker_host
            .watchers()
            .update_notification_presence(presence_for_worker, None);
        assert!(dropped.is_empty());

        worker_host
            .watch_mobile(2, MobileWatch::Notifications)
            .unwrap();
        worker_host
            .watch_mobile(3, MobileWatch::BridgePresence)
            .unwrap();
        worker_host.watchers().register_mobile_bridge(3, endpoints);
        assert_eq!(
            worker_host.watchers().mobile_bridges(3, true),
            (1, vec![endpoints])
        );

        worker_host.watchers().notifications_changed();
        worker_host
            .watchers()
            .notify_window_watchers(ServerMessage::AutomationsChanged);
        let dest = worker_host.watchers().activate_notification_destination(
            Target::Session(session),
            Some(session),
            None,
            None,
        );
        assert_eq!(dest.window, crate::instance::PRIMARY_WINDOW);
        let _ = worker_host.notification_snapshot();
    });
    handle.join().unwrap();
    drop(guard);

    window_delivery.close_after_drain();
    assert!(matches!(
        window_delivery.pop().unwrap().into_message(),
        ServerMessage::NotificationsChanged
    ));
    assert!(matches!(
        window_delivery.pop().unwrap().into_message(),
        ServerMessage::AutomationsChanged
    ));
    assert!(matches!(
        window_delivery.pop().unwrap().into_message(),
        ServerMessage::NotificationActivated {
            target: Target::Session(actual),
        } if actual == session
    ));
    mobile_delivery.close_after_drain();
    assert!(matches!(
        mobile_delivery.pop().unwrap().into_message(),
        ServerMessage::MobileChanged {
            topic: MobileWatch::Notifications,
        }
    ));
}

#[test]
fn model_and_terminal_watcher_broadcasts_do_not_block_on_host_mutex() {
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let (model_delivery, terminal_delivery) = {
        let mut state = host.lock().unwrap();
        let m = state.register_client(1);
        let t = state.register_client(2);
        (m, t)
    };
    let (signal, pending) = std::sync::mpsc::sync_channel(1);
    host.history_retirement().set(Some(signal));

    // Hold HostMutex<HostState> on this thread while another thread subscribes
    // watchers, broadcasts a workspace-model edit, announces a created
    // terminal, and nudges history retirement without touching HostMutex.
    let guard = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let created = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        crate::model::LaunchRecipe::shell("/".into()).unwrap(),
        None,
    );
    let created_for_worker = created.clone();
    let handle = std::thread::spawn(move || {
        worker_host.watchers().subscribe_model(1);
        worker_host.watchers().watch_terminals(2);
        assert!(worker_host.watchers().has_other_terminal_watcher(1));
        assert!(!worker_host.watchers().has_other_terminal_watcher(2));

        let mut effects = crate::workspace_model::delta::EditEffects::default();
        effects.removed_agents.push(crate::model::AgentId::new());
        worker_host.announce_model_edit(
            0,
            7,
            &crate::workspace_model::ModelEdit::AgentsChanged,
            &effects,
        );
        worker_host
            .watchers()
            .announce_terminal_created(1, &created_for_worker);
    });
    handle.join().unwrap();
    drop(guard);

    pending.try_recv().expect("history retirement nudged");
    model_delivery.close_after_drain();
    assert!(matches!(
        model_delivery.pop().unwrap().into_message(),
        ServerMessage::WorkspaceModelEdited { sequence: 7, .. }
    ));
    terminal_delivery.close_after_drain();
    assert!(matches!(
        terminal_delivery.pop().unwrap().into_message(),
        ServerMessage::TerminalCreated { terminal } if terminal.session.id == created.session.id
    ));
}

#[test]
fn request_gates_and_handshake_metadata_do_not_block_on_host_mutex() {
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let _delivery = host.lock().unwrap().register_client(1);
    let device_id: crate::device::DeviceId =
        "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    host.set_device_id(Some(device_id));

    // Hold HostMutex<HostState> on this thread while a worker thread runs
    // handshake peer/device checks and request-admission gates off HostMutex.
    let guard = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let handle = std::thread::spawn(move || {
        assert_eq!(worker_host.device_id(), Some(device_id));
        assert!(!worker_host.shutting_down());
        assert!(!worker_host.is_shutting_down());
        assert!(worker_host.watchers().contains_client(1));
        worker_host
            .client_standing()
            .record_peer(1, Some(42), None, false, false, None);
        assert_eq!(worker_host.client_standing().peer_pid(1), Some(42));
        assert!(crate::host::client::ensure_control_open(&worker_host).is_ok());
        assert!(
            crate::host::client::ensure_open(
                &worker_host,
                Some(&crate::terminal_ipc::ClientRequest::List),
            )
            .is_ok()
        );
        assert!(
            worker_host
                .lifecycle()
                .snapshot()
                .terminal_close_admission_open()
        );
    });
    handle.join().unwrap();
    drop(guard);

    host.lock().unwrap().begin_ordinary_exit_control();
    assert!(host.shutting_down());
    assert!(host.is_shutting_down());
    assert!(crate::host::client::ensure_control_open(&host).is_err());
    assert!(
        crate::host::client::ensure_open(
            &host,
            Some(&crate::terminal_ipc::ClientRequest::StartupState),
        )
        .is_ok()
    );
    assert!(
        crate::host::client::ensure_open(
            &host,
            Some(&crate::terminal_ipc::ClientRequest::WatchWork),
        )
        .is_err()
    );
    assert!(crate::host::client::ensure_open(&host, None).is_err());
}

#[test]
fn interactive_terminal_presentation_and_redraw_do_not_block_on_host_mutex() {
    let host = Arc::new(crate::host::state::HostLock::new(test_host()));
    let terminal_id = TerminalId::new();
    let stream = crate::terminal::RenderStreamFixture::new(|_| {});
    stream.publish(1);
    let delivery = {
        let mut state = host.lock().unwrap();
        let delivery = state.register_client(1);
        state.reserve_spawn(terminal_id).unwrap();
        state
            .finish_spawn(
                1,
                redraw_identity_tests::session(terminal_id),
                stream.handle.clone(),
                true,
            )
            .unwrap();
        delivery
    };
    while delivery.queued() > 0 {
        drop(delivery.pop());
    }

    // Hold HostMutex<HostState> on this thread while a worker thread runs
    // interactive terminal presentation, input handle lookup, redraw broadcast,
    // redraw acknowledgement, hidden output observation, snapshot, and detach
    // entirely off HostMutex<HostState>.
    let guard = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let worker_handle = stream.handle.clone();
    let thread = std::thread::spawn(move || {
        assert!(worker_host.watchers().delivery(1).is_some());
        assert!(
            worker_host
                .presentation()
                .surface_handle(1, terminal_id)
                .unwrap()
                .same_worker(&worker_handle)
        );
        assert!(
            worker_host
                .presentation()
                .history_handle(1, terminal_id)
                .unwrap()
                .same_worker(&worker_handle)
        );
        worker_host
            .presentation()
            .focus_client(1, terminal_id, true)
            .unwrap();
        worker_host
            .presentation()
            .resize_client(
                1,
                terminal_id,
                crate::terminal::TerminalSize {
                    columns: 80,
                    rows: 24,
                    cell_width_px: 8,
                    cell_height_px: 16,
                },
            )
            .unwrap();
        broadcast_redraw(
            &Arc::downgrade(&worker_host),
            terminal_id,
            2,
            &worker_handle,
        );
        let revision = worker_host
            .presentation()
            .presentation_revision(1, terminal_id);
        acknowledge_redraw(&worker_host, 1, terminal_id, revision).unwrap();
        worker_host
            .presentation()
            .set_visibility(1, terminal_id, TerminalVisibility::Hidden)
            .unwrap();
        worker_host
            .presentation()
            .acknowledge_output(1, terminal_id, 1)
            .unwrap();
        broadcast_output(&Arc::downgrade(&worker_host), terminal_id, 10);
        worker_host.presentation().detach(1, terminal_id).unwrap();
    });
    thread.join().unwrap();
    drop(guard);
}
