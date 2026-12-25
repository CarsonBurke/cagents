// Included in the existing Registry automation tests; no provider or shell runs.

/// Lets one agent run at a time and starts someone else's, which holds the
/// only slot until `slot_wait_release` ends it.
fn slot_wait_hold(
    registry: &mut Registry,
    definition: &Definition,
) -> crate::agent_execution::Accepted {
    use crate::agent_execution::{Destination, Origin, Submit, concurrency::Setting};
    registry.use_concurrency(Setting::fixed(1));
    registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(definition.agent.clone()),
                prompt: "Hold the only slot".into(),
                idempotency_key: "slot-holder".into(),
            },
            50,
        )
        .unwrap()
}

fn slot_wait_release(registry: &mut Registry, holder: &crate::agent_execution::Accepted) {
    slot_wait_finish(registry, holder, crate::agent_execution::State::Succeeded);
}

fn slot_wait_finish(
    registry: &mut Registry,
    accepted: &crate::agent_execution::Accepted,
    state: crate::agent_execution::State,
) {
    use crate::agent_execution::Update;
    let started = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: format!("turn-{}", accepted.run.id),
            },
            60,
        )
        .unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            started.revision,
            Update::Finished {
                state,
                result: Default::default(),
            },
            70,
        )
        .unwrap();
}

fn slot_wait_claim(registry: &mut Registry, automation: Uuid, now_ms: u64) -> Claimed {
    registry
        .claim_automation(
            automation,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            now_ms,
        )
        .unwrap()
}

fn slot_wait_rows(registry: &Registry, table: &str) -> usize {
    registry
        .db
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn a_firing_refused_for_the_agent_limit_waits_and_starts_once_a_slot_frees() {
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();

    let claim = slot_wait_claim(&mut registry, automation.id, 200);
    assert!(claim.created && claim.accepted.is_none());
    let waiting = claim.firing;
    assert!(waiting.awaits_start());
    assert_eq!(waiting.state, FiringState::Accepted);
    assert_eq!((waiting.agent, waiting.run), (None, None));
    assert_eq!(waiting.finished_ms, None);
    assert_eq!(
        waiting.diagnostic.as_deref(),
        Some(
            "Waiting for an agent slot: 1 of the 1 agent runs allowed at once are active or unconfirmed. This run starts once one finishes or its agent is closed; an interrupted run whose process may still be running keeps its slot until its agent is closed."
        )
    );
    assert_eq!(waiting.state_label(), "Waiting for an agent slot");
    let owner = registry.automation(automation.id).unwrap();
    assert_eq!(owner.active_firing, Some(waiting.id));
    assert_eq!((owner.reuse_agent, owner.channel), (None, None));
    // Removing its worktree is refused as for a run that waits to start.
    let target = owner.definition.agent.target.directory.clone();
    assert_eq!(
        registry.active_automation_directories().unwrap(),
        [(target.clone(), true)]
    );
    // The refused submission left nothing of its own behind.
    for table in ["agents", "agent_runs", "channels"] {
        assert_eq!(slot_wait_rows(&registry, table), 1, "{table}");
    }

    // Asking again while the slot is held changes nothing.
    assert!(
        !registry
            .automation_slot_retry_due(waiting.id, true)
            .unwrap()
    );
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 300).unwrap(),
        SlotRetry::Waiting
    ));
    assert_eq!(registry.automation_firing(waiting.id).unwrap(), waiting);
    assert_eq!(registry.automation(automation.id).unwrap(), owner);

    slot_wait_release(&mut registry, &holder);
    assert!(
        registry
            .automation_slot_retry_due(waiting.id, true)
            .unwrap()
    );
    let SlotRetry::Started(accepted) = registry.retry_automation_slot(waiting.id, 400).unwrap()
    else {
        panic!("the freed slot starts the waiting firing");
    };
    let started = registry.automation_firing(waiting.id).unwrap();
    assert_eq!(started.state, FiringState::Accepted);
    assert_eq!(started.created_ms, 200);
    assert_eq!(started.agent, Some(accepted.agent.id));
    assert_eq!(started.run, Some(accepted.run.id));
    assert_eq!(started.diagnostic.as_deref(), Some(SLOT_WAITED));
    assert_eq!(started.state_label(), "Queued");
    assert_eq!(
        registry.active_automation_directories().unwrap(),
        [(target, false)]
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().reuse_agent,
        Some(accepted.agent.id)
    );
    // One firing records the whole of it, and it no longer asks for a slot.
    assert_eq!(slot_wait_rows(&registry, "automation_firings"), 1);
    assert!(
        registry
            .automation_slot_retry_due(waiting.id, true)
            .unwrap()
    );
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 410).unwrap(),
        SlotRetry::Settled
    ));

    // A run that ends with nothing to say keeps the note that it waited.
    slot_wait_finish(
        &mut registry,
        &accepted,
        crate::agent_execution::State::Succeeded,
    );
    let finished = registry
        .reconcile_automation_run(accepted.run.id, 500)
        .unwrap()
        .unwrap();
    assert_eq!(finished.state, FiringState::Succeeded);
    assert_eq!(finished.diagnostic.as_deref(), Some(SLOT_WAITED));
}

