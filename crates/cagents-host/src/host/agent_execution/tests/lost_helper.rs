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
    _lease: crate::daemon::HostLease,
}

/// Takes the broker's reports to `host`.
fn notified(host: &SharedHost) -> crate::host::notifications::Broker {
    let broker =
        crate::host::notifications::Broker::start(host, crate::notifications::Application::Cagents)
            .unwrap();
    host.services().set_notifications(Some(broker.handle()));
    broker
}

impl AtWork {
    fn new() -> Self {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_path_buf();
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        // How a helper's turn ended reaches its run through the broker.
        let notifications = notified(&host);
        let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
        let agent = accepted.agent.id;
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        resume::show_in_a_channel(&host, &path, &accepted);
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
            _lease: lease,
        };
        this.run = this.prompt("HOLD_UNTIL_INTERRUPT");
        eventually(
            || this.root.join("turn-open").exists() && this.state(this.run) == State::Running,
            "the turn never began",
        );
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

    /// The daemon is gone after its helper, and the next one starts in the
    /// same boot. Returns the state of the one that is gone.
    fn next_daemon(&mut self) -> SharedHost {
        self.courier = None;
        let (next, _, path) = fixture();
        crate::host::model::Registry::at(&path)
            .unwrap()
            .interrupt_unproven_agent_runs(now())
            .unwrap();
        self._notifications = notified(&next);
        let gone = std::mem::replace(&mut self.host, next);
        self.courier = Some(mailbox::Courier::start(&self.host).unwrap());
        gone
    }

    /// What `cagents agent status` says of the run, and the chat of it.
    fn told(&self) -> (Option<String>, Option<String>) {
        let reply = process(
            &self.host,
            Authority::default(),
            Operation::Status(self.agent),
        );
        let Ok(Reply::Status { run, .. }) = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(run.id, self.run);
        let chats = crate::host::unfinished::left_running(&self.host);
        assert!(chats.len() <= 1, "{chats:?}");
        let chat = chats.into_iter().next().map(|chat| {
            assert_eq!(chat.session, resume::session_of(&self.host, self.agent).id);
            assert_eq!(chat.fact.kind, crate::chat::unfinished::LEFT_RUNNING);
            chat.fact.detail.unwrap()
        });
        (run.result.diagnostic, chat)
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

/// The next daemon starts no second agent beside what the first one left. It
/// says what that is for as long as it runs, and then goes on by itself.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_cut_off_says_what_still_runs_and_goes_on_once_that_ends() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::write(root.join("leave-survivor"), "").unwrap();
    let mut work = AtWork::new();
    // The next daemon knows the conversation only by what was saved of it.
    let mut session = resume::session_of(&work.host, work.agent);
    session.launch.session_id = work.host.lock().unwrap().chats[&session.id]
        .handle()
        .confirmed_session_id();
    {
        let registry = registry(&work.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let bound = registry.agent(work.agent).unwrap().session;
        registry
            .bind_agent(
                work.agent,
                bound.as_ref(),
                HostedSession::Chat(session.clone()),
            )
            .unwrap();
    }
    // While its helper runs, nothing has been left, whatever else is wrong.
    assert!(super::super::reopens_later(
        &work.host,
        Some(&session),
        work.agent,
        work.run,
        "it could not be started",
    ));
    assert_eq!(work.told(), (None, None));
    work.host.execution().reopening_ended(work.agent);

    work.lose_helper();
    // What it waits for is noted while its run is on its way back to the queue.
    // The courier may look just then, and leaves it.
    assert_eq!(work.state(work.run), State::Running);
    assert!(super::super::reopens_later(
        &work.host,
        Some(&session),
        work.agent,
        work.run,
        "its helper died",
    ));
    let noted = |work: &AtWork| work.host.execution().left_running(work.agent, work.run);
    let before = noted(&work);
    assert!(before.is_some());
    super::super::start_queued(&work.host, |_| false).unwrap();
    assert_eq!(noted(&work), before);

    let _gone = work.next_daemon();
    let pid: i32 = std::fs::read_to_string(work.root.join("survivor-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The status says from the start that it was cut off, so the chat tells.
    eventually(|| work.told().1.is_some(), "it never said why it waits");
    let (status, chat) = work.told();
    let status = status.unwrap();
    assert!(status.contains(&format!("(PID {pid})")), "{status}");
    assert!(status.contains("earlier agent"), "{status}");
    // The status then says how often it was.
    assert_eq!(status.lines().next(), chat.as_deref(), "{status}");
    // It outlasts every attempt that another refusal would get.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(work.state(work.run), State::Accepted);
    assert_eq!(work.told(), (Some(status), chat));
    assert_eq!(prompts(&work.root), 2, "nothing starts beside it");

    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::fs::write(work.root.join("survivor-ended"), "").unwrap();
    let ended = settled(&work.host, work.run);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    let (status, chat) = work.told();
    assert!(!status.unwrap_or_default().contains("PID"));
    assert_eq!(chat, None);
    work.courier.as_ref().unwrap().wake_and_wait_for_scan();
    assert_eq!(prompts(&work.root), 3, "it carries on once");

    // Whatever is noted of a run that has ended is forgotten.
    let why = Some("claude (PID 42)".to_owned());
    let execution = work.host.execution();
    assert!(execution.reopening_failed(work.agent, work.run, now(), why));
    work.courier.as_ref().unwrap().wake_and_wait_for_scan();
    assert_eq!(noted(&work), None);
}

/// A server the agent detached, which closing its chat spared, isn't why the
/// chat can't be opened again: whatever is gets its few attempts and is said.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn what_a_closed_chat_spared_does_not_hide_why_it_cannot_be_opened() {
    if isolated_retained() {
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::write(root.join("leave-survivor"), "").unwrap();
    let work = AtWork::new();
    let session = resume::session_of(&work.host, work.agent);
    work.lose_helper();
    let left = || crate::host::chat::left_running(&work.host, &session);
    assert!(left().is_some(), "nothing says its owner ended");

    // As its close records it. Only that there is a receipt is read here.
    let db = rusqlite::Connection::open(root.join("registry.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO native_actor_retirements(actor,receipt)
         SELECT actor,'fixture' FROM native_actor_ownerships",
        [],
    )
    .unwrap();
    assert_eq!(left(), None);
    let still = crate::host::chat::lost_processes(&work.host, &session, &[]).unwrap();
    assert!(!still.is_empty(), "the spared server ended");
    let again = || {
        super::super::reopens_later(
            &work.host,
            Some(&session),
            work.agent,
            work.run,
            "its folder is missing",
        )
    };
    for _ in 0..4 {
        assert!(again());
        assert_eq!(work.told(), (None, None));
    }
    assert!(!again(), "it gets no more attempts than any other refusal");
    db.execute("DELETE FROM native_actor_retirements", [])
        .unwrap();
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
