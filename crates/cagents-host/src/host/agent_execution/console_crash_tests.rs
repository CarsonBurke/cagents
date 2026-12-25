//! A daemon that dies at any point while it replaces an agent's console leaves
//! an agent that goes on, whose pane shows the console it really has.
use super::{EXECUTION_CLIENT, SharedRegistry, consoles, mailbox::Courier, process, registry};
use crate::{
    agent::Provider,
    agent_execution::{
        Agent, Authority, Destination, HostedSession, Operation, Run, Spec, State, Submit, Surface,
        Target, same_terminal_process,
    },
    chat::{Session, runtime::Handle},
    daemon::HostLease,
    host::{
        chat::{
            console_relaunch_tests::{
                CONSOLE_PROGRAM, executable, fail_after_for_test, fixture_root, notified,
                run_ended, submit_after, wait,
            },
            retained_actor_tests::install_provider,
            retained_resolution_tests::stop_fixture_process,
        },
        model::Registry,
        notifications::Broker,
        state::{HostLock, HostState, SharedHost},
    },
    model::{
        AgentId, CardId, CardKind, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind,
        TerminalId, TerminalSession,
    },
    workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The installation of a test, across the daemons it starts.
struct Fixture {
    root: PathBuf,
    agent: AgentId,
    prompts: usize,
    last: Option<Run>,
}

/// A daemon with one agent in a terminal, which has finished a turn.
struct Daemon {
    host: SharedHost,
    registry: SharedRegistry,
    courier: Courier,
    _notifications: Broker,
    _lease: HostLease,
}

impl Daemon {
    /// Starts as the daemon does, with what the last one left.
    fn start(root: &Path, name: &str) -> Self {
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("console-fixture"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(name),
        };
        let lease = HostLease::acquire(&paths, &proof).unwrap();
        let mut model = Registry::at(&root.join("registry.sqlite3")).unwrap();
        model
            .apply(&ModelEdit::OpenProject {
                repository: root.join("project"),
                name: "Console fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let mut state = HostState::new(proof);
        state.enable_holder_recovery();
        state.install_model(model);
        let host = Arc::new(HostLock::new(state));
        let notifications = notified(&host);
        crate::host::update_recovery::restore_ordinary(&host).unwrap();
        Self {
            registry: registry(&host).unwrap(),
            courier: Courier::start(&host).unwrap(),
            _notifications: notifications,
            _lease: lease,
            host,
        }
    }

    /// Ends as a killed daemon does: what it had runs on, or ends by itself.
    fn kill(self) {
        {
            let state = self.host.lock().unwrap();
            for chat in state.chats.values() {
                let handle = chat.handle();
                let preserved = handle.preserve_for_restart();
                // A helper that was killed too has nothing to preserve.
                let helper = handle.actor_identity().unwrap().record;
                assert!(preserved.is_ok() || helper.holder.exited(), "{preserved:?}");
            }
            for terminal in state.terminals.values() {
                if !terminal.handle.is_completed() {
                    let preserved = terminal.handle.preserve_for_restart();
                    let holder = terminal.handle.holder_identity().unwrap();
                    assert!(preserved.is_ok() || holder.holder.exited(), "{preserved:?}");
                }
            }
        }
        drop(self.courier);
    }

    fn agent(&self, id: AgentId) -> Agent {
        self.registry.lock().unwrap().agent(id).unwrap()
    }

    fn chat(&self, id: AgentId) -> (Session, crate::chat::runtime::Handle) {
        let session = self.agent(id).session.unwrap().id();
        let state = self.host.lock().unwrap();
        let record = state
            .chats
            .get(&session)
            .unwrap_or_else(|| panic!("the agent isn't here: {:?}", held(&state, session)));
        (record.current_session(), record.handle())
    }

    fn shown(&self, id: AgentId) -> CardKind {
        let card = CardId::from_uuid(id.as_uuid());
        let model = self.registry.lock().unwrap().model().unwrap();
        let mut panes = model.views.into_iter().flat_map(|view| view.panes);
        panes.find(|pane| pane.id == card).unwrap().kind
    }

    /// The agent runs here, and its record, its pane and its helper agree on
    /// its console. Returns it.
    fn settled(&self, id: AgentId) -> Option<TerminalSession> {
        let (session, handle) = self.chat(id);
        let agent = self.agent(id);
        assert!(!self.host.lifecycle().holds_originals());
        let owner = handle.actor_identity().unwrap().record;
        let helper = Handle::inspect_remote(&owner, self.host.proof().clone()).unwrap();
        let paired = helper.source.terminal.as_deref();
        assert_eq!(helper.paired_holder.is_some(), paired.is_some());
        let shown = self.shown(id);
        match &agent.console {
            Some(console) => {
                assert!(paired.is_some_and(|paired| same_terminal_process(paired, console)));
                assert!(
                    matches!(&shown, CardKind::Terminal(shown) if same_terminal_process(shown, console)),
                    "the pane shows {shown:?}, but the agent has {console:?}"
                );
                let state = self.host.lock().unwrap();
                assert!(!state.terminals[&console.id].handle.is_completed());
            }
            None => {
                assert!(paired.is_none(), "the helper has {paired:?}");
                assert!(
                    matches!(&shown, CardKind::Chat(shown) if shown.id == session.id),
                    "the pane shows {shown:?}, but the agent has no console"
                );
            }
        }
        agent.console
    }

    fn holders(&self, id: AgentId) -> Vec<crate::daemon::holder_registry::Record> {
        let (session, handle) = self.chat(id);
        let state = self.host.lock().unwrap();
        let console = state.terminals.get(&session.id);
        let console = console.and_then(|record| record.handle.holder_identity().cloned());
        let actor = handle.actor_identity().unwrap().record;
        std::iter::once(actor).chain(console).collect()
    }
}

fn held(state: &HostState, id: TerminalId) -> Option<&str> {
    state.held_agent(id).map(|held| held.reason.as_str())
}

impl Fixture {
    /// `None` in the test itself, which runs this in a process of its own.
    fn start() -> Option<(Self, Daemon)> {
        if crate::retained_fixture::run_isolated() {
            return None;
        }
        let root = fixture_root("new/cagents")?;
        // A failure shows what the daemon logged on its way there.
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .try_init();
        install_provider(&root.join("bin/claude"));
        executable(&root.join("new/cagents"), CONSOLE_PROGRAM);
        // A conversation that opens again reads Claude's own record.
        fs::write(root.join("persist-history"), "").unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        fs::write(root.join("console-lock-path"), paths.lock.to_str().unwrap()).unwrap();
        let daemon = Daemon::start(&root, "one");
        let submit = Submit {
            name: Some("console-fixture".into()),
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: root.join("project"),
                    directory: root.join("project"),
                    placement: None,
                },
                surface: Surface::Terminal,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Start".into(),
            idempotency_key: "start".into(),
        };
        let run = super::submit(&daemon.host, &Authority::default(), submit)
            .unwrap()
            .run
            .id;
        let ended = run_ended(&daemon.registry, &root, run);
        assert_eq!(ended.state, State::Succeeded, "{ended:?}");
        let agent = daemon.agent(ended.agent);
        let pane = Pane {
            id: CardId::from_uuid(agent.id.as_uuid()),
            title: "Working console".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.4,
            kind: CardKind::Terminal(agent.console.clone().unwrap()),
            scope: None,
        };
        daemon
            .registry
            .lock()
            .unwrap()
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(agent.channel().unwrap()),
                panes: vec![pane],
                closed: vec![],
            })
            .unwrap();
        daemon.settled(agent.id).unwrap();
        let fixture = Self {
            root,
            agent: agent.id,
            prompts: 1,
            last: Some(ended),
        };
        Some((fixture, daemon))
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.root.join(name)).map_or_else(
            |_| Vec::new(),
            |text| text.lines().map(str::to_owned).collect(),
        )
    }

    /// The agent answers a prompt once, in the only console that runs.
    fn goes_on(&mut self, daemon: &Daemon, launches: usize) {
        self.prompts += 1;
        let mut ended = self.last.take().unwrap();
        // A machine busy with other processes can keep the check that an old
        // console ended from finishing, and the refusal says to prompt again.
        for attempt in 1..=10 {
            let text = format!("Prompt {} ({attempt})", self.prompts);
            let run = submit_after(&daemon.host, self.agent, &text, &ended);
            ended = run_ended(&daemon.registry, &self.root, run);
            let refused = ended.result.diagnostic.as_deref();
            if !refused.is_some_and(|refused| refused.contains("In a moment, send")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert_eq!(ended.state, State::Succeeded, "{ended:?}");
        self.last = Some(ended);
        assert_eq!(self.lines("prompts").len(), self.prompts);
        assert_eq!(self.lines("launches").len(), launches);
        daemon
            .settled(self.agent)
            .expect("the agent has no console");
        self.one_console_runs();
    }

    fn one_console_runs(&self) {
        let mut running = Vec::new();
        wait(
            || {
                running = self.lines("new-views");
                running.retain(|pid| {
                    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty())
                });
                running.len() == 1
            },
            "not exactly one console runs",
        );
    }

    fn put_away(&self, daemon: &Daemon) -> Result<Session, String> {
        let (session, handle) = daemon.chat(self.agent);
        consoles::put_away(&daemon.host, session.id, &handle)
    }

    fn close(self, daemon: Daemon) {
        let holders = daemon.holders(self.agent);
        process(
            &daemon.host,
            Authority::default(),
            Operation::Close(self.agent),
        )
        .unwrap();
        for holder in holders {
            wait(|| holder.root.exited(), "closing the agent left it running");
        }
        daemon.kill();
    }
}

