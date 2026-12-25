// Included in the existing Registry automation tests; no provider or shell runs.

const STOPPED_LIMIT: &str = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";

/// The run `claim` accepted, at work in its conversation.
fn stopped_at_work(registry: &mut Registry, claim: &Claimed) -> crate::model::RunId {
    let accepted = claim.accepted.as_ref().expect("the firing runs");
    bind_fixture_agent(registry, &accepted.agent);
    registry
        .report_agent_run(
            accepted.run.id,
            accepted.run.revision,
            crate::agent_execution::Update::Started {
                provider_key: "turn".into(),
            },
            300,
        )
        .unwrap();
    registry
        .reconcile_automation_run(accepted.run.id, 300)
        .unwrap();
    accepted.run.id
}

fn stopped_by_limit(registry: &mut Registry, run: crate::model::RunId) {
    use crate::agent_execution::{ResultSummary, State, Update};
    let revision = registry.agent_run(run).unwrap().revision;
    registry
        .report_agent_run(
            run,
            revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    text: "Half of it".into(),
                    diagnostic: Some(STOPPED_LIMIT.into()),
                    ..Default::default()
                },
            },
            400,
        )
        .unwrap();
}

fn stopped_by_hand(registry: &mut Registry, definition: Definition) -> Claimed {
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    stopped_run_now(registry, automation.id)
}

fn stopped_run_now(registry: &mut Registry, automation: Uuid) -> Claimed {
    let revision = registry.automation(automation).unwrap().execution_revision;
    let request = Uuid::new_v4();
    let next = registry.automation(automation).unwrap().next;
    registry
        .claim_automation(
            automation,
            revision,
            None,
            crate::automations::Trigger::Manual { request },
            next,
            true,
            None,
            200,
        )
        .unwrap()
}

/// Pauses `automation`, or has its schedule start runs again.
fn stopped_switch(registry: &mut Registry, automation: Uuid, on: bool) {
    let revision = registry.automation(automation).unwrap().revision;
    let next = on.then(|| Occurrence {
        due_ms: 90_000,
        local: "2026-09-28T09:00".into(),
    });
    registry
        .set_automation_enabled(automation, revision, next, true, 350)
        .unwrap();
}

fn stopped_claim(registry: &mut Registry, run: crate::model::RunId) -> bool {
    let run = registry.agent_run(run).unwrap();
    let accepted = crate::agent_execution::Accepted {
        agent: registry.agent(run.agent).unwrap(),
        run,
        created: true,
    };
    registry.claim_agent_dispatch(&accepted, 500).unwrap()
}

/// The run ended, its automation is about to let go of its agent, and does.
fn stopped_and_let_go(registry: &mut Registry, claim: &Claimed) -> Firing {
    let id = claim.accepted.as_ref().unwrap().run.id;
    let firing = registry.reconcile_automation_run(id, 600).unwrap().unwrap();
    assert!(firing.release_pending, "{firing:?}");
    let owner = registry.automation(firing.automation).unwrap();
    assert!(owner.holds(firing.id));
    let agent = registry.agent(firing.agent.unwrap()).unwrap();
    let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
    registry
        .finish_automation_release(firing.id, &closed, 610)
        .unwrap();
    let owner = registry.automation(firing.automation).unwrap();
    assert_eq!(owner.active_firing, None);
    firing
}

#[test]
fn a_run_by_hand_whose_automation_was_paused_ends_at_its_limit() {
    let (mut registry, _directory, definition) = fixture();
    let claim = stopped_by_hand(&mut registry, definition);
    let run = stopped_at_work(&mut registry, &claim);
    stopped_switch(&mut registry, claim.firing.automation, false);
    assert_eq!(
        registry.agent_run(run).unwrap().state,
        crate::agent_execution::State::Running,
        "pausing stops no work"
    );
    stopped_by_limit(&mut registry, run);
    assert!(!registry.agent_run_is_held(run).unwrap());
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, crate::agent_execution::State::Failed);
    assert_eq!(ended.result.text, "Half of it");
    let firing = stopped_and_let_go(&mut registry, &claim);
    assert_eq!(firing.state, FiringState::Failed);
    assert_eq!(
        firing.diagnostic.as_deref(),
        Some(
            "Stopped at a usage limit, and cagents could not carry it on: its automation was paused"
        )
    );
}

