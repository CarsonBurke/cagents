// Submodule of the Registry automation tests; no provider or shell runs.

use super::placement_tests::placement_finish;
use super::stopped_tests::{stopped_at_work, stopped_by_limit};
use super::*;
use crate::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Mode, State, Taken, Work},
    },
    host::model::steward_queue::Waiting,
    work::ItemKey,
};

struct Queue {
    registry: Registry,
    directory: tempfile::TempDir,
    checkout: crate::workspace_model::CheckoutFixture,
    automation: Automation,
    now: u64,
}

fn definition_of(checkout: &crate::workspace_model::CheckoutFixture, at_once: u32) -> Definition {
    let (_, _, mut definition) = fixture();
    definition.name = "Steward".into();
    definition.prompt = "Review {branch} ({pull_request}), {mode}".into();
    definition.session_mode = SessionMode::Fresh;
    definition.agent.target = Target {
        repository: checkout.repository.clone(),
        directory: checkout.main.clone(),
        placement: None,
    };
    definition.when = crate::automations::When::StewardQueue {
        scope: crate::automations::PromptScope::Project,
        at_once,
    };
    definition
}

impl Queue {
    fn new(at_once: u32) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let checkout = crate::workspace_model::CheckoutFixture::new();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: checkout.repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let automation = registry
            .create_automation(definition_of(&checkout, at_once), 100, test_identity())
            .unwrap();
        let automation = registry
            .set_event_automation_enabled(automation.id, automation.revision, true, true, 110)
            .unwrap();
        Self {
            registry,
            directory,
            checkout,
            automation,
            now: 200,
        }
    }

    fn item(&self, branch: &str) -> ItemRef {
        ItemRef {
            project: self.checkout.repository.clone(),
            key: ItemKey::Branch(branch.into()),
            pull_request: None,
        }
    }

    fn mark(&mut self, branches: &[&str], mode: Mode) {
        let items: Vec<_> = branches.iter().map(|branch| self.item(branch)).collect();
        self.registry
            .mark_for_steward(&items, mode, None, self.now)
            .unwrap();
    }

    fn waiting(&self) -> Vec<String> {
        let waiting = self.registry.waiting_for_steward().unwrap();
        waiting.iter().map(branch).collect()
    }

    fn entry(&self, name: &str) -> Entry {
        let queue = self.registry.steward_queue().unwrap();
        queue.of(&self.item(name)).unwrap().clone()
    }

    fn claim(&mut self, waiting: &Waiting) -> Result<Claimed, String> {
        let work = self.work(waiting);
        self.claim_as(waiting, &work)
    }

    fn work(&self, waiting: &Waiting) -> Work {
        Work {
            project: self.checkout.repository.clone(),
            root: Some(self.checkout.main.clone()),
            worktree: Some(self.checkout.linked.clone()),
            branch: Some(branch(waiting)),
            pull_request: None,
            mode: waiting.mode,
        }
    }

    fn claim_as(&mut self, waiting: &Waiting, work: &Work) -> Result<Claimed, String> {
        self.now += 100;
        let current = self.registry.automation(self.automation.id)?;
        self.registry.claim_automation(
            self.automation.id,
            current.execution_revision,
            None,
            crate::automations::Trigger::StewardQueue {
                attempt: waiting.attempt,
                work: work.label(),
                pull_request: None,
                mode: waiting.mode,
            },
            None,
            false,
            Some(&serde_json::to_string(work).unwrap()),
            self.now,
        )
    }

    fn take(&mut self) -> Claimed {
        let next = self.registry.waiting_for_steward().unwrap().remove(0);
        self.claim(&next).unwrap()
    }

    fn enabled(&mut self, enabled: bool) {
        self.now += 1;
        let revision = self
            .registry
            .automation(self.automation.id)
            .unwrap()
            .revision;
        self.registry
            .set_event_automation_enabled(self.automation.id, revision, enabled, enabled, self.now)
            .unwrap();
    }

    /// The daemon stops, and the next one serves.
    fn restart(&mut self) {
        let path = self.directory.path().join("model.sqlite3");
        self.registry = Registry::at(&path).unwrap();
        self.registry
            .interrupt_unproven_agent_runs(self.now)
            .unwrap();
    }

    /// The run cut off by [`Self::restart`] can't go on, and is released
    /// as the scheduler's next look does.
    fn settle_cut(&mut self, run: crate::model::RunId, agent: crate::model::AgentId) {
        self.cut(run);
        self.let_go(run, agent);
    }

    fn cut(&mut self, run: crate::model::RunId) {
        self.now += 1;
        let revision = self.registry.agent_run(run).unwrap().revision;
        self.registry
            .update_agent_run(
                run,
                revision,
                crate::agent_execution::Update::Finished {
                    state: crate::agent_execution::State::Interrupted,
                    result: Default::default(),
                },
                self.now,
            )
            .unwrap();
    }

    fn let_go(&mut self, run: crate::model::RunId, agent: crate::model::AgentId) {
        let firing = self
            .registry
            .reconcile_automation_run(run, self.now)
            .unwrap()
            .unwrap();
        assert!(firing.release_pending);
        let agent = self.registry.agent(agent).unwrap();
        let closed = self.registry.close_agent(&agent.origin, agent.id).unwrap();
        self.registry
            .finish_automation_release(firing.id, &closed, self.now)
            .unwrap();
    }
}

fn branch(waiting: &Waiting) -> String {
    crate::candidates::steward::name(&waiting.item)
}