#[test]
fn a_run_that_waited_for_a_slot_reports_its_own_failure() {
    use crate::agent_execution::{State, Update};
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let waiting = slot_wait_claim(&mut registry, automation.id, 200).firing;
    slot_wait_release(&mut registry, &holder);
    let SlotRetry::Started(accepted) = registry.retry_automation_slot(waiting.id, 300).unwrap()
    else {
        panic!("the freed slot starts the waiting firing");
    };
    let result = crate::agent_execution::ResultSummary {
        diagnostic: Some("The provider stopped".into()),
        ..Default::default()
    };
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Finished {
                state: State::Failed,
                result,
            },
            310,
        )
        .unwrap();
    let failed = registry
        .reconcile_automation_run(accepted.run.id, 320)
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, FiringState::Failed);
    assert_eq!(failed.diagnostic.as_deref(), Some("The provider stopped"));
}

#[test]
fn a_firing_waiting_for_a_slot_owns_its_automation_but_no_precheck_slot() {
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let mut checked = definition.clone();
    checked.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 5,
    });
    let automation = registry
        .create_automation(checked.clone(), 100, test_identity())
        .unwrap();

    // The limit is met after the precheck passes; the firing waits then too.
    let claim = slot_wait_claim(&mut registry, automation.id, 200);
    assert_eq!(claim.firing.state, FiringState::Prechecking);
    assert!(
        registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                210,
            )
            .unwrap()
            .is_none()
    );
    let waiting = registry.automation_firing(claim.firing.id).unwrap();
    assert!(waiting.awaits_start());
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(waiting.id)
    );

    // A later occurrence is skipped while this one waits, as for any run.
    let overlap = slot_wait_claim(&mut registry, automation.id, 220).firing;
    assert_eq!(overlap.state, FiringState::Skipped);
    assert_eq!(overlap.skip, Some(crate::automations::SkipReason::Overlap));

    // It holds no precheck slot, and has nothing an update must wait for.
    assert!(registry.automation_update_blockers().unwrap().is_empty());
    for _ in 0..crate::automations::MAX_CONCURRENT_PRECHECKS {
        let other = registry
            .create_automation(checked.clone(), 100, test_identity())
            .unwrap();
        assert_eq!(
            slot_wait_claim(&mut registry, other.id, 230).firing.state,
            FiringState::Prechecking
        );
    }
    assert_eq!(
        registry.automation_update_blockers().unwrap().len(),
        crate::automations::MAX_CONCURRENT_PRECHECKS
    );

    slot_wait_release(&mut registry, &holder);
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 300).unwrap(),
        SlotRetry::Started(_)
    ));
}

