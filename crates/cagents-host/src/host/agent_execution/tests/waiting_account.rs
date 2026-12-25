//! Which account a new agent starts on once it gets the slot it waited for.
use super::*;
use crate::{
    account::UsageStatus, agent_execution::concurrency::Setting,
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

fn chosen(accounts: &Accounts, project: &Path, account: &Account) {
    accounts.edit(|registry| registry.set_project_default(project, account));
}

/// Removes `account` and its home, as its removal in cagents does.
fn remove(accounts: &Accounts, account: &Account) {
    accounts.edit(|registry| {
        registry.unregister(account.registry_key().unwrap());
    });
    std::fs::remove_dir_all(home(account)).unwrap();
}

fn home(account: &Account) -> PathBuf {
    account.home_directory(&|_| None).unwrap()
}

impl Waiting {
    fn new(ask: impl FnOnce(&mut Spec, &Accounts)) -> Self {
        Self::of(Provider::Claude, ask)
    }

    fn of(provider: Provider, ask: impl FnOnce(&mut Spec, &Accounts)) -> Self {
        let (host, mut request, path) = fixture();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        let accounts = Accounts::of(provider);
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        take_the_only_slot(&host, &request);
        request.idempotency_key = "waits".into();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        ask(spec, &accounts);
        let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
        assert!(waits_for_slot(&host, accepted.run.id));
        assert_eq!(
            accepted.agent.spec.account,
            Some(accounts.default.id()),
            "it was accepted on the default"
        );
        Self {
            host,
            root: path.parent().unwrap().to_owned(),
            accounts,
            request,
            accepted,
        }
    }

    fn project(&self) -> &Path {
        &self.accepted.agent.spec.target.repository
    }

    /// Frees a slot and has the courier start the agent. Returns how its run
    /// ended and the agent as it is saved.
    fn starts(&self) -> (Run, Agent) {
        registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .use_concurrency(Setting::fixed(2));
        self.courier_starts_it()
    }

    fn courier_starts_it(&self) -> (Run, Agent) {
        let id = self.accepted.agent.id;
        super::super::start_queued(&self.host, |accepted| accepted.agent.id != id).unwrap();
        let run = settled(&self.host, self.accepted.run.id);
        let agent = registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(id)
            .unwrap();
        (run, agent)
    }

    /// Checks that the agent ran on `account`, and is saved as being on it.
    fn ran_on(&self, account: &Account) -> Agent {
        let (run, agent) = self.starts();
        started_on(&run, &agent, account);
        agent
    }

    /// Checks that the agent never started, and returns why.
    fn refused(&self) -> String {
        let (run, agent) = self.starts();
        assert_eq!(run.state, State::Failed, "{run:?}");
        assert_eq!(agent.session, None);
        assert_eq!(agent.spec, self.accepted.agent.spec);
        assert!(!self.root.join("spawns").exists(), "a provider started");
        assert_eq!(
            self.host.account_reservations().lock().unwrap().len(),
            0,
            "nothing is held for an agent that won't start"
        );
        assert!(!waits_for_slot(&self.host, run.id));
        self.keeps_its_prompt();
        let why = run.result.diagnostic.unwrap();
        assert!(why.contains("Start"), "it says what to do: {why}");
        why
    }

    /// Checks that the prompt of an agent that ended before it started can
    /// still be read whole, and that nothing sends it by itself.
    fn keeps_its_prompt(&self) {
        super::super::start_queued(&self.host, |_| false).unwrap();
        let operation = Operation::Submitted(self.request.idempotency_key.clone());
        let reply = super::super::process(&self.host, Authority::default(), operation).unwrap();
        let Reply::Submitted(Some(submitted)) = reply else {
            panic!("the request is still known");
        };
        assert_eq!(submitted.request.prompt, self.request.prompt);
        assert_eq!(submitted.accepted.run.state, State::Failed);
        assert_eq!(prompts(&self.root), 0);
        assert!(!self.root.join("spawns").exists(), "a provider started");
    }
}

fn started_on(run: &Run, agent: &Agent, account: &Account) {
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    assert_eq!(agent.spec.account, Some(account.id()));
    let Some(HostedSession::Chat(session)) = &agent.session else {
        panic!("the agent has a conversation");
    };
    assert_eq!(
        session
            .launch
            .recipe
            .environment
            .get("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from),
        Some(home(account))
    );
}

#[test]
fn a_waiting_agent_starts_on_the_account_its_project_was_given() {
    if isolated(&name(
        "a_waiting_agent_starts_on_the_account_its_project_was_given",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|spec, _| spec.permission_mode = Some("acceptEdits".into()));
    chosen(
        &waiting.accounts,
        waiting.project(),
        &waiting.accounts.other,
    );
    let agent = waiting.ran_on(&waiting.accounts.other);
    assert_eq!(
        agent.spec,
        Spec {
            account: Some(waiting.accounts.other.id()),
            ..waiting.accepted.agent.spec.clone()
        },
        "only its account changed"
    );
    let arguments = std::fs::read_to_string(waiting.root.join("claude-arguments")).unwrap();
    assert!(arguments.contains("acceptEdits"), "{arguments}");

    // The request is still the one the caller made, so a retry finds it.
    let again = submit(
        &waiting.host,
        &Authority::default(),
        waiting.request.clone(),
    )
    .unwrap();
    assert_eq!(
        (again.run.id, again.created),
        (waiting.accepted.run.id, false)
    );
}

#[test]
fn a_waiting_agent_stays_when_the_default_account_changes() {
    if isolated(&name(
        "a_waiting_agent_stays_when_the_default_account_changes",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let accounts = &waiting.accounts;
    accounts.edit(|registry| registry.set_default(&accounts.other));
    waiting.ran_on(&accounts.default);
}

#[test]
fn a_waiting_agent_stays_on_the_account_named_for_it() {
    if isolated(&name("a_waiting_agent_stays_on_the_account_named_for_it")).is_some() {
        return;
    }
    let waiting = Waiting::new(|spec, accounts| spec.account = Some(accounts.default.id()));
    chosen(
        &waiting.accounts,
        waiting.project(),
        &waiting.accounts.other,
    );
    waiting.ran_on(&waiting.accounts.default);
}

/// Nothing is left to compare its permissions with, so it doesn't move, also
/// where its project was given another account.
#[test]
fn a_waiting_agent_ends_with_its_account() {
    if isolated(&name("a_waiting_agent_ends_with_its_account")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let accounts = &waiting.accounts;
    chosen(accounts, waiting.project(), &accounts.other);
    remove(accounts, &accounts.default);
    let why = waiting.refused();
    assert!(
        why.contains("account was removed. Start again with the account you want"),
        "{why}"
    );
}

/// A daemon that ended with the slot taken and nothing else done leaves an
/// agent that waits for none, and has its account settled all the same.
#[test]
fn a_restart_after_the_slot_was_taken_still_settles_the_account() {
    if isolated(&name(
        "a_restart_after_the_slot_was_taken_still_settles_the_account",
    ))
    .is_some()
    {
        return;
    }
    let mut waiting = Waiting::new(|_, _| {});
    chosen(
        &waiting.accounts,
        waiting.project(),
        &waiting.accounts.other,
    );
    {
        let store = registry(&waiting.host).unwrap();
        let mut store = store.lock().unwrap();
        store.use_concurrency(Setting::fixed(2));
        assert!(store.take_agent_slot(waiting.accepted.run.id).unwrap());
    }
    waiting.host = fixture_after_a_reboot().0;
    assert!(!waits_for_slot(&waiting.host, waiting.accepted.run.id));
    let (run, agent) = waiting.courier_starts_it();
    started_on(&run, &agent, &waiting.accounts.other);
}

/// The mode is the one it was accepted in or none at all: an account that
/// forbids it doesn't get the agent in another.
#[test]
fn a_waiting_agent_does_not_start_where_its_permission_mode_is_forbidden() {
    if isolated(&name(
        "a_waiting_agent_does_not_start_where_its_permission_mode_is_forbidden",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|spec, _| spec.permission_mode = Some("bypassPermissions".into()));
    let other = &waiting.accounts.other;
    std::fs::write(
        home(other).join("settings.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    chosen(&waiting.accounts, waiting.project(), other);
    let why = waiting.refused();
    assert!(why.contains("permission mode YOLO"), "{why}");
}

/// The reason names what differs, and neither its value nor its file.
#[test]
fn a_waiting_agent_does_not_start_where_its_permissions_differ() {
    if isolated(&name(
        "a_waiting_agent_does_not_start_where_its_permissions_differ",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let other = &waiting.accounts.other;
    std::fs::write(
        home(other).join("settings.json"),
        r#"{"permissions":{"allow":["Bash(deploy:*)"]}}"#,
    )
    .unwrap();
    chosen(&waiting.accounts, waiting.project(), other);
    let why = waiting.refused();
    assert!(why.contains("whose permission rules differ"), "{why}");
    assert!(!why.contains("deploy"), "{why}");
}

#[test]
fn a_waiting_agent_does_not_start_where_the_model_it_named_is_missing() {
    if isolated(&name(
        "a_waiting_agent_does_not_start_where_the_model_it_named_is_missing",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::new(|spec, _| spec.model = Some("spark".into()));
    let other = &waiting.accounts.other;
    Accounts::lists(other, &["opus"], now());
    chosen(&waiting.accounts, waiting.project(), other);
    let why = waiting.refused();
    assert!(why.contains("doesn't offer the model spark"), "{why}");
}

/// Codex reads the sandbox that `never` leaves out from its configuration, which
/// says nothing of it here. The accounts have the same, so nothing changes.
#[test]
fn a_waiting_codex_agent_moves_between_accounts_configured_alike() {
    if isolated(&name(
        "a_waiting_codex_agent_moves_between_accounts_configured_alike",
    ))
    .is_some()
    {
        return;
    }
    let waiting = Waiting::of(Provider::Codex, |spec, _| {
        spec.permission_mode = Some("never".into());
    });
    let accounts = &waiting.accounts;
    for account in [&accounts.default, &accounts.other] {
        std::fs::write(home(account).join("config.toml"), "model = \"a\"\n").unwrap();
    }
    chosen(accounts, waiting.project(), &accounts.other);
    let store = registry(&waiting.host).unwrap();
    let settle = |accepted: &Accepted| {
        super::super::waiting_account::settle(&waiting.host, &store, accepted, |why| why).unwrap()
    };
    let settled = settle(&waiting.accepted).unwrap();
    assert_eq!(
        settled.agent.spec,
        Spec {
            account: Some(accounts.other.id()),
            ..waiting.accepted.agent.spec.clone()
        }
    );
    assert_eq!(
        store.lock().unwrap().agent(settled.agent.id).unwrap(),
        settled.agent
    );
    assert!(settle(&settled).is_none(), "it is settled already");
}

/// Its first message decides where the agent starts, and what waits behind it
/// goes to the same conversation.
#[test]
fn a_follow_up_goes_where_the_waiting_agent_went() {
    if isolated(&name("a_follow_up_goes_where_the_waiting_agent_went")).is_some() {
        return;
    }
    let waiting = Waiting::new(|_, _| {});
    let id = waiting.accepted.agent.id;
    let (follow_up, start) = super::super::prompt(
        &waiting.host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(id),
            idempotency_key: "follow-up".into(),
            ..waiting.request.clone()
        },
        false,
    )
    .unwrap();
    assert_eq!(
        start,
        Start::Queued {
            behind: Some(waiting.accepted.run.id)
        }
    );
    chosen(
        &waiting.accounts,
        waiting.project(),
        &waiting.accounts.other,
    );
    let first = waiting.ran_on(&waiting.accounts.other);
    eventually(
        || {
            super::super::start_queued(&waiting.host, |accepted| accepted.agent.id != id).unwrap();
            let store = registry(&waiting.host).unwrap();
            let run = store.lock().unwrap().agent_run(follow_up.run.id).unwrap();
            run.state.is_terminal()
        },
        "the follow-up never ran",
    );
    let run = settled(&waiting.host, follow_up.run.id);
    let agent = registry(&waiting.host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(id)
        .unwrap();
    started_on(&run, &agent, &waiting.accounts.other);
    assert_eq!(
        agent.session.map(|session| session.id()),
        first.session.map(|session| session.id())
    );
    assert_eq!(prompts(&waiting.root), 2);
}
