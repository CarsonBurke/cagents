//! What becomes of the prompts an agent was given during a turn.
use super::super::tests::{fixture, follow_up, message_run, source};
use super::super::{Retained, UpdateSuspension};
use super::*;
use crate::agent_execution::{Accepted, Update, taken_into_key};

/// An agent in the turn of a run, with a prompt and then a message waiting.
struct Busy {
    registry: Registry,
    _directory: tempfile::TempDir,
    source: HostedSession,
    head: Accepted,
    prompt: Accepted,
    message: Accepted,
}

impl Busy {
    fn new() -> Self {
        let (mut registry, directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 1).unwrap();
        let mut source = source();
        let HostedSession::Chat(chat) = &mut source else {
            unreachable!()
        };
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        registry
            .bind_agent(head.agent.id, None, source.clone())
            .unwrap();
        registry.register_agent_authority(&source).unwrap();
        let provider_key = "turn".into();
        let started = Update::Started { provider_key };
        registry
            .update_agent_run(head.run.id, head.run.revision, started, 2)
            .unwrap();
        let request = follow_up(head.agent.id, "first");
        let prompt = registry.submit_agent(&Origin::User, &request, 3).unwrap();
        let (_, message) = message_run(&mut registry, &head.agent, &source, 4);
        Self {
            registry,
            _directory: directory,
            source,
            head,
            prompt,
            message,
        }
    }

    /// One whose waiting prompts were handed over, with no answer yet.
    fn steered() -> Self {
        let mut busy = Self::new();
        assert!(busy.claim());
        busy
    }

    /// One whose provider took them into the turn.
    fn taken() -> Self {
        let mut busy = Self::steered();
        for run in busy.waiting() {
            busy.take(run);
        }
        busy
    }

    fn waiting(&self) -> [RunId; 2] {
        [self.prompt.run.id, self.message.run.id]
    }

    fn steerable(&self) -> Vec<RunId> {
        let runs = self.registry.steerable_runs(self.head.agent.id).unwrap();
        runs.iter().map(|waiting| waiting.run.id).collect()
    }

    fn claim(&mut self) -> bool {
        let agent = self.registry.agent(self.head.agent.id).unwrap();
        let runs = self.waiting().map(|run| self.run(run));
        self.registry.claim_steer(&agent, &runs, 5).unwrap()
    }

    fn take(&mut self, run: RunId) {
        let provider_key = taken_into_key(self.head.run.id);
        self.report(run, Update::Started { provider_key }, 6);
    }

    fn run(&self, run: RunId) -> Run {
        self.registry.agent_run(run).unwrap()
    }

    fn report(&mut self, run: RunId, update: Update, now_ms: u64) {
        let revision = self.run(run).revision;
        self.registry
            .report_agent_run(run, revision, update, now_ms)
            .unwrap();
    }

    fn finish(&mut self, state: State, result: ResultSummary) {
        self.report(self.head.run.id, Update::Finished { state, result }, 8);
    }

    fn ask_to_stop(&mut self) {
        let chat = self.source.id();
        self.registry.ask_agent_to_stop(chat, true).unwrap();
    }

    /// A daemon starts that adopted the agent's helper, which has `runs`.
    fn adopted_with(&mut self, runs: &[RunId]) {
        let runs = runs.iter().map(|run| (*run, self.source.clone()));
        let retained = Retained {
            runs: runs.collect(),
            actors: vec![self.source.clone()],
            steering: vec![self.source.clone()],
        };
        self.registry
            .interrupt_unproven_agent_runs_except(9, &retained)
            .unwrap();
    }

    fn assert_waiting(&self) {
        for run in self.waiting() {
            assert_eq!(self.run(run).state, State::Accepted);
            assert!(self.registry.agent_run_is_queued(run).unwrap());
        }
    }
}

fn answer() -> ResultSummary {
    ResultSummary {
        text: "The whole answer".into(),
        ..Default::default()
    }
}

#[test]
fn what_waits_goes_together_and_is_claimed_once() {
    let mut busy = Busy::new();
    assert_eq!(busy.steerable(), busy.waiting());
    let agents = busy.registry.agents_with_waiting_runs().unwrap();
    assert_eq!(agents.len(), 1);
    assert!(busy.claim());
    assert!(!busy.claim(), "nothing sends them again");
    assert!(busy.steerable().is_empty());
    assert!(busy.registry.agents_with_waiting_runs().unwrap().is_empty());
    assert!(busy.registry.queued_agent_runs().unwrap().is_empty());
}