#[test]
fn ten_items_each_get_one_run_and_an_outcome_across_a_restart() {
    let mut queue = Queue::new(1);
    let names: Vec<String> = (0..10).map(|n| format!("branch-{n}")).collect();
    queue.mark(
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
        Mode::Soft,
    );
    let mut started = Vec::new();
    for (turn, name) in names.iter().enumerate() {
        let next = queue.registry.waiting_for_steward().unwrap().remove(0);
        started.push(branch(&next));
        let claim = queue.claim(&next).unwrap();
        let accepted = claim.accepted.clone().expect("the run starts");
        assert_eq!(
            accepted.agent.spec.target.directory, queue.checkout.linked,
            "in the item's worktree"
        );
        let prompt: String = queue
            .registry
            .db
            .query_row(
                "SELECT json_extract(request, '$.prompt') FROM agent_runs WHERE id=?1",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            prompt.starts_with("Review <branch> (none), soft\n\n"),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("\"branch\": \"branch-{turn}\"")),
            "{prompt}"
        );
        // The same item isn't started twice, nor another beside it.
        assert!(!queue.claim(&next).unwrap().created);
        assert!(!queue.registry.stewards().unwrap()[0].has_room);
        let entry = queue.entry(name);
        assert_eq!(entry.state, State::Running);
        assert!(entry.is_held());
        assert_eq!(entry.agent, Some(accepted.agent.id));
        let accepted_firing = claim.firing.id;
        if turn == 5 {
            bind_fixture_agent(&mut queue.registry, &accepted.agent);
            queue
                .registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    crate::agent_execution::Update::Started {
                        provider_key: "turn".into(),
                    },
                    queue.now,
                )
                .unwrap();
            queue.restart();
            let again = queue.claim(&next).unwrap();
            assert!(!again.created, "a restart starts nothing again");
            let entry = queue.entry(name);
            assert_eq!(entry.state, State::Running, "its run may go on");
            assert_eq!(entry.firing, Some(accepted_firing));
            queue.settle_cut(accepted.run.id, accepted.agent.id);
        } else {
            placement_finish(&mut queue.registry, claim, queue.now + 1);
        }
    }
    assert_eq!(started, names, "in the order they were marked");
    assert!(queue.waiting().is_empty());
    for (turn, name) in names.iter().enumerate() {
        let entry = queue.entry(name);
        let state = if turn == 5 {
            State::NeedsMe
        } else {
            State::Done
        };
        assert_eq!(entry.state, state, "{name}");
        assert!(!entry.is_held() && entry.finished_at_unix_ms.is_some());
        assert_eq!(entry.automation.unwrap().name, "Steward");
    }
    let automation = queue.registry.automation(queue.automation.id).unwrap();
    assert!(automation.enabled && automation.blocked.is_none());
    let history = queue
        .registry
        .automation_history(Some(automation.id), None, 20)
        .unwrap();
    assert_eq!(history.firings.len(), 10);
    // The items it works on leave the automation no channel of its own.
    assert_eq!(automation.channel, None);
}

/// An older window reads the queue without it, and a newer one takes an older
/// daemon's queue as one that is taken everywhere.
#[test]
fn the_queue_says_whose_work_a_bot_that_is_on_takes() {
    let mut queue = Queue::new(1);
    let own = queue.checkout.repository.clone();
    let other = std::path::Path::new("/src/other");
    let taken = |queue: &Queue| queue.registry.steward_queue().unwrap().taken;
    assert!(taken(&queue).includes(&own) && !taken(&queue).includes(other));
    queue.enabled(false);
    assert_eq!(taken(&queue), Taken::NOTHING);

    let mut everywhere = definition_of(&queue.checkout, 1);
    everywhere.when = crate::automations::When::StewardQueue {
        scope: crate::automations::PromptScope::Everywhere,
        at_once: 1,
    };
    let saved = queue
        .registry
        .create_automation(everywhere, 300, test_identity())
        .unwrap();
    assert_eq!(taken(&queue), Taken::NOTHING, "it isn't on yet");
    queue
        .registry
        .set_event_automation_enabled(saved.id, saved.revision, true, true, 310)
        .unwrap();
    assert!(taken(&queue).includes(other));

    let older = serde_json::json!({"entries": []});
    let read: crate::candidates::steward::Queue = serde_json::from_value(older.clone()).unwrap();
    assert_eq!(read.taken, Taken::Everywhere);
    assert_eq!(serde_json::to_value(read).unwrap(), older);
}

#[test]
fn an_automation_takes_as_many_items_at_once_as_it_is_set_to() {
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b", "c"], Mode::Merge);
    let first = queue.take();
    assert!(queue.registry.stewards().unwrap()[0].has_room);
    let second = queue.take();
    assert_ne!(first.firing.id, second.firing.id);
    assert!(!queue.registry.stewards().unwrap()[0].has_room);
    let third = queue.registry.waiting_for_steward().unwrap().remove(0);
    assert!(queue.claim(&third).is_err());
    let active = |registry: &Registry| -> std::collections::BTreeSet<Uuid> {
        let firings = registry.active_automation_firings().unwrap();
        firings.iter().map(|firing| firing.id).collect()
    };
    assert_eq!(
        active(&queue.registry),
        [first.firing.id, second.firing.id].into()
    );
    // The first ending leaves the other its automation's.
    placement_finish(&mut queue.registry, first, queue.now + 1);
    queue.now += 100;
    assert_eq!(active(&queue.registry), [second.firing.id].into());
    assert_eq!(queue.entry("a").state, State::Done);
    assert_eq!(queue.entry("b").state, State::Running);
    let third = queue.take();
    placement_finish(&mut queue.registry, second, queue.now + 1);
    placement_finish(&mut queue.registry, third, queue.now + 1);
    let automation = queue.registry.automation(queue.automation.id).unwrap();
    assert_eq!(automation.held().count(), 0);
    assert_eq!(queue.entry("c").state, State::Done);
}

