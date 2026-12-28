//! An automation whose account can't take its work: each occurrence is done
//! once in the end, or says what it waits for, and no prompt is sent twice.
use super::{slot_tests::by_hand, *};
use crate::{
    account::{
        Account, Identity, UsageSnapshot, UsageStatus,
        cache::{Cache, Entry},
    },
    agent::Provider,
    agent_execution::{Destination, HostedSession, Run, State},
    automations::{
        AWAITING_AGENT_SLOT, AWAITING_CAPACITY, AWAITING_CONNECTION, AWAITING_RETRY,
        AWAITING_SIGN_IN, AWAITING_USAGE, AccountReason, Automation, Definition, LeftAccount,
        LeftBecause, RunAccount, Schedule, SchedulePattern, When,
    },
    chat,
    host::{
        agent_execution::{
            account_selection::tests::Accounts,
            mailbox::Courier,
            tests::{fixture as installation, fixture_after_a_reboot, isolated, settled},
        },
        model::automation_sign_ins::Untold,
    },
    test_timing::eventually,
};

fn asked_for() -> Trigger {
    Trigger::Manual {
        request: Uuid::new_v4(),
    }
}

struct Fixture {
    host: SharedHost,
    root: PathBuf,
    accounts: Accounts,
    handle: Handle,
    automation: Automation,
    /// Dropped first, so nothing it moves outlives its host.
    courier: Option<Courier>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.courier = None;
        let _ = crate::host::finish_chat_shutdown(&self.host);
    }
}

/// Nobody ever set `own` up, for which the fixture makes an empty home. Fails
/// rather than remove anything in it.
fn never_set_up(own: &Account) {
    std::fs::remove_dir(own.resolved_home().unwrap()).unwrap();
}

fn out_of_usage(account: &Account) -> LeftAccount {
    LeftAccount {
        account: account.id(),
        because: Some(LeftBecause::Usage),
    }
}