#[test]
fn cancelling_a_firing_waiting_for_a_slot_ends_it_at_once() {
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let waiting = slot_wait_claim(&mut registry, automation.id, 200).firing;

    let cancelled = registry
        .cancel_unstarted_automation_firing(automation.id, waiting.id, 250)
        .unwrap();
    assert_eq!(cancelled.state, FiringState::Cancelled);
    assert_eq!(cancelled.finished_ms, Some(250));
    assert_eq!(
        cancelled.diagnostic.as_deref(),
        Some("Cancelled while waiting for an agent slot")
    );
    assert_eq!(registry.automation_firing(waiting.id).unwrap(), cancelled);
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        None
    );

    // A slot freed later starts nothing for it.
    slot_wait_release(&mut registry, &holder);
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 300).unwrap(),
        SlotRetry::Settled
    ));
    assert_eq!(slot_wait_rows(&registry, "agent_runs"), 1);
    assert!(
        registry
            .cancel_unstarted_automation_firing(automation.id, waiting.id, 310)
            .is_err()
    );
}

#[test]
fn disabling_an_automation_skips_its_firing_waiting_for_a_slot() {
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let waiting = slot_wait_claim(&mut registry, automation.id, 200).firing;
    let enabled = enable_fixture(&mut registry, &automation);
    registry
        .set_automation_enabled(automation.id, enabled.revision, None, false, 250)
        .unwrap();

    // The scheduler need not wait for a slot to end it.
    assert!(
        registry
            .automation_slot_retry_due(waiting.id, true)
            .unwrap()
    );

    // Even with a slot free, the paused automation's firing does not start.
    slot_wait_release(&mut registry, &holder);
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 300).unwrap(),
        SlotRetry::Settled
    ));
    let skipped = registry.automation_firing(waiting.id).unwrap();
    assert_eq!(skipped.state, FiringState::Skipped);
    assert_eq!(
        skipped.skip,
        Some(crate::automations::SkipReason::DefinitionChanged)
    );
    assert_eq!(skipped.finished_ms, Some(300));
    // The reason says it all, rather than what the run last waited for.
    assert_eq!(skipped.diagnostic, None);
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        None
    );
    assert_eq!(slot_wait_rows(&registry, "agent_runs"), 1);
}

#[test]
fn enabling_an_automation_keeps_the_run_started_by_hand_while_it_was_paused() {
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let waiting = slot_wait_claim(&mut registry, automation.id, 200).firing;
    let next = Occurrence {
        due_ms: 9_000,
        local: "2026-09-28T09:00".into(),
    };
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(next.clone()),
            true,
            250,
        )
        .unwrap();
    assert!(enabled.enabled && enabled.holds(waiting.id));
    assert_eq!(enabled.revision, automation.revision + 1);
    assert_eq!(enabled.execution_revision, waiting.revision);

    slot_wait_release(&mut registry, &holder);
    let SlotRetry::Started(accepted) = registry.retry_automation_slot(waiting.id, 300).unwrap()
    else {
        panic!("the run started by hand goes on");
    };
    slot_wait_release(&mut registry, &accepted);

    // One a pause has voided stays so, whatever is enabled after it.
    let (mut registry, _directory, definition) = fixture();
    let _holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let waiting = slot_wait_claim(&mut registry, automation.id, 200).firing;
    let enabled = enable_fixture(&mut registry, &automation);
    let paused = registry
        .set_automation_enabled(automation.id, enabled.revision, None, false, 250)
        .unwrap();
    let enabled = registry
        .set_automation_enabled(automation.id, paused.revision, Some(next), true, 260)
        .unwrap();
    assert_ne!(enabled.execution_revision, waiting.revision);
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 300).unwrap(),
        SlotRetry::Settled
    ));
}

