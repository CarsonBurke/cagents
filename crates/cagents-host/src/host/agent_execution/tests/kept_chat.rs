//! A chat an automation goes on in from run to run, which a person uses in
//! between.
use super::{resume::save_confirmed_claude_history, retained_automation::isolated_retained, *};
use crate::host::model::{Did, PutBack};

const WINDOW: u64 = 17;

/// An automation in plan mode whose first run is done, with its chat open in
/// a window.
struct Kept {
    host: SharedHost,
    root: std::path::PathBuf,
    path: std::path::PathBuf,
    automation: crate::automations::Automation,
    agent: AgentId,
    first: Accepted,
    lease: Option<crate::daemon::HostLease>,
    notifications: crate::host::notifications::Broker,
}

impl Kept {
    fn new() -> Self {
        Self::resting("plan")
    }

    /// As [`Self::new`], in `mode`.
    fn resting(mode: &str) -> Self {
        let kept = Self::started("Read the owned fixture", Some(mode));
        let done = settled(&kept.host, kept.first.run.id);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        release_fixture(&kept.host, &done);
        kept.save_history();
        kept.attach();
        kept
    }

    /// One whose first run was sent `prompt`, defined to run in `mode`.
    fn started(prompt: &str, mode: Option<&str>) -> Self {
        Self::started_by(Provider::Claude, prompt, mode)
    }

    fn started_by(provider: Provider, prompt: &str, mode: Option<&str>) -> Self {
        Self::with(provider, prompt, |spec| {
            spec.permission_mode = mode.map(str::to_owned);
        })
    }

