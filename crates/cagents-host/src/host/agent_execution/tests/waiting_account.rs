//! New agents that wait for a slot while their account changes under them.
use super::*;
use crate::{
    account::{UsageStatus, info::WaitingAgents},
    agent_execution::{Submitted, concurrency::Setting},
    host::agent_execution::account_selection::tests::Accounts,
};
use std::path::PathBuf;

/// A new agent that waits for its slot, accepted on the default account.
struct Waiting {
    host: SharedHost,
    root: PathBuf,
    accounts: Accounts,
    request: Submit,
    accepted: Accepted,
}

/// The name [`isolated`] runs `test` of this module by.
fn name(test: &str) -> String {
    format!("host::agent_execution::tests::waiting_account::{test}")
}

fn host_with_accounts() -> (SharedHost, PathBuf, Submit, Accounts) {
    let (host, request, path) = fixture();
    let accounts = Accounts::of(Provider::Claude);
    accounts.edit(|registry| registry.set_label(&accounts.other, Some("Work".into())));
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
    (host, path.parent().unwrap().to_owned(), request, accounts)
}

/// Gives the project of `agent` the account called Work.
fn give_work(accounts: &Accounts, agent: &Agent) {
    let project = &agent.spec.target.repository;
    accounts.edit(|registry| registry.set_project_default(project, &accounts.other));
}

/// What the courier's next pass does with `agent`, and with no other.
fn courier(host: &SharedHost, agent: AgentId) {
    super::super::start_queued(host, |accepted| accepted.agent.id != agent).unwrap();
}

fn agents_may_run(host: &SharedHost, count: usize) {
    let registry = registry(host).unwrap();
    registry
        .lock()
        .unwrap()
        .use_concurrency(Setting::fixed(count));
}

fn saved(host: &SharedHost, agent: AgentId) -> Agent {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
}

fn submitted(host: &SharedHost, authority: &Authority, key: &str) -> Option<Box<Submitted>> {
    let operation = Operation::Submitted(key.into());
    match process(host, authority.clone(), operation).unwrap() {
        Reply::Submitted(submitted) => submitted,
        reply => panic!("{reply:?}"),
    }
}

/// What the person is told waits, all of it on the account of `agent`.
fn counted(host: &SharedHost, agent: &Agent) -> Vec<WaitingAgents> {
    let report = super::super::account_report(
        host,
        &Authority::default(),
        crate::account::info::Query::default(),
        false,
    )
    .unwrap();
    let counted = report.waiting.expect("the daemon counted them");
    for waiting in &counted {
        assert_eq!(waiting.repository, agent.spec.target.repository);
        assert_eq!(waiting.provider, Provider::Claude);
        assert_eq!(Some(&waiting.account), agent.spec.account.as_ref());
    }
    counted
}

impl Waiting {
    fn new(ask: impl FnOnce(&mut Spec, &Accounts)) -> Self {
        let (host, root, mut request, accounts) = host_with_accounts();
        take_the_only_slot(&host, &request);
        request.idempotency_key = "waits".into();
        request.prompt = "Read the owned fixture\n\nThen say all that is in it.".into();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        ask(spec, &accounts);
        let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
        assert!(waits_for_slot(&host, accepted.run.id));
        assert_eq!(accepted.agent.spec.account, Some(accounts.default.id()));
        Self {
            host,
            root,
            accounts,
            request,
            accepted,
        }
    }

    fn give_work(&self) {
        give_work(&self.accounts, &self.accepted.agent);
    }

    /// Checks that the agent starts, once it can, on the account it was
    /// accepted on.
    fn starts_where_it_was(&self) {
        agents_may_run(&self.host, 2);
        courier(&self.host, self.accepted.agent.id);
        let run = settled(&self.host, self.accepted.run.id);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
        let agent = saved(&self.host, self.accepted.agent.id);
        assert_eq!(agent.spec, self.accepted.agent.spec);
        assert!(agent.session.is_some());
    }

    /// Checks that the courier ends the agent without starting it, that its
    /// whole prompt can still be read, and that nothing sends it later.
    /// Returns why it ended.
    fn ends(&self) -> String {
        courier(&self.host, self.accepted.agent.id);
        let run = settled(&self.host, self.accepted.run.id);
        assert_eq!(run.state, State::Failed, "{run:?}");
        assert!(!waits_for_slot(&self.host, run.id));
        assert_eq!(
            self.host.account_reservations().lock().unwrap().len(),
            0,
            "nothing is held for an agent that won't start"
        );
        courier(&self.host, self.accepted.agent.id);
        assert_eq!(
            saved(&self.host, self.accepted.agent.id),
            self.accepted.agent
        );
        assert!(!self.root.join("spawns").exists(), "a provider started");
        for key in ["waits".to_owned(), self.accepted.agent.id.to_string()] {
            let kept = submitted(&self.host, &Authority::default(), &key).unwrap();
            assert_eq!(kept.request, self.request);
            assert_eq!(kept.accepted.run, run);
        }
        run.result.diagnostic.unwrap()
    }
}