#[test]
fn a_run_that_waits_for_the_person_leaves_its_place_to_the_next_item() {
    let mut queue = Queue::new(1);
    let names: Vec<String> = (0..10).map(|n| format!("branch-{n}")).collect();
    queue.mark(
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
        Mode::Soft,
    );
    for asked in 1..=8 {
        let accepted = queue.take().accepted.expect("the run starts");
        assert!(!queue.registry.stewards().unwrap()[0].has_room);
        let next = queue.registry.waiting_for_steward().unwrap().remove(0);
        assert!(queue.claim(&next).is_err(), "one works at a time");
        bind_fixture_agent(&mut queue.registry, &accepted.agent);
        let started = crate::agent_execution::Update::Started {
            provider_key: format!("turn-{asked}"),
        };
        let mut revision = accepted.run.revision;
        for update in [started, crate::agent_execution::Update::Waiting] {
            queue.now += 1;
            revision = queue
                .registry
                .update_agent_run(accepted.run.id, revision, update, queue.now)
                .unwrap()
                .revision;
        }
        queue
            .registry
            .reconcile_automation_run(accepted.run.id, queue.now)
            .unwrap();
        assert_eq!(queue.entry(&names[asked - 1]).state, State::NeedsMe);
        // As many as an automation can have at all are left waiting.
        assert_eq!(queue.registry.stewards().unwrap()[0].has_room, asked < 8);
    }
    let next = queue.registry.waiting_for_steward().unwrap().remove(0);
    assert!(queue.claim(&next).is_err());
    assert_eq!(queue.waiting(), names[8..]);
}

#[test]
fn an_item_says_what_its_run_waits_for() {
    let mut queue = Queue::new(1);
    queue.mark(&["a"], Mode::Soft);
    let firing = queue.take().firing.id;
    assert_eq!(queue.entry("a").note, None);
    queue
        .registry
        .unsent_firing_says(firing, "its account is signed out")
        .unwrap();
    let entry = queue.entry("a");
    assert_eq!(entry.state, State::Running);
    assert!(entry.note.unwrap().contains("signed out"));
}

#[test]
fn marking_moving_and_removing_change_only_what_waits() {
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b", "c"], Mode::Soft);
    let attempt = |queue: &Queue| queue.registry.waiting_for_steward().unwrap()[1].attempt;
    let soft = attempt(&queue);
    queue.mark(&["b"], Mode::Soft);
    assert_eq!(attempt(&queue), soft);
    queue.mark(&["b"], Mode::Merge);
    assert_ne!(
        attempt(&queue),
        soft,
        "a run about to start on it as it was finds it gone"
    );
    assert_eq!(queue.waiting(), ["a", "b", "c"], "it keeps its place");
    let merging = queue.registry.waiting_for_steward().unwrap().remove(1);
    queue.mark(&["b"], Mode::Soft);
    assert!(
        queue.claim(&merging).is_err(),
        "it is no longer to be merged"
    );
    assert_eq!(queue.entry("b").state, State::Queued);
    queue.mark(&["b"], Mode::Merge);
    assert_eq!(queue.entry("b").mode, Mode::Merge);

    let id = |queue: &Queue, name: &str| queue.entry(name).id;
    let (a, b, c) = (id(&queue, "a"), id(&queue, "b"), id(&queue, "c"));
    queue.registry.move_in_steward_queue(c, Some(a)).unwrap();
    assert_eq!(queue.waiting(), ["c", "a", "b"]);
    queue.registry.move_in_steward_queue(c, None).unwrap();
    assert_eq!(queue.waiting(), ["a", "b", "c"]);

    let running = queue.take();
    let refused = queue.registry.move_in_steward_queue(a, None);
    assert!(refused.is_err());
    assert!(queue.registry.move_in_steward_queue(b, Some(a)).is_err());
    assert!(queue.registry.remove_from_steward_queue(&[a]).is_err());
    let again = queue
        .registry
        .mark_for_steward(&[queue.item("a")], Mode::Merge, None, queue.now);
    assert!(again.is_err());
    assert_eq!(queue.entry("a").mode, Mode::Soft);
    queue.registry.remove_from_steward_queue(&[b, a]).unwrap();
    queue.registry.remove_from_steward_queue(&[b]).unwrap();
    assert_eq!(queue.waiting(), ["c"]);
    assert_eq!(queue.entry("a").state, State::Running, "taken meanwhile");

    // Done, it can be queued again, after what waits.
    placement_finish(&mut queue.registry, running, queue.now + 1);
    queue.mark(&["a"], Mode::Merge);
    assert_eq!(queue.waiting(), ["c", "a"]);
    assert_eq!(queue.registry.steward_queue().unwrap().entries.len(), 2);
    assert_ne!(id(&queue, "a"), a);
}

