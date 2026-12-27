// Submodule of the Registry automation tests; no provider or shell runs.
use super::slot_wait_tests::{slot_wait_hold, slot_wait_release, slot_wait_rows};
use super::*;

/// Creates a channel in `repository` for an automation to be placed in.
fn placement_channel(
    registry: &mut Registry,
    repository: &std::path::Path,
) -> crate::model::ChannelId {
    let id = crate::model::ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id,
            repository: repository.into(),
            title: "Chosen channel".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    id
}

fn placement_channels(registry: &Registry) -> Vec<crate::model::ChannelId> {
    let model = registry.model().unwrap();
    model.channels.iter().map(|channel| channel.id).collect()
}

/// Runs `claim` to its end and releases its automation, closing the agent as
/// a fresh conversation's release does.
pub(super) fn placement_finish(registry: &mut Registry, claim: Claimed, now_ms: u64) {
    let accepted = claim.accepted.expect("the firing runs");
    let agent = if accepted.agent.session.is_some() {
        accepted.agent
    } else {
        bind_fixture_agent(registry, &accepted.agent)
    };
    let firing = finish_run(registry, &accepted.run, now_ms);
    let agent = match claim.definition.session_mode {
        SessionMode::Fresh => registry.close_agent(&agent.origin, agent.id).unwrap(),
        SessionMode::Reuse => agent,
    };
    registry
        .finish_automation_release(firing.id, &agent, now_ms + 20)
        .unwrap();
}

fn placement_claim(
    registry: &mut Registry,
    automation: Uuid,
    request: Uuid,
    now_ms: u64,
) -> Claimed {
    registry
        .claim_automation(
            automation,
            1,
            None,
            crate::automations::Trigger::Manual { request },
            None,
            true,
            None,
            now_ms,
        )
        .unwrap()
}

/// The approved definition, its revision and the directory it was approved for
/// are what they were; only where its runs are shown changed.
fn placement_assert_approval_kept(registry: &Registry, approved: &Automation) {
    let saved = registry.automation(approved.id).unwrap();
    assert_eq!(saved.definition, approved.definition);
    assert_eq!(
        (saved.revision, saved.execution_revision),
        (approved.revision, approved.execution_revision)
    );
    assert_eq!(saved.target_identity, approved.target_identity);
    assert_eq!(
        read_definition(&registry.db, approved.id, approved.execution_revision).unwrap(),
        approved.definition
    );
}

#[test]
fn a_run_whose_chosen_channel_was_deleted_opens_one_that_later_runs_keep() {
    for mode in [SessionMode::Reuse, SessionMode::Fresh] {
        // Whether the automation ran in the chosen channel before it went.
        for ran_before in [false, true] {
            let (mut registry, directory, mut definition) = fixture();
            let path = directory.path().join("model.sqlite3");
            let chosen = placement_channel(&mut registry, directory.path());
            definition.session_mode = mode;
            definition.agent.target.placement =
                Some(crate::agent_execution::Placement::Channel(chosen));
            let automation = registry
                .create_automation(definition, 100, test_identity())
                .unwrap();
            if ran_before {
                let claim = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 200);
                assert_eq!(
                    claim.accepted.as_ref().unwrap().agent.channel(),
                    Some(chosen)
                );
                placement_finish(&mut registry, claim, 205);
            }
            let reused = registry.automation(automation.id).unwrap().reuse_agent;
            registry
                .apply(&ModelEdit::DeleteChannel { id: chosen })
                .unwrap();
            drop(registry);

            let mut registry = Registry::at(&path).unwrap();
            let request = Uuid::new_v4();
            let claim = placement_claim(&mut registry, automation.id, request, 300);
            assert_eq!(claim.firing.diagnostic, None, "{mode:?} {ran_before}");
            let accepted = claim.accepted.as_ref().unwrap();
            if let Some(reused) = reused {
                assert_eq!(accepted.agent.id, reused, "the conversation continues");
            }
            let replacement = accepted.agent.channel().unwrap();
            assert_ne!(replacement, chosen);
            assert_eq!(placement_channels(&registry), [replacement]);
            assert_eq!(
                registry
                    .model()
                    .unwrap()
                    .channel(replacement)
                    .unwrap()
                    .title,
                automation.definition.name
            );
            drop(registry);

            // The daemon lost the reply to a committed acceptance. The same
            // occurrence starts nothing more and opens no other channel.
            let mut registry = Registry::at(&path).unwrap();
            let again = placement_claim(&mut registry, automation.id, request, 310);
            assert!(!again.created && again.accepted.is_none());
            assert_eq!(again.firing.id, claim.firing.id);
            placement_finish(&mut registry, claim, 320);
            assert_eq!(
                slot_wait_rows(&registry, "agent_runs"),
                1 + usize::from(ran_before)
            );

            let next = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 400);
            assert_eq!(
                next.accepted.as_ref().unwrap().agent.channel(),
                Some(replacement)
            );
            assert_eq!(placement_channels(&registry), [replacement]);
            assert_eq!(
                registry.automation(automation.id).unwrap().channel,
                Some(replacement)
            );
            placement_assert_approval_kept(&registry, &automation);
        }
    }
}

