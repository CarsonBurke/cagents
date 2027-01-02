// Submodule of the Registry automation tests; no provider or shell runs.
use super::*;

#[test]
fn precheck_retirement_distinguishes_pending_acknowledged_pruned_and_protected_owners() {
    use history::PrecheckRetirement;
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 1, test_identity())
        .unwrap();
    let (_, claim) = history_claim_manual(&mut registry, automation.id, 1, 2);
    let id = claim.firing.id;
    assert_eq!(
        registry.automation_precheck_retirement(id, 1).unwrap(),
        PrecheckRetirement::Protected
    );
    history_stop_precheck(&mut registry, &claim.firing, 3, false);
    assert_eq!(
        registry.automation_precheck_retirement(id, 2).unwrap(),
        PrecheckRetirement::Protected
    );
    assert_eq!(
        registry.automation_precheck_retirement(id, 1).unwrap(),
        PrecheckRetirement::ReleasedPending
    );
    registry.db.execute(
        "INSERT INTO automation_precheck_history_cleanup(firing,revision,evidence) VALUES(?1,2,'retired')",
        [id.to_string()],
    ).unwrap();
    assert_eq!(
        registry.automation_precheck_retirement(id, 1).unwrap(),
        PrecheckRetirement::Protected
    );
    registry
        .db
        .execute(
            "DELETE FROM automation_precheck_history_cleanup WHERE firing=?1",
            [id.to_string()],
        )
        .unwrap();
    registry
        .confirm_retired_automation_precheck(id, 1, 4)
        .unwrap();
    assert_eq!(
        registry.automation_precheck_retirement(id, 1).unwrap(),
        PrecheckRetirement::Acknowledged
    );
    registry
        .remove_automation(automation.id, automation.revision, 5)
        .unwrap();
    assert_eq!(
        registry.next_removed_automation_history_deadline().unwrap(),
        Some(5 + history::REMOVED_TTL_MS)
    );
    registry
        .maintain_removed_automation_history(6 + history::REMOVED_TTL_MS)
        .unwrap();
    assert_eq!(history_count(&registry, automation.id), 0);
    assert_eq!(
        registry.automation_precheck_retirement(id, 1).unwrap(),
        PrecheckRetirement::Missing
    );
    assert_eq!(
        history_count(&registry, automation.id),
        0,
        "observation must not invent an ACK or firing"
    );
}

pub(super) fn history_occurrence(index: u64) -> Occurrence {
    Occurrence {
        due_ms: index * 60_000,
        local: format!("1970-01-01T{:02}:{:02}", index / 60, index % 60),
    }
}
pub(super) fn history_precheck_definition(mut value: Definition) -> Definition {
    value.when.schedule_mut().unwrap().pattern = SchedulePattern::Cron {
        expression: "* * * * *".into(),
    };
    value.when.schedule_mut().unwrap().timezone = "UTC".into();
    value.precheck = Some(crate::automations::Precheck {
        command: "exit 7".into(),
        timeout_seconds: 5,
    });
    value
}
pub(super) fn history_claim_manual(
    registry: &mut Registry,
    id: Uuid,
    revision: u64,
    now: u64,
) -> (Uuid, Claimed) {
    let request = Uuid::new_v4();
    let claim = registry
        .claim_automation(
            id,
            revision,
            None,
            crate::automations::Trigger::Manual { request },
            None,
            true,
            None,
            now,
        )
        .unwrap();
    (request, claim)
}
fn history_stop_precheck(registry: &mut Registry, firing: &Firing, now: u64, clear: bool) {
    assert!(
        registry
            .finish_automation_precheck(
                firing.id,
                crate::host::automations::precheck::Outcome::Stopped {
                    state: FiringState::Failed,
                    skip: None,
                    diagnostic: "Fixture precheck refused".into()
                },
                now
            )
            .unwrap()
            .is_none()
    );
    if clear {
        registry
            .confirm_retired_automation_precheck(firing.id, firing.revision, now + 1)
            .unwrap();
    }
}
fn history_prune_to(registry: &mut Registry, id: Uuid, limit: usize, now: u64) {
    let tx = registry
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    history::prune(&tx, Some(id), now, limit).unwrap();
    tx.commit().unwrap();
}
fn history_count(registry: &Registry, id: Uuid) -> usize {
    registry
        .db
        .query_row(
            "SELECT count(*) FROM automation_firings WHERE automation=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}
fn history_finish_agent(
    registry: &mut Registry,
    accepted: crate::agent_execution::Accepted,
    now: u64,
) {
    use crate::agent_execution::{State, Update};
    let run = registry.agent_run(accepted.run.id).unwrap();
    let run = if run.state == State::Accepted {
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Started {
                    provider_key: "history-fixture".into(),
                },
                now,
            )
            .unwrap()
    } else {
        run
    };
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            now + 1,
        )
        .unwrap();
    let done = registry
        .reconcile_automation_run(run.id, now + 2)
        .unwrap()
        .unwrap();
    let agent = registry.agent(run.agent).unwrap();
    let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
    registry
        .finish_automation_release(done.id, &closed, now + 3)
        .unwrap();
}