/// The helper gave the console up, and nothing saved that.
#[test]
fn a_daemon_killed_before_it_saved_that_a_console_ended_leaves_an_agent_that_goes_on() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    fail_after_for_test("end");
    let error = fixture.put_away(&daemon).unwrap_err();
    assert!(error.contains("fixture crash"), "{error}");
    assert!(daemon.agent(fixture.agent).console.is_some());
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    assert_eq!(daemon.settled(fixture.agent), None);
    fixture.goes_on(&daemon, 1);
    fixture.close(daemon);
}

/// Its next prompt opens a console, which its pane shows again.
#[test]
fn a_daemon_killed_before_the_next_console_leaves_a_pane_that_shows_it_once_it_opens() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    fixture.put_away(&daemon).unwrap();
    assert_eq!(daemon.settled(fixture.agent), None);
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    assert_eq!(daemon.settled(fixture.agent), None);
    fixture.goes_on(&daemon, 1);
    fixture.close(daemon);
}

/// The next console started, and neither the helper nor the agent has it.
#[test]
fn a_console_its_daemon_never_paired_gives_way_to_one_that_is() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    let console = daemon.agent(fixture.agent).console.unwrap();
    fixture.put_away(&daemon).unwrap();
    {
        let mut state = daemon.host.lock().unwrap();
        let record = state.chats.get_mut(&console.id).unwrap();
        record.console_recipe = Some(console.launch.clone());
    }
    crate::host::state::spawn_terminal_view_owned(
        &daemon.host,
        EXECUTION_CLIENT,
        crate::terminal_ipc::TerminalDescriptor::relaunchable(console.id, console.launch, None)
            .session,
        Default::default(),
        None,
        true,
    )
    .unwrap();
    wait(
        || fixture.lines("new-views").len() == 2,
        "the next console never started",
    );
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    assert_eq!(daemon.settled(fixture.agent), None);
    fixture.goes_on(&daemon, 1);
    fixture.close(daemon);
}