/// The claim is for all of them or none, so none goes ahead of an older one.
#[test]
fn a_claim_leaves_them_all_where_one_has_ended() {
    let mut busy = Busy::new();
    let agent = busy.registry.agent(busy.head.agent.id).unwrap();
    let runs = busy.waiting().map(|run| busy.run(run));
    let withdrawn = BTreeSet::from([runs[1].id]);
    let update = Update::Finished {
        state: State::Cancelled,
        result: ResultSummary::default(),
    };
    busy.registry
        .update_agent_run(runs[1].id, runs[1].revision, update, 5)
        .unwrap();
    assert!(!busy.registry.claim_steer(&agent, &runs, 6).unwrap());
    assert!(busy.registry.agent_run_is_queued(runs[0].id).unwrap());
    let ended = busy
        .registry
        .release_steer(&[runs[0].id], &withdrawn, "withdrawn", 7);
    assert!(!ended.unwrap());
}

/// The answer and what it cost are the turn's, told of once.
#[test]
fn a_taken_prompt_ends_with_the_turn_and_points_at_its_answer() {
    for state in [State::Succeeded, State::Failed, State::Interrupted] {
        let mut busy = Busy::taken();
        let head = busy.head.run.id;
        for run in busy.waiting() {
            assert_eq!(busy.run(run).state, State::Running);
            // What its own report says of it is the turn's to say.
            let result = answer();
            busy.report(run, Update::Finished { state, result }, 7);
            assert_eq!(busy.run(run).state, State::Running);
        }
        let agent = busy.head.agent.id;
        assert_eq!(busy.registry.latest_agent_run(agent).unwrap().id, head);
        busy.finish(state, answer());
        for run in busy.waiting().map(|run| busy.run(run)) {
            assert_eq!(run.state, state);
            assert_eq!(run.finished_ms, Some(8));
            assert_eq!(run.taken_into(), Some(head));
            assert!(run.result.text.is_empty());
            assert_eq!(run.result.usage, Default::default());
            let says = run.result.diagnostic.unwrap();
            assert!(says.contains(&head.to_string()), "{says}");
        }
        assert_eq!(busy.run(head).result.text, "The whole answer");
        assert_eq!(busy.registry.standing_agent_run(agent).unwrap().id, head);
        assert!(
            busy.registry
                .unfinished_agent_runs(agent)
                .unwrap()
                .is_empty()
        );
    }
}

/// The provider can say that it took a prompt as late as after the turn.
#[test]
fn a_prompt_taken_as_the_turn_ends_ends_as_it_did() {
    let mut busy = Busy::steered();
    busy.finish(State::Succeeded, answer());
    let run = busy.prompt.run.id;
    assert_eq!(busy.run(run).state, State::Accepted);
    busy.take(run);
    assert_eq!(busy.run(run).state, State::Succeeded);
}

/// The turn that ends before its provider takes the prompts leaves them to
/// start the next one, in their order and once.
#[test]
fn prompts_the_turn_did_not_take_wait_again_and_go_once() {
    let mut busy = Busy::steered();
    busy.finish(State::Succeeded, answer());
    let runs = busy.waiting();
    assert!(busy.registry.queued_agent_runs().unwrap().is_empty());
    let ended = busy
        .registry
        .release_steer(&runs, &BTreeSet::new(), "withdrawn", 9);
    assert!(!ended.unwrap());
    busy.assert_waiting();
    let next = busy.registry.queued_agent_runs().unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].run.id, runs[0]);
    assert!(busy.registry.claim_agent_dispatch(&next[0], 10).unwrap());
    assert!(!busy.registry.claim_agent_dispatch(&next[0], 10).unwrap());
}

/// One its owner withdrew while its provider had yet to answer ends unsent
/// once that refuses it. A message is not its owner's to withdraw.
#[test]
fn a_withdrawn_prompt_the_provider_refused_ends_unsent() {
    let mut busy = Busy::steered();
    let withdrawn = BTreeSet::from([busy.prompt.run.id]);
    let ended = busy
        .registry
        .release_steer(&busy.waiting(), &withdrawn, "withdrawn", 7);
    assert!(ended.unwrap());
    let prompt = busy.run(busy.prompt.run.id);
    assert_eq!(prompt.state, State::Cancelled);
    assert_eq!(prompt.result.diagnostic.as_deref(), Some("withdrawn"));
    assert_eq!(busy.steerable(), [busy.message.run.id]);
}