#[test]
fn an_item_says_which_agent_queued_it_until_someone_changes_its_mode() {
    let mut queue = Queue::new(1);
    let agent = crate::model::TerminalId::new();
    let mark = |queue: &mut Queue, mode, by| {
        let items = [queue.item("a")];
        queue
            .registry
            .mark_for_steward(&items, mode, by, queue.now)
            .unwrap();
        let kept: String = queue
            .registry
            .db
            .query_row("SELECT item FROM automation_steward_queue", [], |row| {
                row.get(0)
            })
            .unwrap();
        // What a daemon that knows of no agents reads.
        assert_eq!(
            serde_json::from_str::<ItemRef>(&kept).unwrap(),
            queue.item("a")
        );
        assert_eq!(
            kept.contains("queued_by"),
            queue.entry("a").queued_by.is_some()
        );
        queue.entry("a").queued_by
    };
    assert_eq!(mark(&mut queue, Mode::Soft, Some(agent)), Some(agent));
    assert_eq!(mark(&mut queue, Mode::Soft, None), Some(agent));
    assert_eq!(mark(&mut queue, Mode::Merge, None), None);
    assert_eq!(mark(&mut queue, Mode::Merge, Some(agent)), None);
    assert_eq!(mark(&mut queue, Mode::Soft, Some(agent)), Some(agent));

    // Its run is the automation's, whoever queued it.
    let id = queue.entry("a").id;
    let claimed = queue.take();
    assert!(claimed.accepted.is_some());
    let entry = queue.entry("a");
    assert_eq!((entry.id, entry.state), (id, State::Running));
    assert_eq!(entry.automation.unwrap().id, queue.automation.id);
    assert_eq!(entry.queued_by, Some(agent));
}

#[test]
fn an_item_whose_run_never_started_waits_again_once_its_automation_is_off() {
    let mut queue = Queue::new(1);
    queue
        .registry
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(0));
    queue.mark(&["a", "b"], Mode::Soft);
    let claim = queue.take();
    assert!(claim.accepted.is_none() && claim.firing.awaits_start());
    assert_eq!(queue.entry("a").state, State::Running);
    queue.enabled(false);
    let retried = queue
        .registry
        .retry_automation_slot(claim.firing.id, queue.now + 1)
        .unwrap();
    assert!(matches!(retried, SlotRetry::Settled));
    let entry = queue.entry("a");
    assert_eq!((entry.state, entry.automation), (State::Queued, None));
    assert!(entry.note.is_some());
    assert_eq!(queue.waiting(), ["a", "b"], "in its place");
    // It is another attempt, so the run that never was can't have it.
    queue.enabled(true);
    assert_eq!(
        queue.entry("a").automation.map(|taker| taker.id),
        Some(queue.automation.id)
    );
    assert!(queue.take().created);
}

#[test]
fn an_item_known_never_to_have_been_sent_waits_again_once_its_automation_is_off() {
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b"], Mode::Soft);
    let accepted = queue.take().accepted.expect("the run is accepted");
    queue.enabled(false);
    assert_eq!(queue.entry("a").state, State::Running);
    let claimed = queue
        .registry
        .claim_agent_dispatch(&accepted, queue.now + 1)
        .unwrap();
    assert!(!claimed);
    let entry = queue.entry("a");
    assert_eq!((entry.state, entry.firing), (State::Queued, None));
    assert!(entry.note.unwrap().contains("before this run started"));
    assert_eq!(queue.waiting(), ["a", "b"], "in its place");
    queue.enabled(true);
    assert!(queue.take().accepted.is_some());
}

#[test]
fn an_item_whose_run_stops_after_its_automation_was_off_says_why() {
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b"], Mode::Soft);
    let claim = queue.take();
    let run = stopped_at_work(&mut queue.registry, &claim);
    queue.enabled(false);
    assert_eq!(queue.entry("a").state, State::Running);
    queue.enabled(true);
    stopped_by_limit(&mut queue.registry, run);
    assert!(!queue.registry.agent_run_is_held(run).unwrap());
    let agent = claim.firing.agent.unwrap();
    queue.let_go(run, agent);
    let entry = queue.entry("a");
    assert_eq!(entry.state, State::Failed);
    let note = entry.note.unwrap();
    assert!(note.contains("paused and resumed"), "{note}");
    assert_eq!(queue.waiting(), ["b"]);
    assert!(queue.take().accepted.is_some(), "the next one starts");
}

#[test]
fn a_finished_item_carries_what_its_agent_said_and_what_ended_with_its_chat() {
    use crate::agent_execution::{ResultSummary, State as RunState, Update};
    let went_on = "It was cut off, and cagents had it go on by itself.";
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b"], Mode::Merge);
    let claim = queue.take();
    let accepted = claim.accepted.expect("the run is accepted");
    let agent = bind_fixture_agent(&mut queue.registry, &accepted.agent);
    let mut revision = accepted.run.revision;
    for update in [
        Update::Started {
            provider_key: "turn".into(),
        },
        Update::Finished {
            state: RunState::Succeeded,
            result: ResultSummary {
                text: "Waiting for the checks before I merge.".into(),
                diagnostic: Some(went_on.into()),
                ..Default::default()
            },
        },
    ] {
        queue.now += 1;
        revision = queue
            .registry
            .update_agent_run(accepted.run.id, revision, update, queue.now)
            .unwrap()
            .revision;
    }
    queue
        .registry
        .reconcile_automation_run(accepted.run.id, queue.now)
        .unwrap();
    // It ended, but its automation holds it until its agent is let go of.
    let ended = queue.registry.stewards().unwrap()[0].holds_ended_ms;
    assert_eq!(ended, Some(queue.now));
    let said = "When its run ended, its agent said: “Waiting for the checks before I merge.”";
    assert_eq!(queue.entry("a").note.as_deref(), Some(said));

    // Nor does it, while its subagents may have its agent say more.
    queue
        .registry
        .automation_awaits_subagents(claim.firing.id, queue.now)
        .unwrap();
    let entry = queue.entry("a");
    assert_eq!((entry.state, entry.note), (State::Running, None));
    queue
        .registry
        .automation_said_last(claim.firing.id, "Merged it.".into(), queue.now)
        .unwrap();
    let said = "When its run ended, its agent said: “Merged it.”";

    queue
        .registry
        .automation_left_running(claim.firing.id, &["gh pr checks".into()], queue.now)
        .unwrap();
    let closed = queue.registry.close_agent(&agent.origin, agent.id).unwrap();
    queue
        .registry
        .finish_automation_release(claim.firing.id, &closed, queue.now)
        .unwrap();
    let entry = queue.entry("a");
    assert_eq!(entry.state, State::Done);
    let stopped = "What its agent had left running in the background stopped with it: ";
    assert_eq!(
        entry.note,
        Some(format!("{stopped}gh pr checks. {said}")),
        "kept once the run is let go of"
    );
    let run = queue.registry.agent_run(accepted.run.id).unwrap();
    assert_eq!(run.result.diagnostic.as_deref(), Some(went_on));
    assert_eq!(queue.registry.stewards().unwrap()[0].holds_ended_ms, None);
}