#[test]
fn one_hundred_overlaps_keep_waiting_owner_and_one_exact_skip_group_after_reopen() {
    use crate::agent_execution::Update;
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.when.schedule_mut().unwrap().pattern = SchedulePattern::Cron {
        expression: "* * * * *".into(),
    };
    definition.when.schedule_mut().unwrap().timezone = "UTC".into();
    let automation = registry
        .create_automation(definition, 0, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(history_occurrence(1)),
            true,
            1,
        )
        .unwrap();
    let (_, owner) =
        history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 100);
    let accepted = owner.accepted.unwrap();
    let started = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "waiting-history".into(),
            },
            200,
        )
        .unwrap();
    registry
        .update_agent_run(started.id, started.revision, Update::Waiting, 300)
        .unwrap();
    registry.reconcile_automation_run(started.id, 301).unwrap();
    let original_name = enabled.definition.name.clone();
    let mut group = None;
    for index in 1..=100 {
        if index == 51 {
            let current = registry.automation(enabled.id).unwrap();
            let mut renamed = current.definition.clone();
            renamed.name = "Renamed while waiting".into();
            let renamed = registry
                .edit_automation(
                    enabled.id,
                    current.revision,
                    renamed,
                    3_000_001,
                    test_identity(),
                )
                .unwrap();
            assert_eq!(renamed.execution_revision, enabled.execution_revision);
        }
        let occurrence = history_occurrence(index);
        let claim = registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                Some(&occurrence),
                crate::automations::Trigger::Scheduled {
                    occurrence: occurrence.clone(),
                },
                Some(history_occurrence(index + 1)),
                false,
                None,
                occurrence.due_ms,
            )
            .unwrap();
        assert!(claim.accepted.is_none());
        assert!(claim.created);
        // The reader is told of the first, and of none after it.
        let untold = registry.untold_wait(occurrence.due_ms).unwrap();
        assert_eq!(untold.is_some(), index == 1);
        if let Some(told) = untold {
            assert_eq!(
                told.missed,
                Some(crate::host::model::automation_sign_ins::Missed::AwaitingAnswer)
            );
            registry.told_of_wait(&told).unwrap();
        }
        assert_eq!(
            claim.firing.skipped_as(),
            Some(crate::automations::WAITED_FOR_ANSWER)
        );
        assert_eq!(
            claim.firing.name, original_name,
            "group retains first immutable presentation snapshot"
        );
        if let Some(id) = group {
            assert_eq!(claim.firing.id, id);
        } else {
            group = Some(claim.firing.id);
        }
        let summary = claim.firing.skipped_occurrences.unwrap();
        assert_eq!(
            (
                summary.count,
                summary.first_occurrence_ms,
                summary.last_occurrence_ms
            ),
            (index, 60_000, index * 60_000)
        );
    }
    let page = registry
        .automation_history(Some(enabled.id), None, 100)
        .unwrap();
    assert_eq!(page.firings.len(), 2);
    assert!(page.next.is_none());
    assert!(
        page.firings
            .iter()
            .any(|row| row.id == owner.firing.id && row.state == FiringState::Waiting)
    );
    assert_eq!(
        registry.automation(enabled.id).unwrap().active_firing,
        Some(owner.firing.id)
    );
    // The list tells of the run under way, not of the times skipped for it.
    assert_eq!(
        registry.automations(None, 10).unwrap()[0].last_state,
        Some(FiringState::Waiting)
    );
    let latest = history_occurrence(100);
    let replay = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            Some(&latest),
            crate::automations::Trigger::Scheduled {
                occurrence: latest.clone(),
            },
            Some(history_occurrence(101)),
            false,
            None,
            6_000_000,
        )
        .unwrap();
    assert!(!replay.created);
    assert_eq!(
        replay.firing.skipped_occurrences.as_ref().unwrap().count,
        100
    );
    let stale = history_occurrence(1);
    assert!(
        registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                Some(&stale),
                crate::automations::Trigger::Scheduled {
                    occurrence: stale.clone()
                },
                Some(history_occurrence(2)),
                false,
                None,
                6_000_000
            )
            .is_err()
    );
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry
            .automation_history(Some(enabled.id), None, 100)
            .unwrap(),
        page
    );
    assert_eq!(
        registry.agent_run(started.id).unwrap().state,
        crate::agent_execution::State::Waiting
    );
    // Nor did the times missed altogether while it waited have another cause.
    let missed = registry
        .skip_automation_deadlines(
            enabled.id,
            enabled.execution_revision,
            &history_occurrence(101),
            history_occurrence(200),
            199 * 60_000,
        )
        .unwrap();
    assert_eq!(
        missed.skipped_as(),
        Some(crate::automations::WAITED_FOR_ANSWER)
    );
}

/// A scheduled run that waits to start does what the ones skipped for it would
/// have, and they say so. One started by hand can be about something else, and
/// one that was sent is at work already.
#[test]
fn a_time_skipped_for_a_run_yet_to_start_says_that_run_does_its_work() {
    use crate::automations::{
        AWAITING_COMMAND, CHAT_RUNS_COMMAND, SkipReason, Trigger, WAITED_TO_START,
    };
    for by_hand in [false, true] {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 0, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(history_occurrence(1)),
                true,
                1,
            )
            .unwrap();
        let comes_due = |registry: &mut Registry, index| {
            let occurrence = history_occurrence(index);
            registry
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    Some(&occurrence),
                    Trigger::Scheduled {
                        occurrence: occurrence.clone(),
                    },
                    Some(history_occurrence(index + 1)),
                    false,
                    None,
                    occurrence.due_ms,
                )
                .unwrap()
        };
        let (held, first) = if by_hand {
            let (_, held) =
                history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 100);
            (held, 1)
        } else {
            (comes_due(&mut registry, 1), 2)
        };
        let run = held.accepted.unwrap().run;
        registry
            .unsent_firing_says(held.firing.id, CHAT_RUNS_COMMAND)
            .unwrap();
        let waiting = registry.automation_firing(held.firing.id).unwrap();
        assert_eq!(waiting.waits_for(), Some(AWAITING_COMMAND));
        let listed = registry.automations(None, 10).unwrap().remove(0);
        assert_eq!(listed.waiting.as_deref(), Some(AWAITING_COMMAND));

        let skipped = comes_due(&mut registry, first).firing;
        assert_eq!(skipped.skip, Some(SkipReason::Overlap));
        assert_eq!(
            skipped.skipped_as(),
            (!by_hand).then_some(WAITED_TO_START),
            "{skipped:?}"
        );
        if !by_hand {
            let due_ms = history_occurrence(first).due_ms;
            let told = registry.untold_wait(due_ms).unwrap().expect("a notice");
            assert_eq!(
                told.missed,
                Some(crate::host::model::automation_sign_ins::Missed::AwaitingStart)
            );
        }
        // What somebody starts can be about something else.
        let (_, asked) =
            history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 101);
        assert_eq!(asked.firing.skip, Some(SkipReason::Overlap));
        assert_eq!(asked.firing.skipped_as(), None);
        // It is still the one that starts.
        let current = registry.automation(enabled.id).unwrap();
        assert_eq!(current.active_firing, Some(held.firing.id));
        assert!(registry.agent_run_is_queued(run.id).unwrap());

        registry
            .update_agent_run(
                run.id,
                run.revision,
                crate::agent_execution::Update::Started {
                    provider_key: "sent".into(),
                },
                10_000_000,
            )
            .unwrap();
        registry
            .reconcile_automation_run(run.id, 10_000_001)
            .unwrap();
        let skipped = comes_due(&mut registry, first + 1).firing;
        assert_eq!(skipped.skip, Some(SkipReason::Overlap));
        assert_eq!(skipped.skipped_as(), None, "{skipped:?}");
    }
}