/// The daemon was lost between giving the provider the prompts and hearing
/// its answer. The helper kept its record of what the provider has, so what is
/// on it was given, and isn't given again.
#[test]
fn a_daemon_lost_before_the_answer_asks_the_helper_what_became_of_them() {
    let mut busy = Busy::steered();
    let [prompt, message] = busy.waiting();
    let head = busy.head.run.id;
    busy.adopted_with(&[head, prompt]);
    // The helper took one, whose answer it still has to report, and no other.
    assert_eq!(busy.run(prompt).state, State::Accepted);
    assert!(!busy.registry.agent_run_is_queued(prompt).unwrap());
    assert!(busy.registry.agent_run_is_queued(message).unwrap());
    let unanswered = busy.registry.unanswered_runs().unwrap();
    assert_eq!(unanswered.len(), 1);
    assert_eq!(unanswered[0].0, prompt);
    // It says that the provider took it, and nothing is left to ask.
    busy.take(prompt);
    assert!(busy.registry.unanswered_runs().unwrap().is_empty());
    busy.finish(State::Succeeded, answer());
    assert_eq!(busy.run(prompt).state, State::Succeeded);
}

/// Or the provider refused it, which nobody was there to hear: it no longer
/// is on the helper's record, and waits again.
#[test]
fn a_prompt_refused_with_no_daemon_to_hear_it_waits_again() {
    let mut busy = Busy::steered();
    let runs = busy.waiting();
    busy.adopted_with(&[busy.head.run.id, runs[0], runs[1]]);
    assert_eq!(busy.registry.unanswered_runs().unwrap().len(), 2);
    for run in runs {
        assert!(busy.registry.release_unanswered(run).unwrap());
    }
    busy.assert_waiting();
    assert!(busy.registry.unanswered_runs().unwrap().is_empty());
}

/// With the helper gone too, the turn goes on in another process, which the
/// prompts nobody took wait for.
#[test]
fn prompts_lost_with_their_provider_wait_for_the_turn_to_go_on() {
    let mut busy = Busy::steered();
    busy.registry.interrupt_unproven_agent_runs(9).unwrap();
    let head = busy.head.run.id;
    assert!(busy.registry.agent_run_was_cut_off(head).unwrap());
    busy.assert_waiting();
    for run in busy.waiting() {
        assert_eq!(busy.registry.run_ahead_of(run).unwrap(), Some(head));
    }
}

/// The conversation can have some of them, which the provider took in with no
/// daemon there to hear it. Those go on with the turn and only the rest are
/// sent.
#[test]
fn prompts_the_conversation_has_go_on_with_the_turn_that_was_cut_off() {
    let mut busy = Busy::steered();
    busy.registry.interrupt_unproven_agent_runs(9).unwrap();
    let head = busy.head.run.id;
    let [prompt, message] = busy.waiting();
    assert!(busy.registry.keep_taken(head, &[prompt], 10).unwrap());
    assert!(!busy.registry.keep_taken(head, &[prompt], 10).unwrap());
    assert_eq!(busy.run(prompt).taken_into(), Some(head));
    assert_eq!(busy.registry.run_ahead_of(message).unwrap(), Some(head));
    // What a daemon that is lost now leaves is the same.
    busy.registry.interrupt_unproven_agent_runs(11).unwrap();
    assert_eq!(busy.run(prompt).taken_into(), Some(head));
    assert!(busy.registry.agent_run_is_queued(message).unwrap());
    let provider_key = "goes on".into();
    let next = busy.registry.queued_agent_runs().unwrap();
    assert_eq!(next[0].run.id, head);
    assert!(busy.registry.claim_agent_dispatch(&next[0], 12).unwrap());
    busy.report(head, Update::Started { provider_key }, 13);
    busy.finish(State::Succeeded, answer());
    assert_eq!(busy.run(prompt).state, State::Succeeded);
    assert_eq!(
        busy.registry.queued_agent_runs().unwrap()[0].run.id,
        message
    );
}

/// Where the turn doesn't go on, nobody can say whether the provider had them.
/// They end, never sent again, and only the turn's own run is left to
/// acknowledge.
#[test]
fn prompts_lost_with_a_turn_that_ends_end_and_hold_up_nothing_more() {
    let mut busy = Busy::steered();
    busy.ask_to_stop();
    busy.registry.interrupt_unproven_agent_runs(9).unwrap();
    let head = busy.head.run.id;
    assert_eq!(busy.run(head).state, State::Interrupted);
    for run in busy.waiting() {
        assert_eq!(busy.run(run).state, State::Cancelled);
    }
    assert!(busy.registry.queued_agent_runs().unwrap().is_empty());
    let agent = busy.head.agent.id;
    assert_eq!(busy.registry.standing_agent_run(agent).unwrap().id, head);
}