/// The channel and the run it is for are accepted together, so a start that
/// fails, or waits for a slot, leaves no channel behind.
#[test]
fn a_replacement_channel_is_opened_only_with_its_accepted_run() {
    let (mut registry, directory, mut definition) = fixture();
    let holder = slot_wait_hold(&mut registry, &definition);
    let chosen = placement_channel(&mut registry, directory.path());
    definition.agent.target.placement = Some(crate::agent_execution::Placement::Channel(chosen));
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    registry
        .apply(&ModelEdit::DeleteChannel { id: chosen })
        .unwrap();
    let before = placement_channels(&registry);

    let waiting = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 200);
    assert!(waiting.firing.awaits_start());
    assert_eq!(placement_channels(&registry), before);
    assert!(matches!(
        registry
            .retry_automation_slot(waiting.firing.id, 210)
            .unwrap(),
        SlotRetry::Waiting
    ));
    assert_eq!(placement_channels(&registry), before);
    registry
        .cancel_unstarted_automation_firing(automation.id, waiting.firing.id, 220)
        .unwrap();
    slot_wait_release(&mut registry, &holder);

    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, 'injected acceptance failure'); END;",
        )
        .unwrap();
    let refused = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 300);
    assert_eq!(
        refused.firing.waits_for(),
        Some(crate::automations::AWAITING_RETRY)
    );
    assert_eq!(placement_channels(&registry), before);
    registry
        .db
        .execute_batch("DROP TRIGGER refuse_run")
        .unwrap();

    let SlotRetry::Started(accepted) = registry
        .retry_automation_slot(refused.firing.id, 400)
        .unwrap()
    else {
        panic!("the refused run starts once it can");
    };
    let replacement = accepted.agent.channel().unwrap();
    let mut expected = before;
    expected.push(replacement);
    assert_eq!(placement_channels(&registry), expected);
    placement_assert_approval_kept(&registry, &automation);
}

#[test]
fn a_run_whose_worktree_and_channel_are_gone_opens_one_that_later_runs_keep() {
    use crate::agent_execution::Placement;
    for (mode, ran_before) in [
        (SessionMode::Reuse, false),
        (SessionMode::Reuse, true),
        (SessionMode::Fresh, false),
        (SessionMode::Fresh, true),
    ] {
        let (mut registry, directory, mut definition) = fixture();
        let checkout = crate::workspace_model::CheckoutFixture::new();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: checkout.repository.clone(),
                name: "Repository".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        definition.session_mode = mode;
        // It works in the main checkout and is shown with the worktree.
        definition.agent.target = Target {
            repository: checkout.repository.clone(),
            directory: checkout.main.clone(),
            placement: Some(Placement::Worktree {
                repository: checkout.repository.clone(),
                path: checkout.linked.clone(),
            }),
        };
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        if ran_before {
            let claim = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 150);
            let shared = claim.accepted.as_ref().unwrap().agent.channel().unwrap();
            placement_finish(&mut registry, claim, 155);
            std::fs::remove_dir_all(&checkout.linked).unwrap();
            // The worktree's channel outlives it and keeps the runs.
            let claim = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 180);
            assert_eq!(
                claim.accepted.as_ref().unwrap().agent.channel(),
                Some(shared)
            );
            placement_finish(&mut registry, claim, 185);
            registry
                .apply(&ModelEdit::DeleteChannel { id: shared })
                .unwrap();
        } else {
            std::fs::remove_dir_all(&checkout.linked).unwrap();
        }
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let claim = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 230);
        assert_eq!(claim.firing.diagnostic, None, "{mode:?}");
        let replacement = claim.accepted.as_ref().unwrap().agent.channel().unwrap();
        let model = registry.model().unwrap();
        let channel = model.channel(replacement).unwrap();
        assert_eq!(
            (channel.title.as_str(), channel.checkout.as_deref()),
            (automation.definition.name.as_str(), None)
        );
        placement_finish(&mut registry, claim, 235);
        let next = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 300);
        assert_eq!(next.accepted.unwrap().agent.channel(), Some(replacement));
        assert_eq!(placement_channels(&registry), [replacement]);
        placement_assert_approval_kept(&registry, &automation);
    }
}