#[test]
fn relinking_a_merged_skip_finds_its_successor_through_an_index() {
    // One cleanup can merge hundreds of rows one at a time in its transaction,
    // so a table scan per merge would hold the registry.
    let (registry, _directory, _definition) = fixture();
    let plan: Vec<String> = registry
        .db
        .prepare(
            "EXPLAIN QUERY PLAN UPDATE automation_firings SET previous_firing=?1
             WHERE automation=?2 AND previous_firing=?3",
        )
        .unwrap()
        .query_map(params!["a", "b", "c"], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("automation_firing_successors")),
        "{plan:?}"
    );
}

#[test]
fn a_run_that_left_history_explains_itself_instead_of_a_query_error() {
    let (registry, _directory, _definition) = fixture();
    let expected =
        "This run's details are no longer available. Older run history is removed over time.";
    assert_eq!(
        registry
            .automation_run_detail(Uuid::new_v4())
            .err()
            .unwrap(),
        expected
    );
    assert_eq!(
        registry
            .automation_detail_for_run(crate::model::RunId::new())
            .err()
            .unwrap(),
        expected
    );
}

#[test]
fn a_precheck_launch_that_left_nothing_needs_no_retirement() {
    use history::PrecheckRetirement;
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (_, claim) = history_claim_manual(&mut registry, automation.id, 1, 2);
    registry
        .fail_automation_start(claim.firing.id, "Cannot start the precheck".into(), 3, None)
        .unwrap();
    assert_eq!(
        registry
            .automation_precheck_retirement(claim.firing.id, 1)
            .unwrap(),
        PrecheckRetirement::ReleasedPending
    );
    registry
        .confirm_unlaunched_automation_precheck(claim.firing.id, 1, 4)
        .unwrap();
    assert_eq!(
        registry
            .automation_precheck_retirement(claim.firing.id, 1)
            .unwrap(),
        PrecheckRetirement::Acknowledged
    );
    assert!(
        !registry
            .automation_precheck_retirement(claim.firing.id, 1)
            .unwrap()
            .is_protected()
    );
}

#[test]
fn a_scheduled_run_waits_for_a_precheck_slot_while_it_may_still_start() {
    let (mut registry, _directory, definition) = fixture();
    let checked = history_precheck_definition(definition.clone());
    let mut owners = Vec::new();
    for _ in 0..crate::automations::MAX_CONCURRENT_PRECHECKS {
        let owner = registry
            .create_automation(checked.clone(), 0, test_identity())
            .unwrap();
        let revision = owner.execution_revision;
        owners.push(history_claim_manual(&mut registry, owner.id, revision, 1).1);
    }
    let mut enable = |definition: Definition| {
        let automation = registry
            .create_automation(definition, 0, test_identity())
            .unwrap();
        registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(history_occurrence(1)),
                true,
                1,
            )
            .unwrap()
            .id
    };
    let waits = enable(checked);
    let unchecked = enable(definition);
    let due = |registry: &Registry, now| -> Vec<Uuid> {
        let due = registry.due_automations(now, 4).unwrap();
        due.iter().map(|automation| automation.id).collect()
    };
    let at = history_occurrence(1).due_ms;
    assert_eq!(
        due(&registry, at),
        [unchecked],
        "nor does it hold others up"
    );
    let automation = registry.automation(unchecked).unwrap();
    registry
        .set_automation_enabled(unchecked, automation.revision, None, false, at)
        .unwrap();
    // It is looked at again soon, not at once.
    assert_eq!(
        registry.next_automation_deadline(at).unwrap(),
        Some(at + 1000)
    );
    // Once too late to start, its turn is recorded as missed.
    let late = at + crate::automations::MISFIRE_GRACE_MS;
    assert_eq!(due(&registry, late), [waits]);
    assert!(!registry.awaits_precheck_slot(waits, late).unwrap());

    history_stop_precheck(&mut registry, &owners[0].firing, at, true);
    assert_eq!(due(&registry, at), [waits], "a slot is free");
    // Another that takes it first leaves this one its turn.
    let first = registry.automation(owners[0].firing.automation).unwrap();
    history_claim_manual(&mut registry, first.id, first.execution_revision, at);
    assert!(registry.awaits_precheck_slot(waits, at).unwrap());
    // What it missed says that no slot was free, not that nothing ran.
    let automation = registry.automation(waits).unwrap();
    let skipped = registry
        .skip_automation_deadlines(
            waits,
            automation.execution_revision,
            &history_occurrence(1),
            history_occurrence(17),
            late,
        )
        .unwrap();
    assert_eq!(skipped.skip, Some(crate::automations::SkipReason::Capacity));
}