#[test]
fn a_stopped_item_carries_what_its_agent_said_and_a_failed_one_its_reason() {
    use crate::agent_execution::{ResultSummary, State as RunState, Update};
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b"], Mode::Soft);
    for (state, diagnostic) in [
        (RunState::Cancelled, None),
        (RunState::Failed, Some("The provider refused it")),
    ] {
        let accepted = queue.take().accepted.expect("the run is accepted");
        bind_fixture_agent(&mut queue.registry, &accepted.agent);
        let mut revision = accepted.run.revision;
        for update in [
            Update::Started {
                provider_key: "turn".into(),
            },
            Update::Finished {
                state,
                result: ResultSummary {
                    text: "Couldn't push: permission denied.".into(),
                    diagnostic: diagnostic.map(Into::into),
                    ..Default::default()
                },
            },
        ] {
            queue.now += 1;
            revision = queue
                .registry
                .update_agent_run(accepted.run.id, revision, update, queue.now)
                .unwrap()
                .revision;
        }
        queue
            .registry
            .reconcile_automation_run(accepted.run.id, queue.now)
            .unwrap();
    }
    let ended = |name| {
        let entry = queue.entry(name);
        (entry.state, entry.note.unwrap())
    };
    let said = "Its run was stopped. When its run ended, its agent said: \
                    “Couldn't push: permission denied.”";
    assert_eq!(ended("a"), (State::Failed, said.to_owned()));
    assert_eq!(
        ended("b"),
        (State::Failed, "The provider refused it".to_owned())
    );
}

#[test]
fn only_items_a_run_has_or_had_lately_are_looked_up_for_a_pull_request() {
    const MINUTE: u64 = 60 * 1000;
    const DAY: u64 = 24 * 60 * MINUTE;
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b"], Mode::Soft);
    let claim = queue.take();
    let id = queue.entry("a").id;
    let to_note = |queue: &Queue, now| {
        let items = queue.registry.steward_items_to_note(now).unwrap();
        items.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
    };
    assert_eq!(
        to_note(&queue, queue.now + 2 * DAY),
        [id],
        "not one that waits"
    );
    placement_finish(&mut queue.registry, claim, queue.now + 1);
    let finished = queue.entry("a").finished_at_unix_ms.unwrap();
    assert_eq!(to_note(&queue, finished + DAY), [id]);
    assert!(to_note(&queue, finished + DAY + 1).is_empty());
}

/// The run merged its own. Another opened from the branch that day is other
/// work, and the item would say that it hasn't merged.
#[test]
fn a_pull_request_opened_long_after_the_run_does_not_replace_the_runs_own() {
    const MINUTE: u64 = 60 * 1000;
    let mut queue = Queue::new(1);
    let [own, soon, later] =
        [7, 8, 9].map(|number| format!("https://github.com/o/r/pull/{number}"));
    queue.mark(&["a"], Mode::Merge);
    let claim = queue.take();
    let look = |queue: &mut Queue, now, address: &str| {
        for (id, _) in queue.registry.steward_items_to_note(now).unwrap() {
            queue.registry.steward_item_opened(id, address).unwrap();
        }
        queue.entry("a").item.pull_request
    };
    let now = queue.now;
    assert_eq!(look(&mut queue, now, &own), Some(own));
    placement_finish(&mut queue.registry, claim, now + 1);
    let finished = queue.entry("a").finished_at_unix_ms.unwrap();
    assert_eq!(
        look(&mut queue, finished + 15 * MINUTE, &soon),
        Some(soon.clone()),
        "GitHub may be read that long after"
    );
    assert_eq!(
        look(&mut queue, finished + 15 * MINUTE + 1, &later),
        Some(soon)
    );
}

