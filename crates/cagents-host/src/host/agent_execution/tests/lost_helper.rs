//! What becomes of an agent whose helper process dies while the daemon runs.
use super::*;

/// An agent whose first run succeeded and whose next, under way, holds its
/// turn open in a real helper.
struct AtWork {
    host: SharedHost,
    request: Submit,
    root: std::path::PathBuf,
    agent: AgentId,
    run: RunId,
    owner: crate::daemon::holder_registry::Record,
    courier: Option<mailbox::Courier>,
    _notifications: crate::host::notifications::Broker,
    lease: Option<crate::daemon::HostLease>,
}

/// Takes the broker's reports to `host`. How a helper's turn ended reaches its
/// run through the broker.
pub(super) fn notified(host: &SharedHost) -> crate::host::notifications::Broker {
    let broker =
        crate::host::notifications::Broker::start(host, crate::notifications::Application::Cagents)
            .unwrap();
    host.services().set_notifications(Some(broker.handle()));
    broker
}

pub(super) fn leased(host: &SharedHost) -> crate::daemon::HostLease {
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    crate::daemon::HostLease::acquire(&paths, &proof).unwrap()
}

impl AtWork {
    fn new() -> Self {
        Self::start(true)
    }

    /// `shown`: whether a pane shows the agent.
    fn start(shown: bool) -> Self {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_path_buf();
        let lease = leased(&host);
        let notifications = notified(&host);
        let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
        let agent = accepted.agent.id;
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        if shown {
            resume::show_in_a_channel(&host, &path, &accepted);
        } else {
            let (chat, _) = resume::confirmed_conversation(&host, &path, &accepted);
            let registry = registry(&host).unwrap();
            let mut registry = registry.lock().unwrap();
            let bound = registry.agent(agent).unwrap().session;
            registry
                .bind_agent(agent, bound.as_ref(), HostedSession::Chat(chat))
                .unwrap();
        }
        let owner = owner_of(&host, agent);
        let mut this = Self {
            host,
            request,
            root,
            agent,
            run: accepted.run.id,
            owner,
            courier: None,
            _notifications: notifications,
            lease: Some(lease),
        };
        this.run = this.prompt("HOLD_UNTIL_INTERRUPT");
        eventually(
            || this.root.join("turn-open").exists() && this.state(this.run) == State::Running,
            "the turn never began",
        );
        // The provider can read the prompt before its helper has said so. The
        // dispatch holds this gate until then, and a helper killed first
        // leaves a run nobody may repeat.
        drop(agent_gate(&this.host, agent).lock().unwrap());
        this
    }

    fn prompt(&self, text: &str) -> RunId {
        self.prompt_after(text, None)
    }

    /// `seen`: the run without a proved outcome that whoever prompts it has
    /// looked at.
    fn prompt_after(&self, text: &str, seen: Option<RunId>) -> RunId {
        super::super::accept_with_acknowledgment(
            &self.host,
            &Authority::default(),
            Submit {
                destination: Destination::Existing(self.agent),
                prompt: text.into(),
                idempotency_key: text.into(),
                ..self.request.clone()
            },
            false,
            seen,
            None,
        )
        .unwrap()
        .0
        .run
        .id
    }

    fn state(&self, run: RunId) -> State {
        let registry = registry(&self.host).unwrap();
        let registry = registry.lock().unwrap();
        registry.agent_run(run).unwrap().state
    }

    fn lose_helper(&self) {
        assert!(self.owner.holder.is_current());
        unsafe { libc::kill(self.owner.holder.pid, libc::SIGKILL) };
        eventually(
            || !self.owner.holder.is_current() && !self.owner.root.is_current(),
            "the helper and its provider never exited",
        );
    }
}