#[test]
fn a_scheduled_firing_waiting_for_a_slot_keeps_its_schedule_and_skips_what_overlaps() {
    use crate::automations::{Occurrence, SkipReason, Trigger};
    let (mut registry, _directory, definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let occurrence = |due_ms: u64, day: u8| Occurrence {
        due_ms,
        local: format!("2026-09-{day}T09:00"),
    };
    let (first, second, third) = (
        occurrence(200, 27),
        occurrence(400, 28),
        occurrence(600, 29),
    );
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(first.clone()), true, 150)
        .unwrap();
    let mut claim = |expected: &Occurrence, next: &Occurrence, now_ms: u64| {
        registry
            .claim_automation(
                automation.id,
                enabled.execution_revision,
                Some(expected),
                Trigger::Scheduled {
                    occurrence: expected.clone(),
                },
                Some(next.clone()),
                false,
                None,
                now_ms,
            )
            .unwrap()
    };

    let waiting = claim(&first, &second, 200).firing;
    assert!(waiting.awaits_start());
    // The occurrence that passes while it waits is recorded as overlapping.
    let overlap = claim(&second, &third, 400).firing;
    assert_eq!(overlap.state, FiringState::Skipped);
    assert_eq!(overlap.skip, Some(SkipReason::Overlap));

    // The schedule was neither paused nor blocked by the refusal.
    let owner = registry.automation(automation.id).unwrap();
    assert!(owner.enabled);
    assert!(owner.blocked.is_none());
    assert_eq!(owner.next, Some(third));
    assert_eq!(owner.active_firing, Some(waiting.id));

    slot_wait_release(&mut registry, &holder);
    assert!(matches!(
        registry.retry_automation_slot(waiting.id, 450).unwrap(),
        SlotRetry::Started(_)
    ));
}

/// The agents that hold every slot may be the ones stopped on the prompts the
/// run would decide, so it can't wait for one of them.
#[test]
fn a_run_answering_prompts_starts_though_others_hold_every_slot() {
    use crate::automations::{PromptScope, Trigger, When};
    let (mut registry, _directory, mut definition) = fixture();
    slot_wait_hold(&mut registry, &definition);
    let scheduled = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    definition.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    definition.agent.provider = Provider::Codex;
    definition.agent.permission_mode =
        crate::automations::prompts::read_only_mode(Provider::Codex).map(str::to_owned);
    let answering = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let answering = registry
        .set_event_automation_enabled(answering.id, answering.revision, true, true, 150)
        .unwrap();
    let mut claim = |now_ms| {
        registry
            .claim_automation(
                answering.id,
                answering.execution_revision,
                None,
                Trigger::PermissionPrompts {
                    request: Uuid::new_v4(),
                    prompts: 1,
                },
                None,
                false,
                Some("## Prompt P1"),
                now_ms,
            )
            .unwrap()
    };
    assert!(claim(200).accepted.is_some());
    // Still one run of its own at a time.
    assert_eq!(
        claim(210).firing.skip,
        Some(crate::automations::SkipReason::Overlap)
    );
    // Any other automation waits.
    assert_eq!(
        slot_wait_claim(&mut registry, scheduled.id, 220)
            .firing
            .waits_for(),
        Some(crate::automations::AWAITING_AGENT_SLOT)
    );
}