/// Prompts the provider took are lost with the turn they went into.
#[test]
fn taken_prompts_end_with_a_turn_that_was_lost() {
    let mut busy = Busy::taken();
    busy.ask_to_stop();
    busy.registry.interrupt_unproven_agent_runs(9).unwrap();
    for run in busy.waiting() {
        assert_eq!(busy.run(run).state, State::Interrupted);
        assert_eq!(busy.run(run).taken_into(), Some(busy.head.run.id));
    }
    // One acknowledgement is enough for all of them.
    let agent = busy.head.agent.id;
    let standing = busy.registry.standing_agent_run(agent).unwrap();
    assert_eq!(standing.id, busy.head.run.id);
}

/// An update stops the turn, which goes on afterwards with what it took in.
#[test]
fn a_turn_that_goes_on_after_an_update_keeps_what_it_took_in() {
    let mut busy = Busy::steered();
    let [prompt, message] = busy.waiting();
    busy.take(prompt);
    let head = busy.head.run.id;
    let marked = [head, prompt].map(|run| (run, UpdateSuspension::Stopped));
    let marked = busy.registry.mark_update_carried_runs(&marked, 7).unwrap();
    assert_eq!(marked, [head], "the taken one follows");
    assert!(busy.registry.stop_agent_process(&busy.source, 8).unwrap());
    assert_eq!(busy.run(head).state, State::Accepted);
    assert_eq!(busy.run(prompt).state, State::Running);
    assert_eq!(busy.run(prompt).taken_into(), Some(head));
    // The one its provider never answered goes behind the turn.
    assert!(busy.registry.agent_run_is_queued(message).unwrap());
    assert_eq!(busy.registry.run_ahead_of(message).unwrap(), Some(head));
}

/// A stop ends the turn, and with it what it took in.
#[test]
fn a_stopped_process_ends_what_its_turn_took_in() {
    let mut busy = Busy::taken();
    assert!(busy.registry.stop_agent_process(&busy.source, 8).unwrap());
    for run in busy.waiting() {
        assert_eq!(busy.run(run).state, State::Cancelled);
        assert_eq!(busy.run(run).taken_into(), Some(busy.head.run.id));
    }
}

#[test]
fn a_turn_asked_to_stop_takes_nothing_more() {
    let mut busy = Busy::new();
    busy.ask_to_stop();
    assert!(busy.steerable().is_empty());
}

/// A run stopped at a usage limit is in no turn, so neither it nor what waits
/// behind it goes into one, such as a turn the person starts meanwhile: also
/// not once it is told how to go on.
#[test]
fn a_run_that_waits_for_its_account_goes_into_no_turn_nor_does_what_is_behind_it() {
    let mut busy = Busy::new();
    let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
    let limited = ResultSummary {
        diagnostic: Some(limit.into()),
        ..Default::default()
    };
    busy.finish(State::Failed, limited);
    let head = busy.head.run.id;
    assert!(busy.registry.agent_run_is_held(head).unwrap());
    assert!(busy.steerable().is_empty());
    let chat = busy.source.id();
    assert!(
        busy.registry
            .carry_on_held_run(head, chat, "Go on")
            .unwrap()
    );
    assert!(busy.steerable().is_empty());
    busy.assert_waiting();
}

/// Its scheduler starts an automation's run, or tries it again: one that waits
/// for that goes into no turn of its agent's.
#[test]
fn a_waiting_run_of_an_automation_goes_into_no_turn() {
    let mut busy = Busy::new();
    let agent = busy.head.agent.id;
    let origin = Origin::Automation {
        id: uuid::Uuid::from_u128(1),
    };
    busy.registry
        .db
        .execute(
            "UPDATE agents SET origin = ?2, record = json_set(record, '$.origin', json(?2))
             WHERE id = ?1",
            params![agent.to_string(), serde_json::to_string(&origin).unwrap()],
        )
        .unwrap();
    assert!(busy.registry.agents_with_waiting_runs().unwrap().is_empty());
    assert!(!busy.claim());
    busy.assert_waiting();
}
