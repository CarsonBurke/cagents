use super::*;
use crate::{
    host::{
        client::process_request,
        delivery::DeliveryQueue,
        model::Registry,
        state::{HostLock, HostState, Retirement},
    },
    model::{
        BootId, CardId, CardKind, ChannelId, HostIncarnation, HostSessionId, HostSessionProof,
        LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal::TerminalHandle,
    terminal_ipc::{ClientRequest, ServerMessage, ServerResponse},
    workspace_model::views::{Pane, Scope},
};
use std::{
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

mod delta_delivery_tests;
mod dormant_title_tests;
mod older_client_tests;
mod pane_move_tests;
mod removal_tests;

type BusyGate = (mpsc::Sender<()>, mpsc::Receiver<()>);

// The registry connection invokes this from its actual SQLite busy loop. The
// test below uses it to distinguish an editor blocked in BEGIN IMMEDIATE from
// one that merely acquired the Rust writer mutex but has not reached SQLite.
static TITLE_BUSY_GATE: OnceLock<Mutex<Option<BusyGate>>> = OnceLock::new();

fn title_busy_gate(attempt: i32) -> bool {
    let gate = TITLE_BUSY_GATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some((entered, proceed)) = gate
        && (entered.send(()).is_err() || proceed.recv_timeout(Duration::from_secs(5)).is_err())
    {
        return false;
    }
    thread::sleep(Duration::from_millis(1));
    attempt < 5_000
}

fn fixture() -> (tempfile::TempDir, SharedHost, Arc<DeliveryQueue>) {
    let directory = tempfile::tempdir().unwrap();
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("workspace-progress"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    state.install_model(Registry::at(&directory.path().join("model.sqlite3")).unwrap());
    state.register_client(1);
    let delivery = state.register_client(2);
    (directory, Arc::new(HostLock::new(state)), delivery)
}

#[test]
fn watching_distinguishes_a_missing_registry_from_a_missing_writer() {
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("no-workspace-registry"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    state.register_client(1);
    let host = Arc::new(HostLock::new(state));

    let refusal = process_request(&host, 1, ClientRequest::WatchWorkspaceModel).unwrap_err();
    assert_eq!(
        refusal.message,
        crate::workspace_model::REGISTRY_UNAVAILABLE
    );
    assert!(!refusal.retryable);

    let refusal = subscriber_snapshot(&host, None).unwrap_err();
    assert_eq!(refusal.message, WORKSPACE_WRITER_UNAVAILABLE);

    let (_directory, partial, _delivery) = fixture();
    {
        partial.services().set_workspace_registry(None);
        let state = partial.lock().unwrap();
        assert!(state.model_path().is_some());
    }
    let refusal = process_request(&partial, 1, ClientRequest::WatchWorkspaceModel).unwrap_err();
    assert_eq!(refusal.message, WORKSPACE_WRITER_UNAVAILABLE);
}

struct Terminal(TerminalHandle);
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

fn terminal(
    host: &SharedHost,
    root: &std::path::Path,
    script: &str,
) -> (TerminalSession, Terminal) {
    let launch = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into()],
        working_directory: root.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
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
    let handle =
        Terminal(TerminalHandle::spawn(session.clone(), Default::default(), |_| {}).unwrap());
    host.lock()
        .unwrap()
        .finish_spawn(1, session.clone(), handle.0.clone(), false)
        .unwrap();
    (session, handle)
}

fn open_project(root: &std::path::Path) -> ModelEdit {
    ModelEdit::OpenProject {
        repository: root.to_owned(),
        name: "Fixture".into(),
        kind: Default::default(),
    }
}

/// A title suggestion has to authenticate against a resident conversation,
/// rather than trusting a pane's stale serialized launch recipe.
fn title_chat(host: &SharedHost, root: &std::path::Path) -> crate::chat::Session {
    use crate::chat::protocol::{Adapter, Step};

    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn command(&mut self, _: crate::chat::Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    install_title_chat(host, root, Quiet).0
}

fn install_title_chat(
    host: &SharedHost,
    root: &std::path::Path,
    mut adapter: impl crate::chat::protocol::Adapter + 'static,
) -> (crate::chat::Session, crate::chat::runtime::Handle) {
    use crate::chat::protocol::{ProcessSpec, TransportSpec};

    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: root.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut spec = ProcessSpec::from(&recipe);
    spec.transport = TransportSpec::History;
    let mut initial = adapter.initialize().unwrap();
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let session = crate::chat::Session {
        id: TerminalId::new(),
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: None,
            draft_model: None,
        },
    };
    let id = session.id;
    let instance = uuid::Uuid::new_v4();
    let weak = Arc::downgrade(host);
    let handle = crate::chat::runtime::Handle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        move |update| {
            crate::host::chat::changed_owned(&weak, id, instance, update);
        },
    )
    .unwrap();
    let mut state = host.lock().unwrap();
    state.chats.insert(id, {
        let __exec_instance = instance;
        let __session = session.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            Default::default(),
            Default::default(),
        );
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    state.chat_added(id);
    (session, handle)
}

#[test]
fn hidden_primary_chat_names_its_channel_and_follows_provider_renames() {
    use crate::{
        chat::{
            self, Command, Event, Item, ItemContent, Role,
            protocol::{Adapter, Step},
        },
        model::ChannelTitleSource::{Manual, Prompt, Provider},
    };

    fn user(id: &str, text: &str) -> Event {
        Event::Item(Item {
            id: id.into(),
            role: Role::User,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        })
    }

    struct Conversation(u8);
    impl Adapter for Conversation {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::OpeningHistoryComplete,
                    user("image", "[Image 236]"),
                    Event::Ready(true),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            let name = |title: Option<&str>| Event::Session {
                id: "exact-conversation".into(),
                title: title.map(str::to_owned),
            };
            let events = match self.0 {
                1 => vec![
                    name(None),
                    user("first-text", "[Image 206] Fix the sidebar channel names"),
                ],
                2 => vec![user("another-text", "Review unrelated code")],
                3 => vec![name(Some("Channel naming review"))],
                4 => vec![name(Some("Sidebar naming follow-up"))],
                5 | 7 => vec![Event::ProviderTitleCleared {
                    id: "exact-conversation".into(),
                }],
                _ => vec![name(Some("Provider's last title"))],
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let (directory, host, _) = fixture();
    titles::install(&host);
    let (session, handle) = install_title_chat(&host, directory.path(), Conversation(0));
    let id = crate::model::ChannelId::new();
    let commit = |change| edit_delta(&host, 1, change).unwrap();
    commit(open_project(directory.path()));
    commit(ModelEdit::CreateChannel {
        id,
        repository: directory.path().into(),
        title: String::new(),
        title_source: Manual,
        checkout: None,
    });
    let name = || {
        let model = snapshot(&host, None).unwrap();
        let channel = model.channel(id).unwrap();
        (channel.title.clone(), channel.title_source)
    };
    let wait_for = |expected: &str, source| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (title, current_source) = name();
            if title == expected && current_source == source {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected:?}, got {title:?} ({current_source:?})"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };
    assert_eq!(name(), (String::new(), Manual));
    commit(ModelEdit::SeedView {
        scope: Scope::Channel(id),
        panes: vec![Pane {
            id: CardId::new(),
            title: "Chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.,
            scope: Some(directory.path().into()),
            kind: CardKind::Chat(session.clone()),
        }],
        closed: Vec::new(),
    });
    wait_for("Image conversation", Prompt);
    handle.command(Command::Compact).unwrap();
    wait_for("Fix the sidebar channel names", Prompt);
    handle.command(Command::Compact).unwrap();
    assert_eq!(
        handle
            .conversation_naming()
            .unwrap()
            .opening
            .as_ref()
            .map(chat::OpeningTitle::text),
        Some("Fix the sidebar channel names")
    );
    handle.command(Command::Compact).unwrap();
    wait_for("Channel naming review", Provider);
    handle.command(Command::Compact).unwrap();
    wait_for("Sidebar naming follow-up", Provider);
    handle.command(Command::Compact).unwrap();
    wait_for("Fix the sidebar channel names", Prompt);
    handle.command(Command::Compact).unwrap();
    wait_for("Provider's last title", Provider);
    commit(ModelEdit::RetitleChannel {
        id,
        title: "Release checklist".into(),
    });
    handle.command(Command::Compact).unwrap();
    super::titles::refresh(
        &host,
        super::titles::Target::Chat(session.id),
        &mut Default::default(),
    )
    .unwrap();
    assert_eq!(name(), ("Release checklist".into(), Manual));
    commit(ModelEdit::RetitleChannel {
        id,
        title: String::new(),
    });
    wait_for("Fix the sidebar channel names", Prompt);
    handle.command(Command::Compact).unwrap();
    wait_for("Provider's last title", Provider);
    handle.close().unwrap();
}

#[test]
fn sqlite_writer_contention_keeps_terminal_input_and_inventory_responsive() {
    assert_sqlite_progress(false);
}

#[test]
fn title_suggestion_sqlite_contention_keeps_the_host_lock_available() {
    let (directory, host, _) = fixture();
    let session = title_chat(&host, directory.path());
    let channel = crate::model::ChannelId::new();
    process_request(
        &host,
        1,
        ClientRequest::ApplyWorkspaceEdit {
            edit: open_project(directory.path()),
        },
    )
    .unwrap();
    process_request(
        &host,
        1,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::CreateChannel {
                id: channel,
                repository: directory.path().to_owned(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let card = CardId::new();
    let response = process_request(
        &host,
        1,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes: vec![Pane {
                    id: card,
                    title: "Chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.,
                    scope: Some(directory.path().to_owned()),
                    kind: CardKind::Chat(session.clone()),
                }],
                closed: Vec::new(),
            },
        },
    )
    .unwrap();
    let ServerResponse::WorkspaceEdit(receipt) = response.0 else {
        panic!("seeding the conversation pane must return its delta receipt")
    };
    let revision = receipt.effects.views[0]
        .after
        .expect("newly seeded view has a revision");
    let blocker = rusqlite::Connection::open(directory.path().join("model.sqlite3")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let registry = writer(&host).unwrap();
    let (entered, busy_wait) = mpsc::channel();
    let (continue_busy_wait, proceed) = mpsc::channel();
    *TITLE_BUSY_GATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((entered, proceed));
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set_busy_handler_for_test(Some(title_busy_gate))
        .unwrap();
    let editor = {
        let host = host.clone();
        thread::spawn(move || {
            process_request(
                &host,
                1,
                ClientRequest::ApplyWorkspaceEdit {
                    edit: ModelEdit::SuggestConversationTitle {
                        id: channel,
                        card,
                        expected_revision: revision,
                        title: "A prompt title".into(),
                        source: crate::model::ChannelTitleSource::Prompt,
                    },
                },
            )
        })
    };
    busy_wait
        .recv_timeout(Duration::from_secs(5))
        .expect("title publication did not enter SQLite's BEGIN IMMEDIATE busy wait");
    let (listed, response) = mpsc::channel();
    let inspector = {
        let host = host.clone();
        thread::spawn(move || {
            listed
                .send(process_request(&host, 2, ClientRequest::List))
                .unwrap();
        })
    };
    let during_contention = response.recv_timeout(Duration::from_secs(1));
    continue_busy_wait.send(()).unwrap();
    blocker.execute_batch("ROLLBACK").unwrap();
    let result = editor.join().unwrap();
    inspector.join().unwrap();
    let (reply, _, _) = during_contention
        .expect("terminal inventory blocked behind a title suggestion's SQLite wait")
        .unwrap();
    assert!(matches!(reply, ServerResponse::Listed { .. }));
    assert!(matches!(
        result.unwrap().0,
        ServerResponse::WorkspaceEdit(_)
    ));
    let record = host.lock().unwrap().chats.remove(&session.id).unwrap();
    record.handle().close().unwrap();
}

#[test]
fn source_checked_removal_sqlite_contention_keeps_terminal_input_and_inventory_responsive() {
    assert_sqlite_progress(true);
}

fn assert_sqlite_progress(removing: bool) {
    let (directory, host, _) = fixture();
    let root = directory.path().canonicalize().unwrap();
    let (session, _terminal) = terminal(
        &host,
        &root,
        "while IFS= read -r line; do printf '%s' \"$line\" > received; done",
    );
    let edit = if removing {
        edit(&host, 1, open_project(&root)).unwrap();
        let scope = Scope::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        let source = host
            .lock()
            .unwrap()
            .descriptor(1, session.id)
            .unwrap()
            .session;
        let pane = Pane {
            id: CardId::new(),
            title: "Contention fixture".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Terminal(source),
            scope: None,
        };
        let model = edit(
            &host,
            1,
            ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            },
        )
        .unwrap();
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: model.views[0].revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: model.identity,
                repository: root.clone(),
                before: pane.clone(),
                terminal: Some(
                    crate::workspace_model::views::TerminalRemovalBasis::Worker {
                        owner: host.lock().unwrap().proof().clone(),
                        instance: _terminal.0.execution_instance(),
                    },
                ),
                capture: Some(crate::workspace_model::views::CapturedTerminalSource {
                    registry: model.identity,
                    repository: root.clone(),
                    scope,
                    view_revision: model.views[0].revision,
                    model_sequence: model.sequence,
                    before: Box::new(pane),
                }),
            },
        }
    } else {
        open_project(&root)
    };
    let blocker = rusqlite::Connection::open(root.join("model.sqlite3")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let registry = writer(&host).unwrap();
    let (finished, completion) = mpsc::channel();
    let editor = {
        let host = host.clone();
        thread::spawn(move || {
            let result = process_request(&host, 2, ClientRequest::EditWorkspaceModel { edit });
            finished.send(()).unwrap();
            result
        })
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let entered = loop {
        if matches!(
            registry.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            break true;
        }
        if Instant::now() >= deadline || completion.try_recv().is_ok() {
            break false;
        }
        thread::sleep(Duration::from_millis(1));
    };
    thread::sleep(Duration::from_millis(30));
    let (responsive, response) = mpsc::channel();
    let inspector = {
        let host = host.clone();
        let received = root.join("received");
        thread::spawn(move || {
            let input = process_request(
                &host,
                1,
                ClientRequest::Input {
                    terminal_id: session.id,
                    bytes: b"responsive\n".to_vec(),
                },
            );
            let listed = process_request(&host, 1, ClientRequest::List);
            let deadline = Instant::now() + Duration::from_secs(1);
            while std::fs::read(&received).ok().as_deref() != Some(b"responsive")
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            responsive
                .send((input, listed, std::fs::read(received)))
                .unwrap();
        })
    };
    let during_contention = response.recv_timeout(Duration::from_secs(2));
    let still_waiting = completion.try_recv().is_err();
    blocker.execute_batch("ROLLBACK").unwrap();
    let edited = editor.join().unwrap();
    inspector.join().unwrap();
    assert!(
        entered && still_waiting,
        "edit must be waiting for the real SQLite writer"
    );
    edited.unwrap();
    let (input, listed, received) =
        during_contention.expect("terminal traffic blocked behind SQLite");
    assert!(matches!(input.unwrap().0, ServerResponse::Accepted));
    assert!(
        matches!(listed.unwrap().0, ServerResponse::Listed { terminals } if terminals.len() == 1)
    );
    assert_eq!(received.unwrap(), b"responsive");
}

#[test]
fn watching_before_snapshot_cannot_lose_a_concurrent_execution_writer_edge() {
    let (directory, host, delivery) = fixture();
    let mut execution = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let (reading, reached_read) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    let observer = {
        let host = host.clone();
        thread::spawn(move || {
            crate::host::model::pause_at(crate::host::model::Pause::SequenceRead, move || {
                reading.send(()).unwrap();
                proceed.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            snapshot(&host, Some(2))
        })
    };
    reached_read.recv_timeout(Duration::from_secs(10)).unwrap();
    let edit = open_project(directory.path());
    let applied = execution.apply(&edit);
    if let Ok(applied) = &applied {
        host.lock().unwrap().announce_model_edit(
            1,
            applied.model.sequence,
            &edit,
            &applied.effects,
        );
    }
    resume.send(()).unwrap();
    let observed = observer.join().unwrap().unwrap();
    let applied = applied.unwrap();
    delivery.close_after_drain();
    let edges = std::iter::from_fn(|| delivery.pop())
        .filter_map(|envelope| match envelope.into_message() {
            ServerMessage::WorkspaceModelEdited { sequence, edit, .. } => Some((sequence, edit)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        observed.sequence, 0,
        "the snapshot was established before the concurrent commit"
    );
    assert!(
        observed.projects.is_empty(),
        "snapshot rows must match its sequence"
    );
    assert_eq!(edges, vec![(applied.model.sequence, edit)]);
}

/// `cagents terminal spawn` starts a terminal no saved pane shows. Moving it
/// into a channel gives it one, once, and it keeps running (#5705).
#[test]
fn moving_a_terminal_no_pane_shows_opens_its_pane_in_the_channel() {
    use crate::workspace_model::PaneDestination;
    let (directory, host, _) = fixture();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let project = root.join("project");
    let elsewhere = root.join("elsewhere");
    for path in [&project, &elsewhere] {
        std::fs::create_dir(path).unwrap();
    }
    let edit = |edit| {
        process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    };
    edit(open_project(&project));
    let channels = [ChannelId::new(), ChannelId::new()];
    for id in channels {
        edit(ModelEdit::CreateChannel {
            id,
            repository: project.clone(),
            title: "Channel".into(),
            title_source: Default::default(),
            checkout: None,
        });
    }
    let move_to = |session: TerminalId, channel| {
        process_request(
            &host,
            1,
            ClientRequest::MovePane {
                pane: Some(CardId::from_uuid(session.as_uuid())),
                destination: PaneDestination::Channel(channel),
                operation: uuid::Uuid::new_v4(),
            },
        )
        .map(|(response, _, _)| match response {
            ServerResponse::PaneMoved(moved) => moved,
            response => panic!("unexpected move reply {response:?}"),
        })
    };

    let (session, running) = terminal(&host, &project, "cat");
    let opened = move_to(session.id, channels[0]).unwrap();
    assert!(opened.opened);
    assert_eq!(opened.pane.title, "project");
    assert_eq!(opened.pane.scope.as_deref(), Some(project.as_path()));
    let CardKind::Terminal(shown) = &opened.pane.kind else {
        panic!("not a terminal pane: {:?}", opened.pane)
    };
    assert_eq!(shown.id, session.id);
    assert!(
        shown.continuity.live_proof().is_some(),
        "a window attaches it"
    );
    assert!(!running.0.is_completed());

    // Named again, that pane moves on; there is never a second.
    let moved = move_to(session.id, channels[1]).unwrap();
    assert!(!moved.opened);
    assert_eq!(moved.pane.id, opened.pane.id);
    let model = snapshot(&host, None).unwrap();
    let panes: Vec<_> = model
        .views
        .iter()
        .flat_map(|view| view.panes.iter().map(move |pane| (&view.scope, pane.id)))
        .collect();
    assert_eq!(panes, [(&Scope::Channel(channels[1]), opened.pane.id)]);

    // One whose conversation has a pane is that pane's; once that pane is gone
    // it gets one of its own.
    let (returned, _still_running) = terminal(&host, &project, "cat");
    let handed_over = |card| {
        let mut state = host.lock().unwrap();
        state.terminals.get_mut(&returned.id).unwrap().chat_handoff =
            Some((card, TerminalId::new()));
    };
    handed_over(opened.pane.id);
    let refusal = move_to(returned.id, channels[0]).unwrap_err();
    assert!(
        refusal.message.contains("a pane of its own"),
        "{}",
        refusal.message
    );
    handed_over(CardId::new());
    assert!(move_to(returned.id, channels[0]).unwrap().opened);

    // One in no open project has no channel to go to.
    let (outside, _running) = terminal(&host, &elsewhere, "cat");
    let refusal = move_to(outside.id, channels[0]).unwrap_err();
    assert!(
        refusal.message.contains("no open project contains"),
        "{}",
        refusal.message
    );
}

#[test]
fn shared_view_publication_preserves_the_exact_worker_retirement_fence() {
    let (directory, host, _) = fixture();
    let edit = open_project(directory.path());
    process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    let (session, terminal) = terminal(&host, directory.path(), "exit 0");
    host.lock()
        .unwrap()
        .terminal_retirements
        .insert(session.id, Retirement::submitting(terminal.0.clone()));
    let edit = ModelEdit::SeedView {
        scope: Scope::Worktree {
            repository: directory.path().to_owned(),
            path: directory.path().to_owned(),
        },
        panes: vec![Pane {
            id: CardId::new(),
            title: "terminal".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Terminal(session.clone()),
        }],
        closed: vec![],
    };
    let before = snapshot(&host, None).unwrap();
    let error = process_request(
        &host,
        1,
        ClientRequest::EditWorkspaceModel { edit: edit.clone() },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable);
    assert_eq!(snapshot(&host, None).unwrap(), before);
    host.lock()
        .unwrap()
        .terminal_retirements
        .mutate(&session.id, |entry| {
            entry.failure = Some("retained worker".into());
        })
        .unwrap();
    process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    assert_eq!(snapshot(&host, None).unwrap().views.len(), 1);
}

/// `project close` sends the channels it showed the user. A window that
/// creates a channel after that read, before the close commits, must keep it:
/// the cascade may only take what was confirmed. Once the confirmed set
/// matches, watchers are told of the close as the plain close they fold.
#[test]
fn a_confirmed_project_close_cannot_take_a_channel_created_after_confirmation() {
    let (_directory, host, delivery) = fixture();
    // A removed checkout: the key alone must be enough to close it.
    let repository = std::path::PathBuf::from("/cagents-removed-checkout/.git");
    process_request(&host, 2, ClientRequest::WatchWorkspaceModel).unwrap();
    process_request(
        &host,
        1,
        ClientRequest::EditWorkspaceModel {
            edit: open_project(&repository),
        },
    )
    .unwrap();
    let confirmed = snapshot(&host, None).unwrap();
    assert!(
        confirmed.channels.is_empty(),
        "the CLI read an empty project"
    );
    let late = crate::model::ChannelId::new();
    process_request(
        &host,
        2,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: late,
                repository: repository.clone(),
                title: "created by another window".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let before = snapshot(&host, None).unwrap();
    let close = |channels: &[crate::model::ChannelId]| ClientRequest::EditWorkspaceModel {
        edit: ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: channels.iter().copied().collect(),
        },
    };
    let error = process_request(&host, 1, close(&[])).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict);
    assert!(error.retryable, "the CLI reads the project again");
    assert_eq!(
        snapshot(&host, None).unwrap(),
        before,
        "a refused close removes nothing"
    );
    process_request(&host, 1, close(&[late, crate::model::ChannelId::new()])).unwrap_err();
    assert_eq!(snapshot(&host, None).unwrap(), before);

    process_request(&host, 1, close(&[late])).unwrap();
    let after = snapshot(&host, None).unwrap();
    assert!(after.project(&repository).is_none());
    assert!(after.channel(late).is_none());
    delivery.close_after_drain();
    let last = std::iter::from_fn(|| delivery.pop())
        .filter_map(|envelope| match envelope.into_message() {
            ServerMessage::WorkspaceModelEdited { edit, effects, .. } => Some((edit, effects)),
            _ => None,
        })
        .last()
        .expect("the watching window is told of the close");
    assert_eq!(last.0, ModelEdit::CloseProject { repository });
    assert_eq!(last.1.removed_channels, [late]);
}

#[test]
fn project_close_distinguishes_late_publication_from_replayed_creation() {
    let (directory, host, _) = fixture();
    let repository = directory.path().canonicalize().unwrap().join("project");
    let open = open_project(&repository);
    let apply =
        |client, edit| process_request(&host, client, ClientRequest::ApplyWorkspaceEdit { edit });
    apply(1, open.clone()).unwrap();
    let registered = crate::model::ChannelId::new();
    let unpublished = crate::model::ChannelId::new();
    let create = |id| ModelEdit::CreateChannel {
        id,
        repository: repository.clone(),
        title: "Work".into(),
        title_source: Default::default(),
        checkout: None,
    };
    apply(2, create(registered)).unwrap();
    let held_publication = create(unpublished);

    apply(
        1,
        ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: [registered].into(),
        },
    )
    .unwrap();
    assert!(apply(2, held_publication.clone()).is_err());
    apply(2, open).unwrap();
    let closed = snapshot(&host, None).unwrap();
    assert!(closed.project(&repository).is_none());
    assert!(closed.channels.is_empty());
    assert!(closed.closed_projects.contains(&repository));

    let reopen_unless = |withdrawn: bool| {
        super::reopen_observed_project(
            &host,
            1,
            repository.clone(),
            "Reopened".into(),
            crate::model::ProjectKind::Git,
            crate::workspace_model::ProjectCloseObservation {
                registry: closed.identity,
                through: closed.sequence,
            },
            move || withdrawn,
        )
    };
    let reopen = || reopen_unless(false);
    // A reopen its requester withdrew while it waited leaves no trace.
    let withdrawn = reopen_unless(true).unwrap_err();
    assert_eq!(withdrawn.code, ProtocolErrorCode::InvalidRequest);
    assert!(!withdrawn.retryable);
    assert_eq!(snapshot(&host, None).unwrap(), closed);
    let receipt = reopen().unwrap();
    assert!(
        receipt
            .effects
            .projects
            .iter()
            .any(|project| project.repository == repository)
    );
    apply(2, create(registered)).unwrap();
    apply(2, held_publication).unwrap();
    let reopened = snapshot(&host, None).unwrap();
    assert!(reopened.channel(registered).is_none());
    assert!(reopened.channel(unpublished).is_some());

    apply(
        2,
        ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: [unpublished].into(),
        },
    )
    .unwrap();
    let refusal = reopen().unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::InvalidRequest);
    assert!(!refusal.retryable);
    assert!(
        snapshot(&host, None)
            .unwrap()
            .closed_projects
            .contains(&repository)
    );
}

#[test]
fn an_edit_rebases_only_a_typed_precondition_refusal() {
    let (directory, host, _) = fixture();
    let writer = writer(&host).unwrap();
    let mut registry = writer.lock().unwrap();
    let edit = open_project(directory.path());

    for (failure, code, retryable) in [
        (
            EditError::SourceConflict,
            ProtocolErrorCode::ViewConflict,
            true,
        ),
        (
            EditError::Store(Registry::VIEW_SOURCE_CONFLICT.to_owned()),
            ProtocolErrorCode::Internal,
            false,
        ),
    ] {
        let result =
            apply_delta_guarded::<()>(&mut registry, &edit, None, None, |_, _| Err(failure));
        let refusal = result.expect_err("the edit was refused");
        assert_eq!(refusal.code, code);
        assert_eq!(refusal.message, Registry::VIEW_SOURCE_CONFLICT);
        assert_eq!(refusal.retryable, retryable);
        assert!(registry.model().unwrap().projects.is_empty());
    }
}

/// SQLite's own report of a full disk refuses nothing about the edit, which
/// applies as it stands once there is room.
#[test]
fn an_edit_a_full_disk_refused_can_be_asked_again() {
    let (directory, host, _) = fixture();
    let writer = writer(&host).unwrap();
    let mut registry = writer.lock().unwrap();
    let edit = open_project(directory.path());
    let refusal = apply_delta_guarded::<()>(&mut registry, &edit, None, None, |_, connection| {
        let full = connection
            .execute_batch(
                "PRAGMA max_page_count = 1; CREATE TABLE filler AS SELECT zeroblob(1000000)",
            )
            .expect_err("the store has no room");
        connection
            .execute_batch("PRAGMA max_page_count = 1073741823")
            .unwrap();
        Err(EditError::Store(full.to_string()))
    })
    .expect_err("the edit was refused");
    assert_eq!(refusal.code, ProtocolErrorCode::StoreBusy);
    assert!(refusal.retryable);
    assert!(crate::terminal_ipc::says_disk_is_full(&refusal.message));
    assert!(registry.model().unwrap().projects.is_empty());

    apply_delta(&mut registry, &edit).unwrap();
    assert_eq!(registry.model().unwrap().projects.len(), 1);
}

#[test]
fn a_confirmed_project_close_uses_the_key_even_if_it_now_resolves_elsewhere() {
    let (directory, host, _) = fixture();
    let stored = directory.path().join("missing-project");
    let other = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("other-project");
    std::fs::create_dir(&other).unwrap();
    let mut channels = Vec::new();
    for repository in [&stored, &other] {
        process_request(
            &host,
            1,
            ClientRequest::EditWorkspaceModel {
                edit: open_project(repository),
            },
        )
        .unwrap();
        let id = crate::model::ChannelId::new();
        process_request(
            &host,
            1,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: repository.clone(),
                    title: "Kept until confirmed".into(),
                    title_source: Default::default(),
                    checkout: None,
                },
            },
        )
        .unwrap();
        channels.push(id);
    }
    std::os::unix::fs::symlink(&other, &stored).unwrap();
    let request = |channel| ClientRequest::ApplyWorkspaceEdit {
        edit: ModelEdit::CloseConfirmedProject {
            repository: stored.clone(),
            channels: [channel].into_iter().collect(),
        },
    };
    let before = snapshot(&host, None).unwrap();
    let error = process_request(&host, 1, request(channels[1])).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict);
    assert_eq!(snapshot(&host, None).unwrap(), before);

    process_request(&host, 1, request(channels[0])).unwrap();
    let after = snapshot(&host, None).unwrap();
    assert!(after.project(&stored).is_none());
    assert!(after.channel(channels[0]).is_none());
    assert!(after.project(&other).is_some());
    assert!(after.channel(channels[1]).is_some());
}