#[test]
fn exact_reason_manual_success_and_execution_revision_break_scheduled_groups() {
    use crate::automations::{SkipReason, Trigger};
    let (mut registry, _directory, definition) = fixture();
    let definition = history_precheck_definition(definition);
    let mut owners = Vec::new();
    for _ in 0..crate::automations::MAX_CONCURRENT_PRECHECKS {
        let automation = registry
            .create_automation(definition.clone(), 0, test_identity())
            .unwrap();
        owners.push(
            history_claim_manual(
                &mut registry,
                automation.id,
                automation.execution_revision,
                1,
            )
            .1,
        );
    }
    let automation = registry
        .create_automation(definition.clone(), 0, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(history_occurrence(1)),
            true,
            1,
        )
        .unwrap();
    let scheduled = |registry: &mut Registry, index| {
        let occurrence = history_occurrence(index);
        registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                Some(&occurrence),
                Trigger::Scheduled {
                    occurrence: occurrence.clone(),
                },
                Some(history_occurrence(index + 1)),
                false,
                None,
                occurrence.due_ms,
            )
            .unwrap()
    };
    let capacity = scheduled(&mut registry, 1);
    let repeated = scheduled(&mut registry, 2);
    assert_eq!(capacity.firing.id, repeated.firing.id);
    assert_eq!(repeated.firing.skip, Some(SkipReason::Capacity));
    assert_eq!(
        repeated.firing.skipped_occurrences.as_ref().unwrap().count,
        2
    );
    // Same reason, no intervening firing, but a changed execution revision:
    // this is an independent negative for the coalescer revision guard.
    let revised = registry
        .create_automation(definition.clone(), 0, test_identity())
        .unwrap();
    let revised = registry
        .set_automation_enabled(revised.id, 1, Some(history_occurrence(1)), true, 1)
        .unwrap();
    let due = history_occurrence(1);
    let old_revision = registry
        .claim_automation(
            revised.id,
            revised.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(2)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    let paused = registry
        .set_automation_enabled(revised.id, revised.revision, None, false, 60_001)
        .unwrap();
    let revised = registry
        .set_automation_enabled(
            revised.id,
            paused.revision,
            Some(history_occurrence(2)),
            true,
            60_002,
        )
        .unwrap();
    let due = history_occurrence(2);
    let new_revision = registry
        .claim_automation(
            revised.id,
            revised.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(3)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    assert_eq!(old_revision.firing.skip, new_revision.firing.skip);
    assert_ne!(old_revision.firing.revision, new_revision.firing.revision);
    assert_ne!(old_revision.firing.id, new_revision.firing.id);
    history_stop_precheck(&mut registry, &owners[0].firing, 150_000, true);
    let first = scheduled(&mut registry, 3);
    assert_eq!(first.firing.state, FiringState::Prechecking);
    let skipped = || crate::host::automations::precheck::Outcome::Stopped {
        state: FiringState::Skipped,
        skip: Some(SkipReason::PrecheckExit),
        diagnostic: "exit7".into(),
    };
    registry
        .finish_automation_precheck(first.firing.id, skipped(), 180_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(first.firing.id, first.firing.revision, 180_002)
        .unwrap();
    let next = scheduled(&mut registry, 4);
    registry
        .finish_automation_precheck(next.firing.id, skipped(), 240_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(next.firing.id, next.firing.revision, 240_002)
        .unwrap();
    let grouped = registry.automation_firing(first.firing.id).unwrap();
    assert_eq!(grouped.skipped_occurrences.as_ref().unwrap().count, 2);
    assert_ne!(grouped.id, capacity.firing.id);
    let (_, manual) = history_claim_manual(
        &mut registry,
        enabled.id,
        enabled.execution_revision,
        250_000,
    );
    history_stop_precheck(&mut registry, &manual.firing, 250_001, true);
    let after_manual = scheduled(&mut registry, 5);
    registry
        .finish_automation_precheck(after_manual.firing.id, skipped(), 300_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(
            after_manual.firing.id,
            after_manual.firing.revision,
            300_002,
        )
        .unwrap();
    assert_ne!(after_manual.firing.id, grouped.id);
    let success = scheduled(&mut registry, 6);
    let accepted = registry
        .finish_automation_precheck(
            success.firing.id,
            crate::host::automations::precheck::Outcome::Passed,
            360_001,
        )
        .unwrap()
        .unwrap();
    history_finish_agent(&mut registry, accepted, 360_002);
    registry
        .confirm_retired_automation_precheck(success.firing.id, success.firing.revision, 360_006)
        .unwrap();
    let after_success = scheduled(&mut registry, 7);
    registry
        .finish_automation_precheck(after_success.firing.id, skipped(), 420_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(
            after_success.firing.id,
            after_success.firing.revision,
            420_002,
        )
        .unwrap();
    assert_ne!(after_success.firing.id, after_manual.firing.id);
    assert_eq!(
        registry.automation_firing(success.firing.id).unwrap().state,
        FiringState::Succeeded
    );
    // Re-enabling changes execution revision; a same-reason skip cannot adopt
    // the preceding revision's immutable definition.
    let current = registry.automation(enabled.id).unwrap();
    let paused = registry
        .set_automation_enabled(current.id, current.revision, None, false, 430_000)
        .unwrap();
    let changed = registry
        .set_automation_enabled(
            paused.id,
            paused.revision,
            Some(history_occurrence(8)),
            true,
            430_001,
        )
        .unwrap();
    let (_, active) = history_claim_manual(
        &mut registry,
        changed.id,
        changed.execution_revision,
        440_000,
    );
    let due = history_occurrence(8);
    let changed_skip = registry
        .claim_automation(
            changed.id,
            changed.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(9)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    assert_eq!(changed_skip.firing.revision, changed.execution_revision);
    assert_ne!(changed_skip.firing.id, after_success.firing.id);
    assert_eq!(
        registry.automation(changed.id).unwrap().active_firing,
        Some(active.firing.id)
    );
}

#[test]
fn protected_cleanup_rows_do_not_consume_settled_history_slots() {
    let (mut registry, _directory, definition) = fixture();
    let definition = history_precheck_definition(definition);
    let automation = registry
        .create_automation(definition, 0, test_identity())
        .unwrap();
    let mut protected = Vec::new();
    for now in 1..=3 {
        let (_, claim) = history_claim_manual(
            &mut registry,
            automation.id,
            automation.execution_revision,
            now * 10,
        );
        registry
            .interrupt_automation_precheck(
                claim.firing.id,
                "cleanup unconfirmed".into(),
                now * 10 + 1,
            )
            .unwrap();
        registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                now * 10 + 2,
            )
            .unwrap();
        protected.push(claim.firing.id);
    }
    for now in 4..=7 {
        let (_, claim) = history_claim_manual(
            &mut registry,
            automation.id,
            automation.execution_revision,
            now * 10,
        );
        history_stop_precheck(&mut registry, &claim.firing, now * 10 + 1, true);
    }
    let (_, active) = history_claim_manual(
        &mut registry,
        automation.id,
        automation.execution_revision,
        80,
    );
    history_prune_to(&mut registry, automation.id, 2, 100);
    assert_eq!(
        history_count(&registry, automation.id),
        6,
        "four protected rows plus two eligible slots"
    );
    for id in protected {
        assert_eq!(
            registry.automation_firing(id).unwrap().state,
            FiringState::Interrupted
        );
        assert!(registry.retired_automation_precheck(id).unwrap().is_some());
    }
    assert!(
        registry
            .retired_automation_precheck(active.firing.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(active.firing.id)
    );
    registry
        .interrupt_automation_precheck(active.firing.id, "still uncertain".into(), 101)
        .unwrap();
    history_prune_to(&mut registry, automation.id, 1, u64::from(1_000_000u32));
    assert_eq!(
        history_count(&registry, automation.id),
        6,
        "blocked ownership is never silently pruned"
    );
}

#[test]
fn retention_ranks_late_completion_not_old_creation_and_keeps_manual_replay_proofs() {
    let (mut registry, directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (_, old) = history_claim_manual(&mut registry, automation.id, 1, 10);
    let (pruned, _) = history_claim_manual(&mut registry, automation.id, 1, 20);
    history_claim_manual(&mut registry, automation.id, 1, 30);
    history_stop_precheck(&mut registry, &old.firing, 10_000, true);
    let (_, latest) = history_claim_manual(&mut registry, automation.id, 1, 10_001);
    history_stop_precheck(&mut registry, &latest.firing, 10_002, true);
    history_prune_to(&mut registry, automation.id, 2, 10_003);
    assert_eq!(history_count(&registry, automation.id), 2);
    assert!(registry.automation_firing(old.firing.id).is_ok());
    assert!(registry.automation_firing(latest.firing.id).is_ok());
    assert!(
        registry
            .previous_manual_automation_firing(automation.id, 1, pruned)
            .unwrap_err()
            .contains("already recorded")
    );
    let rows = history_count(&registry, automation.id);
    assert!(
        registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual { request: pruned },
                None,
                true,
                None,
                10_004
            )
            .is_err()
    );
    assert_eq!(history_count(&registry, automation.id), rows);
    registry
        .remove_automation(automation.id, 1, 10_005)
        .unwrap();
    registry
        .maintain_removed_automation_history(10_006 + history::REMOVED_TTL_MS)
        .unwrap();
    assert_eq!(history_count(&registry, automation.id), 0);
    let revisions: usize = registry
        .db
        .query_row(
            "SELECT count(*) FROM automation_revisions WHERE automation=?1",
            [automation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(revisions, 0);
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert!(
        registry
            .previous_manual_automation_firing(automation.id, 1, pruned)
            .unwrap_err()
            .contains("already recorded")
    );
    assert!(
        registry
            .previous_manual_automation_firing(automation.id, 2, pruned)
            .unwrap_err()
            .contains("another automation revision")
    );
}

#[test]
fn removed_history_ttl_keeps_cleanup_authority_until_exact_ack_then_idle_maintenance_deletes() {
    let (mut registry, directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (_, claim) = history_claim_manual(&mut registry, automation.id, 1, 10);
    history_stop_precheck(&mut registry, &claim.firing, 11, false);
    registry.remove_automation(automation.id, 1, 12).unwrap();
    let expired = 13 + history::REMOVED_TTL_MS;
    registry
        .maintain_removed_automation_history(expired)
        .unwrap();
    assert_eq!(
        registry
            .retired_automation_precheck(claim.firing.id)
            .unwrap(),
        Some(1)
    );
    assert_eq!(history_count(&registry, automation.id), 1);
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry
            .retired_automation_precheck(claim.firing.id)
            .unwrap(),
        Some(1)
    );
    // Exact caller ACK represents actual Worker retirement, not filesystem
    // absence. A removed owner is still inspectable for cleanup, not management.
    registry
        .confirm_retired_automation_precheck(claim.firing.id, 1, expired)
        .unwrap();
    assert!(registry.automation(automation.id).is_err());
    assert_eq!(history_count(&registry, automation.id), 0);
    registry
        .confirm_retired_automation_precheck(claim.firing.id, 1, expired + 1)
        .unwrap();
}

#[test]
fn expired_removed_batch_skips_protected_tombstones_and_reaches_idle_eligible_history() {
    let (mut registry, _directory, definition) = fixture();
    let definition = history_precheck_definition(definition);
    for index in 0..10 {
        let automation = registry
            .create_automation(definition.clone(), 0, test_identity())
            .unwrap();
        let (_, claim) = history_claim_manual(&mut registry, automation.id, 1, 1);
        history_stop_precheck(&mut registry, &claim.firing, 2, false);
        registry
            .remove_automation(automation.id, 1, 3 + index)
            .unwrap();
    }
    let eligible = registry
        .create_automation(definition, 20, test_identity())
        .unwrap();
    let (_, claim) = history_claim_manual(&mut registry, eligible.id, 1, 21);
    history_stop_precheck(&mut registry, &claim.firing, 22, true);
    registry.remove_automation(eligible.id, 1, 23).unwrap();
    for _ in 0..2 {
        registry
            .maintain_removed_automation_history(24 + history::REMOVED_TTL_MS)
            .unwrap();
    }
    assert_eq!(
        history_count(&registry, eligible.id),
        0,
        "protected old tombstones must not monopolize the eight-ID maintenance batch"
    );
}

#[test]
fn delayed_cleanup_cannot_coalesce_across_pruned_manual_predecessor() {
    use crate::automations::{SkipReason, Trigger};
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(history_occurrence(1)), true, 1)
        .unwrap();
    let due = history_occurrence(1);
    let first = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(2)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    let skipped = || crate::host::automations::precheck::Outcome::Stopped {
        state: FiringState::Skipped,
        skip: Some(SkipReason::PrecheckExit),
        diagnostic: "exit7".into(),
    };
    registry
        .finish_automation_precheck(first.firing.id, skipped(), 60_001)
        .unwrap();
    let (manual_request, manual) = history_claim_manual(
        &mut registry,
        enabled.id,
        enabled.execution_revision,
        61_000,
    );
    history_stop_precheck(&mut registry, &manual.firing, 61_001, true);
    let due = history_occurrence(2);
    let second = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(3)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    registry
        .finish_automation_precheck(second.firing.id, skipped(), 120_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(second.firing.id, second.firing.revision, 120_002)
        .unwrap();
    history_prune_to(&mut registry, enabled.id, 1, 120_003);
    assert!(registry.automation_firing(manual.firing.id).is_err());
    assert!(
        registry
            .previous_manual_automation_firing(
                enabled.id,
                enabled.execution_revision,
                manual_request
            )
            .is_err()
    );
    registry
        .confirm_retired_automation_precheck(first.firing.id, first.firing.revision, 120_004)
        .unwrap();
    assert!(
        registry
            .automation_firing(second.firing.id)
            .unwrap()
            .skipped_occurrences
            .is_none(),
        "missing predecessor remains a barrier"
    );
    let due = history_occurrence(3);
    let third = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(history_occurrence(4)),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    registry
        .finish_automation_precheck(third.firing.id, skipped(), 180_001)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(third.firing.id, third.firing.revision, 180_002)
        .unwrap();
    let group = registry.automation_firing(second.firing.id).unwrap();
    assert_eq!(group.skipped_occurrences.as_ref().unwrap().count, 2);
    assert_eq!(
        (
            group
                .skipped_occurrences
                .as_ref()
                .unwrap()
                .first_occurrence_ms,
            group
                .skipped_occurrences
                .as_ref()
                .unwrap()
                .last_occurrence_ms
        ),
        (120_000, 180_000)
    );
}

#[test]
fn skipped_downtime_intervals_are_not_fabricated_occurrence_counts() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 0, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(history_occurrence(1)), true, 1)
        .unwrap();
    let row = registry
        .skip_automation_deadlines(
            enabled.id,
            enabled.execution_revision,
            &history_occurrence(1),
            history_occurrence(100),
            99 * 60_000,
        )
        .unwrap();
    assert_eq!(
        row.skip,
        Some(crate::automations::SkipReason::MissedDeadline)
    );
    assert!(row.skipped_occurrences.is_none());
    assert_eq!(
        registry
            .automation_history(Some(enabled.id), None, 100)
            .unwrap()
            .firings
            .len(),
        1
    );
}

/// The run before still goes on, so both the range slept through and the time
/// after it are overlaps.
#[test]
fn a_range_skipped_under_a_run_is_not_counted_as_one_occurrence() {
    use crate::automations::{SkipReason, Trigger};
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 0, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(history_occurrence(1)), true, 1)
        .unwrap();
    history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 2);
    let range = registry
        .skip_automation_deadlines(
            enabled.id,
            enabled.execution_revision,
            &history_occurrence(1),
            history_occurrence(100),
            100 * 60_000,
        )
        .unwrap();
    assert_eq!(range.skip, Some(SkipReason::Overlap));
    let mut claim = |index| {
        let due = history_occurrence(index);
        registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                Some(&due),
                Trigger::Scheduled {
                    occurrence: due.clone(),
                },
                Some(history_occurrence(index + 1)),
                false,
                None,
                due.due_ms,
            )
            .unwrap()
            .firing
    };
    let next = claim(100);
    assert_ne!(next.id, range.id);
    assert_eq!(next.skipped_occurrences.unwrap().count, 1);
    // Those after it still join.
    let later = claim(101);
    assert_eq!(later.id, next.id);
    assert_eq!(later.skipped_occurrences.unwrap().count, 2);
    let kept = registry.automation_firing(range.id).unwrap();
    assert!(kept.skipped_occurrences.is_none());
    assert_eq!(kept.diagnostic, range.diagnostic);
}

#[test]
fn cleanup_ack_failure_keeps_history_and_exact_retry_commits_without_resend() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (request, claim) = history_claim_manual(&mut registry, automation.id, 1, 10);
    history_stop_precheck(&mut registry, &claim.firing, 11, false);
    registry.db.execute_batch("CREATE TEMP TRIGGER refuse_history_cleanup BEFORE INSERT ON main.automation_precheck_history_cleanup BEGIN SELECT RAISE(ABORT,'fixture ACK storage failure'); END;").unwrap();
    assert!(
        registry
            .confirm_retired_automation_precheck(claim.firing.id, 1, 12)
            .is_err()
    );
    assert_eq!(
        registry
            .retired_automation_precheck(claim.firing.id)
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        registry
            .previous_manual_automation_firing(automation.id, 1, request)
            .unwrap()
            .unwrap()
            .id,
        claim.firing.id
    );
    history_prune_to(&mut registry, automation.id, 1, 13);
    assert!(registry.automation_firing(claim.firing.id).is_ok());
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_history_cleanup")
        .unwrap();
    registry
        .confirm_retired_automation_precheck(claim.firing.id, 1, 14)
        .unwrap();
    registry
        .confirm_retired_automation_precheck(claim.firing.id, 1, 15)
        .unwrap();
    assert_eq!(history_count(&registry, automation.id), 1);
    let markers: usize = registry
        .db
        .query_row(
            "SELECT count(*) FROM automation_precheck_history_cleanup WHERE firing=?1",
            [claim.firing.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(markers, 1);
}

#[test]
fn published_twenty_one_upgrades_history_without_inventing_legacy_cleanup_proof() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (_, first) = history_claim_manual(&mut registry, automation.id, 1, 10);
    let (_, second) = history_claim_manual(&mut registry, automation.id, 1, 20);
    history_stop_precheck(&mut registry, &first.firing, 30, false);
    let mut legacy =
        serde_json::to_value(registry.automation_firing(first.firing.id).unwrap()).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("skipped_occurrences");
    registry
        .db
        .execute(
            "UPDATE automation_firings SET record=?2 WHERE id=?1",
            params![first.firing.id.to_string(), legacy.to_string()],
        )
        .unwrap();
    let before = registry.model().unwrap();
    let path =
        super::super::super::automation_proposals::published_fixture_from_rows(&registry, 21);
    drop(registry);
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.model().unwrap(), before);
    assert!(
        registry
            .automation_firing(first.firing.id)
            .unwrap()
            .skipped_occurrences
            .is_none()
    );
    let previous: String = registry
        .db
        .query_row(
            "SELECT previous_firing FROM automation_firings WHERE id=?1",
            [second.firing.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(previous, first.firing.id.to_string());
    let clear: usize = registry
        .db
        .query_row(
            "SELECT count(*) FROM automation_precheck_history_cleanup",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(clear, 0, "migration cannot manufacture Worker retirement");
    let version: u32 = registry
        .db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, super::super::super::SCHEMA_VERSION);
}

#[test]
fn retained_history_writer_refuses_future_schema_without_changes() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(history_precheck_definition(definition), 0, test_identity())
        .unwrap();
    let (_, claim) = history_claim_manual(&mut registry, automation.id, 1, 10);
    history_stop_precheck(&mut registry, &claim.firing, 11, false);
    registry
        .db
        .pragma_update(
            None,
            "user_version",
            super::super::super::SCHEMA_VERSION + 1,
        )
        .unwrap();
    let count = history_count(&registry, automation.id);
    let before = registry.automation_firing(claim.firing.id).unwrap();
    assert!(
        registry
            .confirm_retired_automation_precheck(claim.firing.id, 1, 12)
            .is_err()
    );
    assert!(
        registry
            .maintain_removed_automation_history(12 + history::REMOVED_TTL_MS)
            .is_err()
    );
    assert!(registry.maintain_automation_history(13).is_err());
    assert!(
        registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4()
                },
                None,
                true,
                None,
                14
            )
            .is_err()
    );
    assert_eq!(history_count(&registry, automation.id), count);
    assert_eq!(registry.automation_firing(claim.firing.id).unwrap(), before);
    let version: u32 = registry
        .db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, super::super::super::SCHEMA_VERSION + 1);
}