/// Startup repair can leave a reused agent in a worktree view.
#[test]
fn a_reused_agent_in_a_missing_worktree_view_continues_in_a_new_channel() {
    use crate::agent_execution::Placement;
    // Whether the view's row outlives its checkout, without the agent's pane.
    for view_kept in [false, true] {
        let (mut registry, directory, definition) = fixture();
        let (automation, firing, mut agent) = completed_run(&mut registry, definition);
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let first = agent.channel().unwrap();
        registry
            .apply(&ModelEdit::DeleteChannel { id: first })
            .unwrap();
        agent.placement = Placement::Worktree {
            repository: directory.path().into(),
            path: directory.path().join("removed"),
        };
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![agent.id.to_string(), encode(&agent).unwrap()],
            )
            .unwrap();
        if view_kept {
            super::super::super::views::store::register(&registry.db, &agent.placement).unwrap();
        }
        let claim = placement_claim(&mut registry, automation.id, Uuid::new_v4(), 300);
        assert_eq!(claim.firing.diagnostic, None, "view kept: {view_kept}");
        let accepted = claim.accepted.unwrap();
        assert_eq!(accepted.agent.id, agent.id);
        assert_eq!(accepted.agent.session, agent.session);
        let replacement = accepted.agent.channel().unwrap();
        assert_eq!(placement_channels(&registry), [replacement]);
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            Some(replacement)
        );
    }
}

#[test]
fn a_closed_channel_blocks_choosing_it_but_not_keeping_or_enabling_the_automation() {
    use crate::agent_execution::{Destination, Origin, Placement, Submit};
    let (mut registry, directory, mut definition) = fixture();
    let chosen = placement_channel(&mut registry, directory.path());
    definition.agent.target.placement = Some(Placement::Channel(chosen));
    let automation = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    registry
        .apply(&ModelEdit::DeleteChannel { id: chosen })
        .unwrap();

    let mut renamed = definition.clone();
    renamed.name = "Renamed".into();
    let edited = registry
        .edit_automation(automation.id, 1, renamed, 110, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            edited.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "1970-01-01T00:01".into(),
            }),
            true,
            120,
        )
        .unwrap();
    assert!(enabled.enabled);

    // Naming a channel that is gone is still refused, for an automation's new
    // target and for an agent someone starts.
    let mut elsewhere = definition.clone();
    elsewhere.agent.target.placement = Some(Placement::Channel(crate::model::ChannelId::new()));
    assert_eq!(
        registry
            .edit_automation(
                automation.id,
                enabled.revision,
                elsewhere,
                130,
                test_identity()
            )
            .unwrap_err(),
        "The channel is no longer open"
    );
    assert_eq!(
        registry
            .create_automation(definition.clone(), 130, test_identity())
            .unwrap_err(),
        "The channel is no longer open"
    );
    assert_eq!(
        registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(definition.agent),
                    prompt: "Explicitly placed".into(),
                    idempotency_key: "explicit".into(),
                },
                140,
            )
            .unwrap_err()
            .to_string(),
        "The channel is no longer open"
    );
    assert!(placement_channels(&registry).is_empty());
}