impl Drop for AtWork {
    fn drop(&mut self) {
        drop(self.courier.take());
        if let Ok(pid) = std::fs::read_to_string(self.root.join("survivor-pid"))
            && !self.root.join("survivor-ended").exists()
        {
            unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        }
        let chats: Vec<_> = self.host.lock().unwrap().chats.keys().copied().collect();
        for chat_id in chats {
            if let Err(error) = crate::host::chat::process(
                &self.host,
                EXECUTION_CLIENT,
                ClientRequest::ChatClose { chat_id },
            ) {
                eprintln!("lost helper fixture cleanup failed: {}", error.message);
            }
        }
    }
}

fn owner_of(host: &SharedHost, agent: AgentId) -> crate::daemon::holder_registry::Record {
    let chat = resume::session_of(host, agent).id;
    host.lock().unwrap().chats[&chat]
        .handle()
        .actor_identity()
        .expect("the fixture runs the real helper")
        .record
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_turn_cut_off_by_stopping_the_daemon_says_so() {
    if isolated_retained() {
        return;
    }
    let work = AtWork::new();
    crate::host::finish_chat_shutdown(&work.host).unwrap();
    let registry = registry(&work.host).unwrap();
    let run = registry.lock().unwrap().agent_run(work.run).unwrap();
    assert_eq!(run.state, State::Cancelled);
    assert_eq!(
        run.result.diagnostic.as_deref(),
        Some("The background service was stopped before this finished")
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_whose_helper_dies_goes_on_with_its_run_and_then_its_queue() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    let queued = work.prompt("QUEUE_ORDER_2");
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    for run in [work.run, queued] {
        let ended = settled(&work.host, run);
        assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    }
    assert_eq!(
        provider_order(&work.root),
        [0, 2],
        "it carries on once, and then reads what waited"
    );
    assert_eq!(prompts(&work.root), 4);
    assert_ne!(owner_of(&work.host, work.agent), work.owner);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_asked_to_stop_does_not_go_on_when_its_helper_dies() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    std::fs::write(work.root.join("withhold-first-interrupt"), "").unwrap();
    process(
        &work.host,
        Authority::default(),
        Operation::Control {
            agent: work.agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    eventually(
        || work.root.join("interrupts").exists(),
        "the provider never got the interrupt",
    );
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    let ended = settled(&work.host, work.run);
    assert!(
        matches!(ended.state, State::Interrupted | State::Cancelled),
        "{ended:?}"
    );
    assert_eq!(prompts(&work.root), 2, "nothing is sent again");

    // The agent takes the next prompt once its owner has seen that.
    let next = work.prompt_after("Go on with something else", Some(work.run));
    assert_eq!(settled(&work.host, next).state, State::Succeeded);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_waits_while_something_of_its_dead_helper_still_runs() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::write(root.join("leave-survivor"), "").unwrap();
    let mut work = AtWork::new();
    let courier = mailbox::Courier::start(&work.host).unwrap();
    work.lose_helper();
    courier.wake_and_wait_for_scan();
    courier.wake_and_wait_for_scan();
    assert_eq!(work.state(work.run), State::Running);
    assert_eq!(
        prompts(&work.root),
        2,
        "nothing starts beside what survives"
    );
    // A prompt waits rather than fail.
    let queued = work.prompt("QUEUE_ORDER_2");
    assert_eq!(work.state(queued), State::Accepted);

    let pid: i32 = std::fs::read_to_string(work.root.join("survivor-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::fs::write(work.root.join("survivor-ended"), "").unwrap();
    eventually(
        || {
            crate::chat::runtime::retained_actor_abandoned(&work.owner.holder, &work.owner.root)
                .unwrap()
        },
        "the survivor never exited",
    );
    courier.wake_and_wait_for_scan();
    work.courier = Some(courier);
    for run in [work.run, queued] {
        assert_eq!(settled(&work.host, run).state, State::Succeeded);
    }
    assert_eq!(provider_order(&work.root), [0, 2]);
}

/// Its provider can't start at first, as while it is being updated. The same
/// run goes on once it can.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_goes_on_once_its_conversation_can_be_opened() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    let refusal = work.root.join("refuse-start-once");
    std::fs::write(&refusal, "").unwrap();
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    let ended = settled(&work.host, work.run);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    assert!(!refusal.exists(), "its first start is refused");
    assert_eq!(prompts(&work.root), 3, "it carries on once");
}

/// The running helper other than `not`, whether or not its agent is bound to it.
fn other_helper(
    not: Option<&crate::daemon::holder_registry::Record>,
) -> crate::daemon::holder_registry::Record {
    use crate::daemon::holder_registry as registry;
    let boot = crate::daemon::read_boot_id().unwrap();
    let mut found = None;
    eventually(
        || {
            found = registry::observe_account_owners(registry::Kind::Native, &boot)
                .unwrap()
                .into_iter()
                .find(|record| {
                    not.is_none_or(|not| not.holder != record.holder) && record.holder.is_current()
                });
            found.is_some()
        },
        "the helper has no record",
    );
    found.unwrap()
}

/// No start, chat or census entry of a killed helper outlives it. `chat`: the
/// conversation that goes on, if one does.
fn assert_nothing_held(host: &SharedHost, chat: Option<TerminalId>) {
    eventually(
        || {
            let registry = registry(host).unwrap();
            let pending = registry
                .lock()
                .unwrap()
                .native_actor_ownerships(None, 64)
                .unwrap()
                .into_iter()
                .any(|ownership| ownership.is_pending());
            let state = host.lock().unwrap();
            !pending
                && state.native_actor_startups.is_empty()
                && state.chats.keys().copied().eq(chat)
        },
        "something of the killed helper is still held",
    );
}

impl AtWork {
    /// The run went on once, in a conversation that can be closed.
    fn assert_went_on(&self) {
        let ended = settled(&self.host, self.run);
        assert_eq!(ended.state, State::Succeeded, "{ended:?}");
        assert_eq!(prompts(&self.root), 3, "it carries on once");
        let chat = resume::session_of(&self.host, self.agent).id;
        assert_nothing_held(&self.host, Some(chat));
        process(
            &self.host,
            Authority::default(),
            Operation::Close(self.agent),
        )
        .unwrap();
        assert_nothing_held(&self.host, None);
    }
}

/// The helper that reopened the conversation is killed too, before it was
/// installed. Nothing was sent to it, so the same run goes on.
// Needs `startup_install_fixture`, which is Linux-only.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_goes_on_when_the_helper_that_reopens_it_is_killed() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    let (arrived, release) = crate::host::chat::retained_actor::startup_install_fixture::arm_next();
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    arrived
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    work.owner = other_helper(Some(&work.owner));
    work.lose_helper();
    release.send(()).unwrap();
    work.assert_went_on();
}

/// Closed while the killed helper was still to be given up, the agent leaves
/// that start to nobody. It doesn't keep the worktree from being deleted.
// Needs `startup_install_fixture`, which is Linux-only.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_start_of_a_closed_agent_does_not_hold_its_worktree() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    let (arrived, release) = crate::host::chat::retained_actor::startup_install_fixture::arm_next();
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    arrived
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    work.owner = other_helper(Some(&work.owner));
    work.lose_helper();
    process(
        &work.host,
        Authority::default(),
        Operation::Close(work.agent),
    )
    .unwrap();
    release.send(()).unwrap();
    eventually(
        || work.host.lock().unwrap().chat_spawning.is_empty(),
        "the killed start was never given up",
    );
    assert!(!work.host.lock().unwrap().native_actor_startups.is_empty());
    let directory = registry(&work.host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(work.agent)
        .unwrap()
        .spec
        .target
        .directory;
    let worktree =
        crate::host::worktree_removal::Reservation::install(&work.host, &directory).unwrap();
    eventually(
        || worktree.ensure_unoccupied(&work.host).is_ok(),
        "the killed start still holds the worktree",
    );
    assert_nothing_held(&work.host, None);
}

/// As above, once it was installed but before its provider was ready.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_goes_on_when_the_helper_that_reopened_it_dies_too() {
    if isolated_retained() {
        return;
    }
    let mut work = AtWork::new();
    std::fs::write(work.root.join("hold-start-once"), "").unwrap();
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    eventually(
        || work.root.join("start-held").exists(),
        "its conversation was never opened again",
    );
    let reopened = other_helper(Some(&work.owner));
    eventually(
        || {
            work.host.lock().unwrap().chats.values().any(|chat| {
                chat.handle()
                    .actor_identity()
                    .is_some_and(|identity| identity.record == reopened)
            })
        },
        "the reopened conversation was never installed",
    );
    work.owner = reopened;
    work.lose_helper();
    work.assert_went_on();
}

/// The first helper of a new agent is killed before it was installed.
// Needs `startup_install_fixture`, which is Linux-only.
#[cfg(target_os = "linux")]
#[test]
fn a_new_agent_whose_helper_is_killed_can_be_closed() {
    if isolated_retained() {
        return;
    }
    let (host, request, _) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (arrived, release) = crate::host::chat::retained_actor::startup_install_fixture::arm_next();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    arrived
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    let helper = other_helper(None);
    unsafe { libc::kill(helper.holder.pid, libc::SIGKILL) };
    eventually(
        || !helper.holder.is_current() && !helper.root.is_current(),
        "the helper never exited",
    );
    release.send(()).unwrap();
    let ended = settled(&host, accepted.run.id);
    assert_ne!(ended.state, State::Succeeded, "{ended:?}");
    process(
        &host,
        Authority::default(),
        Operation::Close(accepted.agent.id),
    )
    .unwrap();
    assert_nothing_held(&host, None);
}

/// As above, but something it ran goes on. It isn't closed over that, and the
/// person can end what is left first.
// Needs `startup_install_fixture`, which is Linux-only.
#[cfg(target_os = "linux")]
#[test]
fn what_a_killed_start_left_running_can_be_ended() {
    if isolated_retained() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("outlive-start-once"), "").unwrap();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (arrived, release) = crate::host::chat::retained_actor::startup_install_fixture::arm_next();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    arrived
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    eventually(
        || std::fs::read_to_string(root.join("survivor-pid")).is_ok_and(|pid| pid.ends_with('\n')),
        "the provider never started anything",
    );
    let helper = other_helper(None);
    unsafe { libc::kill(helper.holder.pid, libc::SIGKILL) };
    eventually(
        || !helper.holder.is_current() && !helper.root.is_current(),
        "the helper never exited",
    );
    release.send(()).unwrap();
    settled(&host, accepted.run.id);
    let agent = accepted.agent.id;
    let close = || process(&host, Authority::default(), Operation::Close(agent));
    let launch = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .pending_agent_launch(agent)
        .unwrap();
    let Some(HostedSession::Chat(session)) = launch else {
        panic!("its launch was never settled: {launch:?}");
    };
    assert!(close().unwrap_err().contains("may still be running"));

    let left = crate::host::chat::lost_processes(&host, &session, &[]).unwrap();
    assert!(!left.is_empty());
    let end: Vec<_> = left.iter().map(|process| process.process).collect();
    let left = crate::host::chat::lost_processes(&host, &session, &end).unwrap();
    assert!(left.is_empty(), "{left:?}");
    close().unwrap();
    assert_nothing_held(&host, None);
}

/// A window shows an agent's conversation for the first time after the daemon
/// that ran it was replaced.
struct FirstShown {
    work: AtWork,
    source: chat::Session,
    serving: crate::model::HostSessionProof,
    channel: crate::model::ChannelId,
    _gone: Vec<SharedHost>,
}

impl FirstShown {
    const WINDOW: u64 = 1;

    /// The next daemon serves, and nothing has gone on yet.
    fn new() -> Self {
        let mut work = AtWork::start(false);
        work.lose_helper();
        let (next, _, _) = fixture_after_a_restart();
        let (gone, serving) = Self::replace_daemon(&mut work, next);
        let source = resume::session_of(&work.host, work.agent);
        assert_ne!(source.proof.as_ref(), Some(&serving));
        let channel = crate::model::ChannelId::new();
        let this = Self {
            work,
            source,
            serving,
            channel,
            _gone: vec![gone],
        };
        this.edit(crate::workspace_model::ModelEdit::CreateChannel {
            id: channel,
            repository: this.work.root.join("project"),
            title: "Recovery".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
        this
    }

    /// `next` serves in place of the daemon that did, which it returns.
    fn replace_daemon(
        work: &mut AtWork,
        next: SharedHost,
    ) -> (SharedHost, crate::model::HostSessionProof) {
        crate::host::model::Registry::at(&work.root.join("registry.sqlite3"))
            .unwrap()
            .interrupt_unproven_agent_runs(now())
            .unwrap();
        next.lock().unwrap().register_client(Self::WINDOW);
        work.lease = None;
        work.lease = Some(leased(&next));
        work._notifications = notified(&next);
        let serving = next.lock().unwrap().proof().clone();
        (std::mem::replace(&mut work.host, next), serving)
    }

    /// The daemon is replaced once more, while the agent has nothing to do.
    fn replaced_again(&mut self) {
        drop(self.work.courier.take());
        crate::host::finish_chat_shutdown(&self.work.host).unwrap();
        let boot = crate::daemon::read_boot_id().unwrap();
        let (next, _, _) = fixture_served("last-fixture", boot);
        let (gone, serving) = Self::replace_daemon(&mut self.work, next);
        self._gone.push(gone);
        self.serving = serving;
    }

    fn edit(
        &self,
        edit: crate::workspace_model::ModelEdit,
    ) -> Result<crate::workspace_model::delta::EditReceipt, crate::terminal_ipc::ProtocolError>
    {
        crate::host::workspace::edit_delta(&self.work.host, Self::WINDOW, edit)
    }

    fn scope(&self) -> crate::workspace_model::views::Scope {
        crate::workspace_model::views::Scope::Channel(self.channel)
    }

    /// The pane of a window that holds `session` for the agent.
    fn pane(&self, session: &chat::Session) -> crate::workspace_model::views::Pane {
        crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(self.work.agent.as_uuid()),
            title: "Agent".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: crate::model::CardKind::Chat(session.clone()),
            scope: Some(self.work.root.join("project")),
        }
    }

    fn seed(
        &self,
        panes: Vec<crate::workspace_model::views::Pane>,
    ) -> Result<crate::workspace_model::delta::EditReceipt, crate::terminal_ipc::ProtocolError>
    {
        self.edit(crate::workspace_model::ModelEdit::SeedView {
            scope: self.scope(),
            closed: vec![],
            panes,
        })
    }

    /// Saves the pane of a window that holds `session` for the agent.
    fn show(
        &self,
        session: &chat::Session,
    ) -> Result<crate::workspace_model::delta::EditReceipt, crate::terminal_ipc::ProtocolError>
    {
        self.seed(vec![self.pane(session)])
    }

    /// Windows that hold the channel, still empty, see `change` made to it.
    /// They have to read what the daemon saved, as it isn't what was asked.
    fn assert_windows_read(&self, change: crate::workspace_model::views::Change) {
        self.seed(vec![]).unwrap();
        let model = registry(&self.work.host)
            .unwrap()
            .lock()
            .unwrap()
            .model()
            .unwrap();
        let mut mirror = crate::workspace_model::delta::Mirror::for_model(&model);
        let edit = crate::workspace_model::ModelEdit::ChangeView {
            scope: self.scope(),
            expected_revision: mirror.revision(&self.scope()).unwrap(),
            operation: uuid::Uuid::new_v4(),
            change,
        };
        let receipt = self.edit(edit.clone()).unwrap();
        let applied = mirror.apply(&edit, &receipt.effects);
        assert_eq!(applied.unresolved, [self.scope()]);
        assert!(applied.changes.views.is_empty(), "{applied:?}");
        self.assert_followed();
    }

    fn go_on(&mut self) {
        self.work.courier = Some(mailbox::Courier::start(&self.work.host).unwrap());
        let ended = settled(&self.work.host, self.work.run);
        assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    }

    /// The one pane shows the conversation where the agent went on in it.
    fn assert_followed(&self) {
        let reopened = resume::session_of(&self.work.host, self.work.agent);
        assert_eq!(reopened.proof.as_ref(), Some(&self.serving));
        let shown = resume::panes(&self.work.host);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            crate::agent_execution::same_chat_process(&shown[0], &reopened),
            "{shown:?} {reopened:?}"
        );
    }

    fn assert_left_out(&self, session: &chat::Session) {
        self.show(session).unwrap();
        assert!(resume::panes(&self.work.host).is_empty());
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_pane_first_shown_before_its_cut_off_agent_goes_on_follows_it() {
    if isolated_retained() {
        return;
    }
    let mut first = FirstShown::new();
    // Only what the agent's record holds is let in.
    first.assert_left_out(&chat::Session {
        id: TerminalId::new(),
        ..first.source.clone()
    });
    first
        .show(&first.source)
        .expect("the pane shows the conversation as its agent records it");
    assert_eq!(resume::panes(&first.work.host), [first.source.clone()]);
    first.go_on();
    first.assert_followed();
    // A window that wasn't open meanwhile still names the earlier session.
    first
        .show(&first.source)
        .expect("a pane its view already holds keeps nothing back");
    first.assert_followed();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_window_that_missed_its_agent_going_on_gets_the_conversation_as_it_is_now() {
    if isolated_retained() {
        return;
    }
    let mut first = FirstShown::new();
    first.go_on();
    first
        .show(&first.source)
        .expect("the pane shows where its agent went on");
    first.assert_followed();
    // Saying it again, as a reopened window does, changes nothing.
    first.show(&first.source).unwrap();
    first.assert_followed();
}

/// An update replaces the daemon the agent went on under, too.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_window_that_missed_its_agent_going_on_under_a_replaced_daemon_shows_it_too() {
    if isolated_retained() {
        return;
    }
    let mut first = FirstShown::new();
    first.go_on();
    first.replaced_again();
    let went_on = resume::session_of(&first.work.host, first.work.agent);
    assert_ne!(went_on.proof.as_ref(), Some(&first.serving));
    first
        .show(&first.source)
        .expect("the pane shows the conversation as its agent records it");
    assert_eq!(resume::panes(&first.work.host), [went_on]);
    // Its next prompt reopens the agent, and the pane goes along.
    let next = first.work.prompt("Go on with something else");
    assert_eq!(settled(&first.work.host, next).state, State::Succeeded);
    first.assert_followed();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_an_earlier_conversation_of_an_agent_shows_every_window_the_current_one() {
    if isolated_retained() {
        return;
    }
    let mut first = FirstShown::new();
    first.go_on();
    first.assert_windows_read(crate::workspace_model::views::Change::Insert {
        pane: first.pane(&first.source),
        before: None,
    });
}

/// It was reopened in place: only the daemon that serves it is another.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_a_conversation_under_its_earlier_daemon_shows_every_window_the_current_one() {
    if isolated_retained() {
        return;
    }
    let mut first = FirstShown::new();
    first.go_on();
    let earlier = chat::Session {
        proof: first.source.proof.clone(),
        ..resume::session_of(&first.work.host, first.work.agent)
    };
    first.assert_windows_read(crate::workspace_model::views::Change::InsertIfEmpty {
        pane: first.pane(&earlier),
    });
}