/// An agent is stopped until its prompt is answered, so a run that would wait
/// for its account fails instead, and the next prompt is tried afresh.
#[test]
fn a_run_answering_prompts_does_not_wait_for_an_account() {
    use crate::automations::{PromptScope, Trigger, When};
    let (mut registry, _directory, mut definition) = fixture();
    let scheduled = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    definition.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    definition.agent.provider = Provider::Codex;
    definition.agent.permission_mode =
        crate::automations::prompts::read_only_mode(Provider::Codex).map(str::to_owned);
    let answering = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let answering = registry
        .set_event_automation_enabled(answering.id, answering.revision, true, true, 150)
        .unwrap();
    let out = AccountRoute::Wait {
        wait: AccountWait {
            why: "Waiting for a sign-in: Work is signed out.".into(),
            sign_in: Some(crate::account::Account::system(Provider::Codex).id()),
        },
        refusal: "Could not start: Work is signed out.".into(),
    };
    let mut claim = |owner: &Automation, trigger, route: &AccountRoute, now_ms| {
        registry
            .claim_automation_routed(
                owner.id,
                owner.execution_revision,
                None,
                trigger,
                None,
                true,
                None,
                route,
                now_ms,
            )
            .unwrap()
    };
    let prompt = || Trigger::PermissionPrompts {
        request: Uuid::new_v4(),
        prompts: 1,
    };
    let refused = claim(&answering, prompt(), &out, 200);
    assert!(refused.accepted.is_none());
    assert_eq!(refused.firing.state, FiringState::Failed);
    assert_eq!(
        refused.firing.diagnostic.as_deref(),
        Some("Could not start: Work is signed out.")
    );
    assert!(
        claim(&answering, prompt(), &AccountRoute::Saved, 210)
            .accepted
            .is_some()
    );
    // Any other automation waits.
    let manual = Trigger::Manual {
        request: Uuid::new_v4(),
    };
    assert_eq!(
        claim(&scheduled, manual, &out, 220).firing.waits_for(),
        Some(crate::automations::AWAITING_SIGN_IN)
    );
    assert!(registry.automation(answering.id).unwrap().enabled);
}

#[test]
fn a_waiting_firing_says_how_many_runs_hold_the_slots() {
    let refusal = crate::agent_execution::concurrency::LimitReached {
        running: 2,
        limit: 2,
        yours: 2,
        holders: Vec::new(),
    };
    assert!(slot_wait_diagnostic(&refusal).starts_with(
        "Waiting for an agent slot: 2 of the 2 agent runs allowed at once are active or unconfirmed."
    ));
}

/// A trigger that refuses each new run with `why`.
fn slot_wait_refuse(registry: &Registry, why: &str) {
    registry
        .db
        .execute_batch(&format!(
            "DROP TRIGGER IF EXISTS temp.refuse_run;
             CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, '{why}'); END;"
        ))
        .unwrap();
}

/// What refuses a run may need the person, who hears of each cause once, and
/// not of one that passes within a minute.
#[test]
fn a_refused_run_is_tried_again_and_makes_one_notice_for_each_cause() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    slot_wait_refuse(&registry, "first cause");
    let refused = slot_wait_claim(&mut registry, automation.id, 1_000);
    let id = refused.firing.id;
    assert_eq!(
        refused.firing.state_label(),
        crate::automations::AWAITING_RETRY
    );
    assert_eq!(refused.firing.retry_cause(), Some("first cause"));
    // A free agent slot is not what it waits for.
    assert!(!registry.automation_slot_retry_due(id, true).unwrap());

    assert_eq!(registry.untold_wait(60_999).unwrap(), None);
    let first = registry.untold_wait(61_000).unwrap().expect("a notice");
    assert_eq!(first.automation, automation.id);
    assert_eq!(
        first.evidence_key(),
        format!("automation:{}:start:{id}:1000", automation.id)
    );
    registry.told_of_wait(&first).unwrap();
    assert!(matches!(
        registry.retry_automation_slot(id, 70_000).unwrap(),
        SlotRetry::Waiting
    ));
    assert_eq!(registry.untold_wait(200_000).unwrap(), None);
    assert!(registry.wait_notices_over().unwrap().is_empty());

    slot_wait_refuse(&registry, "second cause");
    assert!(matches!(
        registry.retry_automation_slot(id, 200_000).unwrap(),
        SlotRetry::Waiting
    ));
    assert_eq!(
        registry.wait_notices_over().unwrap(),
        [(automation.id.to_string(), first.sequence)]
    );
    assert_eq!(registry.untold_wait(259_999).unwrap(), None);
    let second = registry.untold_wait(260_000).unwrap().expect("a notice");
    assert_ne!(second.evidence_key(), first.evidence_key());
    registry.told_of_wait(&second).unwrap();

    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_run")
        .unwrap();
    let SlotRetry::Started(accepted) = registry.retry_automation_slot(id, 270_000).unwrap() else {
        panic!("the run starts once nothing refuses it");
    };
    assert_eq!(slot_wait_rows(&registry, "agent_runs"), 1);
    let started = registry.automation_firing(id).unwrap();
    assert_eq!(started.run, Some(accepted.run.id));
    assert_eq!(started.diagnostic, None);
    assert_eq!(registry.wait_notices_over().unwrap().len(), 1);
    assert_eq!(registry.untold_wait(900_000).unwrap(), None);
}