/// A later release can mark an item in a way this one has no word for. It
/// isn't marked beside that, and what is known to be other work is.
#[test]
fn an_item_that_cannot_be_read_is_not_marked_twice() {
    let mut queue = Queue::new(1);
    queue.mark(&["a"], Mode::Soft);
    let change = |queue: &Queue, change: &str| {
        assert_eq!(queue.registry.db.execute(change, []).unwrap(), 1);
    };
    change(&queue, "UPDATE automation_steward_queue SET mode = 'later'");
    let items = [queue.item("a")];
    let again = queue
        .registry
        .mark_for_steward(&items, Mode::Soft, None, queue.now);
    assert!(again.is_err());
    queue.mark(&["b"], Mode::Soft);
    assert_eq!(queue.waiting(), ["b"]);
    change(
        &queue,
        "UPDATE automation_steward_queue SET item = '{}' WHERE mode = 'later'",
    );
    let items = [queue.item("c")];
    let unknown = queue
        .registry
        .mark_for_steward(&items, Mode::Soft, None, queue.now);
    assert!(unknown.is_err(), "it may be of that item");
}

#[test]
fn an_item_marked_by_its_branch_is_found_by_the_pull_request_opened_from_it() {
    let mut queue = Queue::new(1);
    let [first, second, third] =
        [7, 8, 9].map(|number| format!("https://github.com/o/r/pull/{number}"));
    queue.mark(&["a"], Mode::Soft);
    let marked = ItemRef {
        pull_request: Some(third.clone()),
        ..queue.item("b")
    };
    queue
        .registry
        .mark_for_steward(&[marked], Mode::Soft, None, queue.now)
        .unwrap();
    let ids: Vec<_> = {
        let entries = queue.registry.steward_queue().unwrap().entries;
        entries.iter().map(|entry| entry.id).collect()
    };
    let known = |queue: &Queue| -> Vec<_> {
        let entries = queue.registry.steward_queue().unwrap().entries;
        let known = |entry: Entry| entry.item.pull_request;
        entries.into_iter().map(known).collect()
    };
    for address in [&first, &second] {
        queue.registry.steward_item_opened(ids[0], address).unwrap();
        let expected = [Some(address.clone()), Some(third.clone())];
        assert_eq!(known(&queue), expected, "the newer one takes its place");
    }
    queue.registry.steward_item_opened(ids[1], &first).unwrap();
    queue.registry.steward_item_opened(ids[0], &third).unwrap();
    assert_eq!(
        known(&queue),
        [Some(second), Some(third)],
        "what the person marked stays, and stays one item"
    );
}

/// One run asks the person while the next is under way: the list says so,
/// and a refused start of a third still tells them that all of it stopped.
#[test]
fn another_run_under_way_hides_neither_a_question_nor_a_stop() {
    use crate::agent_execution::Update;
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b", "c"], Mode::Soft);
    for updates in [2, 1] {
        let accepted = queue.take().accepted.expect("the run is accepted");
        bind_fixture_agent(&mut queue.registry, &accepted.agent);
        let started = Update::Started {
            provider_key: "turn".into(),
        };
        let mut revision = accepted.run.revision;
        for update in [started, Update::Waiting].into_iter().take(updates) {
            queue.now += 1;
            revision = queue
                .registry
                .update_agent_run(accepted.run.id, revision, update, queue.now)
                .unwrap()
                .revision;
        }
        queue
            .registry
            .reconcile_automation_run(accepted.run.id, queue.now)
            .unwrap();
    }
    let listed = |queue: &Queue| queue.registry.automations(None, 10).unwrap().remove(0);
    assert_eq!(queue.entry("b").state, State::Running);
    assert_eq!(listed(&queue).last_state, Some(FiringState::Waiting));

    queue
        .registry
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(0));
    let third = queue.take();
    assert!(third.accepted.is_none());
    queue
        .registry
        .fail_automation_start(
            third.firing.id,
            "Refused".into(),
            queue.now + 1,
            Some(crate::automations::StartProblem::Folder),
        )
        .unwrap();
    assert!(!listed(&queue).enabled);
    assert_eq!(listed(&queue).last_state, Some(FiringState::Waiting));
    let notices = queue.registry.pending_automation_notifications(10).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event().firing, Some(third.firing.id));
}

#[test]
fn an_item_whose_worktree_is_gone_fails_and_the_queue_goes_on() {
    let mut queue = Queue::new(1);
    queue.mark(&["a", "b"], Mode::Soft);
    let elsewhere = queue.checkout.linked.with_extension("moved");
    std::fs::rename(&queue.checkout.linked, &elsewhere).unwrap();
    assert!(queue.take().accepted.is_none());
    let entry = queue.entry("a");
    assert_eq!(entry.state, State::Failed);
    assert!(entry.note.is_some());
    std::fs::rename(&elsewhere, &queue.checkout.linked).unwrap();
    assert!(queue.registry.stewards().unwrap()[0].has_room);
    assert!(queue.take().accepted.is_some());
}

#[test]
fn an_item_of_another_project_without_a_worktree_is_worked_on_in_that_project() {
    let mut queue = Queue::new(2);
    let other = crate::workspace_model::CheckoutFixture::new();
    let open = |queue: &mut Queue| {
        let opening = ModelEdit::OpenProject {
            repository: other.repository.clone(),
            name: "Other".into(),
            kind: ProjectKind::Git,
        };
        queue.registry.apply(&opening).unwrap();
    };
    queue.mark(&["a"], Mode::Soft);
    let next = queue.registry.waiting_for_steward().unwrap().remove(0);
    let mut work = queue.work(&next);
    work.project = other.repository.clone();
    work.root = Some(other.main.clone());
    work.worktree = None;

    // Its project isn't open: nothing runs, and it keeps its place.
    assert!(queue.claim_as(&next, &work).unwrap().accepted.is_none());
    let entry = queue.entry("a");
    assert_eq!(entry.state, State::Queued);
    assert_eq!(
        entry.note.as_deref(),
        Some(crate::host::model::steward_queue::PROJECT_CLOSED)
    );
    assert!(queue.registry.steward_folders().unwrap().is_empty());

    open(&mut queue);
    let next = queue.registry.waiting_for_steward().unwrap().remove(0);
    let claim = queue.claim_as(&next, &work).unwrap();
    let target = &claim.accepted.as_ref().unwrap().agent.spec.target;
    assert_eq!(target.directory, other.main);
    assert_eq!(target.repository, other.repository);
    assert_eq!(
        queue.registry.steward_folders().unwrap(),
        std::slice::from_ref(&other.main)
    );
    placement_finish(&mut queue.registry, claim, queue.now + 1);
    assert!(queue.registry.steward_folders().unwrap().is_empty());
}