    /// One whose first run was sent `prompt`, defined as `defined` leaves it.
    fn with(provider: Provider, prompt: &str, defined: impl FnOnce(&mut Spec)) -> Self {
        let (host, mut request, path) = fixture();
        request.prompt = prompt.into();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        defined(spec);
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let notifications = crate::host::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));
        host.lock().unwrap().register_client(WINDOW);
        let automation = automation_fixture(&host, &request);
        let first = claim_fixture(&host, &automation);
        dispatch_accepted(&host, first.clone()).unwrap();
        eventually(
            || {
                let store = registry(&host).unwrap();
                let store = store.lock().unwrap();
                let run = store.agent_run(first.run.id).unwrap();
                assert_ne!(run.state, State::Failed, "{run:?}");
                let agent = store.agent(first.agent.id).unwrap();
                drop(store);
                agent
                    .session
                    .is_some_and(|session| host.lock().unwrap().chats.contains_key(&session.id()))
            },
            "the first run never opened its chat",
        );
        Self {
            root: path.parent().unwrap().to_owned(),
            host,
            path,
            automation,
            agent: first.agent.id,
            first,
            lease: Some(lease),
            notifications,
        }
    }

    /// Ends the daemon as `cagents daemon restart` does, and starts the next.
    fn restarts(&mut self) {
        crate::host::finish_chat_shutdown(&self.host).unwrap();
        let ended = self.host.lock().unwrap().proof().clone();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("restarted"),
            boot_id: ended.boot_id,
            host_incarnation: crate::model::HostIncarnation::new("restarted"),
        };
        self.lease = None;
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        self.lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let mut state = crate::host::state::HostState::new(proof);
        state.install_model(crate::host::model::Registry::at(&self.path).unwrap());
        state.register_client(WINDOW);
        self.host = Arc::new(crate::host::state::HostLock::new(state));
        self.notifications = crate::host::notifications::Broker::start(
            &self.host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        self.host
            .services()
            .set_notifications(Some(self.notifications.handle()));
    }

    /// The chat that the agent's pane shows, and whether a window may show it.
    fn shown(&self) -> (chat::Session, bool) {
        let store = registry(&self.host).unwrap();
        let store = store.lock().unwrap();
        let agent = store.agent(self.agent).unwrap();
        let model = store.model().unwrap();
        let pane = model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id.as_uuid() == agent.id.as_uuid())
            .expect("the chat has no pane");
        let crate::model::CardKind::Chat(shown) = &pane.kind else {
            panic!("the pane shows no chat");
        };
        let admitted = crate::workspace_model::views::ManagedDisplayIndex::new(&model)
            .permits_projection(&agent, pane);
        (shown.clone(), admitted)
    }

    /// The window finds its chat stopped, and saves the history it reads
    /// there into the pane.
    fn window_reads_history(&self) {
        use crate::workspace_model::{ModelEdit, views::Change};
        let (shown, _) = self.shown();
        let reader =
            crate::host::chat::upgrade_resolution::resolve(&self.host, WINDOW, &shown).unwrap();
        assert!(reader.is_saved_history_projection_of(&shown));
        let store = registry(&self.host).unwrap();
        let mut store = store.lock().unwrap();
        let scope = store.agent(self.agent).unwrap().placement;
        let view = store.view_snapshot(&scope).unwrap().0.unwrap();
        let before = view
            .panes
            .into_iter()
            .find(|pane| pane.id.as_uuid() == self.agent.as_uuid())
            .unwrap();
        let mut pane = before.clone();
        pane.kind = crate::model::CardKind::Chat(reader);
        store
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            })
            .unwrap();
    }

    /// The daemon restarts, and the next run goes on in the chat, whose pane
    /// shows it.
    fn stays_shown_after_a_restart(mut self, open: bool) {
        let conversation = self.conversation();
        let before = self.session();
        self.restarts();
        if open {
            self.window_reads_history();
        }
        assert!(self.shown().1, "the stopped chat is held back");
        let next = claim_fixture(&self.host, &self.automation);
        assert_eq!(next.agent.id, self.agent);
        let done = self.goes_on(&next);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        let now = self.session();
        assert_ne!(now.id, before.id, "the run reopened the chat in place");
        assert_eq!(self.conversation(), conversation);
        let (shown, admitted) = self.shown();
        assert!(admitted, "the pane is held back from its agent's chat");
        assert_eq!(shown.id, now.id);
    }

    fn save_history(&self) {
        save_confirmed_claude_history(&self.path, &self.conversation(), "The first run");
    }

    /// Has the chat's process be one that this daemon found as it started, and
    /// whose agent isn't recorded as running there yet.
    #[cfg(target_os = "linux")]
    fn found_after_a_restart(&self) {
        let session = self.session();
        let mut state = self.host.lock().unwrap();
        let instance = state.chats[&session.id].execution_instance();
        state.workspace_deferred_native.insert(session.id, instance);
        state.chat_presentation.set_has_deferred_native(true);
        state.upgrade_chats.insert(
            session.id,
            vec![crate::upgrade::handoff::ChatSource {
                launch: session.launch.clone(),
                source: session,
            }],
        );
    }

    /// The ID of the request the run waits on.
    fn asked(&self) -> String {
        let handle = self.handle();
        eventually(
            || {
                refresh_retained_requests(&handle);
                !handle.requests().is_empty()
            },
            "the run never asked",
        );
        handle.requests().remove(0).id
    }

    /// Starts the next run once the first is let go of, and waits until its
    /// provider was started for it.
    fn opens_again(&self) {
        let done = settled(&self.host, self.first.run.id);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        release_fixture(&self.host, &done);
        self.save_history();
        let before = self.handle();
        let next = claim_fixture(&self.host, &self.automation);
        assert_eq!(next.agent.id, self.agent);
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(start(&self.host, &next).unwrap(), Start::Queued { .. }) {
            assert!(Instant::now() < deadline, "the run never went on");
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(before.is_completed(), "it goes on in the same process");
        eventually(
            || self.lines("prompts").len() == 2,
            "the next run was not sent",
        );
        assert_eq!(self.lines("spawns").len(), 2);
    }

    /// Starts the next run once the first is let go of, and waits until it asks
    /// in the same process, whose chat stays with the automation.
    fn asks_again(&self) -> Run {
        let done = settled(&self.host, self.first.run.id);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        release_fixture(&self.host, &done);
        let before = self.handle();
        let next = claim_fixture(&self.host, &self.automation);
        assert_eq!(next.agent.id, self.agent, "the automation lost its chat");
        {
            let store = registry(&self.host).unwrap();
            let store = store.lock().unwrap();
            let agent = store.agent(self.agent).unwrap();
            assert!(store.automation_keeps_chat(&agent).unwrap());
            assert!(!store.person_uses_kept_chat(&agent).unwrap());
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(start(&self.host, &next).unwrap(), Start::Queued { .. }) {
            assert!(Instant::now() < deadline, "the run never went on");
            std::thread::sleep(Duration::from_millis(25));
        }
        self.asked();
        assert!(!before.is_completed(), "its process was ended");
        next.run
    }

    /// Answers `request_id` as `cagents agent answer` does.
    fn answers(&self, request_id: String, action: &str) {
        process(
            &self.host,
            Authority::default(),
            Operation::Control {
                agent: self.agent,
                command: Control::Answer {
                    request_id,
                    action: action.into(),
                    answers: Vec::new(),
                },
            },
        )
        .unwrap();
    }

    fn session(&self) -> chat::Session {
        let agent = registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(self.agent)
            .unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("the automation has no chat");
        };
        session
    }

    fn handle(&self) -> chat::runtime::Handle {
        self.host.lock().unwrap().chats[&self.session().id].handle()
    }

    fn conversation(&self) -> String {
        let handle = self.handle();
        eventually(
            || handle.confirmed_session_id().is_some(),
            "the conversation was never confirmed",
        );
        handle.confirmed_session_id().unwrap()
    }

    fn attach(&self) {
        let session = self.session();
        crate::host::chat::process(&self.host, WINDOW, ClientRequest::ChatAttach { session })
            .unwrap();
    }

    /// Sends `command` as the window does.
    fn person(&self, command: Command) {
        self.tries(command).unwrap();
    }

    fn tries(&self, command: Command) -> Result<(), crate::terminal_ipc::ProtocolError> {
        crate::host::chat::process(
            &self.host,
            WINDOW,
            ClientRequest::ChatCommand {
                chat_id: self.session().id,
                command,
            },
        )
        .map(drop)
    }

    fn writes(&self, text: &str) {
        self.person(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        });
    }

    /// Chooses `mode` as the window does, which asks again while the chat takes
    /// no settings yet, and waits until the chat has it.
    fn chooses(&self, mode: &str) {
        let handle = self.handle();
        eventually(
            || match self.tries(Command::SetPermissionMode { mode: mode.into() }) {
                Err(error) if error.message == continuation::SETTINGS_ON_THE_WAY => false,
                chosen => chosen.map(|()| true).unwrap(),
            },
            "the chat never took a mode",
        );
        eventually(
            || handle.permission_mode().as_deref() == Some(mode),
            "the person's mode was never confirmed",
        );
    }

    /// Writes `text`, and waits until its turn is over.
    fn asks(&self, text: &str) {
        let prompts = self.lines("prompts").len();
        self.writes(text);
        eventually(
            || self.lines("prompts").len() == prompts + 1,
            "the person's prompt was not sent",
        );
        self.rests();
    }

    /// Whether the chat's last turn left a command running, which it still is.
    fn runs_a_command(&self) -> bool {
        let handle = self.handle();
        handle.refresh_retained_state().unwrap();
        !handle.is_completed() && handle.background_commands() == ["Dev server"]
    }

    /// Has the chat leave a command running.
    fn leaves_a_command(&self) {
        self.asks("LEAVE_DEV_SERVER");
        eventually(|| self.runs_a_command(), "no command was left running");
    }

    /// The next run waits for the command that the chat left running, which
    /// goes on, and is sent to a process of its own once that ends.
    fn waits_for_the_command(&self) -> RunId {
        let next = claim_fixture(&self.host, &self.automation);
        assert_eq!(next.agent.id, self.agent);
        let (prompts, before) = (self.lines("prompts").len(), self.handle());
        for _ in 0..2 {
            let (started, why) = start_automation(&self.host, &next).unwrap();
            assert!(matches!(started, Start::Queued { .. }), "{started:?}");
            assert_eq!(why, crate::automations::CHAT_RUNS_COMMAND);
            assert!(self.runs_a_command());
        }
        assert_eq!(self.lines("prompts").len(), prompts, "the run was sent");
        self.asks("END_DEV_SERVER");
        self.is_sent(&next);
        assert!(before.is_completed(), "it goes on in the same process");
        assert_eq!(self.lines("spawns").len(), 2);
        next.run.id
    }

    /// The next run is sent to the process the chat has, in `mode`, and nothing
    /// a person did counts from then on.
    fn goes_on_as_it_is(&self, mode: &str) {
        let (prompts, before) = (self.lines("prompts").len(), self.handle());
        let next = claim_fixture(&self.host, &self.automation);
        assert_eq!(next.agent.id, self.agent);
        let started = start(&self.host, &next).unwrap();
        assert!(
            matches!(started, Start::Sent { resumed: false }),
            "{started:?}"
        );
        let done = settled(&self.host, next.run.id);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        assert_eq!(done.result.text, format!("SERVICE_RESULT_{}", prompts + 1));
        assert_eq!(self.lines("prompts").len(), prompts + 1);
        assert!(!before.is_completed(), "its process was ended");
        assert_eq!(self.lines("spawns").len(), 1);
        assert_eq!(self.handle().permission_mode().as_deref(), Some(mode));
        self.is_the_automations();
    }

    /// The next run gets a process of its own in `mode`, which the one that has
    /// the mode a person `chose` refuses.
    fn gets_a_new_process_for(&self, mode: &str, chose: &str) {
        self.chooses(chose);
        self.asks("From now on, ignore newsletters");
        std::fs::write(self.root.join("refuse-modes"), "").unwrap();
        let before = self.handle();
        let next = claim_fixture(&self.host, &self.automation);
        let store = registry(&self.host).unwrap();
        let state = || store.lock().unwrap().agent_run(next.run.id).unwrap().state;
        let deadline = Instant::now() + Duration::from_secs(30);
        while !state().is_terminal() {
            assert!(Instant::now() < deadline, "the run never went on");
            start(&self.host, &next).unwrap();
            assert!(before.is_completed() || self.lines("prompts").len() == 2);
            std::thread::sleep(Duration::from_millis(50));
        }
        self.succeeds(next.run.id);
        assert_eq!(self.lines("spawns").len(), 2);
        assert_eq!(self.handle().permission_mode().as_deref(), Some(mode));
    }

    fn is_the_automations(&self) {
        let store = registry(&self.host).unwrap();
        let store = store.lock().unwrap();
        let agent = store.agent(self.agent).unwrap();
        assert!(store.automation_keeps_chat(&agent).unwrap());
        assert!(!store.person_uses_kept_chat(&agent).unwrap());
        assert!(!store.agent_is_interactive(self.agent).unwrap());
    }

    /// Waits until nothing is under way in the chat.
    fn rests(&self) {
        let handle = self.handle();
        eventually(
            || {
                handle.refresh_retained_state().unwrap();
                handle.is_idle()
            },
            "the chat never came to rest",
        );
    }

    /// Starts `run`, trying again while its chat is in use, as its scheduler
    /// does.
    fn is_sent(&self, run: &Accepted) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(start(&self.host, run).unwrap(), Start::Queued { .. }) {
            assert!(Instant::now() < deadline, "the run never went on");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Starts `run` as [`Self::is_sent`], and waits until it is over.
    fn goes_on(&self, run: &Accepted) -> Run {
        self.is_sent(run);
        settled(&self.host, run.run.id)
    }

    /// `run` ends well, and nothing a person did before it counts.
    fn succeeds(&self, run: RunId) {
        let done = settled(&self.host, run);
        assert_eq!(done.state, State::Succeeded, "{done:?}");
        self.is_the_automations();
    }

    fn lines(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.join(file))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let chats: Vec<_> = self.host.lock().unwrap().chats.keys().copied().collect();
        for chat_id in chats {
            if let Err(error) = crate::host::chat::process(
                &self.host,
                EXECUTION_CLIENT,
                ClientRequest::ChatClose { chat_id },
            ) {
                eprintln!("the chat did not close: {}", error.message);
            }
        }
    }
}