#[test]
fn a_refused_run_can_be_cancelled_before_it_starts() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    slot_wait_refuse(&registry, "a cause");
    let refused = slot_wait_claim(&mut registry, automation.id, 1_000);
    let cancelled = registry
        .cancel_unstarted_automation_firing(automation.id, refused.firing.id, 2_000)
        .unwrap();
    assert_eq!(cancelled.state, FiringState::Cancelled);
    assert_eq!(
        cancelled.diagnostic.as_deref(),
        Some("Cancelled before it could start")
    );
    assert_eq!(registry.untold_wait(900_000).unwrap(), None);
}

#[test]
fn cancelling_a_firing_waiting_for_its_account_or_provider_says_what_it_waited_for() {
    use crate::automations::{
        AWAITING_CAPACITY, AWAITING_CONNECTION, AWAITING_SIGN_IN, AWAITING_USAGE, Trigger,
    };

    let cases = [
        (
            AWAITING_USAGE,
            "Waiting for usage: Work is out until Friday. The run starts by itself then.",
            None,
            "Cancelled while waiting for usage",
        ),
        (
            AWAITING_SIGN_IN,
            "Waiting for a sign-in: Work is signed out. Sign in to it under Accounts, and the run starts by itself.",
            Some(crate::account::Account::system(Provider::Claude).id()),
            "Cancelled while waiting for a sign-in",
        ),
        (
            AWAITING_CAPACITY,
            "Waiting for the model: Claude Code has no capacity for it now. The run starts by itself once it has.",
            None,
            "Cancelled while waiting for the model",
        ),
        (
            AWAITING_CONNECTION,
            "Waiting for the network: Claude Code lost its connection. The run starts by itself once the connection is back.",
            None,
            "Cancelled while waiting for the network",
        ),
    ];

    for (wait_label, why, sign_in, expected_cancelled) in cases {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let has_sign_in = sign_in.is_some();
        let route = AccountRoute::Wait {
            wait: AccountWait {
                why: why.into(),
                sign_in,
            },
            refusal: format!("Could not start: {why}"),
        };
        let claim = registry
            .claim_automation_routed(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                &route,
                200,
            )
            .unwrap();
        assert!(claim.created && claim.accepted.is_none());
        assert!(claim.firing.awaits_start());
        assert_eq!(claim.firing.waits_for(), Some(wait_label));
        assert_eq!(claim.firing.state_label(), wait_label);
        if has_sign_in {
            assert!(registry.untold_wait(200).unwrap().is_some());
        }

        let cancelled = registry
            .cancel_unstarted_automation_firing(automation.id, claim.firing.id, 250)
            .unwrap();
        assert_eq!(cancelled.state, FiringState::Cancelled);
        assert_eq!(cancelled.finished_ms, Some(250));
        assert_eq!(cancelled.diagnostic.as_deref(), Some(expected_cancelled));
        assert_eq!(
            registry.automation_firing(claim.firing.id).unwrap(),
            cancelled
        );
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            None
        );
        assert!(matches!(
            registry
                .retry_automation_slot(claim.firing.id, 300)
                .unwrap(),
            SlotRetry::Settled
        ));
        assert_eq!(slot_wait_rows(&registry, "agent_runs"), 0);
        if has_sign_in {
            assert_eq!(registry.untold_wait(250).unwrap(), None);
        }
    }
}