/// The helper has the next console, and the agent's record doesn't.
#[test]
fn a_console_its_daemon_never_recorded_is_the_agents_again() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    let alone = fixture.put_away(&daemon).unwrap();
    consoles::open(&daemon.host, alone.id, None);
    let console = daemon.settled(fixture.agent).unwrap();
    daemon
        .registry
        .lock()
        .unwrap()
        .unbind_agent_console(fixture.agent, &alone, &console)
        .unwrap();
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    assert!(daemon.settled(fixture.agent).is_some());
    fixture.one_console_runs();
    fixture.goes_on(&daemon, 1);
    fixture.close(daemon);
}

/// The daemon goes on, and what it does next saves what it couldn't.
#[test]
fn a_console_whose_end_was_not_saved_is_dropped_by_the_next_step() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    fail_after_for_test("end");
    fixture.put_away(&daemon).unwrap_err();
    fixture.goes_on(&daemon, 1);

    fail_after_for_test("end");
    fixture.put_away(&daemon).unwrap_err();
    let alone = fixture.put_away(&daemon).unwrap();
    assert_eq!(daemon.settled(fixture.agent), None);
    consoles::open(&daemon.host, alone.id, None);
    assert!(daemon.settled(fixture.agent).is_some());

    fail_after_for_test("end");
    fixture.put_away(&daemon).unwrap_err();
    consoles::open(&daemon.host, alone.id, None);
    assert!(daemon.settled(fixture.agent).is_some());
    fixture.one_console_runs();
    fixture.goes_on(&daemon, 1);
    fixture.close(daemon);
}