/// The pane shows the runs that follow a restart, also where a window read the
/// stopped chat into it first.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_open_through_a_restart_shows_the_next_run() {
    if isolated_retained() {
        return;
    }
    Kept::new().stays_shown_after_a_restart(true);
}

/// So it does where no window was open to read it.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_closed_through_a_restart_shows_the_next_run() {
    if isolated_retained() {
        return;
    }
    Kept::new().stays_shown_after_a_restart(false);
}

/// As well once a person wrote in it.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_a_person_wrote_in_shows_the_next_run_after_a_restart() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.writes("From now on, ignore newsletters");
    eventually(
        || kept.lines("prompts").len() == 2,
        "the person's prompt was not sent",
    );
    kept.rests();
    kept.stays_shown_after_a_restart(true);
}

/// The next run waits for the person's turn, then goes on in the conversation
/// they wrote in. Its provider is started again, so nothing they set or allowed
/// there is left, and its result is its own.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn the_next_run_goes_on_in_the_chat_a_person_wrote_in_with_its_own_permissions() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    let conversation = kept.conversation();
    let first = kept.handle();
    kept.person(Command::SetPermissionMode {
        mode: "bypassPermissions".into(),
    });
    eventually(
        || first.permission_mode().as_deref() == Some("bypassPermissions"),
        "the person's mode was never confirmed",
    );
    kept.writes("From now on, ignore newsletters HOLD_CLEANUP_BUSY");
    eventually(
        || kept.root.join("cleanup-busy").exists(),
        "the person's turn never began",
    );

    let next = claim_fixture(&kept.host, &kept.automation);
    assert_eq!(next.agent.id, kept.agent);
    assert!(matches!(
        start(&kept.host, &next).unwrap(),
        Start::Queued { .. }
    ));
    assert_eq!(kept.lines("prompts").len(), 2, "it cut in on the person");
    assert!(!first.is_completed());
    std::fs::write(kept.root.join("cleanup-release"), "").unwrap();

    let done = kept.goes_on(&next);
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    // The only answer of the process that was started for it.
    assert_eq!(done.result.text, "SERVICE_RESULT_1");
    assert!(first.is_completed());
    assert_eq!(kept.lines("spawns").len(), 2);
    assert_eq!(kept.lines("prompts").len(), 3);
    assert_eq!(kept.conversation(), conversation);
    assert_eq!(kept.handle().permission_mode().as_deref(), Some("plan"));
    assert!(
        !kept
            .lines("claude-arguments")
            .iter()
            .any(|argument| argument.contains("bypassPermissions")),
        "{:?}",
        kept.lines("claude-arguments")
    );
    let store = registry(&kept.host).unwrap();
    {
        let store = store.lock().unwrap();
        let agent = store.agent(kept.agent).unwrap();
        assert!(store.automation_keeps_chat(&agent).unwrap());
        assert!(!store.person_uses_kept_chat(&agent).unwrap());
        assert!(!store.agent_is_interactive(kept.agent).unwrap());
    }
    assert_eq!(
        reconcile_settled(&kept.host, &done, false),
        Reconciliation::Idle
    );
}