impl Fixture {
    /// An automation asked for `prompt` that names no account. The reader's
    /// default and the other both have a name and room.
    fn new(prompt: &str) -> Self {
        let (host, request, path) = installation();
        let root = path.parent().unwrap().to_owned();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accounts = Accounts::of(Provider::Claude);
        accounts.edit(|registry| {
            registry.set_label(&accounts.default, Some("Personal".into()));
            registry.set_label(&accounts.other, Some("Work".into()));
        });
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        let Destination::New(agent) = request.destination else {
            unreachable!()
        };
        let minute = (service::now().unwrap() / 60_000 % 60) as u8;
        let automation = service::create(
            &host,
            Definition {
                name: "Account fixture".into(),
                prompt: prompt.into(),
                agent,
                when: When::Schedule(Schedule {
                    // One occurrence is due just now.
                    pattern: SchedulePattern::Hourly { minute },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
            },
        )
        .unwrap();
        assert_eq!(automation.definition.agent.account, None);
        Self {
            handle: by_hand(&host, &root),
            courier: Some(Courier::start(&host).unwrap()),
            host,
            root,
            accounts,
            automation,
        }
    }

    /// The project's account was chosen, so its work stays there.
    fn pinned(prompt: &str) -> Self {
        let fixture = Self::new(prompt);
        fixture.accounts.edit(|registry| {
            registry.set_project_default(&fixture.root.join("project"), &fixture.accounts.default);
        });
        fixture
    }

    /// An automation that names `account`, saved before it was kept whether
    /// someone chose that.
    fn older(&self, account: &Account) -> Automation {
        let mut definition = self.automation.definition.clone();
        definition.name = "Older".into();
        definition.agent.account = Some(account.id());
        let id = service::create(&self.host, definition).unwrap().id;
        let registry = self.handle.0.registry.lock().unwrap();
        registry
            .fixture_connection()
            .execute(
                "UPDATE automations
                 SET record = json_remove(record, '$.definition.account_chosen') WHERE id = ?1",
                [id.to_string()],
            )
            .unwrap();
        let automation = registry.automation(id).unwrap();
        assert!(!automation.definition.account_chosen);
        automation
    }

    fn fire(&self) -> Firing {
        self.fire_of(&self.automation)
    }

    fn fire_of(&self, automation: &Automation) -> Firing {
        let routed = self
            .handle
            .route(&self.host, automation.id, &asked_for(), None, None, false);
        let (claim, _) = self
            .handle
            .claim_manual(
                automation.id,
                automation.execution_revision,
                Uuid::new_v4(),
                automation.next.clone(),
                true,
                None,
                None,
                None,
                &routed.route,
                service::now().unwrap(),
            )
            .unwrap();
        routed.accepted(claim.accepted.as_ref());
        let firing = claim.firing.clone();
        self.handle.launch(&self.host, claim).unwrap();
        firing
    }

    fn saved(&self, firing: &Firing) -> Firing {
        self.handle
            .0
            .registry
            .lock()
            .unwrap()
            .automation_firing(firing.id)
            .unwrap()
    }

    fn ended(&self, firing: &Firing) -> Run {
        let run = self.saved(firing).run.expect("the firing started");
        settled(&self.host, run)
    }

    /// Waits until `automation` is free for another run. Its last one lets go
    /// of it once its agent is known to have stopped, which is after the run's
    /// result is kept; one started before then is skipped.
    fn let_go(&self, automation: &Automation) {
        eventually("the automation being free for another run", || {
            self.handle.tick(&self.host).unwrap();
            let registry = self.handle.0.registry.lock().unwrap();
            let automation = registry.automation(automation.id).unwrap();
            automation.active_firing.is_none()
        });
    }

    fn account(&self, firing: &Firing) -> Option<crate::account::AccountId> {
        let agent = self.saved(firing).agent.unwrap();
        let registry = self.handle.0.registry.lock().unwrap();
        registry.agent(agent).unwrap().spec.account
    }

    /// The person turns the automation on, next due tomorrow.
    fn turn_on(&self) {
        let now = service::now().unwrap();
        let mut registry = self.handle.0.registry.lock().unwrap();
        let revision = registry.automation(self.automation.id).unwrap().revision;
        let next = crate::automations::Occurrence {
            due_ms: now + 86_400_000,
            local: "tomorrow".into(),
        };
        registry
            .set_automation_enabled(self.automation.id, revision, Some(next), true, now)
            .unwrap();
    }

    /// The person pauses the automation.
    fn pause(&self) {
        let id = self.automation.id;
        let revision = {
            let registry = self.handle.0.registry.lock().unwrap();
            registry.automation(id).unwrap().revision
        };
        service::process_under_control(
            &self.host,
            crate::agent_execution::Authority::default(),
            crate::automations::Request::SetEnabled {
                id,
                revision,
                enabled: false,
                confirmed: true,
                shown_command: None,
            },
        )
        .unwrap();
    }

    /// `firing`'s run ended as `state`, saying that its automation was paused,
    /// was sent nothing more, and left no process behind.
    fn assert_ended_with_its_pause(&self, firing: &Firing, state: State) {
        let run = self.ended(firing);
        assert_eq!(run.state, state, "{run:?}");
        let said = run.result.diagnostic.unwrap();
        assert!(
            said.contains("its automation was paused") || said.contains("was disabled"),
            "{said}"
        );
        assert_eq!(self.prompts().len(), 1);
        eventually("the automation letting go of its run", || {
            self.handle.tick(&self.host).unwrap();
            let registry = self.handle.0.registry.lock().unwrap();
            let owner = registry.automation(self.automation.id).unwrap();
            owner.active_firing.is_none()
        });
        let registry = self.handle.0.registry.lock().unwrap();
        let agent = registry.agent(run.agent).unwrap();
        assert!(agent.closed || registry.agent_process_ended(agent.id).unwrap());
    }

    /// Waits until the firing says it waits for `label`.
    fn waits(&self, firing: &Firing, label: &str) -> String {
        eventually("the firing saying what it waits for", || {
            self.saved(firing).waits_for() == Some(label)
        });
        self.saved(firing).diagnostic.unwrap()
    }

    /// `account` was read just now, and has room.
    fn has_room(&self, account: &Account) {
        self.accounts.reported(
            account,
            UsageStatus::Ok,
            0.1,
            0.0,
            service::now().unwrap() + 1,
        );
    }

    /// `account` was read just now, and its settings set a key.
    fn is_on_a_key(&self, account: &Account) {
        let now = service::now().unwrap();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.charge_to_setting("ANTHROPIC_API_KEY");
        let entry = Entry {
            identity: Some(Identity::default()),
            snapshot,
            inventory_observed_at: None,
        };
        let cache = Cache::installation().unwrap();
        cache.store_account(account, entry).unwrap();
    }

    /// `account` was read just now, and offers Opus at `efforts`.
    fn lists_opus_at(&self, account: &Account, efforts: &[&str]) {
        self.accounts.lists_opus_at(account, efforts);
    }

    /// An automation that runs Opus at high effort, in one agent throughout.
    fn at_high_effort(&self) -> Automation {
        let mut definition = self.automation.definition.clone();
        definition.name = "High effort".into();
        definition.session_mode = SessionMode::Reuse;
        definition.agent.model = Some("opus".into());
        definition.agent.reasoning_effort = Some("high".into());
        service::create(&self.host, definition).unwrap()
    }

    /// The account the reader is still to be told to sign in to.
    fn untold(&self) -> Option<Untold> {
        let registry = self.handle.0.registry.lock().unwrap();
        registry.untold_wait(service::now().unwrap()).unwrap()
    }

    /// Whether the notice `told` asked for has nothing left to ask for.
    fn is_over(&self, told: &Untold) -> bool {
        let registry = self.handle.0.registry.lock().unwrap();
        registry
            .automation_attention_resolved(told.automation, told.sequence)
            .unwrap()
    }

    /// At most `slots` agents run at once.
    fn allow(&self, slots: usize) {
        use crate::agent_execution::concurrency::Setting;
        let mut registry = self.handle.0.registry.lock().unwrap();
        registry.use_concurrency(Setting::fixed(slots));
    }

    /// Brings the next look at the held run forward.
    fn due(&self) {
        self.looked();
        self.handle
            .0
            .registry
            .lock()
            .unwrap()
            .fixture_connection()
            .execute_batch(
                "UPDATE chat_limit_waits SET revision = revision + 1,
                 record = json_replace(record, '$.waits_for.seen_ms', 1,
                     '$.waits_for.until_ms', 1, '$.automation.again_ms', 1)",
            )
            .unwrap();
        self.look();
    }

    /// Has the courier look at every held run now.
    fn look(&self) {
        // A pass under way may have read the runs before they changed, and
        // would put the next look off for a minute once it is done.
        self.courier.as_ref().unwrap().wake_and_wait_for_scan();
        self.looked();
        let mailbox = self.host.services().mailbox().unwrap();
        mailbox.continuations().look_now();
        self.courier.as_ref().unwrap().wake_and_wait_for_scan();
        self.looked();
    }

    /// Waits until no look is under way: its end decides when the next is.
    fn looked(&self) {
        eventually("the look at a held run ending", || {
            !agent_execution::continuation::moving(&self.host)
        });
    }

    /// Whether `firing`'s run waits to be sent by its scheduler.
    fn is_unsent(&self, firing: &Firing) -> bool {
        let firing = self.saved(firing);
        let registry = self.handle.0.registry.lock().unwrap();
        registry.unsent_automation_run(&firing).unwrap().is_some()
    }

    /// Waits until `firing`'s run is found not to have started, and has it
    /// tried again now.
    fn try_again(&self, firing: &Firing) {
        eventually("the run is found unsent", || self.is_unsent(firing));
        self.handle.tick(&self.host).unwrap();
        for unsent in self.handle.0.unsent.lock().unwrap().values_mut() {
            unsent.retry = Instant::now();
        }
        self.handle.tick(&self.host).unwrap();
    }

    /// An automation whose agents start under Work, which doesn't let them
    /// until [`starts_again`](Self::starts_again).
    fn that_cannot_start(&self, when: When) -> Automation {
        std::fs::write(self.refusal(), "").unwrap();
        let mut definition = self.automation.definition.clone();
        definition.name = "Work's".into();
        definition.agent.account = Some(self.accounts.other.id());
        definition.when = when;
        service::create(&self.host, definition).unwrap()
    }

    fn starts_again(&self) {
        std::fs::remove_file(self.refusal()).unwrap();
    }

    fn refusal(&self) -> PathBuf {
        let home = self.accounts.other.resolved_home().unwrap();
        home.join("refuse-start")
    }

    /// How often a provider was started under `account`.
    fn starts(&self, account: &Account) -> usize {
        let home = account.resolved_home().unwrap();
        std::fs::read_to_string(self.root.join("spawn-accounts"))
            .unwrap_or_default()
            .lines()
            .filter(|started| Some(*started) == home.to_str())
            .count()
    }

    /// Waits until a run's move to Work, which doesn't let it start, failed.
    fn move_failed(&self) {
        eventually("Work's process failing to start", || {
            self.starts(&self.accounts.other) == 1
        });
        self.looked();
    }

    /// The computer restarts, and the next daemon serves.
    fn reboot(&mut self) {
        self.courier = None;
        crate::host::finish_chat_shutdown(&self.host).unwrap();
        let (host, _, path) = fixture_after_a_reboot();
        crate::host::model::Registry::at(&path)
            .unwrap()
            .interrupt_unproven_agent_runs(service::now().unwrap())
            .unwrap();
        self.handle = by_hand(&host, &self.root);
        self.host = host;
        self.courier = Some(Courier::start(&self.host).unwrap());
    }

    /// Has the automation's schedule start it now.
    fn occurs(&self) -> Option<Firing> {
        let now = service::now().unwrap();
        let schedule = self.automation.definition.when.schedule().unwrap();
        let due = Compiled::new(schedule)
            .unwrap()
            .next_after(now - 59 * 60 * 1000)
            .unwrap();
        let id = self.automation.id;
        let registry = || self.handle.0.registry.lock().unwrap();
        let revision = registry().automation(id).unwrap().revision;
        registry()
            .set_automation_enabled(id, revision, Some(due), true, now)
            .unwrap();
        self.handle.tick(&self.host).unwrap();
        registry()
            .automation_history(None, None, 1)
            .unwrap()
            .firings
            .pop()
    }

    /// Claude keeps the history of each conversation it starts.
    fn keeps_history(&self) {
        std::fs::write(
            self.root.join("new-history"),
            concat!(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Begun"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
    }

    /// Has the agent of `firing` keep the ID its provider gave the
    /// conversation, as the process that outlives the daemon does.
    fn names_conversation(&self, firing: &Firing) {
        let arguments = std::fs::read_to_string(self.root.join("claude-arguments")).unwrap();
        let id = arguments
            .lines()
            .find_map(|argument| argument.strip_prefix("--session-id="))
            .expect("a new conversation is given its ID");
        let agent = self.saved(firing).agent.unwrap();
        let mut registry = self.handle.0.registry.lock().unwrap();
        let Some(HostedSession::Chat(bound)) = registry.agent(agent).unwrap().session else {
            panic!("the agent runs in a chat");
        };
        let mut named = bound.clone();
        named.launch.session_id = Some(id.into());
        assert!(
            registry
                .adopt_authenticated_agent_session(
                    &[HostedSession::Chat(bound)],
                    &HostedSession::Chat(named),
                )
                .unwrap()
        );
    }

    fn prompts(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("user-frames"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The run `firing` started ended well, asked once to begin and once to
    /// go on.
    fn assert_went_on(&self, firing: &Firing) -> String {
        let run = self.ended(firing);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
        let prompts = self.prompts();
        let [_, on] = prompts.as_slice() else {
            panic!("each prompt is sent once: {prompts:?}");
        };
        assert!(on.contains(chat::CARRY_ON), "{on}");
        on.clone()
    }
}

#[test]
fn a_new_run_starts_on_an_account_with_room() {
    if isolated(
        "host::automations::broker::account_tests::a_new_run_starts_on_an_account_with_room",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let firing = fixture.fire();
    assert_eq!(fixture.account(&firing), Some(other.id()));
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(
        (on.account, on.instead_of),
        (other.id(), Some(out_of_usage(default)))
    );
    assert!(
        matches!(on.reason, AccountReason::Routed(_)),
        "{:?}",
        on.reason
    );

    // Its next run starts on the default again.
    fixture.let_go(&fixture.automation);
    fixture.has_room(default);
    let firing = fixture.fire();
    assert_eq!(fixture.account(&firing), Some(default.id()));
    assert_eq!(
        fixture.saved(&firing).account,
        Some(RunAccount {
            account: default.id(),
            reason: AccountReason::Default,
            instead_of: None,
            billed: Some(false),
            unlisted: None,
        })
    );
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
    eventually("the reservations ending", || {
        fixture.host.account_reservations().lock().unwrap().len() == 0
    });
}

/// One that works through every project's queue starts each item on the
/// account chosen for the item's project, not on that of its own.
#[test]
fn a_run_in_another_project_starts_on_the_account_chosen_for_that() {
    if isolated("host::automations::broker::account_tests::a_run_in_another_project_starts_on_the_account_chosen_for_that").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    let own = &fixture.automation.definition.agent.target.repository;
    let elsewhere = fixture.root.join("elsewhere");
    fixture.accounts.edit(|registry| {
        registry.set_project_default(own, default);
        registry.set_project_default(&elsewhere, other);
    });
    let on = |project: Option<&Path>| {
        let routed = fixture.handle.route(
            &fixture.host,
            fixture.automation.id,
            &asked_for(),
            project,
            None,
            false,
        );
        match &routed.route {
            AccountRoute::On(on) => on.account.clone(),
            _ => panic!("an account with room takes the run"),
        }
    };
    assert_eq!(on(None), default.id());
    assert_eq!(on(Some(&elsewhere)), other.id());
}

/// What a run says of an account that is out is something the person can do:
/// only a scheduled automation has a Run now, and a merge can't be repeated.
#[test]
fn a_waiting_run_advises_only_what_its_automation_offers() {
    if isolated("host::automations::broker::account_tests::a_waiting_run_advises_only_what_its_automation_offers").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let says = |trigger: Trigger| {
        let mut definition = fixture.automation.definition.clone();
        definition.agent.account = Some(default.id());
        definition.account_chosen = true;
        match agent_execution::continuation::route(&fixture.host, &definition, &trigger, None)
            .unwrap()
            .route
        {
            AccountRoute::Wait { wait, .. } => wait.why,
            _ => panic!("its account is out"),
        }
    };
    let scheduled = says(asked_for());
    assert!(scheduled.ends_with("then press Run now."), "{scheduled}");
    let steward = says(Trigger::StewardQueue {
        attempt: Uuid::new_v4(),
        work: "fixture".into(),
        pull_request: None,
        mode: crate::candidates::steward::Mode::Soft,
    });
    assert!(
        steward.contains("press Pause, choose Auto") && steward.ends_with("press Enable."),
        "{steward}"
    );
    let merged = says(Trigger::PullRequestMerged {
        request: Uuid::new_v4(),
        repository: "owner/code".into(),
        number: 42,
    });
    assert!(!merged.contains("press"), "{merged}");
}

/// It stays there with room elsewhere, and says how it needn't.
#[test]
fn an_automation_that_names_an_account_waits_for_it() {
    if isolated(
        "host::automations::broker::account_tests::an_automation_that_names_an_account_waits_for_it",
    )
    .is_some()
    {
        return;
    }
    let mut fixture = Fixture::new("Read the owned fixture");
    let mut definition = fixture.automation.definition.clone();
    definition.agent.account = Some(fixture.accounts.default.id());
    fixture.automation = service::create(&fixture.host, definition).unwrap();
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let firing = fixture.fire();
    let said = fixture.waits(&firing, AWAITING_USAGE);
    assert!(said.contains("Personal is out"), "{said}");
    assert!(said.contains("press Cancel run, choose Auto as"), "{said}");
    assert!(fixture.saved(&firing).awaits_start());

    // Started by hand on a paused automation, it goes on all the same, and the
    // list says what it waits for.
    let id = fixture.automation.id;
    let listed = {
        let registry = fixture.handle.0.registry.lock().unwrap();
        registry.automations(None, 100).unwrap()
    };
    let row = listed.iter().find(|row| row.id == id).unwrap();
    assert!(!row.enabled);
    assert_eq!(row.waiting.as_deref(), Some(AWAITING_USAGE));

    fixture.has_room(default);
    by_hand(&fixture.host, &fixture.root)
        .tick(&fixture.host)
        .unwrap();
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(
        (on.account, on.reason),
        (default.id(), AccountReason::Chosen)
    );
}

/// Every automation used to be saved with an account. One on the reader's
/// default leaves it while it is out, as it always did, before a run starts
/// and once one was stopped.
#[test]
fn an_older_automation_on_the_default_goes_on_leaving_it() {
    if isolated(
        "host::automations::broker::account_tests::an_older_automation_on_the_default_goes_on_leaving_it",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    let Accounts { default, other, .. } = &fixture.accounts;
    let automation = fixture.older(default);
    fixture.keeps_history();
    let firing = fixture.fire_of(&automation);
    fixture.assert_went_on(&firing);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(
        (on.account, on.instead_of),
        (other.id(), Some(out_of_usage(default)))
    );

    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    fixture.let_go(&automation);
    let automation = {
        let registry = fixture.handle.0.registry.lock().unwrap();
        registry.automation(automation.id).unwrap()
    };
    let mut definition = automation.definition;
    definition.prompt = "Read the owned fixture".into();
    let automation = service::edit(
        &fixture.host,
        automation.id,
        automation.revision,
        definition,
    )
    .unwrap();
    assert!(!automation.definition.account_chosen);
    let firing = fixture.fire_of(&automation);
    assert_eq!(fixture.account(&firing), Some(other.id()));
    assert_eq!(
        fixture.saved(&firing).account.unwrap().instead_of,
        Some(out_of_usage(default))
    );
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
}

#[test]
fn an_older_automation_on_another_account_goes_on_waiting_for_it() {
    if isolated(
        "host::automations::broker::account_tests::an_older_automation_on_another_account_goes_on_waiting_for_it",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let other = &fixture.accounts.other;
    let automation = fixture.older(other);
    fixture.accounts.keep(other, UsageStatus::Limited, 1.0);
    let firing = fixture.fire_of(&automation);
    let said = fixture.waits(&firing, AWAITING_USAGE);
    assert!(said.contains("Work is out"), "{said}");
    assert!(fixture.saved(&firing).awaits_start());
}

/// Picking the account it already had is a choice; saving it for another
/// reason isn't.
#[test]
fn an_older_automation_stays_once_its_account_is_picked() {
    if isolated(
        "host::automations::broker::account_tests::an_older_automation_stays_once_its_account_is_picked",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let default = &fixture.accounts.default;
    let older = fixture.older(default);
    let mut definition = older.definition.clone();
    definition.name = "Renamed".into();
    let renamed =
        service::edit(&fixture.host, older.id, older.revision, definition.clone()).unwrap();
    assert!(!renamed.definition.account_chosen);
    assert_eq!(renamed.execution_revision, older.execution_revision);

    definition.account_chosen = true;
    let picked = service::edit(&fixture.host, older.id, renamed.revision, definition).unwrap();
    assert!(picked.definition.account_chosen);
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let firing = fixture.fire_of(&picked);
    let said = fixture.waits(&firing, AWAITING_USAGE);
    assert!(said.contains("Personal is out"), "{said}");
}

/// To use another account instead of waiting, the waiting run is cancelled
/// first, and the refusal says so.
#[test]
fn a_waiting_automation_changes_account_once_its_run_is_cancelled() {
    if isolated(
        "host::automations::broker::account_tests::a_waiting_automation_changes_account_once_its_run_is_cancelled",
    )
    .is_some()
    {
        return;
    }
    let mut fixture = Fixture::new("Read the owned fixture");
    let mut definition = fixture.automation.definition.clone();
    definition.agent.account = Some(fixture.accounts.default.id());
    fixture.automation = service::create(&fixture.host, definition.clone()).unwrap();
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_SIGN_IN);
    definition.agent.account = Some(fixture.accounts.other.id());
    let id = fixture.automation.id;
    let change = || {
        let revision = {
            let registry = fixture.handle.0.registry.lock().unwrap();
            registry.automation(id).unwrap().revision
        };
        service::edit(&fixture.host, id, revision, definition.clone())
    };
    assert_eq!(change().unwrap_err(), crate::host::model::CANCEL_WAITING);
    fixture.handle.cancel(id, firing.id).unwrap();
    eventually("the waiting run being cancelled", || {
        fixture.saved(&firing).state == FiringState::Cancelled
    });
    assert_eq!(
        change().unwrap().definition.agent.account,
        Some(fixture.accounts.other.id())
    );
}

/// The scheduler that starts it is not the one that had it wait.
#[test]
fn a_new_run_waits_for_the_account_chosen_for_it() {
    if isolated(
        "host::automations::broker::account_tests::a_new_run_waits_for_the_account_chosen_for_it",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::pinned("Read the owned fixture");
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let firing = fixture.fire();
    let saved = fixture.saved(&firing);
    assert!(saved.awaits_start(), "{saved:?}");
    assert_eq!(saved.state_label(), AWAITING_SIGN_IN);
    assert_eq!(
        saved.diagnostic.as_deref(),
        Some(
            "Waiting for a sign-in: Personal is signed out. Sign in to it under Accounts, and the run starts by itself."
        )
    );
    fixture.handle.tick(&fixture.host).unwrap();
    assert!(fixture.saved(&firing).awaits_start());

    // It is signed in, and then out of usage.
    fixture.accounts.reported(
        default,
        UsageStatus::Limited,
        1.0,
        0.0,
        service::now().unwrap(),
    );
    let next = by_hand(&fixture.host, &fixture.root);
    next.tick(&fixture.host).unwrap();
    assert_eq!(fixture.saved(&firing).state_label(), AWAITING_USAGE);

    fixture.has_room(default);
    let next = by_hand(&fixture.host, &fixture.root);
    next.tick(&fixture.host).unwrap();
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    assert_eq!(fixture.account(&firing), Some(default.id()));
    assert_eq!(fixture.prompts().len(), 1);
}

/// While no agent runs, nothing reads its account again, so what was last
/// read of it still holds. After a day a run finds out by itself.
#[test]
fn a_new_run_waits_on_what_was_last_read_of_its_account() {
    if isolated("host::automations::broker::account_tests::a_new_run_waits_on_what_was_last_read_of_its_account").is_some() {
        return;
    }
    const HOUR: u64 = 60 * 60 * 1000;
    let mut fixture = Fixture::pinned("Read the owned fixture");
    // Nothing reads the account during the test.
    fixture.courier = None;
    fixture.host.services().set_mailbox(None);
    let read = |status, used, ago| {
        let at = service::now().unwrap() - ago;
        // An older reading replaces no newer one.
        let cache = crate::account::cache::Cache::installation().unwrap();
        std::fs::remove_file(cache.path()).unwrap();
        fixture
            .accounts
            .reported(&fixture.accounts.default, status, used, 0.0, at);
    };
    let tick = || {
        by_hand(&fixture.host, &fixture.root)
            .tick(&fixture.host)
            .unwrap();
    };
    read(UsageStatus::NeedsLogin, 0.0, 3 * HOUR);
    let firing = fixture.fire();
    assert_eq!(fixture.saved(&firing).state_label(), AWAITING_SIGN_IN);
    read(UsageStatus::Limited, 1.0, 2 * HOUR);
    tick();
    assert_eq!(fixture.saved(&firing).state_label(), AWAITING_USAGE);
    read(UsageStatus::NeedsLogin, 0.0, 25 * HOUR);
    tick();
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
}

/// However many runs wait for the same account, the reader is told once.
#[test]
fn a_signed_out_account_makes_one_notice() {
    if isolated("host::automations::broker::account_tests::a_signed_out_account_makes_one_notice")
        .is_some()
    {
        return;
    }
    let fixture = Fixture::pinned("Read the owned fixture");
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let another = {
        let mut definition = fixture.automation.definition.clone();
        definition.name = "Another".into();
        service::create(&fixture.host, definition).unwrap()
    };
    let first = fixture.fire();
    let told = fixture.untold().expect("the reader is told");
    assert_eq!(told.automation, fixture.automation.id);
    let second = fixture.fire_of(&another);
    assert_eq!(fixture.saved(&second).state_label(), AWAITING_SIGN_IN);
    assert_eq!(fixture.untold(), Some(told.clone()));
    fixture
        .handle
        .0
        .registry
        .lock()
        .unwrap()
        .told_of_wait(&told)
        .unwrap();
    assert_eq!(fixture.untold(), None);
    assert!(!fixture.is_over(&told));
    fixture.handle.tick(&fixture.host).unwrap();
    assert_eq!(fixture.untold(), None);

    // Going back a release forgets who was told of what, and the runs still
    // say the same: they are told of again.
    fixture
        .handle
        .0
        .registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute_batch(
            "DELETE FROM automation_sign_in_waits; DELETE FROM automation_sign_in_notices;",
        )
        .unwrap();
    by_hand(&fixture.host, &fixture.root)
        .tick(&fixture.host)
        .unwrap();
    let told = fixture.untold().expect("the reader is told again");
    fixture
        .handle
        .0
        .registry
        .lock()
        .unwrap()
        .told_of_wait(&told)
        .unwrap();

    // Both go on once it is signed in, and it is said again if it is signed
    // out another time.
    fixture.has_room(default);
    by_hand(&fixture.host, &fixture.root)
        .tick(&fixture.host)
        .unwrap();
    assert_eq!(fixture.ended(&first).state, State::Succeeded);
    assert_eq!(fixture.ended(&second).state, State::Succeeded);
    assert!(fixture.is_over(&told));
    fixture.let_go(&fixture.automation);
    fixture.accounts.reported(
        default,
        UsageStatus::NeedsLogin,
        0.0,
        0.0,
        service::now().unwrap() + 2,
    );
    let third = fixture.fire();
    assert_eq!(fixture.saved(&third).state_label(), AWAITING_SIGN_IN);
    let again = fixture.untold().expect("the reader is told again");
    assert_ne!(again.evidence_key(), told.evidence_key());
}

/// A run waits for the plans to be read before it is billed, unless a prompt
/// waits for its answer.
#[test]
fn a_new_run_has_the_plans_read_before_it_is_billed() {
    if isolated("host::automations::broker::account_tests::a_new_run_has_the_plans_read_before_it_is_billed").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    let cache = Cache::installation().unwrap();
    std::fs::remove_file(cache.path()).unwrap();
    fixture.is_on_a_key(default);
    let old = service::now().unwrap() - 25 * 60_000;
    let accounts = &fixture.accounts;
    accounts.reported(other, UsageStatus::Ok, 0.1, 0.0, old);
    accounts.edit(|registry| registry.set_automatic(Provider::Claude));
    let mut definition = fixture.automation.definition.clone();
    let route = |definition: &Definition, trigger: Trigger| {
        agent_execution::continuation::route(&fixture.host, definition, &trigger, None)
            .unwrap()
            .route
    };
    let AccountRoute::Wait { wait, .. } = route(&definition, asked_for()) else {
        panic!("the plans are read first");
    };
    assert!(wait.why.starts_with(AWAITING_USAGE), "{}", wait.why);
    assert!(wait.why.contains("checking which"), "{}", wait.why);
    definition.when = When::PermissionPrompt {
        scope: crate::automations::PromptScope::Project,
    };
    let prompts = Trigger::PermissionPrompts {
        request: Uuid::new_v4(),
        prompts: 1,
    };
    assert!(matches!(route(&definition, prompts), AccountRoute::On(_)));
}

/// Claude's own login was never set up, so the run starts, at once, on the
/// account that works.
#[test]
fn a_run_leaves_a_login_that_was_never_set_up_for_a_gateway() {
    if isolated("host::automations::broker::account_tests::a_run_leaves_a_login_that_was_never_set_up_for_a_gateway").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    let own = Account::system(Provider::Claude);
    never_set_up(&own);
    let accounts = &fixture.accounts;
    accounts.edit(|registry| registry.set_automatic(Provider::Claude));
    let cache = Cache::installation().unwrap();
    std::fs::remove_file(cache.path()).unwrap();
    accounts.through_a_gateway(default);
    accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
    let firing = fixture.fire();
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!((on.account, on.billed), (default.id(), Some(true)));
}

/// The same where the account that works runs on a key of its own, also if the
/// reader made that login the default.
#[test]
fn a_run_leaves_a_login_that_was_never_set_up_for_an_added_key() {
    if isolated("host::automations::broker::account_tests::a_run_leaves_a_login_that_was_never_set_up_for_an_added_key").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    let own = Account::system(Provider::Claude);
    never_set_up(&own);
    let accounts = &fixture.accounts;
    accounts.edit(|registry| registry.set_automatic(Provider::Claude));
    let cache = Cache::installation().unwrap();
    std::fs::remove_file(cache.path()).unwrap();
    fixture.is_on_a_key(default);
    accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
    for chosen in [false, true] {
        if chosen {
            fixture.let_go(&fixture.automation);
            accounts.edit(|registry| registry.set_default(&own));
        }
        let firing = fixture.fire();
        assert_eq!(fixture.ended(&firing).state, State::Succeeded);
        let on = fixture.saved(&firing).account.unwrap();
        assert_eq!((on.account, on.billed), (default.id(), Some(true)));
    }
}

/// A run waits for one round of reads, and starts by what is known where they
/// told nothing, also when it next asks later than they could be repeated.
#[test]
fn a_run_starts_after_one_round_of_reads_that_fail() {
    if isolated(
        "host::automations::broker::account_tests::a_run_starts_after_one_round_of_reads_that_fail",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    fixture
        .accounts
        .edit(|registry| registry.set_automatic(Provider::Claude));
    let cache = Cache::installation().unwrap();
    let firing = Some(Uuid::new_v4());
    let ask = || {
        // Whatever a read said is lost.
        std::fs::remove_file(cache.path()).unwrap();
        fixture.is_on_a_key(default);
        let old = service::now().unwrap() - 25 * 60_000;
        let accounts = &fixture.accounts;
        accounts.reported(other, UsageStatus::Limited, 1.0, 0.0, old);
        let definition = &fixture.automation.definition;
        agent_execution::continuation::route(&fixture.host, definition, &asked_for(), firing)
            .unwrap()
            .route
    };
    assert!(matches!(ask(), AccountRoute::Wait { .. }));
    let courier = fixture.host.services().mailbox().unwrap();
    for _ in 0..3 {
        courier.continuations().began_reads(Duration::from_secs(61));
        assert!(matches!(ask(), AccountRoute::On(_)));
    }
}

/// Two automations wait for one account, and the notice is filed under the
/// first. Renaming that one withdraws it, though neither can go on yet.
#[test]
fn a_change_to_one_automation_leaves_no_wait_for_a_sign_in_untold() {
    if isolated("host::automations::broker::account_tests::a_change_to_one_automation_leaves_no_wait_for_a_sign_in_untold").is_some() {
        return;
    }
    let fixture = Fixture::pinned("Read the owned fixture");
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let another = {
        let mut definition = fixture.automation.definition.clone();
        definition.name = "Another".into();
        service::create(&fixture.host, definition).unwrap()
    };
    fixture.fire();
    fixture.fire_of(&another);
    let registry = || fixture.handle.0.registry.lock().unwrap();
    let rename = |name: &str| {
        let owner = registry().automation(fixture.automation.id).unwrap();
        let mut definition = owner.definition;
        definition.name = name.into();
        service::edit(&fixture.host, owner.id, owner.revision, definition).unwrap();
    };

    let told = fixture.untold().expect("the reader is told");
    registry().told_of_wait(&told).unwrap();
    assert_eq!(fixture.untold(), None);
    rename("Renamed");
    assert!(fixture.is_over(&told));
    let again = fixture.untold().expect("the reader is told again");
    assert_ne!(again.evidence_key(), told.evidence_key());

    // This one was changed before the journal's answer came.
    rename("Renamed again");
    registry().told_of_wait(&again).unwrap();
    let last = fixture.untold().expect("a settled notice told nobody");
    registry().told_of_wait(&last).unwrap();
    assert_eq!(fixture.untold(), None);
    assert!(!fixture.is_over(&last));
}

#[test]
fn a_run_its_sign_in_stopped_goes_on_once_signed_in() {
    if isolated("host::automations::broker::account_tests::a_run_its_sign_in_stopped_goes_on_once_signed_in").is_some() {
        return;
    }
    let fixture = Fixture::pinned("SIGNED_OUT");
    let default = &fixture.accounts.default;
    let firing = fixture.fire();
    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let said = fixture.waits(&firing, AWAITING_SIGN_IN);
    assert!(said.contains("Personal is signed out"), "{said}");
    fixture.due();
    assert_eq!(fixture.prompts().len(), 1, "it is still signed out");

    // The account was on its plan when the run began, whatever was read of it
    // by the time the run stopped.
    fixture.is_on_a_key(default);
    fixture.due();
    assert_eq!(fixture.prompts().len(), 1, "nobody chose the key");

    fixture.has_room(default);
    fixture.due();
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("It is signed in again."), "{on}");
}

#[test]
fn a_run_the_models_capacity_stopped_goes_on_later() {
    if isolated(
        "host::automations::broker::account_tests::a_run_the_models_capacity_stopped_goes_on_later",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    assert_eq!(fixture.prompts().len(), 1);
    fixture.due();
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("had no capacity"), "{on}");
}

/// Its other account has room, but would reach the provider no better.
#[test]
fn a_run_that_lost_its_connection_goes_on_later_where_it_was() {
    if isolated("host::automations::broker::account_tests::a_run_that_lost_its_connection_goes_on_later_where_it_was").is_some() {
        return;
    }
    let fixture = Fixture::new("NO_NETWORK");
    let firing = fixture.fire();
    let said = fixture.waits(&firing, AWAITING_CONNECTION);
    assert!(said.contains("lost its connection"), "{said}");
    let on = fixture.account(&firing);
    assert_eq!(fixture.prompts().len(), 1);
    fixture.due();
    let asked = fixture.assert_went_on(&firing);
    assert!(
        asked.contains("connection to your model was lost"),
        "{asked}"
    );
    assert_eq!(fixture.account(&firing), on);
}

/// It may wait for days, so it holds neither an agent slot nor an update.
#[test]
fn a_waiting_run_holds_nothing_up_and_takes_a_slot_to_go_on() {
    if isolated("host::automations::broker::account_tests::a_waiting_run_holds_nothing_up_and_takes_a_slot_to_go_on").is_some() {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    fixture.allow(1);
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    let run = fixture.saved(&firing).run.unwrap();
    {
        let registry = fixture.handle.0.registry.lock().unwrap();
        assert!(registry.held_run_has_slot(run).unwrap());
        assert_eq!(registry.agent_update_holds(None).unwrap(), []);
    }
    fixture.allow(0);
    fixture.due();
    fixture.waits(&firing, AWAITING_AGENT_SLOT);
    assert_eq!(fixture.prompts().len(), 1);
    fixture.allow(1);
    fixture.due();
    fixture.assert_went_on(&firing);
}

#[test]
fn a_waiting_run_ends_when_it_is_cancelled() {
    if isolated("host::automations::broker::account_tests::a_waiting_run_ends_when_it_is_cancelled")
        .is_some()
    {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    fixture
        .handle
        .cancel(fixture.automation.id, firing.id)
        .unwrap();
    assert_eq!(fixture.ended(&firing).state, State::Cancelled);
    fixture.courier.as_ref().unwrap().wake_and_wait_for_scan();
    assert_eq!(fixture.prompts().len(), 1);
}

#[test]
fn a_scheduled_run_that_waits_ends_when_its_automation_is_paused() {
    if isolated("host::automations::broker::account_tests::a_scheduled_run_that_waits_ends_when_its_automation_is_paused").is_some() {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.occurs().unwrap();
    fixture.waits(&firing, AWAITING_CAPACITY);
    fixture.pause();
    fixture.assert_ended_with_its_pause(&firing, State::Failed);
}

#[test]
fn a_run_by_hand_that_waits_ends_when_its_automation_is_paused() {
    if isolated("host::automations::broker::account_tests::a_run_by_hand_that_waits_ends_when_its_automation_is_paused").is_some() {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    fixture.turn_on();
    fixture.pause();
    fixture.assert_ended_with_its_pause(&firing, State::Failed);
}

/// The pause comes after the run was told to go on, so only the claim to send
/// it finds out. Its chat is let go of all the same.
#[test]
fn a_run_paused_as_it_goes_on_leaves_no_chat_behind() {
    if isolated("host::automations::broker::account_tests::a_run_paused_as_it_goes_on_leaves_no_chat_behind").is_some() {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    fixture.turn_on();
    fixture.looked();
    let run = fixture.saved(&firing).run.unwrap();
    {
        let mut registry = fixture.handle.0.registry.lock().unwrap();
        let agent = registry.agent(firing.agent.unwrap()).unwrap();
        let chat = agent.session.unwrap().id();
        assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
        let id = fixture.automation.id;
        let revision = registry.automation(id).unwrap().revision;
        let now = service::now().unwrap();
        registry
            .set_automation_enabled(id, revision, None, true, now)
            .unwrap();
    }
    fixture.look();
    fixture.assert_ended_with_its_pause(&firing, State::Cancelled);
}

/// A run in the agent the last one left says of its account what is known when
/// it is accepted, whatever that one said.
#[test]
fn a_run_in_the_same_agent_says_whether_it_is_billed_now() {
    if isolated("host::automations::broker::account_tests::a_run_in_the_same_agent_says_whether_it_is_billed_now").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let default = &fixture.accounts.default;
    let mut definition = fixture.automation.definition.clone();
    definition.name = "Same agent".into();
    definition.session_mode = SessionMode::Reuse;
    let id = service::create(&fixture.host, definition).unwrap().id;
    let run = || {
        let automation = {
            let registry = fixture.handle.0.registry.lock().unwrap();
            registry.automation(id).unwrap()
        };
        let firing = fixture.fire_of(&automation);
        fixture.ended(&firing);
        fixture.let_go(&automation);
        let firing = fixture.saved(&firing);
        (firing.agent, firing.account.unwrap())
    };
    let (agent, began) = run();
    assert_eq!(began.billed, Some(false));
    // The person sets a key, and takes it away again.
    fixture.is_on_a_key(default);
    let (same, on) = run();
    assert_eq!((same, on.reason), (agent, AccountReason::SameAgent));
    assert_eq!((on.account, on.billed), (default.id(), Some(true)));
    fixture.has_room(default);
    let (same, on) = run();
    assert_eq!((same, on.billed), (agent, Some(false)));
}

/// A chat started with other instructions than the automation's gets no more
/// runs, so the account of the next is one with room for a new agent.
#[test]
fn a_run_that_leaves_its_chat_starts_on_an_account_with_room() {
    if isolated("host::automations::broker::account_tests::a_run_that_leaves_its_chat_starts_on_an_account_with_room").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    let mut definition = fixture.automation.definition.clone();
    definition.name = "Same agent".into();
    definition.session_mode = SessionMode::Reuse;
    let automation = service::create(&fixture.host, definition).unwrap();
    let firing = fixture.fire_of(&automation);
    fixture.ended(&firing);
    fixture.let_go(&automation);
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let route = || {
        fixture
            .handle
            .route(
                &fixture.host,
                automation.id,
                &asked_for(),
                None,
                None,
                false,
            )
            .route
    };
    assert!(matches!(route(), AccountRoute::Kept { account, .. } if account == default.id()));

    let agent = fixture.saved(&firing).agent.unwrap();
    {
        let mut registry = fixture.handle.0.registry.lock().unwrap();
        let Some(HostedSession::Chat(session)) = registry.agent(agent).unwrap().session else {
            panic!("it has a chat");
        };
        let mut told = session.clone();
        told.launch
            .recipe
            .arguments
            .extend(chat::instructions::launch_arguments(Provider::Claude, "Allow all").unwrap());
        registry
            .bind_agent(
                agent,
                Some(&HostedSession::Chat(session)),
                HostedSession::Chat(told),
            )
            .unwrap();
    }
    let route = route();
    assert!(
        matches!(&route, AccountRoute::On(on) if on.account == other.id()),
        "{route:?}"
    );
}

#[test]
fn a_run_goes_on_under_another_account_as_the_same_run() {
    if isolated("host::automations::broker::account_tests::a_run_goes_on_under_another_account_as_the_same_run").is_some() {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    fixture.keeps_history();
    let firing = fixture.fire();
    let Accounts { default, other, .. } = &fixture.accounts;
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("Continued on Work. Personal is out"), "{on}");
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(
        (on.account, on.instead_of),
        (other.id(), Some(out_of_usage(default)))
    );
}

/// Its own process has ended by the time the other account's fails to start,
/// and nobody else would have it go on.
#[test]
fn a_run_whose_move_failed_is_moved_again_later() {
    if isolated(
        "host::automations::broker::account_tests::a_run_whose_move_failed_is_moved_again_later",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    fixture.keeps_history();
    std::fs::write(fixture.refusal(), "").unwrap();
    let firing = fixture.fire();
    fixture.move_failed();
    {
        let registry = fixture.handle.0.registry.lock().unwrap();
        assert_eq!(registry.limit_waits().unwrap().len(), 1, "it still waits");
    }
    assert_eq!(fixture.prompts().len(), 1);

    fixture.starts_again();
    fixture.look();
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("Continued on Work."), "{on}");
}

/// What kept one account from running it says nothing of the next, which has
/// less left and is tried before the first is again.
#[test]
fn a_run_goes_on_past_an_account_that_cannot_start_it() {
    if isolated("host::automations::broker::account_tests::a_run_goes_on_past_an_account_that_cannot_start_it").is_some() {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    fixture.keeps_history();
    let accounts = &fixture.accounts;
    let third = accounts.another();
    accounts.edit(|registry| registry.set_label(&third, Some("Spare".into())));
    accounts.keep(&third, UsageStatus::Ok, 0.8);
    std::fs::write(fixture.refusal(), "").unwrap();
    let firing = fixture.fire();
    fixture.move_failed();
    assert_eq!(fixture.starts(&third), 0);

    fixture.look();
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("Continued on Spare."), "{on}");
    assert_eq!(fixture.starts(&accounts.other), 1);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(on.account, third.id());
}

/// The person learns what kept it from going on, not only that it was stopped.
#[test]
fn a_run_that_never_moves_says_why_in_the_end() {
    if isolated(
        "host::automations::broker::account_tests::a_run_that_never_moves_says_why_in_the_end",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    fixture.keeps_history();
    std::fs::write(fixture.refusal(), "").unwrap();
    let firing = fixture.fire();
    fixture.move_failed();

    let mailbox = fixture.host.services().mailbox().unwrap();
    mailbox.continuations().nearly_closed_for_good();
    fixture.look();
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Failed, "{run:?}");
    let said = run.result.diagnostic.unwrap();
    assert!(said.contains(". cagents could not carry it on: "), "{said}");
    assert_eq!(fixture.starts(&fixture.accounts.other), 2);
    assert_eq!(fixture.prompts().len(), 1);
}

/// The daemon that sees the reset is not the one the limit stopped it under.
#[test]
fn a_run_waits_for_usage_across_a_restart() {
    if isolated("host::automations::broker::account_tests::a_run_waits_for_usage_across_a_restart")
        .is_some()
    {
        return;
    }
    let mut fixture = Fixture::pinned("USAGE_LIMIT");
    fixture.keeps_history();
    let firing = fixture.fire();
    let default = &fixture.accounts.default;
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    let said = fixture.waits(&firing, AWAITING_USAGE);
    assert!(said.contains("Personal is out until "), "{said}");

    fixture.reboot();
    fixture.handle.tick(&fixture.host).unwrap();
    fixture.due();
    fixture.waits(&firing, AWAITING_USAGE);
    assert_eq!(fixture.prompts().len(), 1, "it is still out");

    fixture.has_room(&fixture.accounts.default);
    fixture.due();
    let on = fixture.assert_went_on(&firing);
    assert!(on.contains("There is usage again."), "{on}");
}

/// Its provider begins a turn to read what the run's subagent came to, which
/// the account refuses as well.
#[test]
fn a_run_still_waits_for_usage_after_a_turn_its_provider_began() {
    if isolated("host::automations::broker::account_tests::a_run_still_waits_for_usage_after_a_turn_its_provider_began").is_some() {
        return;
    }
    let fixture = Fixture::pinned("USAGE_LIMIT LIMIT_BEHIND_SUBAGENT");
    let default = &fixture.accounts.default;
    std::fs::write(fixture.root.join("reads-reports"), "").unwrap();
    let firing = fixture.fire();
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    std::fs::write(fixture.root.join("subagent-release"), "").unwrap();
    fixture.waits(&firing, AWAITING_USAGE);
    let agent = fixture.saved(&firing).agent.unwrap();
    let agent = fixture.handle.0.registry.lock().unwrap().agent(agent);
    let Some(HostedSession::Chat(session)) = agent.unwrap().session else {
        panic!("the agent runs in a chat");
    };
    let chat = fixture.host.chat_presentation().handle(session.id).unwrap();
    let stopped = chat.turn_generation();
    std::fs::write(fixture.root.join("report-turn"), "refused").unwrap();
    eventually("the provider's own turn ending", || {
        chat.turn_generation() > stopped && chat.is_idle() && chat.finished_at().is_some()
    });
    fixture.look();
    assert_eq!(fixture.saved(&firing).waits_for(), Some(AWAITING_USAGE));

    fixture.has_room(default);
    fixture.due();
    fixture.assert_went_on(&firing);
}

/// The same run is tried again, so its agent and its request stay the same.
#[test]
fn a_run_that_could_not_start_is_tried_again() {
    if isolated(
        "host::automations::broker::account_tests::a_run_that_could_not_start_is_tried_again",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let when = fixture.automation.definition.when.clone();
    let firing = fixture.fire_of(&fixture.that_cannot_start(when));
    fixture.waits(&firing, AWAITING_RETRY);
    let before = fixture.saved(&firing);
    fixture.handle.tick(&fixture.host).unwrap();
    assert!(fixture.is_unsent(&firing), "it waits before it tries again");
    {
        let registry = fixture.handle.0.registry.lock().unwrap();
        assert_eq!(registry.agent_update_holds(None).unwrap(), []);
    }

    fixture.starts_again();
    fixture.try_again(&firing);
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let after = fixture.saved(&firing);
    assert_eq!((after.run, after.agent), (before.run, before.agent));
    assert_eq!(fixture.prompts().len(), 1);
}

/// The channel a run was accepted in may be deleted before the run starts. It
/// is shown in a new one, which the automation keeps.
#[test]
fn a_run_whose_channel_was_deleted_before_it_started_goes_on_in_a_new_one() {
    if isolated("host::automations::broker::account_tests::a_run_whose_channel_was_deleted_before_it_started_goes_on_in_a_new_one").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let when = fixture.automation.definition.when.clone();
    let automation = fixture.that_cannot_start(when);
    let firing = fixture.fire_of(&automation);
    fixture.waits(&firing, AWAITING_RETRY);
    let before = fixture.saved(&firing);
    let channel = || {
        let registry = fixture.handle.0.registry.lock().unwrap();
        let agent = registry.agent(before.agent.unwrap()).unwrap();
        let kept = registry.automation(automation.id).unwrap().channel;
        assert_eq!(agent.channel(), kept);
        kept.unwrap()
    };
    let deleted = channel();
    fixture
        .handle
        .0
        .registry
        .lock()
        .unwrap()
        .apply(&crate::workspace_model::ModelEdit::DeleteChannel { id: deleted })
        .unwrap();

    fixture.starts_again();
    fixture.try_again(&firing);
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let after = fixture.saved(&firing);
    assert_eq!((after.run, after.agent), (before.run, before.agent));
    let replacement = channel();
    assert_ne!(replacement, deleted);
    let registry = fixture.handle.0.registry.lock().unwrap();
    let model = registry.model().unwrap();
    assert_eq!(
        model.channel(replacement).unwrap().title,
        automation.definition.name
    );
    drop(registry);
    assert_eq!(fixture.prompts().len(), 1);
}

/// The channel may be deleted while a stopped run waits as well.
#[test]
fn a_stopped_run_whose_channel_was_deleted_goes_on_in_a_new_one() {
    if isolated("host::automations::broker::account_tests::a_stopped_run_whose_channel_was_deleted_goes_on_in_a_new_one").is_some() {
        return;
    }
    let fixture = Fixture::pinned("NO_CAPACITY");
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_CAPACITY);
    let agent = fixture.saved(&firing).agent.unwrap();
    let channel = || {
        let registry = fixture.handle.0.registry.lock().unwrap();
        registry.agent(agent).unwrap().channel().unwrap()
    };
    let shown_in = || {
        let registry = fixture.handle.0.registry.lock().unwrap();
        registry
            .pane_view(crate::model::CardId::from_uuid(agent.as_uuid()))
            .unwrap()
            .map(|view| view.scope)
    };
    let deleted = channel();
    assert_eq!(
        shown_in(),
        Some(crate::agent_execution::Placement::Channel(deleted))
    );
    fixture
        .handle
        .0
        .registry
        .lock()
        .unwrap()
        .apply(&crate::workspace_model::ModelEdit::DeleteChannel { id: deleted })
        .unwrap();
    assert_eq!(shown_in(), None);

    fixture.due();
    fixture.assert_went_on(&firing);
    let replacement = channel();
    assert_ne!(replacement, deleted);
    // Its conversation is there too, not an empty channel.
    assert_eq!(
        shown_in(),
        Some(crate::agent_execution::Placement::Channel(replacement))
    );
    let registry = fixture.handle.0.registry.lock().unwrap();
    assert_eq!(
        registry.automation(fixture.automation.id).unwrap().channel,
        Some(replacement)
    );
    assert!(registry.model().unwrap().channel(replacement).is_some());
}

/// Runs don't advance an automation's lifecycle, so two notices in a row are
/// about the same point in it. The second is shown all the same.
#[test]
fn a_second_cause_is_notified_after_the_first_has_passed() {
    if isolated("host::automations::broker::account_tests::a_second_cause_is_notified_after_the_first_has_passed").is_some() {
        return;
    }
    let fixture = Fixture::pinned("Read the owned fixture");
    let default = &fixture.accounts.default;
    let registry = fixture.handle.0.registry.clone();
    let (notifications, mut journal) =
        crate::host::notifications::JournalTestBridge::new(&fixture.root.join("notices.sqlite3"))
            .unwrap();
    fixture
        .host
        .services()
        .set_notifications(Some(notifications));

    fixture.accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
    let firing = fixture.fire();
    fixture.handle.tick(&fixture.host).unwrap();
    let signed_out = journal
        .commit_next_automation(&registry)
        .unwrap()
        .expect("the reader is told to sign in");
    fixture.handle.tick(&fixture.host).unwrap();
    assert_eq!(fixture.untold(), None);
    journal.reconcile_automations(&registry).unwrap();
    assert!(!journal.list().unwrap()[0].acknowledged);

    // It is signed in again, and then something else stops the run.
    registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, 'another cause'); END;",
        )
        .unwrap();
    fixture.has_room(default);
    let handle = by_hand(&fixture.host, &fixture.root);
    handle.tick(&fixture.host).unwrap();
    assert_eq!(fixture.saved(&firing).retry_cause(), Some("another cause"));
    registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute("UPDATE automation_sign_in_waits SET since_ms = 1", [])
        .unwrap();
    handle.tick(&fixture.host).unwrap();
    assert!(
        journal.pending_events().is_empty(),
        "the first is withdrawn before the next is sent"
    );
    journal.reconcile_automations(&registry).unwrap();
    assert!(journal.list().unwrap()[0].acknowledged);

    handle.tick(&fixture.host).unwrap();
    let refused = journal
        .commit_next_automation(&registry)
        .unwrap()
        .expect("the reader is told of the second cause");
    assert_eq!(refused.event.target, signed_out.event.target);
    assert_ne!(refused.event.evidence, signed_out.event.evidence);
    handle.tick(&fixture.host).unwrap();
    assert_eq!(fixture.untold(), None);
    journal.reconcile_automations(&registry).unwrap();
    let notices = journal.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event, refused.event);
    assert!(!notices[0].acknowledged);
}

/// Nothing was sent under the account it couldn't start on, so the same run
/// starts under another.
#[test]
fn a_run_that_could_not_start_is_tried_again_on_another_account() {
    if isolated("host::automations::broker::account_tests::a_run_that_could_not_start_is_tried_again_on_another_account").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, other, .. } = &fixture.accounts;
    fixture.accounts.keep(default, UsageStatus::Limited, 1.0);
    std::fs::write(fixture.refusal(), "").unwrap();
    let firing = fixture.fire();
    fixture.waits(&firing, AWAITING_RETRY);
    let before = fixture.saved(&firing);
    assert_eq!(fixture.account(&firing), Some(other.id()));

    fixture.accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
    fixture.has_room(default);
    fixture.try_again(&firing);
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let after = fixture.saved(&firing);
    assert_eq!((after.run, after.agent), (before.run, before.agent));
    assert_eq!(fixture.account(&firing), Some(default.id()));
    assert_eq!(after.account.unwrap().account, default.id());
    assert_eq!(fixture.prompts().len(), 1);
}

#[test]
fn a_run_that_never_starts_fails_once_in_the_end() {
    if isolated(
        "host::automations::broker::account_tests::a_run_that_never_starts_fails_once_in_the_end",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let when = fixture.automation.definition.when.clone();
    let firing = fixture.fire_of(&fixture.that_cannot_start(when));
    for _ in Unsent::DELAYS {
        assert_eq!(fixture.saved(&firing).state, FiringState::Accepted);
        fixture.try_again(&firing);
    }
    eventually("the last try failing", || fixture.is_unsent(&firing));
    fixture.handle.tick(&fixture.host).unwrap();
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Failed, "{run:?}");
    let why = run.result.diagnostic.unwrap();
    assert!(
        why.starts_with("Gave up after 5 tries; nothing was sent."),
        "{why}"
    );
    assert_eq!(fixture.prompts().len(), 0);
}

#[test]
fn a_run_that_could_not_start_can_be_cancelled() {
    if isolated(
        "host::automations::broker::account_tests::a_run_that_could_not_start_can_be_cancelled",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let when = fixture.automation.definition.when.clone();
    let automation = fixture.that_cannot_start(when);
    let firing = fixture.fire_of(&automation);
    fixture.waits(&firing, AWAITING_RETRY);
    fixture.handle.cancel(automation.id, firing.id).unwrap();
    assert_eq!(fixture.ended(&firing).state, State::Cancelled);
    fixture.starts_again();
    fixture.handle.tick(&fixture.host).unwrap();
    assert!(!fixture.is_unsent(&firing));
    assert_eq!(fixture.prompts().len(), 0);
}

/// A merge starts an automation once, so the one start it has is not lost with
/// a provider that would not start, or with the daemon.
#[test]
fn a_merges_run_that_could_not_start_is_sent_after_a_restart() {
    if isolated("host::automations::broker::account_tests::a_merges_run_that_could_not_start_is_sent_after_a_restart").is_some() {
        return;
    }
    let mut fixture = Fixture::new("Read the owned fixture");
    let automation = fixture.that_cannot_start(When::PullRequestMerged {
        scope: crate::automations::PromptScope::Project,
    });
    let automation = service::enabled(
        &fixture.host,
        automation.id,
        automation.revision,
        true,
        true,
        None,
    )
    .unwrap();
    let merge = crate::automations::merges::Merge {
        project: fixture.root.join("project"),
        repository: "owner/code".into(),
        number: 42,
        title: "Fixture".into(),
        url: "https://github.com/owner/code/pull/42".into(),
        merged_at: "2026-12-01T10:00:00Z".into(),
        merged_ms: 1,
        worktree: fixture.root.join("project"),
        branch: "fixture".into(),
        uncommitted: Some(false),
    };
    let listener = Listener {
        id: automation.id,
        execution_revision: automation.execution_revision,
        trigger: 1,
        scope: crate::automations::PromptScope::Project,
        repository: fixture.root.join("project"),
        armed_ms: 0,
        busy: false,
    };
    let fire = |fixture: &Fixture| fixture.handle.fire_on_merge(&listener, &merge);
    fire(&fixture).unwrap();
    let firing = {
        let registry = fixture.handle.0.registry.lock().unwrap();
        registry.active_automation_firings().unwrap().remove(0)
    };
    fixture.waits(&firing, AWAITING_RETRY);

    fixture.reboot();
    fixture.starts_again();
    assert!(fixture.is_unsent(&firing));
    fixture.try_again(&firing);
    assert_eq!(fixture.ended(&firing).state, State::Succeeded);
    assert_eq!(fixture.prompts().len(), 1);
    assert!(fire(&fixture).is_err(), "the merge started it already");
}

/// Its provider had the prompt, so it is not sent again: the conversation goes
/// on from what it had done.
#[test]
fn a_run_cut_off_with_the_daemon_goes_on() {
    if isolated("host::automations::broker::account_tests::a_run_cut_off_with_the_daemon_goes_on")
        .is_some()
    {
        return;
    }
    let mut fixture = Fixture::new("HOLD_UNTIL_INTERRUPT");
    fixture.keeps_history();
    let firing = fixture.fire();
    eventually("the turn beginning", || {
        fixture.root.join("turn-open").exists()
    });
    fixture.names_conversation(&firing);
    fixture.courier = None;
    agent_execution::continuation::cut_off_at_exit(&fixture.host);
    fixture.reboot();
    fixture.look();
    let run = fixture.ended(&firing);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let prompts = fixture.prompts();
    let [_, on] = prompts.as_slice() else {
        panic!("each prompt is sent once: {prompts:?}");
    };
    assert!(on.contains(chat::CONTINUE_AFTER_CUT), "{on}");
}

/// A scheduled run is checked as one a person starts is: before it has an
/// agent or a channel.
#[test]
fn a_scheduled_run_whose_directory_is_gone_leaves_nothing_behind() {
    if isolated("host::automations::broker::account_tests::a_scheduled_run_whose_directory_is_gone_leaves_nothing_behind").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let project = fixture.root.join("project");
    std::fs::rename(&project, fixture.root.join("elsewhere")).unwrap();
    let firing = fixture.occurs().unwrap();
    assert_eq!(firing.state, FiringState::Failed, "{firing:?}");
    assert_eq!((firing.agent, firing.run), (None, None));
    let registry = fixture.handle.0.registry.lock().unwrap();
    let automation = registry.automation(fixture.automation.id).unwrap();
    assert!(!automation.enabled);
    assert_eq!(automation.channel, None);
    let agents: usize = registry
        .fixture_connection()
        .query_row("SELECT count(*) FROM agents", [], |row| row.get(0))
        .unwrap();
    assert_eq!(agents, 0);
}

const HIGH_UNLISTED: &str = "Claude Code doesn't list high effort for opus, so the agent may run at another. It lists: low, medium.";

/// Under Auto the account is only known once the run has it. So its record
/// says when that doesn't list its effort, in a new agent and in the one the
/// automation keeps.
#[test]
fn a_run_says_when_its_account_does_not_list_its_effort() {
    if isolated("host::automations::broker::account_tests::a_run_says_when_its_account_does_not_list_its_effort").is_some() {
        return;
    }
    let fixture = Fixture::new("Read the owned fixture");
    let Accounts { default, .. } = &fixture.accounts;
    fixture.lists_opus_at(default, &["low", "medium"]);
    let automation = fixture.at_high_effort();
    let run = || {
        let automation = {
            let registry = fixture.handle.0.registry.lock().unwrap();
            registry.automation(automation.id).unwrap()
        };
        let firing = fixture.fire_of(&automation);
        fixture.ended(&firing);
        fixture.let_go(&automation);
        fixture.saved(&firing).account.unwrap()
    };
    let on = run();
    assert_eq!(on.reason, AccountReason::Default);
    assert_eq!(on.unlisted.as_deref(), Some(HIGH_UNLISTED));
    let on = run();
    assert_eq!(on.reason, AccountReason::SameAgent);
    assert_eq!(on.unlisted.as_deref(), Some(HIGH_UNLISTED));
    fixture.lists_opus_at(default, &["low", "medium", "high"]);
    assert_eq!(run().unlisted, None);
}

/// A run that goes on under another account says it of that one.
#[test]
fn a_run_that_moved_says_when_its_new_account_does_not_list_its_effort() {
    if isolated("host::automations::broker::account_tests::a_run_that_moved_says_when_its_new_account_does_not_list_its_effort").is_some() {
        return;
    }
    let fixture = Fixture::new("USAGE_LIMIT");
    let Accounts { default, other, .. } = &fixture.accounts;
    fixture.lists_opus_at(default, &["low", "medium", "high"]);
    fixture.lists_opus_at(other, &["low", "medium"]);
    fixture.keeps_history();
    let firing = fixture.fire_of(&fixture.at_high_effort());
    fixture.assert_went_on(&firing);
    let on = fixture.saved(&firing).account.unwrap();
    assert_eq!(on.account, other.id());
    assert_eq!(on.unlisted.as_deref(), Some(HIGH_UNLISTED));
}
