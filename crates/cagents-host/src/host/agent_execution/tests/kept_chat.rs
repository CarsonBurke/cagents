//! A chat an automation goes on in from run to run, which a person uses in
//! between.
use super::{resume::save_confirmed_claude_history, retained_automation::isolated_retained, *};
use crate::host::model::PutBack;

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
    _lease: crate::daemon::HostLease,
    _notifications: crate::host::notifications::Broker,
}

impl Kept {
    fn new() -> Self {
        let kept = Self::started("Read the owned fixture", Some("plan"));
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
        let (host, mut request, path) = fixture();
        request.prompt = prompt.into();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        spec.permission_mode = mode.map(str::to_owned);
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
            _lease: lease,
            _notifications: notifications,
        }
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
        crate::host::chat::process(
            &self.host,
            WINDOW,
            ClientRequest::ChatCommand {
                chat_id: self.session().id,
                command,
            },
        )
        .unwrap();
    }

    fn writes(&self, text: &str) {
        self.person(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        });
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
    fn goes_on(&self, run: &Accepted) -> Run {
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(start(&self.host, run).unwrap(), Start::Queued { .. }) {
            assert!(Instant::now() < deadline, "the run never went on");
            std::thread::sleep(Duration::from_millis(25));
        }
        settled(&self.host, run.run.id)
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
        // Recorded as put back, though its process has more.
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
    crate::host::chat::reconcile_reopened_authority(&kept.host).unwrap();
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
    crate::host::chat::reconcile_reopened_authority(&kept.host).unwrap();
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
    crate::host::chat::reconcile_reopened_authority(&kept.host).unwrap();
    kept.opens_again();
    assert_eq!(
        kept.handle().permission_mode().as_deref(),
        Some("acceptEdits")
    );
}