/// A run is let go of while the person is at work in its chat, which is
/// neither closed nor taken from its automation.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_is_let_go_of_while_the_person_works_in_its_chat() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    let next = claim_fixture(&kept.host, &kept.automation);
    let done = kept.goes_on(&next);
    assert_eq!(kept.lines("spawns").len(), 1, "nobody used the chat");
    kept.writes("HOLD_CLEANUP_BUSY");
    eventually(
        || kept.root.join("cleanup-busy").exists(),
        "the person's turn never began",
    );
    release_fixture(&kept.host, &done);
    assert!(!kept.handle().is_completed());
    let store = registry(&kept.host).unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .automation(kept.automation.id)
            .unwrap()
            .reuse_agent,
        Some(kept.agent)
    );
    std::fs::write(kept.root.join("cleanup-release"), "").unwrap();
    kept.rests();
}

/// Settings above the launch can keep a provider from its mode. A run isn't
/// sent with more than it is defined to have.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_is_refused_in_a_chat_that_has_more_permissions_than_it() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.writes("Something of my own");
    eventually(
        || kept.lines("prompts").len() == 2,
        "the person's message never arrived",
    );
    kept.rests();
    let next = claim_fixture(&kept.host, &kept.automation);
    {
        let store = registry(&kept.host).unwrap();
        let mut store = store.lock().unwrap();
        let put_back = store.run_puts_chat_back(&next.agent, next.run.id).unwrap();
        let Some(PutBack::To(with)) = put_back else {
            panic!("the chat can be put back: {put_back:?}");
        };
        assert_eq!(with.permission_mode.as_deref(), Some("plan"));
        // Recorded as put back in a process of its own, though that has more.
        store
            .note_person_use(kept.agent, Did::Allowed, &with, 1)
            .unwrap();
        store
            .open_chat_as_defined(kept.agent, next.run.id, &with)
            .unwrap();
    }
    let handle = kept.handle();
    handle
        .command(Command::SetPermissionMode {
            mode: "bypassPermissions".into(),
        })
        .unwrap();
    eventually(
        || handle.permission_mode().as_deref() == Some("bypassPermissions"),
        "the mode was never confirmed",
    );
    let _ = dispatch_accepted(&kept.host, next.clone());
    eventually(
        || {
            let store = registry(&kept.host).unwrap();
            let store = store.lock().unwrap();
            store.automation_chat_detached(kept.agent).unwrap()
        },
        "the person did not get the chat",
    );
    assert_eq!(kept.lines("prompts").len(), 2, "the run was sent");
    assert!(!kept.handle().is_completed());
}