#[test]
fn letting_go_of_one_run_leaves_the_block_of_another() {
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b", "c"], Mode::Soft);
    let runs: Vec<_> = [queue.take(), queue.take()]
        .into_iter()
        .map(|claim| claim.accepted.unwrap())
        .collect();
    queue.restart();
    for run in &runs {
        queue.cut(run.run.id);
    }
    let blocked = |queue: &Queue| {
        let automation = queue.registry.automation(queue.automation.id).unwrap();
        automation.blocked.is_some()
    };
    let stuck = queue
        .registry
        .reconcile_automation_run(runs[1].run.id, queue.now)
        .unwrap()
        .unwrap();
    queue
        .registry
        .block_automation_release(stuck.id, "It can't be closed".into(), queue.now)
        .unwrap();
    // What waits names it, and is told what keeps it from its turn.
    let stewards = queue.registry.stewards().unwrap();
    assert!(stewards[0].blocked && !stewards[0].has_room);
    assert!(queue.entry("c").automation.is_some());
    queue.let_go(runs[0].run.id, runs[0].agent.id);
    assert!(blocked(&queue), "the other is still stuck");
    queue.let_go(runs[1].run.id, runs[1].agent.id);
    assert!(!blocked(&queue));
}

#[test]
fn an_item_says_what_it_waits_for_until_its_run_starts() {
    let mut queue = Queue::new(1);
    queue.mark(&["a"], Mode::Soft);
    let attempt = queue.registry.waiting_for_steward().unwrap()[0].attempt;
    queue
        .registry
        .steward_item_says(attempt, Some("Waits"))
        .unwrap();
    assert_eq!(queue.entry("a").note.as_deref(), Some("Waits"));
    queue
        .registry
        .steward_items_unsay(None, &["Something else"])
        .unwrap();
    assert_eq!(queue.entry("a").note.as_deref(), Some("Waits"));
    queue
        .registry
        .steward_items_unsay(Some(Uuid::new_v4()), &["Waits"])
        .unwrap();
    assert_eq!(queue.entry("a").note.as_deref(), Some("Waits"));
    queue
        .registry
        .steward_items_unsay(Some(attempt), &["Something else", "Waits"])
        .unwrap();
    assert_eq!(queue.entry("a").note, None);
    queue
        .registry
        .steward_item_says(attempt, Some("Waits"))
        .unwrap();
    queue.take();
    assert_eq!(queue.entry("a").note, None);
    queue
        .registry
        .steward_item_says(attempt, Some("Waits"))
        .unwrap();
    assert_eq!(queue.entry("a").note, None);
}

#[test]
fn an_older_daemon_reads_the_queues_automation_as_removed_and_its_runs_as_manual() {
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b", "c"], Mode::Soft);
    let (first, _) = (queue.take(), queue.take());
    let crate::automations::Trigger::StewardQueue { attempt, .. } = first.firing.trigger else {
        panic!("the queue started it");
    };
    let path = queue.directory.path().join("model.sqlite3");
    let id = queue.automation.id;
    drop(queue.registry);
    let older = super::super::super::STEWARD_QUEUE_SCHEMA - 1;
    assert_eq!(
        Registry::downgrade_at(&path, older).unwrap(),
        Some(super::super::super::SCHEMA_VERSION)
    );
    let db = super::super::super::schema::open_readonly(&path).unwrap();
    let json = |sql: &str, id: Uuid| -> serde_json::Value {
        let record: String = db
            .query_row(sql, [id.to_string()], |row| row.get(0))
            .unwrap();
        serde_json::from_str(&record).unwrap()
    };
    let removed = json("SELECT record FROM automations WHERE id=?1", id);
    assert_eq!(removed["enabled"], false);
    assert_eq!(removed["active_firing"], serde_json::Value::Null);
    assert!(removed.get("also_active").is_none());
    assert!(removed["definition"]["schedule"].is_object());
    assert!(removed["definition"].get("steward_queue").is_none());
    let deleted: Option<i64> = db
        .query_row(
            "SELECT deleted_ms FROM automations WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(deleted.is_some());
    let summary = json("SELECT summary FROM automations WHERE id=?1", id);
    assert!(summary.get("event").is_none());
    let firing = json(
        "SELECT record FROM automation_firings WHERE id=?1",
        first.firing.id,
    );
    assert_eq!(firing["trigger"]["manual"]["request"], attempt.to_string());
    let table: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='automation_steward_queue')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!table);
    drop(db);
    assert!(
        Registry::at(&path)
            .unwrap()
            .steward_queue()
            .unwrap()
            .entries
            .is_empty()
    );
}