const PROJECT_USES_WORK: &str =
    "Not started: its project now uses Work. Start it again with the account you want.";

/// It ends at the courier's next look, though no slot is free.
#[test]
fn a_waiting_agent_ends_when_its_project_uses_another_account() {
    if isolated(&name(
        "a_waiting_agent_ends_when_its_project_uses_another_account",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let agent = &waiting.accepted.agent;
    assert_eq!(counted(&waiting.host, agent)[0].agents, 1);
    waiting.give_work();
    assert_eq!(waiting.ends(), PROJECT_USES_WORK);
    assert!(counted(&waiting.host, agent).is_empty());
}

#[test]
fn a_waiting_agent_stays_when_only_the_default_account_changes() {
    if isolated(&name(
        "a_waiting_agent_stays_when_only_the_default_account_changes",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let accounts = &waiting.accounts;
    accounts.edit(|registry| registry.set_default(&accounts.other));
    waiting.starts_where_it_was();
}

#[test]
fn a_waiting_agent_stays_on_the_account_named_for_it() {
    if isolated(&name("a_waiting_agent_stays_on_the_account_named_for_it")).is_some() {
        return;
    }
    let waiting = Waiting::new(|spec, accounts| spec.account = Some(accounts.default.id()));
    assert!(counted(&waiting.host, &waiting.accepted.agent).is_empty());
    waiting.give_work();
    waiting.starts_where_it_was();
}

#[test]
fn a_waiting_agent_ends_when_its_account_is_gone() {
    if isolated(&name("a_waiting_agent_ends_when_its_account_is_gone")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let gone = &waiting.accounts.default;
    waiting.accounts.edit(|registry| {
        registry.unregister(gone.registry_key().unwrap());
    });
    std::fs::remove_dir_all(gone.home_directory(&|_| None).unwrap()).unwrap();
    agents_may_run(&waiting.host, 2);
    let why = waiting.ends();
    assert!(
        why.contains("account was removed. Start again with the account you want."),
        "{why}"
    );
}

/// A daemon that ended with the slot taken and nothing else done leaves an
/// agent that waits for none, and that has still never started.
#[test]
fn a_restart_after_the_slot_was_taken_still_ends_the_agent() {
    if isolated(&name(
        "a_restart_after_the_slot_was_taken_still_ends_the_agent",
    ))
    .is_some()
    {
        return;
    }
    let mut waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    agents_may_run(&waiting.host, 2);
    let taken = registry(&waiting.host)
        .unwrap()
        .lock()
        .unwrap()
        .take_agent_slot(waiting.accepted.run.id)
        .unwrap();
    assert!(taken);
    waiting.host = fixture_after_a_reboot().0;
    assert!(!waits_for_slot(&waiting.host, waiting.accepted.run.id));
    assert_eq!(waiting.ends(), PROJECT_USES_WORK);
}

/// Once its launch is under way, an agent is no longer one that waits.
#[test]
fn an_agent_whose_launch_is_under_way_is_left_alone() {
    if isolated(&name("an_agent_whose_launch_is_under_way_is_left_alone")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    agents_may_run(&waiting.host, 2);
    let run = {
        let store = registry(&waiting.host).unwrap();
        let mut store = store.lock().unwrap();
        assert!(store.take_agent_slot(waiting.accepted.run.id).unwrap());
        let taken = Accepted {
            run: store.agent_run(waiting.accepted.run.id).unwrap(),
            ..waiting.accepted.clone()
        };
        assert!(store.claim_agent_dispatch(&taken, now()).unwrap());
        assert!(!store.agent_never_started(&taken.agent).unwrap());
        taken.run
    };
    waiting.give_work();
    assert!(counted(&waiting.host, &waiting.accepted.agent).is_empty());
    super::super::start(&waiting.host, &waiting.accepted).unwrap();
    courier(&waiting.host, waiting.accepted.agent.id);
    let store = registry(&waiting.host).unwrap();
    assert_eq!(store.lock().unwrap().agent_run(run.id).unwrap(), run);

    // Whether the launch had sent the prompt is unknown once it was cut off,
    // so the prompt is not offered to be sent again.
    let by_id = waiting.accepted.agent.id.to_string();
    let interrupted = Update::Finished {
        state: State::Interrupted,
        result: Default::default(),
    };
    store
        .lock()
        .unwrap()
        .update_agent_run(run.id, run.revision, interrupted, now())
        .unwrap();
    assert!(submitted(&waiting.host, &Authority::default(), &by_id).is_none());
}

/// While anything asked of an agent still waits, nothing is offered to be
/// sent again. Once all of it ended unsent, it is offered in its order.
#[test]
fn what_waits_behind_a_cancelled_prompt_is_offered_with_it_once_it_ended() {
    if isolated(&name(
        "what_waits_behind_a_cancelled_prompt_is_offered_with_it_once_it_ended",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let first = &waiting.accepted;
    let (behind, _) = super::super::prompt(
        &waiting.host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(first.agent.id),
            idempotency_key: "behind".into(),
            prompt: "Then tidy up.".into(),
            ..waiting.request.clone()
        },
        false,
    )
    .unwrap();
    let cancelled = Update::Finished {
        state: State::Cancelled,
        result: Default::default(),
    };
    {
        let store = registry(&waiting.host).unwrap();
        let mut store = store.lock().unwrap();
        let revision = store.agent_run(first.run.id).unwrap().revision;
        store
            .update_agent_run(first.run.id, revision, cancelled, now())
            .unwrap();
    }
    let by_id = first.agent.id.to_string();
    assert!(submitted(&waiting.host, &Authority::default(), &by_id).is_none());

    waiting.give_work();
    courier(&waiting.host, first.agent.id);
    let ended = settled(&waiting.host, behind.run.id);
    assert_eq!(ended.state, State::Failed, "{ended:?}");
    assert_eq!(ended.result.diagnostic.as_deref(), Some(PROJECT_USES_WORK));
    let offered = submitted(&waiting.host, &Authority::default(), &by_id).unwrap();
    assert_eq!(
        offered.request.prompt,
        format!("{}\n\nThen tidy up.", waiting.request.prompt)
    );
}

/// What waits for an agent that has worked goes to its conversation, on the
/// account that has it.
#[test]
fn a_started_agent_goes_on_when_its_project_uses_another_account() {
    if isolated(&name(
        "a_started_agent_goes_on_when_its_project_uses_another_account",
    ))
    .is_some()
    {
        return;
    }
    let (host, _root, request, accounts) = host_with_accounts();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let by_id = first.agent.id.to_string();
    assert!(submitted(&host, &Authority::default(), &by_id).is_none());
    take_the_only_slot(&host, &request);
    let (follow_up, start) = super::super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(first.agent.id),
            idempotency_key: "follow-up".into(),
            ..request
        },
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    assert!(counted(&host, &first.agent).is_empty());
    give_work(&accounts, &first.agent);
    agents_may_run(&host, 2);
    courier(&host, first.agent.id);
    let ran = settled(&host, follow_up.run.id);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
    let agent = saved(&host, first.agent.id);
    assert_eq!(agent.spec.account, Some(accounts.default.id()));
}

/// The agent that started it and waits for it is answered. Only the person
/// reads its prompt by its ID.
#[test]
fn a_parent_hears_that_its_waiting_agent_did_not_start() {
    if isolated(&name("a_parent_hears_that_its_waiting_agent_did_not_start")).is_some() {
        return;
    }
    let (host, _root, request, accounts) = host_with_accounts();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let session = saved(&host, parent.agent.id).session.unwrap();
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(session.id())
        .unwrap();
    take_the_only_slot(&host, &request);
    let child = submit(
        &host,
        &authority,
        Submit {
            idempotency_key: "child".into(),
            prompt: "Read it\n\nThen report.".into(),
            ..request
        },
    )
    .unwrap();
    assert!(waits_for_slot(&host, child.run.id));
    assert_eq!(counted(&host, &child.agent)[0].agents, 1);
    give_work(&accounts, &child.agent);
    courier(&host, child.agent.id);

    // What `cagents agent wait` asks until the run is over.
    let operation = Operation::Run(child.run.id);
    let Reply::Status { run, .. } = process(&host, authority.clone(), operation).unwrap() else {
        panic!("a status");
    };
    assert_eq!(run.state, State::Failed);
    assert_eq!(run.result.diagnostic.as_deref(), Some(PROJECT_USES_WORK));

    let by_id = child.agent.id.to_string();
    let read = submitted(&host, &Authority::default(), &by_id).unwrap();
    assert_eq!(read.request.prompt, "Read it\n\nThen report.");
    assert_eq!(read.accepted.run, run);
    assert!(submitted(&host, &authority, &by_id).is_none());
}