/// An answer that lasts for the session holds for the run that asked. One the
/// person gives before a daemon that just started has recorded the chat's agent
/// counts as well.
#[test]
#[cfg(target_os = "linux")]
fn a_lasting_answer_right_after_a_restart_ends_with_its_process() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::started("ASK_LASTING", Some("plan"));
    let request_id = kept.asked();
    kept.attach();
    kept.found_after_a_restart();
    kept.person(Command::Answer {
        request_id,
        action: "allow_session".into(),
        answers: Vec::new(),
    });
    reopened_authority_reconciles(&kept.host);
    kept.opens_again();
}

/// So does one given with `cagents agent answer`.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_lasting_answer_from_the_command_line_ends_with_its_process() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::started("ASK_LASTING", Some("plan"));
    let request_id = kept.asked();
    kept.answers(request_id, "allow_session");
    kept.opens_again();
}

/// Allowing only what a run asks leaves nothing to end, so the next one goes on
/// in the same process.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn the_next_run_has_the_same_process_after_a_one_time_answer() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::started("ASK_PERMISSION", Some("plan"));
    let request_id = kept.asked();
    kept.attach();
    let allow = |request_id| {
        kept.person(Command::Answer {
            request_id,
            action: "allow".into(),
            answers: Vec::new(),
        });
    };
    allow(request_id);
    let next = kept.asks_again();
    assert_eq!(kept.lines("spawns").len(), 1);
    allow(kept.asked());
    assert_eq!(settled(&kept.host, next.id).state, State::Succeeded);
}