#[test]
fn terminal_prelaunch_failure_and_dispatch_cancellation_prune_newly_eligible_history() {
    // Both terminal paths start from the same full history. Build it once and
    // give each path a page-exact copy of the closed store.
    let (mut registry, directory, mut definition) = fixture();
    definition.precheck = None;
    let automation = registry
        .create_automation(definition, 0, test_identity())
        .unwrap();
    let (_, owner) = history_claim_manual(&mut registry, automation.id, 1, 1);
    let accepted = owner.accepted.unwrap();
    let mut oldest = None;
    for now in 2..=501 {
        let (request, skipped) = history_claim_manual(&mut registry, automation.id, 1, now);
        assert_eq!(
            skipped.firing.skip,
            Some(crate::automations::SkipReason::Overlap)
        );
        assert!(skipped.accepted.is_none());
        oldest.get_or_insert(request);
    }
    assert_eq!(
        history_count(&registry, automation.id),
        501,
        "the Accepted owner is protected outside the 500 settled slots"
    );
    let busy: i64 = registry
        .db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0, "the copies need every committed page");
    let full = registry.path.clone();
    drop(registry);
    for cancel_at_dispatch in [false, true] {
        let path = directory
            .path()
            .join(format!("cancel-at-dispatch-{cancel_at_dispatch}.sqlite3"));
        std::fs::copy(&full, &path).unwrap();
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(history_count(&registry, automation.id), 501);
        if cancel_at_dispatch {
            let current = registry.automation(automation.id).unwrap();
            let enabled = enable_fixture(&mut registry, &current);
            registry
                .set_automation_enabled(automation.id, enabled.revision, None, false, 600)
                .unwrap();
            assert!(!registry.claim_agent_dispatch(&accepted, 601).unwrap());
        } else {
            registry
                .fail_automation_start(
                    owner.firing.id,
                    "Fixture authority refused before dispatch".into(),
                    601,
                    Some(crate::automations::StartProblem::Folder),
                )
                .unwrap();
        }
        assert_eq!(
            history_count(&registry, automation.id),
            500,
            "cancel_at_dispatch={cancel_at_dispatch}"
        );
        let firing = registry.automation_firing(owner.firing.id).unwrap();
        assert_eq!(
            firing.state,
            if cancel_at_dispatch {
                FiringState::Cancelled
            } else {
                FiringState::Failed
            }
        );
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert!(
            registry
                .previous_manual_automation_firing(automation.id, 1, oldest.unwrap())
                .unwrap_err()
                .contains("already recorded")
        );
        let dispatches: usize = registry
            .db
            .query_row("SELECT count(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            dispatches, 0,
            "neither terminal path may dispatch or require a provider"
        );
    }
}