/// An older daemon doesn't know the PR merger, which is added again after an
/// upgrade.
#[test]
fn going_back_a_release_forgets_the_built_in_that_takes_the_queue() {
    use crate::automations::builtin::{self, PR_MERGER};
    let mut queue = Queue::new(1);
    let target = queue.automation.definition.agent.target.clone();
    let merger = queue
        .registry
        .add_builtin(
            Uuid::new_v4(),
            builtin::default(PR_MERGER, target).unwrap(),
            test_identity(),
            Default::default(),
            150,
        )
        .unwrap();
    // The one of the person's own, which was there first, takes the queue.
    let registry = &mut queue.registry;
    registry
        .set_event_automation_enabled(merger.id, merger.revision, true, true, 160)
        .unwrap();
    let stewards = registry.stewards().unwrap();
    assert_eq!(stewards.len(), 2);
    let project = &queue.automation.definition.agent.target.repository;
    let taker = crate::host::model::steward_queue::taker(&stewards, project).unwrap();
    assert_eq!(taker.id, queue.automation.id);

    let path = queue.directory.path().join("model.sqlite3");
    drop(queue.registry);
    Registry::downgrade_at(&path, super::super::super::STEWARD_QUEUE_SCHEMA - 1).unwrap();
    let db = super::super::super::schema::open_readonly(&path).unwrap();
    let (builtin, record, summary): (Option<String>, String, String) = db
        .query_row(
            "SELECT builtin, record, summary FROM automations WHERE id=?1",
            [merger.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(builtin, None);
    assert!(!record.contains(PR_MERGER) && !summary.contains(PR_MERGER));
    drop(db);
    let registry = Registry::at(&path).unwrap();
    assert!(!registry.builtin_added(PR_MERGER).unwrap());
}

/// A run the queue started that was never sent would read, on an older
/// daemon, as one whose prompt may have had effects.
#[test]
fn going_back_a_release_settles_the_queues_runs_that_were_never_sent() {
    let mut queue = Queue::new(2);
    queue.mark(&["a", "b"], Mode::Soft);
    let held = [queue.take(), queue.take()];
    let automation = queue.registry.automation(queue.automation.id).unwrap();
    assert_eq!(automation.held().count(), 2);
    let path = queue.directory.path().join("model.sqlite3");
    drop(queue.registry);
    Registry::downgrade_at(&path, 65).unwrap();
    let db = super::super::super::schema::open_readonly(&path).unwrap();
    for claimed in held {
        let run = claimed.accepted.as_ref().expect("a run").run.id;
        let record: String = db
            .query_row(
                "SELECT record FROM agent_runs WHERE id=?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let run: crate::agent_execution::Run = decode(&record).unwrap();
        assert_eq!(run.state, crate::agent_execution::State::Failed);
        let said = run.result.diagnostic.unwrap();
        assert!(said.contains("hadn't started"), "{said}");
        let record: String = db
            .query_row(
                "SELECT record FROM automation_firings WHERE id=?1",
                [claimed.firing.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let firing: Firing = decode(&record).unwrap();
        assert_eq!(firing.state, FiringState::Failed);
        assert_eq!(firing.diagnostic, Some(said));
    }
}

/// Its items run side by side; a run that anything else starts takes its turn
/// with them, and they with it.
#[test]
fn a_bot_works_on_the_queue_beside_its_other_triggers() {
    use crate::automations::{SkipReason, Trigger, When};
    let mut queue = Queue::new(2);
    let saved = queue.registry.automation(queue.automation.id).unwrap();
    let mut definition = saved.definition;
    definition
        .add_trigger(When::External { label: None })
        .unwrap();
    let steward = definition.when.clone();
    // The queue goes second, and is the trigger it was.
    definition
        .edit_trigger(
            1,
            When::External {
                label: Some("CI".into()),
            },
        )
        .unwrap();
    definition.edit_trigger(2, steward).unwrap();
    let edited = queue
        .registry
        .edit_automation(saved.id, saved.revision, definition, 150, test_identity())
        .unwrap();
    queue
        .registry
        .set_event_automation_enabled(saved.id, edited.revision, true, true, 160)
        .unwrap();
    let by_hand = |queue: &mut Queue| {
        queue.now += 1;
        let current = queue.registry.automation(saved.id).unwrap();
        let trigger = Trigger::Manual {
            request: Uuid::new_v4(),
        };
        let started = super::Started {
            trigger,
            by: Some(2),
        };
        queue
            .registry
            .claim_automation(
                saved.id,
                current.execution_revision,
                None,
                started,
                None,
                true,
                None,
                queue.now,
            )
            .unwrap()
    };

    queue.mark(&["a", "b", "c"], Mode::Merge);
    let first = queue.take();
    let second = queue.take();
    assert_eq!(first.firing.trigger_id, Some(1));
    assert_eq!(second.firing.trigger_id, Some(1));
    assert_eq!(queue.registry.stewards().unwrap()[0].trigger, 1);
    assert_eq!(by_hand(&mut queue).firing.skip, Some(SkipReason::Overlap));
    placement_finish(&mut queue.registry, first, queue.now + 1);
    placement_finish(&mut queue.registry, second, queue.now + 2);
    queue.now += 100;

    let other = by_hand(&mut queue);
    assert_eq!(other.firing.trigger_id, Some(2));
    assert!(other.accepted.is_some());
    assert!(!queue.registry.stewards().unwrap()[0].has_room);
    let next = queue.registry.waiting_for_steward().unwrap().remove(0);
    assert!(queue.claim(&next).is_err());
    placement_finish(&mut queue.registry, other, queue.now + 1);
    queue.now += 100;
    assert!(queue.registry.stewards().unwrap()[0].has_room);
    queue.take();
}
