//! New agents that wait for a slot while their account changes under them.
use super::*;
use crate::{
    account::UsageStatus,
    agent_execution::{Submitted, concurrency::Setting},
    host::agent_execution::account_selection::{AccountSelection, tests::Accounts},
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

/// Whether `agent` is recorded on `account`, and its conversation runs there.
fn runs_on(host: &SharedHost, agent: AgentId, account: &Account) {
    let agent = saved(host, agent);
    assert_eq!(agent.spec.account, Some(account.id()));
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("it has a conversation");
    };
    let bound = AccountSelection::installation()
        .unwrap()
        .bound(&session.launch)
        .unwrap();
    assert_eq!(bound.id(), account.id());
}

/// Lets `run` of `agent` start, and returns what its row says of it.
fn started(host: &SharedHost, agent: AgentId, run: RunId) -> Option<String> {
    agents_may_run(host, 2);
    courier(host, agent);
    let run = settled(host, run);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    run.result.diagnostic
}

impl Waiting {
    fn new(ask: impl FnOnce(&mut Spec, &Accounts)) -> Self {
        Self::asked_by(ask, |host, request, _| {
            submit(host, &Authority::default(), request).unwrap()
        })
    }

    /// As [`Self::new`], for a saved command's agent whose run says
    /// `unlisted` of the account it was accepted on.
    fn of_command(ask: impl FnOnce(&mut Spec, &Accounts), unlisted: Option<&str>) -> Self {
        Self::asked_by(ask, |host, request, accounts| {
            let run = run_command(
                host,
                request,
                &accounts.default,
                (crate::commands::RoutingReason::SelectedAccount, None),
                unlisted,
            );
            let store = registry(host).unwrap();
            let store = store.lock().unwrap();
            Accepted {
                agent: store.agent(run.agent).unwrap(),
                run: store.agent_run(run.id).unwrap(),
                created: true,
            }
        })
    }