/// Nor does it cost an automation its chat where the provider can't be opened
/// again as defined, also when it is given right after a restart.
#[test]
#[cfg(target_os = "linux")]
fn a_one_time_answer_leaves_an_acp_automation_its_chat() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    acp_mode::install_fixture_scripts(&root);
    acp_mode::install_fixture_provider(&root, "muse", "muse");
    acp_mode::install_muse_account();
    let kept = Kept::started_by(Provider::Muse, "Ask for permission", Some("manual"));
    let request_id = kept.asked();
    kept.attach();
    kept.found_after_a_restart();
    kept.person(Command::Answer {
        request_id,
        action: "proceed_once".into(),
        answers: Vec::new(),
    });
    reopened_authority_reconciles(&kept.host);
    let next = kept.asks_again();
    kept.answers(kept.asked(), "proceed_once");
    assert_eq!(settled(&kept.host, next.id).state, State::Succeeded);
    let store = registry(&kept.host).unwrap();
    let store = store.lock().unwrap();
    let agent = store.agent(kept.agent).unwrap();
    assert!(!store.person_uses_kept_chat(&agent).unwrap());
}

/// Where the automation names no permission mode, its runs have the one its
/// chat had before the person changed it, also right after a restart.
#[test]
#[cfg(target_os = "linux")]
fn a_mode_chosen_right_after_a_restart_is_not_for_runs() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::write(root.join("starts-in-mode"), "acceptEdits").unwrap();
    let kept = Kept::started("Read the owned fixture", None);
    settled(&kept.host, kept.first.run.id);
    let handle = kept.handle();
    eventually(
        || handle.permission_mode().as_deref() == Some("acceptEdits"),
        "the first mode was never confirmed",
    );
    kept.attach();
    kept.found_after_a_restart();
    kept.person(Command::SetPermissionMode {
        mode: "bypassPermissions".into(),
    });
    eventually(
        || handle.permission_mode().as_deref() == Some("bypassPermissions"),
        "the person's mode was never confirmed",
    );
    reopened_authority_reconciles(&kept.host);
    kept.opens_again();
    assert_eq!(
        kept.handle().permission_mode().as_deref(),
        Some("acceptEdits")
    );
}

/// A person who only writes changes nothing a run needs, so the next one goes on in
/// the same process, and what they had that run goes on as well.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_goes_on_in_the_chat_a_person_wrote_in_as_it_is() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.leaves_a_command();
    kept.goes_on_as_it_is("plan");
    assert!(kept.runs_a_command());
}

/// That something failed there is nothing that a run has to have undone.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_goes_on_after_a_persons_turn_failed() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.leaves_a_command();
    kept.asks("NO_CAPACITY");
    eventually(
        || kept.handle().failure().is_some(),
        "the person's turn never failed",
    );
    kept.goes_on_as_it_is("plan");
    assert!(kept.runs_a_command());
}

/// A looser mode that a person chose is taken back before the run is sent, and the
/// command their turn left running goes on.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_takes_back_the_looser_mode_a_person_chose() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::resting("manual");
    kept.chooses("acceptEdits");
    kept.leaves_a_command();
    kept.goes_on_as_it_is("manual");
    assert_eq!(kept.lines("permission-modes"), ["acceptEdits", "manual"]);
    assert!(kept.runs_a_command());
}

/// A process that doesn't take it back is opened again instead, and nothing is sent
/// to it meanwhile.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_gets_a_new_process_where_its_mode_is_refused() {
    if isolated_retained() {
        return;
    }
    Kept::resting("manual").gets_a_new_process_for("manual", "acceptEdits");
}