/// Everything was killed while a daemon replaced the console. The process that
/// goes on has its own, which a later daemon can replace in turn.
#[test]
fn a_replacement_that_was_cut_short_leaves_the_next_console_replaceable() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    let holders = daemon.holders(fixture.agent);
    daemon.kill();

    let agent = fixture.agent;
    fail_after_for_test("unpair");
    let daemon = Daemon::start(&fixture.root, "two");
    let relaunch = |daemon: &Daemon| {
        let registry = daemon.registry.lock().unwrap();
        registry.agent_console_relaunch(agent).unwrap()
    };
    assert!(relaunch(&daemon).is_some());
    for holder in &holders {
        for process in [&holder.holder, &holder.root] {
            stop_fixture_process(process);
            wait(|| process.exited(), "a killed process stayed alive");
        }
    }
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "three");
    fixture.goes_on(&daemon, 2);
    assert!(relaunch(&daemon).is_none());
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "four");
    assert!(daemon.settled(fixture.agent).is_some());
    fixture.goes_on(&daemon, 2);
    fixture.close(daemon);
}

impl Fixture {
    /// Moves the agent to another account, as when its own reached a limit.
    fn moves(&self, daemon: &Daemon) {
        let (source, moved) = self.try_move(daemon);
        let Ok(crate::terminal_ipc::ServerResponse::ChatAttached { session, .. }) = moved else {
            panic!("the agent did not move: {moved:?}");
        };
        super::resume::save_pane(&daemon.host, &daemon.registry, &source, &session);
        consoles::open(&daemon.host, session.id, None);
    }

    /// What it left, and how its next process started.
    fn try_move(
        &self,
        daemon: &Daemon,
    ) -> (
        Session,
        Result<crate::terminal_ipc::ServerResponse, crate::terminal_ipc::ProtocolError>,
    ) {
        use crate::account::routing::Hold;
        let home = self.root.join("home/alternate-claude");
        fs::create_dir_all(&home).unwrap();
        let (_, handle) = daemon.chat(self.agent);
        let source = self.put_away(daemon).unwrap();
        let mut replacement = source.account_successor();
        if Hold::recorded(&replacement.launch.recipe).is_none() {
            Hold::Preferred.record(&mut replacement.launch.recipe);
        }
        let home = home.to_str().unwrap().into();
        let environment = &mut replacement.launch.recipe.environment;
        environment.insert("CLAUDE_CONFIG_DIR".into(), home);
        let generation = handle.snapshot(None).unwrap().generation;
        let moved = crate::host::chat::recover_account(
            &daemon.host,
            EXECUTION_CLIENT,
            source.clone(),
            replacement,
            Some(crate::host::chat::AutomaticSwitch {
                generation,
                shared: None,
                until: std::time::Instant::now(),
                withdrawn: &|| false,
                chosen: false,
                keeps_settings: false,
                carried_queue: None,
            }),
            Default::default(),
        );
        (source, moved)
    }
}

#[test]
fn an_agent_that_moved_to_another_account_keeps_a_console_through_a_killed_daemon() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    fixture.moves(&daemon);
    assert!(daemon.settled(fixture.agent).is_some());
    daemon.kill();

    // Killed right after the move, and again once it has worked there.
    let mut daemon = Daemon::start(&fixture.root, "two");
    for next in ["three", "four"] {
        assert!(daemon.settled(fixture.agent).is_some());
        fixture.one_console_runs();
        fixture.goes_on(&daemon, 2);
        daemon.kill();
        daemon = Daemon::start(&fixture.root, next);
    }
    assert!(daemon.settled(fixture.agent).is_some());
    fixture.close(daemon);
}

/// The process it left ended after a turn that failed, as at a usage limit. The
/// next daemon finds that one's helper too, which holds nothing any more.
#[test]
fn an_agent_that_moved_after_a_failed_turn_goes_on_through_a_killed_daemon() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    fs::write(fixture.root.join("fail-turn"), "").unwrap();
    let last = fixture.last.take().unwrap();
    let run = submit_after(&daemon.host, fixture.agent, "Fails", &last);
    let ended = run_ended(&daemon.registry, &fixture.root, run);
    assert_eq!(ended.state, State::Failed, "{ended:?}");
    fixture.last = Some(ended);
    fixture.prompts += 1;
    let (original, handle) = daemon.chat(fixture.agent);
    let left = handle.actor_identity().unwrap().record;
    drop(handle);
    fixture.moves(&daemon);
    // Whichever helper the next daemon happens to find first, this one claims
    // nothing.
    let proof = daemon.host.lock().unwrap().proof().clone();
    let left = Handle::inspect_remote(&left, proof).unwrap().state;
    assert!(left.close.exited);
    assert!(!left.owns_work);
    let (successor, handle) = daemon.chat(fixture.agent);
    let actor = handle.actor_identity().unwrap();
    drop(handle);
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    let (session, handle) = daemon.chat(fixture.agent);
    assert_eq!(session.id, successor.id);
    assert_eq!(handle.actor_identity().unwrap(), actor);
    drop(handle);
    let state = daemon.host.lock().unwrap();
    assert!(!state.chats.contains_key(&original.id));
    drop(state);
    fixture.goes_on(&daemon, 2);
    fixture.close(daemon);
}