#[test]
fn scoped_history_prune_work_does_not_grow_with_unrelated_inventory() {
    use crate::automations::{HISTORY_RETAINED_ROWS, SkipReason, Trigger};
    use rusqlite::StatementStatus;

    fn seed(tx: &Transaction<'_>, definition: &Definition, count: usize) -> Uuid {
        let automation =
            create_automation_in(tx, definition.clone(), 0, test_identity(), None).unwrap();
        // An unreferenced execution revision makes revision pruning do actual
        // work, independently of the firing candidate selection.
        let mut unused = automation.clone();
        unused.revision = 2;
        write_revision(tx, &unused, &test_identity().into()).unwrap();
        for index in 0..count {
            let request = Uuid::new_v4();
            let firing = Firing {
                id: Uuid::new_v4(),
                automation: automation.id,
                name: definition.name.clone(),
                revision: 1,
                trigger: Trigger::Manual { request },
                state: FiringState::Skipped,
                release_pending: false,
                cancel_requested: false,
                created_ms: index as u64,
                started_ms: None,
                finished_ms: Some(index as u64),
                agent: None,
                run: None,
                skip: Some(SkipReason::Overlap),
                diagnostic: None,
                skipped_occurrences: None,
                account: None,
                said: None,
                stopped_by: None,
                command: None,
                agreed_command: None,
                trigger_source: None,
                trigger_id: None,
            };
            insert_firing(tx, &firing, &occurrence_key(1, &firing.trigger)).unwrap();
        }
        automation.id
    }

    fn scoped_work(registry: &mut Registry, automation: Uuid) -> [i32; 2] {
        let tx = registry.db.transaction().unwrap();
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS automation_history_prune(id TEXT PRIMARY KEY); DELETE FROM automation_history_prune;")
            .unwrap();
        let work = {
            // These are the production prepared statements, rather than an
            // EXPLAIN spelling or a second approximation of the query.
            let mut candidates = tx.prepare(&history::prune_candidates_sql(true)).unwrap();
            assert_eq!(
                candidates
                    .execute(params![
                        automation.to_string(),
                        0,
                        HISTORY_RETAINED_ROWS - 1
                    ])
                    .unwrap(),
                1
            );
            let mut revisions = tx.prepare(&history::prune_revisions_sql(true)).unwrap();
            assert_eq!(
                revisions
                    .execute(params![automation.to_string(), 0])
                    .unwrap(),
                1
            );
            [
                candidates.get_status(StatementStatus::VmStep),
                revisions.get_status(StatementStatus::VmStep),
            ]
        };
        tx.rollback().unwrap();
        work
    }

    let (mut registry, _directory, definition) = fixture();
    let tx = registry.db.transaction().unwrap();
    let target = seed(&tx, &definition, HISTORY_RETAINED_ROWS);
    tx.commit().unwrap();
    let before = scoped_work(&mut registry, target);

    // A scan of the unrelated inventory costs at least one VM step per row it
    // visits: 100 definitions with 200 revisions and 1,000 firings are each far
    // past the 128-step allowance, so a larger inventory adds only setup time.
    const UNRELATED_FIRINGS: usize = 10;
    let tx = registry.db.transaction().unwrap();
    let unrelated: Vec<_> = (0..100)
        .map(|_| seed(&tx, &definition, UNRELATED_FIRINGS))
        .collect();
    tx.commit().unwrap();
    let after = scoped_work(&mut registry, target);
    for (statement, (before, after)) in ["firing candidates", "revision deletion"]
        .into_iter()
        .zip(before.into_iter().zip(after))
    {
        assert!(
            after <= before + 128,
            "scoped {statement} visited unrelated inventory: {before} -> {after} VM steps"
        );
    }

    history_prune_to(&mut registry, target, HISTORY_RETAINED_ROWS - 1, 1_000);
    assert_eq!(history_count(&registry, target), HISTORY_RETAINED_ROWS - 1);
    for &automation in &unrelated {
        assert_eq!(history_count(&registry, automation), UNRELATED_FIRINGS);
        let revisions: usize = registry
            .db
            .query_row(
                "SELECT count(*) FROM automation_revisions WHERE automation=?1",
                [automation.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            revisions, 2,
            "a scoped pass cannot prune another definition"
        );
    }
    // Startup still visits every automation and removes its unused revision.
    registry.maintain_automation_history(1_001).unwrap();
    let revisions: usize = registry
        .db
        .query_row("SELECT count(*) FROM automation_revisions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(revisions, unrelated.len() + 1);
    assert_eq!(history_count(&registry, target), HISTORY_RETAINED_ROWS - 1);
    for automation in unrelated {
        assert_eq!(history_count(&registry, automation), UNRELATED_FIRINGS);
    }
}

#[test]
fn a_linked_computers_runs_push_out_no_others() {
    let (mut registry, _directory, definition) = fixture();
    let tx = registry.db.transaction().unwrap();
    let automation =
        create_automation_in(&tx, definition.clone(), 0, test_identity(), None).unwrap();
    for index in 0..40_u64 {
        let linked = index >= 10;
        let firing = Firing {
            id: Uuid::new_v4(),
            automation: automation.id,
            name: definition.name.clone(),
            revision: 1,
            trigger: crate::automations::Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            },
            state: FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: index,
            started_ms: Some(index),
            finished_ms: Some(index),
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: linked.then(|| "laptop".into()),
            trigger_id: None,
        };
        insert_firing(&tx, &firing, &occurrence_key(1, &firing.trigger)).unwrap();
    }
    tx.commit().unwrap();
    history_prune_to(&mut registry, automation.id, 20, 1_000);
    // All ten of this computer's own, and a fifth as many as may be kept.
    assert_eq!(history_count(&registry, automation.id), 10 + 4);
}