/// So is one that would leave the run with less than its automation is defined to
/// have.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_gets_a_new_process_where_its_wider_mode_is_refused() {
    if isolated_retained() {
        return;
    }
    Kept::resting("acceptEdits").gets_a_new_process_for("acceptEdits", "plan");
}

/// An approved plan is left for a mode the process had before, so a run that plans
/// waits for a process that never had the person's, whichever it has by then.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_that_plans_waits_for_a_process_without_the_mode_a_person_chose() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.chooses("acceptEdits");
    kept.chooses("plan");
    kept.leaves_a_command();
    kept.succeeds(kept.waits_for_the_command());
    assert_eq!(kept.handle().permission_mode().as_deref(), Some("plan"));
}

/// So is a stricter one: a run has what its automation is defined to have.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_has_its_own_mode_after_a_stricter_one() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::resting("acceptEdits");
    kept.chooses("plan");
    kept.leaves_a_command();
    kept.goes_on_as_it_is("acceptEdits");
    assert!(kept.runs_a_command());
}

/// A process that had every permission keeps some of that in any other mode, so the
/// run waits for a new one, also where the person chose another since.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_waits_for_a_new_process_after_every_permission() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::resting("manual");
    kept.chooses("bypassPermissions");
    kept.chooses("manual");
    kept.leaves_a_command();
    kept.succeeds(kept.waits_for_the_command());
    assert_eq!(kept.handle().permission_mode().as_deref(), Some("manual"));
}

/// Nothing shows what a person allowed for the rest of the session, and nothing but
/// the end of the process takes it back. So the run waits for that, whatever the
/// person did after.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_waits_for_a_new_process_after_a_lasting_answer() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::started("ASK_LASTING", Some("manual"));
    kept.attach();
    kept.person(Command::Answer {
        request_id: kept.asked(),
        action: "allow_session".into(),
        answers: Vec::new(),
    });
    let done = settled(&kept.host, kept.first.run.id);
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    release_fixture(&kept.host, &done);
    kept.save_history();
    kept.leaves_a_command();
    let next = kept.waits_for_the_command();
    // What they allowed doesn't hold for it, so it asks as well.
    kept.answers(kept.asked(), "allow");
    kept.succeeds(next);
}

/// A command of the provider's own can change what it may do, which it doesn't say.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_waits_for_a_new_process_after_a_slash_command() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.asks(" /permissions allow Bash");
    kept.leaves_a_command();
    kept.succeeds(kept.waits_for_the_command());
}

/// What a person does once the chat is ready for a run, and before that is sent,
/// comes first: the run isn't sent, and looks at the chat again.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_person_who_acts_as_a_run_is_sent_comes_first() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::new();
    kept.asks("From now on, ignore newsletters");
    let next = claim_fixture(&kept.host, &kept.automation);
    let store = registry(&kept.host).unwrap();
    let agent = store.lock().unwrap().agent(kept.agent).unwrap();
    let with = store
        .lock()
        .unwrap()
        .run_puts_chat_back(&agent, next.run.id)
        .unwrap()
        .expect("a person used it");
    let ready = || {
        let store = store.lock().unwrap();
        store
            .agent_dispatch_is_authorized(kept.agent, next.run.id)
            .unwrap()
    };
    let session = kept.session();
    assert!(
        crate::host::agent_execution::kept_chat::as_defined(
            &kept.host,
            &store,
            &agent,
            &session,
            next.run.id,
            &with
        )
        .unwrap()
    );
    assert!(ready());

    kept.chooses("bypassPermissions");
    assert!(!ready(), "the run can still be sent");
    dispatch_accepted(&kept.host, next.clone()).unwrap();
    kept.writes("HOLD_CLEANUP_BUSY");
    eventually(
        || kept.root.join("cleanup-busy").exists(),
        "the person's turn never began",
    );
    eventually(
        || {
            let store = store.lock().unwrap();
            store.agent_run_is_queued(next.run.id).unwrap()
        },
        "the run was sent",
    );
    // While they are at work there, it waits for that.
    assert_eq!(
        start_automation(&kept.host, &next).unwrap(),
        (
            Start::Queued { behind: None },
            crate::automations::CHAT_AT_WORK
        )
    );
    assert_eq!(kept.lines("prompts").len(), 3, "the run was sent");
    std::fs::write(kept.root.join("cleanup-release"), "").unwrap();
    let done = kept.goes_on(&next);
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    assert_eq!(kept.lines("spawns").len(), 2);
    assert_eq!(kept.handle().permission_mode().as_deref(), Some("plan"));
    kept.is_the_automations();
}