    fn asked_by(
        ask: impl FnOnce(&mut Spec, &Accounts),
        submit: impl FnOnce(&SharedHost, Submit, &Accounts) -> Accepted,
    ) -> Self {
        let (host, root, mut request, accounts) = host_with_accounts();
        take_the_only_slot(&host, &request);
        request.idempotency_key = "waits".into();
        request.prompt = "Read the owned fixture\n\nThen say all that is in it.".into();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        ask(spec, &accounts);
        let accepted = submit(&host, request.clone(), &accounts);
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

    /// Takes a slot for the agent and does nothing else, and returns its run.
    fn takes_its_slot(&self) -> Run {
        agents_may_run(&self.host, 2);
        let store = registry(&self.host).unwrap();
        let mut store = store.lock().unwrap();
        assert!(store.take_agent_slot(self.accepted.run.id, now()).unwrap());
        store.agent_run(self.accepted.run.id).unwrap()
    }

    /// Checks that the agent starts, once it can, on the account it was
    /// accepted on, and returns what its row says of that.
    fn starts_where_it_was(&self) -> Option<String> {
        let agent = self.accepted.agent.id;
        let said = started(&self.host, agent, self.accepted.run.id);
        runs_on(&self.host, agent, &self.accounts.default);
        assert_eq!(saved(&self.host, agent).spec, self.accepted.agent.spec);
        said
    }

    /// Checks that the agent starts on the account called Work, with nothing
    /// else of what it was accepted with changed, and says so.
    fn starts_on_work(&self) {
        let agent = self.accepted.agent.id;
        let said = started(&self.host, agent, self.accepted.run.id);
        assert_eq!(said.as_deref(), Some(ON_WORK));
        runs_on(&self.host, agent, &self.accounts.other);
        assert_eq!(
            saved(&self.host, agent).spec,
            Spec {
                account: Some(self.accounts.other.id()),
                ..self.accepted.agent.spec.clone()
            }
        );
    }

    /// Removes the account the agent was accepted on.
    fn lose_its_account(&self) {
        lose(&self.accounts);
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

fn lose(accounts: &Accounts) {
    let gone = &accounts.default;
    accounts.edit(|registry| {
        registry.unregister(gone.registry_key().unwrap());
    });
    std::fs::remove_dir_all(gone.home_directory(&|_| None).unwrap()).unwrap();
}

const ON_WORK: &str = "Started on Work, the account its project uses now.";
const GONE: &str =
    "The selected provider account was removed. Choose another account, then start again.";

#[test]
fn a_waiting_agent_starts_on_the_account_its_project_uses_by_then() {
    if isolated(&name(
        "a_waiting_agent_starts_on_the_account_its_project_uses_by_then",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    courier(&waiting.host, waiting.accepted.agent.id);
    assert!(
        waits_for_slot(&waiting.host, waiting.accepted.run.id),
        "the change alone neither ends nor starts it"
    );
    waiting.starts_on_work();
}

/// A command's run says which account it started on, and what that one doesn't
/// list, not what was true of the account it was accepted on.
#[test]
fn a_waiting_commands_run_says_which_account_it_started_on() {
    if isolated(&name(
        "a_waiting_commands_run_says_which_account_it_started_on",
    ))
    .is_some()
    {
        return;
    }
    let ask = |spec: &mut Spec, accounts: &Accounts| {
        spec.model = Some("opus".into());
        spec.reasoning_effort = Some("high".into());
        accounts.lists_opus_at(&accounts.default, &["low", "medium"]);
        accounts.lists_opus_at(&accounts.other, &["low", "medium", "high"]);
    };
    let waiting = Waiting::of_command(ask, Some("It may run at another effort."));
    let run = waiting.accepted.run.id;
    let accepted = command_run(&waiting.host, run);
    assert_eq!(
        accepted.routing.unwrap().account,
        waiting.accounts.default.id()
    );
    assert!(accepted.unlisted.is_some());
    waiting.give_work();
    waiting.starts_on_work();
    let started = command_run(&waiting.host, run);
    let routing = started.routing.unwrap();
    assert_eq!(routing.account, waiting.accounts.other.id());
    assert_eq!(
        routing.reason,
        crate::commands::RoutingReason::SelectedAccount
    );
    assert_eq!(routing.refused, []);
    assert_eq!(started.unlisted, None);
}

/// Checks that an agent whose project's new account is in the state `status`
/// starts on the account it was accepted with, and says `why`.
fn starts_where_it_was_with_work(status: UsageStatus, used: f32, why: &str) {
    let waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    let accounts = &waiting.accounts;
    accounts.keep(&accounts.other, status, used);
    assert_eq!(
        waiting.starts_where_it_was().unwrap(),
        format!(
            "Started on the account it was accepted with. Work, which its project uses now, {why}."
        )
    );
}

#[test]
fn a_waiting_agent_keeps_its_account_while_its_projects_is_signed_out() {
    if isolated(&name(
        "a_waiting_agent_keeps_its_account_while_its_projects_is_signed_out",
    ))
    .is_some()
    {
        return;
    }
    starts_where_it_was_with_work(UsageStatus::NeedsLogin, 0.1, "is signed out");
}

#[test]
fn a_waiting_agent_keeps_its_account_while_its_projects_is_at_its_limit() {
    if isolated(&name(
        "a_waiting_agent_keeps_its_account_while_its_projects_is_at_its_limit",
    ))
    .is_some()
    {
        return;
    }
    starts_where_it_was_with_work(UsageStatus::Limited, 1.0, "is at its limit");
}

#[test]
fn a_waiting_agent_keeps_its_account_when_its_project_gets_another_providers() {
    if isolated(&name(
        "a_waiting_agent_keeps_its_account_when_its_project_gets_another_providers",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let codex = Accounts::of(Provider::Codex);
    give_work(&codex, &waiting.accepted.agent);
    assert_eq!(waiting.starts_where_it_was(), None);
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
    assert_eq!(waiting.starts_where_it_was(), None);
}

#[test]
fn a_waiting_agent_stays_on_the_account_named_for_it() {
    if isolated(&name("a_waiting_agent_stays_on_the_account_named_for_it")).is_some() {
        return;
    }
    let waiting = Waiting::new(|spec, accounts| spec.account = Some(accounts.default.id()));
    waiting.give_work();
    assert_eq!(waiting.starts_where_it_was(), None);
}

#[test]
fn a_waiting_agent_ends_when_its_account_is_gone() {
    if isolated(&name("a_waiting_agent_ends_when_its_account_is_gone")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    waiting.lose_its_account();
    agents_may_run(&waiting.host, 2);
    assert_eq!(waiting.ends(), GONE);
}

/// Even at its limit: there is no other.
#[test]
fn a_waiting_agent_whose_account_is_gone_starts_on_its_projects() {
    if isolated(&name(
        "a_waiting_agent_whose_account_is_gone_starts_on_its_projects",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    let accounts = &waiting.accounts;
    accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    waiting.lose_its_account();
    waiting.starts_on_work();
}

/// A daemon that ended before it settled the account, though the slot was
/// taken, leaves it to the next.
#[test]
fn a_restart_after_the_slot_was_taken_still_follows_the_project() {
    if isolated(&name(
        "a_restart_after_the_slot_was_taken_still_follows_the_project",
    ))
    .is_some()
    {
        return;
    }
    let mut waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    waiting.takes_its_slot();
    waiting.host = fixture_after_a_reboot().0;
    assert!(!waits_for_slot(&waiting.host, waiting.accepted.run.id));
    waiting.starts_on_work();
}

/// One that ended with the account settled and nothing launched leaves an
/// agent that starts there, whatever its project was given since.
#[test]
fn an_account_settled_before_a_restart_is_the_one_the_agent_starts_on() {
    if isolated(&name(
        "an_account_settled_before_a_restart_is_the_one_the_agent_starts_on",
    ))
    .is_some()
    {
        return;
    }
    let mut waiting = Waiting::new(|_, _| {});
    waiting.give_work();
    let run = waiting.takes_its_slot();
    let store = registry(&waiting.host).unwrap();
    let agent = waiting.accepted.agent.clone();
    let (agent, run) = super::super::waiting_account::settle(&waiting.host, &store, agent, run)
        .unwrap()
        .unwrap();
    assert_eq!(agent.spec.account, Some(waiting.accounts.other.id()));
    assert_eq!(run.result.diagnostic.as_deref(), Some(ON_WORK));
    let third = waiting.accounts.another();
    let project = agent.spec.target.repository;
    waiting
        .accounts
        .edit(|registry| registry.set_project_default(&project, &third));
    waiting.host = fixture_after_a_reboot().0;
    waiting.starts_on_work();
}

/// Once its launch is under way, an agent is no longer one that waits.
#[test]
fn an_agent_whose_launch_is_under_way_is_left_alone() {
    if isolated(&name("an_agent_whose_launch_is_under_way_is_left_alone")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let run = {
        let taken = Accepted {
            run: waiting.takes_its_slot(),
            ..waiting.accepted.clone()
        };
        let store = registry(&waiting.host).unwrap();
        let mut store = store.lock().unwrap();
        assert!(store.claim_agent_dispatch(&taken, now()).unwrap());
        assert!(!store.agent_never_started(&taken.agent).unwrap());
        taken.run
    };
    waiting.give_work();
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
    let cancel = |run: RunId| {
        let cancelled = Update::Finished {
            state: State::Cancelled,
            result: Default::default(),
        };
        let store = registry(&waiting.host).unwrap();
        let mut store = store.lock().unwrap();
        let revision = store.agent_run(run).unwrap().revision;
        store
            .update_agent_run(run, revision, cancelled, now())
            .unwrap();
    };
    cancel(first.run.id);
    let by_id = first.agent.id.to_string();
    assert!(submitted(&waiting.host, &Authority::default(), &by_id).is_none());

    cancel(behind.run.id);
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
    give_work(&accounts, &first.agent);
    agents_may_run(&host, 2);
    courier(&host, first.agent.id);
    let ran = settled(&host, follow_up.run.id);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
    runs_on(&host, first.agent.id, &accounts.default);
}

/// An agent that works, with an agent it started that waits for a slot.
struct Family {
    host: SharedHost,
    accounts: Accounts,
    authority: Authority,
    child: Accepted,
}

impl Family {
    /// `mode` is the child's where it isn't the one its parent gives it.
    fn new(mode: Option<&str>) -> Self {
        let (host, _root, request, accounts) = host_with_accounts();
        let mut parent = request.clone();
        let Destination::New(spec) = &mut parent.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("default".into());
        let parent = submit(&host, &Authority::default(), parent).unwrap();
        assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
        let session = saved(&host, parent.agent.id).session.unwrap();
        let authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session.id())
            .unwrap();
        take_the_only_slot(&host, &request);
        let ask = |key: &str| Submit {
            idempotency_key: key.into(),
            prompt: "Read it\n\nThen report.".into(),
            ..request.clone()
        };
        let mut child = submit(&host, &authority, ask("child")).unwrap();
        if let Some(mode) = mode {
            // As accepted while its parent had that mode too.
            let spec = Spec {
                permission_mode: Some(mode.into()),
                ..child.agent.spec
            };
            let directory = std::fs::File::open(&spec.target.directory).unwrap();
            child = registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .submit_agent_with_spec(
                    &child.agent.origin,
                    &ask("wider child"),
                    Selection {
                        spec: Some(&spec),
                        directory: Some(
                            super::super::working_directory::identity(&directory).unwrap(),
                        ),
                        attachments: &[],
                        waits_for_slot: true,
                        title: None,
                        // Not held to the lead's narrower mode on start, so the
                        // test exercises `waiting_account`'s refusal to move it.
                        led: crate::host::model::Led {
                            sandbox: Some(crate::host::model::Sandbox::Unset),
                            within_lead: Some(false),
                        },
                    },
                    None,
                    now(),
                )
                .unwrap();
        }
        assert!(waits_for_slot(&host, child.run.id));
        Self {
            host,
            accounts,
            authority,
            child,
        }
    }
}

#[test]
fn an_agents_waiting_agent_follows_the_project_within_its_starters_permissions() {
    if isolated(&name(
        "an_agents_waiting_agent_follows_the_project_within_its_starters_permissions",
    ))
    .is_some()
    {
        return;
    }
    let family = Family::new(None);
    let child = &family.child;
    give_work(&family.accounts, &child.agent);
    let said = started(&family.host, child.agent.id, child.run.id);
    assert_eq!(said.as_deref(), Some(ON_WORK));
    runs_on(&family.host, child.agent.id, &family.accounts.other);
    let mode = |agent: &Agent| agent.spec.permission_mode.clone();
    assert_eq!(mode(&child.agent).as_deref(), Some("default"));
    assert_eq!(
        mode(&saved(&family.host, child.agent.id)),
        mode(&child.agent)
    );
}

/// Its starter has fewer permissions now than when it was accepted, so a new
/// agent like it would be refused.
#[test]
fn a_limited_agents_waiting_agent_gets_no_new_account_with_more_permissions() {
    if isolated(&name(
        "a_limited_agents_waiting_agent_gets_no_new_account_with_more_permissions",
    ))
    .is_some()
    {
        return;
    }
    let family = Family::new(Some("bypassPermissions"));
    let child = &family.child;
    give_work(&family.accounts, &child.agent);
    let said = started(&family.host, child.agent.id, child.run.id);
    assert_eq!(
        said.as_deref(),
        Some(
            "Started on the account it was accepted with. Work, which its project uses now, wasn't used: cagents can't confirm that it keeps its permissions there."
        )
    );
    runs_on(&family.host, child.agent.id, &family.accounts.default);
    assert_eq!(saved(&family.host, child.agent.id).spec, child.agent.spec);
}

/// The agent that started it and waits for it is answered. Only the person
/// reads its prompt by its ID.
#[test]
fn a_parent_hears_that_its_waiting_agent_did_not_start() {
    if isolated(&name("a_parent_hears_that_its_waiting_agent_did_not_start")).is_some() {
        return;
    }
    let Family {
        host,
        accounts,
        authority,
        child,
    } = Family::new(None);
    lose(&accounts);
    agents_may_run(&host, 2);
    courier(&host, child.agent.id);

    // What `cagents agent wait` asks until the run is over.
    let operation = Operation::Run(child.run.id);
    let Reply::Status { run, .. } = process(&host, authority.clone(), operation).unwrap() else {
        panic!("a status");
    };
    assert_eq!(run.state, State::Failed);
    assert_eq!(run.result.diagnostic.as_deref(), Some(GONE));

    let by_id = child.agent.id.to_string();
    let read = submitted(&host, &Authority::default(), &by_id).unwrap();
    assert_eq!(read.request.prompt, "Read it\n\nThen report.");
    assert_eq!(read.accepted.run, run);
    assert!(submitted(&host, &authority, &by_id).is_none());
}