/// A start can fail once it dropped the console of an agent that was killed,
/// as when a process it has to rule out can't be read for a moment.
#[test]
fn an_agent_whose_console_was_dropped_by_a_failed_start_goes_on() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    for holder in &daemon.holders(fixture.agent) {
        for process in [&holder.holder, &holder.root] {
            stop_fixture_process(process);
            wait(|| process.exited(), "a killed process stayed alive");
        }
    }
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    let agent = daemon.agent(fixture.agent);
    let Some(HostedSession::Chat(session)) = &agent.session else {
        panic!("the agent has no conversation: {agent:?}");
    };
    assert!(session.terminal.is_some());
    let console = agent.console.as_ref().unwrap();
    daemon
        .registry
        .lock()
        .unwrap()
        .unbind_agent_console(agent.id, session, console)
        .unwrap();
    fixture.goes_on(&daemon, 2);
    fixture.close(daemon);
}

/// Its console was put away for a move that didn't happen, no other could be
/// opened, and then its provider ended while its helper stayed.
#[test]
fn an_agent_whose_provider_ended_after_its_console_was_put_away_goes_on() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    fixture.put_away(&daemon).unwrap();
    let agent = daemon.agent(fixture.agent);
    assert!(agent.console.is_none());
    let Some(HostedSession::Chat(session)) = &agent.session else {
        panic!("the agent has no conversation: {agent:?}");
    };
    assert!(session.terminal.is_some(), "its record names the console");
    let (_, handle) = daemon.chat(fixture.agent);
    let helper = handle.actor_identity().unwrap().record;
    stop_fixture_process(&helper.root);
    wait(|| handle.is_completed(), "the provider never ended");
    assert!(helper.holder.is_current(), "its helper stays");
    drop(handle);
    fixture.goes_on(&daemon, 2);
    fixture.close(daemon);
}

/// The account it was to go on under can't start it, so it is opened again
/// where it was, though its record still names the console put away for that.
#[test]
fn an_agent_whose_move_failed_after_its_console_was_put_away_goes_on() {
    let Some((mut fixture, daemon)) = Fixture::start() else {
        return;
    };
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    let home = fixture.root.join("home/alternate-claude");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("refuse-start"), "").unwrap();
    let (_, moved) = fixture.try_move(&daemon);
    assert!(moved.is_err(), "{moved:?}");
    let agent = daemon.agent(fixture.agent);
    assert!(agent.console.is_none());
    let Some(HostedSession::Chat(session)) = &agent.session else {
        panic!("the agent has no conversation: {agent:?}");
    };
    assert!(session.terminal.is_some(), "its record names the console");
    fixture.goes_on(&daemon, 2);
    fixture.close(daemon);
}

/// Closing an agent needs no prompt first when everything of it was killed.
#[test]
fn an_agent_killed_with_its_provider_and_console_can_be_closed() {
    let Some((fixture, daemon)) = Fixture::start() else {
        return;
    };
    let holders = daemon.holders(fixture.agent);
    for holder in &holders {
        for process in [&holder.holder, &holder.root] {
            stop_fixture_process(process);
            wait(|| process.exited(), "a killed process stayed alive");
        }
    }
    daemon.kill();

    let daemon = Daemon::start(&fixture.root, "two");
    let mut closed = Err(String::new());
    for _ in 0..10 {
        let close = Operation::Close(fixture.agent);
        closed = process(&daemon.host, Authority::default(), close).map(drop);
        if closed.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    closed.unwrap();
    assert!(daemon.agent(fixture.agent).closed);
    assert_eq!(fixture.lines("launches").len(), 1);
    assert_eq!(fixture.lines("prompts").len(), 1);
    daemon.kill();
}