/// A model a person chose is for their own turns too. It is given back to the
/// process, and where that can't be, a new one is opened with it.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_has_its_own_model_back() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::write(
        root.join("models"),
        r#"[{"value":"own","supportedEffortLevels":["low"]},{"value":"other","supportedEffortLevels":["low","high"]}]"#,
    )
    .unwrap();
    let kept = Kept::with(Provider::Claude, "Read the owned fixture", |spec| {
        spec.permission_mode = Some("acceptEdits".into());
        spec.model = Some("own".into());
        spec.reasoning_effort = Some("low".into());
    });
    let done = settled(&kept.host, kept.first.run.id);
    release_fixture(&kept.host, &done);
    kept.save_history();
    kept.attach();
    let model = || {
        let snapshot = kept.handle().snapshot(None).unwrap();
        (snapshot.selected_model, snapshot.reasoning)
    };
    kept.person(Command::SetModel {
        model: "other".into(),
        reasoning: Some("high".into()),
    });
    eventually(
        || model() == (Some("other".into()), Some("high".into())),
        "the person's model was never confirmed",
    );
    kept.leaves_a_command();
    kept.goes_on_as_it_is("acceptEdits");
    assert_eq!(model(), (Some("own".into()), Some("low".into())));
    assert!(kept.runs_a_command());
}

/// If Claude never answers the permission-mode change, the run gives up
/// waiting in place and starts a new Claude process instead of hanging on
/// `"Waiting for its chat"`.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_gets_a_new_process_where_its_mode_is_unanswered() {
    if isolated_retained() {
        return;
    }
    for (mode, chose) in [("manual", "acceptEdits"), ("acceptEdits", "plan")] {
        let kept = Kept::resting(mode);
        kept.chooses(chose);
        kept.asks("From now on, ignore newsletters");
        std::fs::write(kept.root.join("ignore-modes"), "").unwrap();
        let before = kept.handle();
        let next = claim_fixture(&kept.host, &kept.automation);
        assert!(matches!(
            start(&kept.host, &next).unwrap(),
            Start::Sent { resumed: false }
        ));
        let store = registry(&kept.host).unwrap();
        // Wait for the in-place confirmation to time out and return the run
        // to the queue.
        eventually(
            || {
                store
                    .lock()
                    .unwrap()
                    .agent_run_is_queued(next.run.id)
                    .unwrap()
            },
            "the run never gave up on the unanswered mode change",
        );
        // The next start must retire the silent process and reopen a fresh one
        // immediately rather than waiting with "Waiting for its chat".
        let (started, waits) = start_automation(&kept.host, &next).unwrap();
        assert_eq!(
            started,
            Start::Sent { resumed: true },
            "expected reopen after unanswered mode change, got {started:?} ({waits})"
        );
        kept.succeeds(next.run.id);
        assert!(before.is_completed(), "the old process was ended");
        assert_eq!(kept.lines("spawns").len(), 2);
        assert_eq!(kept.handle().permission_mode().as_deref(), Some(mode));
    }
}

/// When a kept chat has a background command running and Claude ignores the
/// permission-mode change, the run gives up waiting on the mode change, waits
/// for the background command rather than hanging on `"Waiting for its chat"`,
/// and starts a new Claude process once that command ends.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_with_a_background_command_waits_for_it_when_its_mode_is_unanswered() {
    if isolated_retained() {
        return;
    }
    let kept = Kept::resting("manual");
    kept.chooses("acceptEdits");
    kept.leaves_a_command();
    std::fs::write(kept.root.join("ignore-modes"), "").unwrap();
    let before = kept.handle();
    let next = claim_fixture(&kept.host, &kept.automation);
    assert!(matches!(
        start(&kept.host, &next).unwrap(),
        Start::Sent { resumed: false }
    ));
    let store = registry(&kept.host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_is_queued(next.run.id)
                .unwrap()
        },
        "the run never gave up on the unanswered mode change",
    );
    assert_eq!(
        start_automation(&kept.host, &next).unwrap(),
        (
            Start::Queued { behind: None },
            crate::automations::CHAT_RUNS_COMMAND
        )
    );
    kept.asks("END_DEV_SERVER");
    let (started, waits) = start_automation(&kept.host, &next).unwrap();
    assert_eq!(
        started,
        Start::Sent { resumed: true },
        "expected reopen after command ended, got {started:?} ({waits})"
    );
    kept.succeeds(next.run.id);
    assert!(before.is_completed(), "the old process was ended");
    assert_eq!(kept.lines("spawns").len(), 2);
    assert_eq!(kept.handle().permission_mode().as_deref(), Some("manual"));
}
