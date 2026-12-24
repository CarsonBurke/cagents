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

impl AtWork {
    fn new() -> Self {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_path_buf();
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        // How a helper's turn ended reaches its run through the broker.
        let notifications = crate::host::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));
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
    current_owner(host, agent).expect("the agent's conversation is open")
}

/// None between a lost conversation's removal and the next one's binding.
fn current_owner(
    host: &SharedHost,
    agent: AgentId,
) -> Option<crate::daemon::holder_registry::Record> {
    let chat = resume::session_of(host, agent).id;
    let host = host.lock().unwrap();
    let identity = host.chats.get(&chat)?.handle().actor_identity();
    Some(identity.expect("the fixture runs the real helper").record)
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

/// The helper that reopened the conversation is killed too, before its
/// provider was ready. Nothing was sent to it, so the same run goes on.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_goes_on_when_the_helper_that_reopened_it_dies_too() {
    if isolated_retained() {
        return;
    }
    use crate::daemon::holder_registry as registry;

    let mut work = AtWork::new();
    std::fs::write(work.root.join("hold-start-once"), "").unwrap();
    work.courier = Some(mailbox::Courier::start(&work.host).unwrap());
    work.lose_helper();
    eventually(
        || work.root.join("start-held").exists(),
        "its conversation was never opened again",
    );
    // The agent isn't bound to it before its provider is ready, so what names
    // it is the record it wrote.
    let boot = crate::daemon::read_boot_id().unwrap();
    let mut reopened = None;
    eventually(
        || {
            reopened = registry::observe_account_owners(registry::Kind::Native, &boot)
                .unwrap()
                .into_iter()
                .find(|record| record.holder != work.owner.holder && record.holder.is_current());
            reopened.is_some()
        },
        "the helper that reopens the conversation has no record",
    );
    work.owner = reopened.unwrap();
    work.lose_helper();
    let ended = settled(&work.host, work.run);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    assert_eq!(prompts(&work.root), 3, "it carries on once");
}