#[test]
fn a_run_by_hand_held_at_its_limit_ends_once_its_automation_is_paused() {
    let (mut registry, _directory, definition) = fixture();
    let claim = stopped_by_hand(&mut registry, definition);
    let run = stopped_at_work(&mut registry, &claim);
    stopped_by_limit(&mut registry, run);
    assert!(registry.held_run_may_go_on(run).unwrap());
    stopped_switch(&mut registry, claim.firing.automation, false);
    assert!(!registry.held_run_may_go_on(run).unwrap());
    assert!(registry.give_up_held_run(run, 450).unwrap());
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, crate::agent_execution::State::Failed);
    assert_eq!(ended.result.text, "Half of it");
    let said = stopped_and_let_go(&mut registry, &claim)
        .diagnostic
        .unwrap();
    assert!(said.ends_with("its automation was paused"), "{said}");
}

#[test]
fn a_scheduled_run_whose_automation_was_paused_and_resumed_ends_at_its_limit() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    stopped_switch(&mut registry, automation.id, true);
    let enabled = registry.automation(automation.id).unwrap();
    let occurrence = enabled.next.clone().unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            enabled.execution_revision,
            Some(&occurrence),
            crate::automations::Trigger::Scheduled {
                occurrence: occurrence.clone(),
            },
            Some(Occurrence {
                due_ms: 180_000,
                local: "2026-09-29T09:00".into(),
            }),
            false,
            None,
            90_000,
        )
        .unwrap();
    let run = stopped_at_work(&mut registry, &claim);
    stopped_switch(&mut registry, automation.id, false);
    stopped_switch(&mut registry, automation.id, true);
    stopped_by_limit(&mut registry, run);
    assert!(!registry.agent_run_is_held(run).unwrap());
    let firing = stopped_and_let_go(&mut registry, &claim);
    assert_eq!(firing.state, FiringState::Failed);
    let said = firing.diagnostic.unwrap();
    assert!(said.contains("paused and resumed"), "{said}");
    assert!(registry.automation(automation.id).unwrap().enabled);
}

/// What starts by hand while the automation is paused goes on, also once the
/// automation is resumed.
#[test]
fn a_run_by_hand_started_while_paused_is_held_and_goes_on_after_resuming() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    stopped_switch(&mut registry, automation.id, true);
    stopped_switch(&mut registry, automation.id, false);
    let claim = stopped_run_now(&mut registry, automation.id);
    let run = stopped_at_work(&mut registry, &claim);
    stopped_by_limit(&mut registry, run);
    assert!(registry.held_run_may_go_on(run).unwrap());
    stopped_switch(&mut registry, automation.id, true);
    assert!(registry.held_run_may_go_on(run).unwrap());
    let agent = registry.agent(claim.firing.agent.unwrap()).unwrap();
    let chat = agent.session.unwrap().id();
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(stopped_claim(&mut registry, run));
}

#[test]
fn a_run_cut_off_after_its_automation_was_paused_says_so() {
    let (mut registry, _directory, definition) = fixture();
    let claim = stopped_by_hand(&mut registry, definition);
    let run = stopped_at_work(&mut registry, &claim);
    stopped_switch(&mut registry, claim.firing.automation, false);
    registry.interrupt_unproven_agent_runs(400).unwrap();
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, crate::agent_execution::State::Interrupted);
    let said = ended.result.diagnostic.unwrap();
    assert!(
        said.ends_with("cagents could not carry it on: its automation was paused"),
        "{said}"
    );
}

/// One paused between the decision to go on and the dispatch keeps what it
/// did, and its automation holds it until its conversation is closed.
#[test]
fn a_run_refused_as_it_goes_on_is_held_until_its_agent_is_let_go() {
    let (mut registry, _directory, definition) = fixture();
    let claim = stopped_by_hand(&mut registry, definition);
    let run = stopped_at_work(&mut registry, &claim);
    stopped_by_limit(&mut registry, run);
    let agent = registry.agent(claim.firing.agent.unwrap()).unwrap();
    let chat = agent.session.unwrap().id();
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    stopped_switch(&mut registry, claim.firing.automation, false);
    assert!(!stopped_claim(&mut registry, run));
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, crate::agent_execution::State::Cancelled);
    assert_eq!(ended.result.text, "Half of it");
    assert!(!registry.agent(agent.id).unwrap().closed);
    let active = registry.active_automation_firings().unwrap();
    assert_eq!(active.len(), 1);
    assert!(active[0].release_pending);
    let firing = stopped_and_let_go(&mut registry, &claim);
    assert_eq!(firing.state, FiringState::Cancelled);
    let said = firing.diagnostic.unwrap();
    assert!(said.contains("before this run could go on"), "{said}");
}
