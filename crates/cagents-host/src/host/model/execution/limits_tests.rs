//! What becomes of a run a usage limit stopped.
use super::super::{
    UpdateSuspension,
    tests::{agent_in_a_turn, assert_carries_on, fixture, follow_up, message_run, message_state},
};
use super::*;
use crate::agent_execution::{Accepted, Destination, Submit};

const LIMIT: &str = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";

fn limited() -> ResultSummary {
    ResultSummary {
        text: "partial".into(),
        diagnostic: Some(LIMIT.into()),
        ..Default::default()
    }
}

/// An agent whose provider reports, at `now_ms`, that a usage limit stopped
/// its turn, with another prompt queued behind.
fn stopped_at_limit(registry: &mut Registry, spawn: &Submit, now_ms: u64) -> (Accepted, RunId) {
    let (head, _source) = agent_in_a_turn(registry, spawn);
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
        .unwrap();
    report(registry, head.run.id, State::Failed, limited(), now_ms);
    (head, queued.run.id)
}

fn report(registry: &mut Registry, run: RunId, state: State, result: ResultSummary, now_ms: u64) {
    let revision = registry.agent_run(run).unwrap().revision;
    registry
        .report_agent_run(run, revision, Update::Finished { state, result }, now_ms)
        .unwrap();
}

/// A run a usage limit stopped was sent before the follow-up that interrupts,
/// so it goes on in its place; only what waits unsent behind it moves.
#[test]
fn an_interrupting_follow_up_leaves_a_held_run_its_place() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    let agent = head.agent.id;
    let second = registry
        .submit_agent(&Origin::User, &follow_up(agent, "second"), 3)
        .unwrap();
    report(
        &mut registry,
        head.run.id,
        State::Succeeded,
        Default::default(),
        4,
    );
    assert!(claim(&mut registry, second.run.id, 5));
    start(&mut registry, second.run.id, 5);
    report(&mut registry, second.run.id, State::Failed, limited(), 6);
    assert!(registry.agent_run_is_held(second.run.id).unwrap());
    let waiting = registry
        .submit_agent(&Origin::User, &follow_up(agent, "waiting"), 7)
        .unwrap();
    let next = registry
        .submit_agent_next(&Origin::User, &follow_up(agent, "next"), 8)
        .unwrap();
    let order: Vec<_> = registry
        .unfinished_agent_runs(agent)
        .unwrap()
        .iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(order, [second.run.id, next.run.id, waiting.run.id]);
}

fn claim(registry: &mut Registry, run: RunId, now_ms: u64) -> bool {
    let run = registry.agent_run(run).unwrap();
    let accepted = Accepted {
        agent: registry.agent(run.agent).unwrap(),
        run,
        created: true,
    };
    registry.claim_agent_dispatch(&accepted, now_ms).unwrap()
}

fn start(registry: &mut Registry, run: RunId, now_ms: u64) {
    let revision = registry.agent_run(run).unwrap().revision;
    registry
        .report_agent_run(
            run,
            revision,
            Update::Started {
                provider_key: "next turn".into(),
            },
            now_ms,
        )
        .unwrap();
}

fn chat(registry: &Registry, run: RunId) -> TerminalId {
    let agent = registry.agent_run(run).unwrap().agent;
    registry.agent(agent).unwrap().session.unwrap().id()
}

/// Nothing sends a held run, its own prompt least of all, or anything behind
/// it, until it is given the prompt that carries it on. Then it goes on as
/// the same run, once.
#[test]
fn a_held_run_is_sent_only_what_carries_it_on() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let run = head.run.id;
    let held = registry.agent_run(run).unwrap();
    assert_carries_on(&registry, &held, queued);
    assert!(registry.agent_run_is_held(run).unwrap());
    assert!(registry.agent_waits_at_limit(held.agent).unwrap());
    assert!(registry.queued_agent_runs().unwrap().is_empty());
    assert!(!claim(&mut registry, run, 6));
    assert!(!registry.agent_has_unsettled_work(held.agent).unwrap());
    let waiting = registry.held_agent_runs().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!((waiting[0].run, waiting[0].stopped_ms), (run, 5));
    assert!(waiting[0].may_go_on && !waiting[0].waits_for_newer);
    let mark = [run.to_string()];
    let marks = |sql: &str| registry.db.execute(sql, mark.clone()).unwrap();
    marks("INSERT INTO holds(subject, feature) VALUES (?1, 'a later one')");
    assert!(registry.held_agent_runs().unwrap()[0].waits_for_newer);
    marks("DELETE FROM holds WHERE subject = ?1");
    // The next daemon finds it as it is.
    registry.interrupt_unproven_agent_runs(6).unwrap();
    assert_eq!(registry.agent_run(run).unwrap(), held);

    assert!(
        !registry
            .carry_on_held_run(run, TerminalId::new(), "Go on")
            .unwrap(),
        "only the agent's own conversation goes on"
    );
    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(!registry.carry_on_held_run(run, chat, "Again").unwrap());
    assert!(!registry.give_up_held_run(run, None, None, 7).unwrap());
    assert_eq!(
        registry.held_run_prompt(run).unwrap().as_deref(),
        Some("Go on")
    );
    assert_eq!(registry.held_run_goes_on_in(run).unwrap(), Some(chat));
    let next: Vec<_> = registry
        .queued_agent_runs()
        .unwrap()
        .into_iter()
        .map(|accepted| accepted.run.id)
        .collect();
    assert_eq!(next, [run]);
    assert!(claim(&mut registry, run, 7));
    assert!(!claim(&mut registry, run, 7));
    start(&mut registry, run, 8);
    report(&mut registry, run, State::Succeeded, Default::default(), 9);
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Succeeded);
    assert_eq!(ended.started_ms, Some(2));
    assert!(stopped(&registry.db, run).unwrap().is_none());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// What waits behind a run at its limit waits for what that run does, until it
/// goes on. The run itself was given to its provider, so it isn't listed.
#[test]
fn a_run_behind_a_limited_one_waits_for_usage() {
    use crate::chat::waiting_work::For;
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let waits = |registry: &Registry| -> Vec<_> {
        registry
            .waiting_agent_runs(head.agent.id)
            .unwrap()
            .into_iter()
            .map(|run| (run.id, run.waits))
            .collect()
    };
    assert_eq!(waits(&registry), [(queued, For::Usage)]);
    // An automation's run is held for its sign-in or for capacity too.
    registry
        .db
        .execute(
            "UPDATE agent_run_limits
             SET result = json_set(result, '$.diagnostic', 'authentication_error: invalid credentials')",
            [],
        )
        .unwrap();
    assert_eq!(waits(&registry), [(queued, For::Access)]);
    go_on(&mut registry, head.run.id, 6);
    assert_eq!(waits(&registry), [(queued, For::Turn)]);
}

fn said(text: &str, input_tokens: u64, output_tokens: u64) -> ResultSummary {
    ResultSummary {
        text: text.into(),
        usage: crate::chat::Usage {
            input_tokens,
            output_tokens,
            // The conversation has all it read and said so far.
            context_tokens: input_tokens + output_tokens,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Goes on from a stop, and has its provider begin that turn.
fn go_on(registry: &mut Registry, run: RunId, now_ms: u64) {
    let chat = chat(registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(claim(registry, run, now_ms));
    start(registry, run, now_ms);
}

/// The owner reads one result, which has the work from before each stop too.
#[test]
fn a_run_that_went_on_reports_all_of_its_work() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    let run = head.run.id;
    let at_limit = |result: ResultSummary| ResultSummary {
        // Claude also says it as its answer.
        text: format!("{}\n\n{LIMIT}", result.text),
        diagnostic: Some(LIMIT.into()),
        ..result
    };
    let first = at_limit(said("Read the code.", 100, 10));
    report(&mut registry, run, State::Failed, first, 5);
    go_on(&mut registry, run, 6);
    let second = at_limit(said("Wrote half.", 200, 20));
    report(&mut registry, run, State::Failed, second, 7);
    go_on(&mut registry, run, 8);
    let last = said("Wrote the rest.", 300, 30);
    report(&mut registry, run, State::Succeeded, last, 9);

    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Succeeded);
    assert_eq!(
        ended.result.text,
        "Read the code.\n\nWrote half.\n\nWrote the rest."
    );
    assert_eq!(ended.result.diagnostic, None);
    let usage = &ended.result.usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (600, 60));
}

/// Codex counts the whole conversation, so its last count has all of it.
#[test]
fn a_count_of_the_whole_conversation_is_not_added_up() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _source) = stopped_at_limit(&mut registry, &spawn, 5);
    let left = |text: &str| Stopped {
        result: said(text, 100, 10),
        ..stopped(&registry.db, head.run.id).unwrap().unwrap()
    };
    let whole = left("before").followed_by(Provider::Codex, said("after", 300, 30));
    assert_eq!(whole.text, "before\n\nafter");
    assert_eq!(
        (whole.usage.input_tokens, whole.usage.output_tokens),
        (300, 30)
    );
    // Nor is one repeated by a turn that did nothing, whatever it said.
    for text in ["", LIMIT] {
        let whole = left("before").followed_by(Provider::Claude, said(text, 100, 10));
        assert_eq!(whole.usage.input_tokens, 100, "{text:?}");
    }
    // A turn can work without a word.
    for (before, after) in [("", "after"), ("before", ""), ("", "")] {
        let whole = left(before).followed_by(Provider::Claude, said(after, 300, 30));
        assert_eq!(
            (whole.usage.input_tokens, whole.usage.output_tokens),
            (400, 40)
        );
    }
}

/// Each process of the provider counts what it cost from nothing.
#[test]
fn a_run_that_went_on_elsewhere_costs_what_both_processes_did() {
    let cost = |earlier, later| {
        let usage = |cost_microusd| crate::chat::Usage {
            cost_microusd,
            ..Default::default()
        };
        used_by_both(Provider::Claude, &usage(earlier), usage(later)).cost_microusd
    };
    assert_eq!(cost(Some(500), Some(200)), Some(700));
    assert_eq!(cost(Some(500), Some(800)), Some(800));
    assert_eq!(cost(Some(500), None), Some(500));
    assert_eq!(cost(None, Some(200)), Some(200));
}

/// Where not all of it fits, how it ended is kept.
#[test]
fn the_end_of_a_long_result_is_kept() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    let run = head.run.id;
    let first = ResultSummary {
        diagnostic: Some(LIMIT.into()),
        ..said(&"a".repeat(MAX_RESULT_BYTES), 1, 1)
    };
    report(&mut registry, run, State::Failed, first, 5);
    go_on(&mut registry, run, 6);
    report(&mut registry, run, State::Succeeded, said("done", 1, 1), 7);
    let result = registry.agent_run(run).unwrap().result;
    assert!(result.text.ends_with("a\n\ndone"));
    assert!(result.text.len() <= MAX_RESULT_BYTES && result.truncated);
}

/// An agent whose Codex refuses to begin its turn at the limit.
fn refused_at_limit(registry: &mut Registry, spawn: &mut Submit) -> (Accepted, HostedSession) {
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let (head, source) = agent_in_a_turn(registry, spawn);
    report(registry, head.run.id, State::Failed, refused(), 5);
    (head, source)
}

fn refused() -> ResultSummary {
    ResultSummary {
        diagnostic: Some(format!(
            "{CODEX_REFUSED_PREFIX}You've hit your usage limit. Try again at Nov 8th, 2026 11:11 AM."
        )),
        ..Default::default()
    }
}

/// The conversation doesn't have the prompt of a turn that never began, so
/// asking it to carry on would lose the work. The run goes as one not sent
/// yet, once its conversation has room.
#[test]
fn a_run_refused_before_it_began_is_sent_its_own_prompt() {
    let (mut registry, _directory, mut spawn) = fixture();
    let (head, _source) = refused_at_limit(&mut registry, &mut spawn);
    let run = head.run.id;
    assert!(registry.agent_run_is_held(run).unwrap());
    let held = registry.agent_run(run).unwrap();
    assert_eq!((&held.provider_key, held.started_ms), (&None, None));
    assert!(!registry.agent_run_resumes_after_update(run).unwrap());
    assert!(!claim(&mut registry, run, 6));

    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(!registry.agent_run_resumes_after_update(run).unwrap());
    assert!(claim(&mut registry, run, 7));
    start(&mut registry, run, 8);
    report(&mut registry, run, State::Succeeded, Default::default(), 9);
    assert_eq!(registry.agent_run(run).unwrap().state, State::Succeeded);
}

/// What is still said of the refused turn, such as that its provider was lost,
/// is not about the turn the run waits for.
#[test]
fn a_late_word_of_the_refused_turn_leaves_the_run_waiting() {
    let (mut registry, _directory, mut spawn) = fixture();
    let (head, source) = refused_at_limit(&mut registry, &mut spawn);
    let run = head.run.id;
    report(&mut registry, run, State::Interrupted, refused(), 6);
    assert!(registry.agent_run_is_held(run).unwrap());
    let HostedSession::Chat(source) = source else {
        unreachable!()
    };
    let lost = Update::Finished {
        state: State::Interrupted,
        result: Default::default(),
    };
    assert!(
        !registry
            .record_native_agent_run(&source, run, &lost, 7)
            .unwrap()
    );
    assert!(registry.agent_run_is_held(run).unwrap());
}

/// Codex can refuse the prompt that carries a run on, too. That run did
/// begin, and its own prompt would do its work a second time.
#[test]
fn a_run_that_began_is_never_sent_its_own_prompt_again() {
    let (mut registry, _directory, mut spawn) = fixture();
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let run = head.run.id;
    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(claim(&mut registry, run, 6));
    report(&mut registry, run, State::Failed, refused(), 7);
    assert!(registry.agent_run_is_held(run).unwrap());
    assert_carries_on(&registry, &registry.agent_run(run).unwrap(), queued);
}

/// A message goes back to those still to be delivered, as its provider never
/// had it.
#[test]
fn a_message_refused_before_it_was_read_still_arrives() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, mut spawn) = fixture();
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let (message, queued) = message_run(&mut registry, &head.agent, &source, 3);
    report(
        &mut registry,
        head.run.id,
        State::Succeeded,
        Default::default(),
        4,
    );
    let run = queued.run.id;
    assert!(claim(&mut registry, run, 5));
    start(&mut registry, run, 6);
    report(&mut registry, run, State::Failed, refused(), 7);
    assert!(registry.agent_run_is_held(run).unwrap());
    assert_eq!(message_state(&registry, &message), Mail::Delivered);
    assert!(registry.give_up_held_run(run, None, None, 8).unwrap());
    let ended = registry.agent_run(run).unwrap();
    assert_eq!((ended.state, ended.result), (State::Failed, refused()));
    assert_eq!(message_state(&registry, &message), Mail::Pending);
}

/// So does one whose run someone stopped as its provider refused it.
#[test]
fn a_message_refused_as_its_run_is_stopped_still_arrives() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, mut spawn) = fixture();
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let (message, queued) = message_run(&mut registry, &head.agent, &source, 3);
    report(
        &mut registry,
        head.run.id,
        State::Succeeded,
        Default::default(),
        4,
    );
    let run = queued.run.id;
    assert!(claim(&mut registry, run, 5));
    start(&mut registry, run, 6);
    registry.ask_agent_to_stop(source.id(), true).unwrap();
    report(&mut registry, run, State::Failed, refused(), 7);
    let ended = registry.agent_run(run).unwrap();
    assert_eq!((ended.state, ended.result), (State::Cancelled, refused()));
    assert_eq!(message_state(&registry, &message), Mail::Pending);
}

/// A run that can't go on ends as though nothing had held it.
#[test]
fn a_run_given_up_fails_with_the_limit_that_stopped_it() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    assert!(
        registry
            .give_up_held_run(head.run.id, None, None, 6)
            .unwrap()
    );
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Failed);
    assert_eq!(ended.result, limited());
    assert!(!registry.agent_has_unverified_run(ended.agent).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    assert!(
        !registry
            .give_up_held_run(head.run.id, None, None, 7)
            .unwrap()
    );
}

/// One whose channel the person deleted meanwhile says that, not that its
/// account ran out.
#[test]
fn a_waiting_run_whose_channel_is_deleted_says_so() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _) = stopped_at_limit(&mut registry, &spawn, 5);
    let channel = head.agent.channel().unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::DeleteChannel { id: channel })
        .unwrap();
    assert!(
        registry
            .give_up_held_run(head.run.id, None, None, 6)
            .unwrap()
    );
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Failed);
    assert_eq!(
        ended.result,
        ResultSummary {
            diagnostic: Some("Its channel was deleted while it waited to go on".into()),
            ..limited()
        }
    );
}

/// One that can't go on for another reason says that one, unless the person
/// put its agent away.
#[test]
fn a_waiting_run_that_can_not_go_on_says_why() {
    const WHY: &str = "Its account was archived";
    let ended = |delete: bool| {
        let (mut registry, _directory, spawn) = fixture();
        let (head, _) = stopped_at_limit(&mut registry, &spawn, 5);
        if delete {
            let channel = head.agent.channel().unwrap();
            registry
                .apply(&crate::workspace_model::ModelEdit::DeleteChannel { id: channel })
                .unwrap();
        }
        assert!(registry.end_held_run(head.run.id, WHY, None, 6).unwrap());
        let ended = registry.agent_run(head.run.id).unwrap();
        assert_eq!(ended.state, State::Failed);
        ended.result.diagnostic.unwrap()
    };
    assert_eq!(ended(false), WHY);
    assert_eq!(
        ended(true),
        "Its channel was deleted while it waited to go on"
    );
}

/// One nothing could carry on says what kept it, after the limit.
#[test]
fn a_run_given_up_says_what_kept_it_from_going_on() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _) = stopped_at_limit(&mut registry, &spawn, 5);
    let why = Some("its history could not be read");
    assert!(
        registry
            .give_up_held_run(head.run.id, why, None, 6)
            .unwrap()
    );
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Failed);
    assert_eq!(
        ended.result.diagnostic,
        Some(format!(
            "{LIMIT}. {CUT_NOT_CARRIED_ON}: its history could not be read"
        ))
    );
}

/// The owner's interrupt ends the wait, before anything was sent and after.
#[test]
fn an_interrupt_ends_a_run_a_limit_stopped() {
    for sent in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
        let run = head.run.id;
        if sent {
            let chat = chat(&registry, run);
            assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            assert!(claim(&mut registry, run, 6));
        }
        let forgone = registry
            .forgo_update_continuations(head.agent.id, 7)
            .unwrap();
        assert_eq!((forgone.ended, forgone.stopping), (!sent, sent));
        if sent {
            // The dispatcher that claimed it finds out and sends nothing.
            assert!(registry.agent_run_continuation_forgone(run).unwrap());
            let revision = registry.agent_run(run).unwrap().revision;
            registry
                .update_agent_run(
                    run,
                    revision,
                    Update::Finished {
                        state: State::Cancelled,
                        result: ResultSummary {
                            diagnostic: Some("its owner interrupted it".into()),
                            ..Default::default()
                        },
                    },
                    8,
                )
                .unwrap();
        }
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.result, limited());
        assert!(!registry.held_run_may_go_on(run).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }
}

/// Someone's stop stands though the limit is what their provider reports, as
/// where it hit that before it heard of the stop. One it refused was none.
#[test]
fn a_run_asked_to_stop_does_not_go_on_after_a_limit() {
    for refused in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, queued) = at_work(&mut registry, &spawn);
        let chat = chat(&registry, run);
        registry.ask_agent_to_stop(chat, true).unwrap();
        if refused {
            registry.ask_agent_to_stop(chat, false).unwrap();
        }
        report(&mut registry, run, State::Failed, limited(), 5);
        let reported = registry.agent_run(run).unwrap();
        assert_eq!(registry.agent_run_is_held(run).unwrap(), refused);
        if refused {
            assert_carries_on(&registry, &reported, queued);
            continue;
        }
        assert_eq!(reported.state, State::Cancelled);
        assert_eq!(reported.result, limited());
        assert_eq!(reported.finished_ms, Some(5));
        assert!(!registry.agent_run_resumes_after_update(run).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }
}

/// An update asks the provider to stop as well, for the run to go on. An
/// earlier daemon recorded that as a stop someone asked for, and the update can
/// ask again after this one took over.
#[test]
fn a_run_an_update_stops_goes_on_after_a_limit() {
    for earlier_daemon in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, queued) = at_work(&mut registry, &spawn);
        let agent = registry.agent_run(run).unwrap().agent;
        assert_eq!(
            registry.mark_update_suspension(agent, 4).unwrap(),
            Some(run)
        );
        if earlier_daemon {
            registry
                .db
                .execute(
                    "UPDATE agent_runs SET stop_asked = 1 WHERE id = ?1",
                    [run.to_string()],
                )
                .unwrap();
        }
        registry.mark_update_suspension(agent, 4).unwrap();
        report(&mut registry, run, State::Failed, limited(), 5);
        assert!(registry.agent_run_is_held(run).unwrap());
        assert_carries_on(&registry, &registry.agent_run(run).unwrap(), queued);
    }
}

/// Someone's stop stands though an update stops the run as well, whichever
/// comes first and however the run then ends.
#[test]
fn a_run_asked_to_stop_does_not_go_on_after_an_update() {
    for order in ["stop first", "update first", "update ended it", "process"] {
        for end in ["limit", "stopped", "daemon lost"] {
            let case = format!("{order}, {end}");
            let (mut registry, _directory, spawn) = fixture();
            let (run, queued) = at_work(&mut registry, &spawn);
            let agent = registry.agent_run(run).unwrap().agent;
            let chat = chat(&registry, run);
            let stopped = [(run, UpdateSuspension::Stopped)];
            match order {
                "stop first" => {
                    registry.ask_agent_to_stop(chat, true).unwrap();
                    registry.mark_update_suspension(agent, 4).unwrap();
                }
                "process" => {
                    registry.ask_agent_to_stop(chat, true).unwrap();
                    let marked = registry.mark_update_carried_runs(&stopped, 4).unwrap();
                    assert_eq!(marked, [run], "{case}");
                }
                _ => {
                    registry.mark_update_suspension(agent, 4).unwrap();
                    registry.ask_agent_to_stop(chat, true).unwrap();
                    if order == "update ended it" {
                        // Its provider has no turn left to stop.
                        registry.ask_agent_to_stop(chat, false).unwrap();
                    }
                }
            }
            match end {
                "limit" => report(&mut registry, run, State::Failed, limited(), 5),
                "stopped" => report(&mut registry, run, State::Cancelled, Default::default(), 5),
                _ => registry.interrupt_unproven_agent_runs(5).unwrap(),
            }
            let ended = registry.agent_run(run).unwrap();
            assert_eq!(ended.state, State::Cancelled, "{case}");
            if end == "limit" {
                assert_eq!(ended.result, limited(), "{case}");
            }
            assert!(!registry.agent_run_is_held(run).unwrap(), "{case}");
            assert!(!registry.agent_run_resumes_after_update(run).unwrap());
            assert!(!registry.agent_run_continuation_forgone(run).unwrap());
            assert!(!registry.agent_has_unverified_run(agent).unwrap());
            // What waits behind it, as a message sent since does, still goes.
            assert!(registry.agent_run_is_queued(queued).unwrap(), "{case}");
            assert_eq!(registry.run_ahead_of(queued).unwrap(), None, "{case}");
        }
    }
}

/// A stop its provider refused is none to an update that comes after it. An
/// update whose own stop is refused leaves the run as it was: asked to stop
/// where someone had, and free to go on where they are refused as well.
#[test]
fn an_update_keeps_no_stop_that_was_refused() {
    for (withdrawn, refused) in [(false, true), (true, false), (true, true)] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, queued) = at_work(&mut registry, &spawn);
        let agent = registry.agent_run(run).unwrap().agent;
        let chat = chat(&registry, run);
        registry.ask_agent_to_stop(chat, true).unwrap();
        if withdrawn {
            registry.mark_update_suspension(agent, 4).unwrap();
            assert!(registry.agent_run_continuation_forgone(run).unwrap());
            registry.clear_update_suspension(run).unwrap();
            assert!(!registry.agent_run_continuation_forgone(run).unwrap());
            assert!(stop_asked(&registry.db, run).unwrap());
        }
        if refused {
            registry.ask_agent_to_stop(chat, false).unwrap();
        }
        registry.mark_update_suspension(agent, 5).unwrap();
        report(&mut registry, run, State::Cancelled, Default::default(), 6);
        let reported = registry.agent_run(run).unwrap();
        if refused {
            assert_carries_on(&registry, &reported, queued);
        } else {
            assert_eq!(reported.state, State::Cancelled);
        }
    }
}

/// 2 says that nobody knows whether a run was asked to stop. It goes on, as it
/// did when no stop was kept.
#[test]
fn a_run_not_known_to_be_stopped_goes_on_after_a_limit() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, queued) = at_work(&mut registry, &spawn);
    registry
        .db
        .execute(
            "UPDATE agent_runs SET stop_asked = 2 WHERE id = ?1",
            [run.to_string()],
        )
        .unwrap();
    report(&mut registry, run, State::Failed, limited(), 5);
    assert!(registry.agent_run_is_held(run).unwrap());
    assert_carries_on(&registry, &registry.agent_run(run).unwrap(), queued);
}
/// Its provider had its prompt and may have changed files, so however it is
/// stopped it never reads as one that was not sent, which would invite its
/// owner to send the work again.
#[test]
fn a_run_a_limit_stopped_never_ends_as_unsent() {
    for sent in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, _queued) = stopped_at_limit(&mut registry, &spawn, 5);
        let run = head.run.id;
        if sent {
            let chat = chat(&registry, run);
            assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            assert!(claim(&mut registry, run, 6));
        }
        let revision = registry.agent_run(run).unwrap().revision;
        registry
            .update_agent_run(
                run,
                revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary {
                        diagnostic: Some(
                            "Cancelled before the provider received the prompt".into(),
                        ),
                        ..Default::default()
                    },
                },
                7,
            )
            .unwrap();
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.result, limited());
        assert!(ended.provider_key.is_some());
    }
}

/// Closing the agent keeps what its stopped run had done and why it stopped.
#[test]
fn closing_an_agent_ends_its_run_as_the_limit_stopped_it() {
    for sent in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
        let run = head.run.id;
        if sent {
            let chat = chat(&registry, run);
            assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            assert!(claim(&mut registry, run, 6));
        }
        let source = registry.agent(head.agent.id).unwrap().session.unwrap();
        assert!(registry.retire_agent_process(&source, 7).unwrap());
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.result, limited());
        let behind = registry.agent_run(queued).unwrap();
        assert_eq!(behind.state, State::Cancelled);
        assert_eq!(behind.result, ResultSummary::default());
    }
}

/// It waits for the account someone chose for its agent.
#[test]
fn a_run_whose_account_was_named_is_held() {
    let (mut registry, _directory, mut spawn) = fixture();
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.account = Some("claude/system".parse().unwrap());
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    report(&mut registry, head.run.id, State::Failed, limited(), 5);
    assert!(registry.agent_run_is_held(head.run.id).unwrap());
}

/// A person who took the agent over decides what it does next.
#[test]
fn only_a_run_the_daemon_decides_about_is_held() {
    for case in ["interactive", "other failure", "cancelled"] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        if case == "interactive" {
            registry
                .claim_agent_interaction(head.agent.id, None)
                .unwrap();
        }
        let mut result = limited();
        if case == "other failure" {
            result.diagnostic = Some("API Error: Connection error.".into());
        }
        let state = if case == "cancelled" {
            State::Cancelled
        } else {
            State::Failed
        };
        report(&mut registry, head.run.id, state, result.clone(), 5);
        let ended = registry.agent_run(head.run.id).unwrap();
        assert_eq!(ended.state, state, "{case}");
        assert_eq!(ended.result, result, "{case}");
        assert!(registry.held_agent_runs().unwrap().is_empty(), "{case}");
    }
}

/// A run stopped again and again within minutes is not carried on for ever.
/// One stopped now and then through a night is.
#[test]
fn stops_close_together_are_carried_on_only_so_often() {
    for (apart, carried) in [(60_000, MOST_STOPS), (RECURS_WITHIN_MS, MOST_STOPS + 3)] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        let run = head.run.id;
        let chat = chat(&registry, run);
        let mut held = 0;
        for stop in 0..MOST_STOPS + 3 {
            let now = 5 + u64::from(stop) * apart;
            report(&mut registry, run, State::Failed, limited(), now);
            if !registry.agent_run_is_held(run).unwrap() {
                break;
            }
            held += 1;
            assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            assert!(claim(&mut registry, run, now + 1));
            start(&mut registry, run, now + 2);
        }
        assert_eq!(held, carried);
    }
}

/// An agent whose requests vanish tries for many minutes before it gives up,
/// and is still stopped by one trouble. One over its account is another.
#[test]
fn lost_connections_are_one_trouble_however_long_each_try_took() {
    const MINUTE: u64 = 60 * 1000;
    let last = |cause, stops| Stopped {
        stopped_ms: 0,
        stops,
        cause: Some(cause),
        result: ResultSummary::default(),
        trouble: None,
        went_on_ms: None,
        prompt: None,
        cut: false,
        counted: true,
        updated: false,
        prompt_key: None,
        ended_turn: None,
    };
    let lost = last(Cause::Connection, 6);
    assert!(Cause::Connection.recurs(&lost, (30 + 59) * MINUTE));
    assert!(!Cause::Connection.recurs(&lost, (30 + 60) * MINUTE));
    assert!(Cause::Capacity.recurs(&lost, 39 * MINUTE));
    assert!(!Cause::Usage.recurs(&lost, MINUTE));
    assert!(!Cause::Connection.recurs(&last(Cause::SignIn, 1), MINUTE));
}

/// What a provider printed before it crashed may be about something else it
/// connects to.
#[test]
fn a_crash_is_no_lost_connection() {
    let of = |diagnostic: &str| {
        let result = ResultSummary {
            diagnostic: Some(diagnostic.into()),
            ..Default::default()
        };
        Cause::of(Provider::Claude, &result)
    };
    let refused = "connect: connection refused";
    assert_eq!(of(refused), Some(Cause::Connection));
    assert_eq!(
        of(&format!(
            "The provider exited with status 3{LAST_ERROR_OUTPUT}{refused}"
        )),
        None
    );
}

/// What was sent to carry a run on may have reached its provider, so the next
/// daemon asks the agent to look at what it did instead of sending it again.
#[test]
fn a_daemon_lost_after_sending_a_run_on_does_not_send_it_twice() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let run = head.run.id;
    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(claim(&mut registry, run, 6));
    registry.interrupt_unproven_agent_runs(7).unwrap();
    assert_cut(&registry, run, queued);
}

/// `run` was cut off, and is asked to look at what it did before going on.
fn assert_cut(registry: &Registry, run: RunId, queued: RunId) {
    assert_carries_on(registry, &registry.agent_run(run).unwrap(), queued);
    assert!(registry.agent_run_was_cut_off(run).unwrap());
    assert_eq!(
        registry.held_run_prompt(run).unwrap().as_deref(),
        Some(crate::chat::CONTINUE_AFTER_CUT)
    );
    // Its process is gone, so another takes it, at once.
    assert!(!registry.agent_run_is_held(run).unwrap());
    assert_eq!(registry.held_run_goes_on_in(run).unwrap(), None);
}

/// An agent in a turn, with another prompt queued behind.
fn at_work(registry: &mut Registry, spawn: &Submit) -> (RunId, RunId) {
    let (head, _source) = agent_in_a_turn(registry, spawn);
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
        .unwrap();
    (head.run.id, queued.run.id)
}

/// The next daemon finds the run as the last one left it, whether that one was
/// killed or told to end with the computer.
#[test]
fn a_run_cut_off_with_its_daemon_goes_on_as_the_same_run() {
    for told in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, queued) = at_work(&mut registry, &spawn);
        if told {
            assert_eq!(registry.cut_off_agent_runs(5, |_| false).unwrap(), 1);
            // What its process still says as it ends is about the turn that
            // was cut off.
            report(
                &mut registry,
                run,
                State::Cancelled,
                ResultSummary::default(),
                5,
            );
            assert_cut(&registry, run, queued);
        }
        registry.interrupt_unproven_agent_runs(6).unwrap();
        assert_cut(&registry, run, queued);
        let cut = registry.agent_run(run).unwrap();
        registry.interrupt_unproven_agent_runs(7).unwrap();
        assert_eq!(registry.agent_run(run).unwrap(), cut, "asked once");

        assert!(claim(&mut registry, run, 8));
        start(&mut registry, run, 9);
        report(&mut registry, run, State::Succeeded, Default::default(), 10);
        assert_eq!(registry.agent_run(run).unwrap().state, State::Succeeded);
        assert!(stopped(&registry.db, run).unwrap().is_none());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }
}

/// At a logout or a shutdown a provider can end a moment before the daemon has
/// cut its run off, and says that the turn failed. The run goes on all the
/// same, unless someone had asked it to stop.
#[test]
fn a_run_whose_provider_ends_before_its_daemon_goes_on() {
    for (state, asked) in [
        (State::Failed, false),
        (State::Interrupted, false),
        (State::Cancelled, false),
        (State::Cancelled, true),
    ] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, queued) = at_work(&mut registry, &spawn);
        if asked {
            let chat = chat(&registry, run);
            registry.ask_agent_to_stop(chat, true).unwrap();
        }
        TOLD_TO_END.set(true);
        report(&mut registry, run, state, ResultSummary::default(), 5);
        TOLD_TO_END.set(false);
        if asked {
            assert_eq!(registry.agent_run(run).unwrap().state, state);
        } else {
            assert_cut(&registry, run, queued);
        }
    }
    // Its own failure, with nothing ending the daemon, stays one.
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    report(&mut registry, run, State::Failed, Default::default(), 5);
    assert_eq!(registry.agent_run(run).unwrap().state, State::Failed);
}

/// Cuts `run` off, and adds `turn`, which its transcript has of the turn it
/// was in, as the next daemon does before it asks the run to go on.
fn cut_and_read(registry: &mut Registry, run: RunId, now_ms: u64, turn: Option<ResultSummary>) {
    registry.interrupt_unproven_agent_runs(now_ms).unwrap();
    let key = registry.uncounted_cut_turn(run).unwrap().unwrap();
    if let Some(turn) = turn {
        let agent = registry.agent_run(run).unwrap().agent;
        assert_eq!(registry.uncounted_cut_run(agent).unwrap(), Some(run));
        assert!(registry.count_cut_turn(run, &key, turn.clone()).unwrap());
        assert_eq!(registry.uncounted_cut_turn(run).unwrap(), None);
        assert_eq!(registry.uncounted_cut_run(agent).unwrap(), None);
        // Once, however often the run is tried.
        assert!(!registry.count_cut_turn(run, &key, turn).unwrap());
    }
}

/// The turn went on without its daemon, or ended as that went: its answer is
/// the run's, and nothing is asked again.
#[test]
fn a_run_whose_cut_turn_was_completed_ends_with_its_answer() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, queued) = at_work(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(5).unwrap();
    let key = registry.uncounted_cut_turn(run).unwrap().unwrap();
    let answer = said("Done.", 0, 0);
    let other = registry.finish_cut_turn(run, "another turn", State::Succeeded, answer.clone(), 6);
    assert!(!other.unwrap());
    assert!(
        registry
            .finish_cut_turn(run, &key, State::Succeeded, answer.clone(), 6)
            .unwrap()
    );
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Succeeded);
    assert_eq!(ended.result.text, "Done.");
    assert_eq!(ended.result.diagnostic, None);
    assert!(stopped(&registry.db, run).unwrap().is_none());
    assert!(
        !registry
            .finish_cut_turn(run, &key, State::Succeeded, answer, 7)
            .unwrap()
    );
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// Somebody stopped the turn as its daemon went, so the run ends with what it
/// had done until then.
#[test]
fn a_run_whose_cut_turn_was_stopped_ends_with_what_it_did() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, queued) = at_work(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(5).unwrap();
    let key = registry.uncounted_cut_turn(run).unwrap().unwrap();
    let turn = said("Read the code.", 100, 10);
    assert!(
        registry
            .finish_cut_turn(run, &key, State::Cancelled, turn, 6)
            .unwrap()
    );
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.text, "Read the code.");
    let used = &ended.result.usage;
    assert_eq!((used.input_tokens, used.output_tokens), (100, 10));
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// Once it was asked to go on, only what it then reports ends the run.
#[test]
fn a_run_that_went_on_does_not_end_with_the_turn_before() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(5).unwrap();
    let key = registry.uncounted_cut_turn(run).unwrap().unwrap();
    assert!(claim(&mut registry, run, 6));
    start(&mut registry, run, 7);
    let answer = said("Done.", 0, 0);
    assert!(
        !registry
            .finish_cut_turn(run, &key, State::Succeeded, answer, 8)
            .unwrap()
    );
    assert_eq!(registry.agent_run(run).unwrap().state, State::Running);
}

/// The owner reads one result, with the work from before each cut and limit.
#[test]
fn a_run_cut_off_reports_all_of_its_work() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let first = said("Read the code.", 100, 10);
    cut_and_read(&mut registry, run, 5, Some(first.clone()));
    let waiting = stopped(&registry.db, run).unwrap().unwrap().result;
    assert_eq!(waiting.diagnostic, Some(format!("{CUT_OFF}.")));
    // Lost again after it was sent on but before its provider began: the
    // transcript has nothing more of it.
    assert!(claim(&mut registry, run, 6));
    registry.interrupt_unproven_agent_runs(7).unwrap();
    assert_eq!(registry.uncounted_cut_turn(run).unwrap(), None);

    assert!(claim(&mut registry, run, 8));
    start(&mut registry, run, 9);
    // The turn before is no longer the one it is in.
    assert!(!registry.count_cut_turn(run, "provider", first).unwrap());
    let limited = ResultSummary {
        // Claude also says it as its answer.
        text: format!("Wrote half.\n\n{LIMIT}"),
        diagnostic: Some(LIMIT.into()),
        ..said("", 200, 20)
    };
    report(&mut registry, run, State::Failed, limited, 10);
    // What stopped at a limit was reported, also where the run was cut off
    // before it went on.
    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(claim(&mut registry, run, 11));
    // A day later, so that the cuts before no longer count.
    let day = CUT_AGAIN_WITHIN_MS;
    registry.interrupt_unproven_agent_runs(day + 12).unwrap();
    assert!(registry.agent_run_was_cut_off(run).unwrap());
    assert_eq!(registry.uncounted_cut_turn(run).unwrap(), None);

    assert!(claim(&mut registry, run, day + 13));
    start(&mut registry, run, day + 14);
    cut_and_read(
        &mut registry,
        run,
        day + 15,
        Some(said("Tested it.", 300, 30)),
    );
    assert!(claim(&mut registry, run, day + 16));
    start(&mut registry, run, day + 17);
    let last = said("Wrote the rest.", 400, 40);
    report(&mut registry, run, State::Succeeded, last, day + 18);

    let result = registry.agent_run(run).unwrap().result;
    assert_eq!(
        result.text,
        "Read the code.\n\nWrote half.\n\nTested it.\n\nWrote the rest."
    );
    assert_went_on_by_itself(&result);
    let usage = &result.usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (1000, 100));
}

/// `result`, of a run cut off for the second time, tells its owner that nobody
/// asked for the rest of it.
fn assert_went_on_by_itself(result: &ResultSummary) {
    let said = result.diagnostic.as_deref().unwrap_or_default();
    assert!(
        said.starts_with("It was cut off, and cagents had it go on by itself at ")
            && said.ends_with(" (attempt 2 of 3)."),
        "{said}"
    );
}

/// An update stops `run`, whose provider reports what it did as `result`, or
/// is lost with the daemon before it can.
fn update(registry: &mut Registry, run: RunId, now_ms: u64, result: Option<ResultSummary>) {
    let agent = registry.agent_run(run).unwrap().agent;
    let marked = registry.mark_update_suspension(agent, now_ms).unwrap();
    assert_eq!(marked, Some(run));
    match result {
        Some(result) => report(registry, run, State::Cancelled, result, now_ms),
        None => registry.interrupt_unproven_agent_runs(now_ms).unwrap(),
    }
    // It goes on as after any update, not as one a limit stopped or cut off.
    assert_eq!(registry.agent_run(run).unwrap().state, State::Accepted);
    assert!(registry.agent_run_resumes_after_update(run).unwrap());
    assert!(!registry.agent_run_is_held(run).unwrap());
    assert!(!registry.agent_run_was_cut_off(run).unwrap());
    assert_eq!(registry.held_run_prompt(run).unwrap(), None);
    assert_eq!(registry.held_run_goes_on_in(run).unwrap(), None);
    assert_eq!(registry.uncounted_cut_turn(run).unwrap(), None);
}

/// What a run did before an update is reported with what it did after, also
/// where a limit or a cut had stopped it before, or does after.
#[test]
fn a_run_an_update_stopped_reports_all_of_its_work() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    cut_and_read(&mut registry, run, 5, Some(said("One.", 100, 10)));
    assert!(claim(&mut registry, run, 6));
    start(&mut registry, run, 7);
    update(&mut registry, run, 8, Some(said("Two.", 200, 20)));

    // The next daemon is lost as it sends the run on, which adds nothing.
    assert!(claim(&mut registry, run, 9));
    registry.interrupt_unproven_agent_runs(10).unwrap();
    assert!(!registry.agent_run_was_cut_off(run).unwrap());
    assert!(claim(&mut registry, run, 11));
    start(&mut registry, run, 12);
    update(&mut registry, run, 13, None);

    assert!(claim(&mut registry, run, 14));
    start(&mut registry, run, 15);
    let limited = ResultSummary {
        diagnostic: Some(LIMIT.into()),
        ..said("Three.", 300, 30)
    };
    report(&mut registry, run, State::Failed, limited, 16);
    assert!(registry.agent_run_is_held(run).unwrap());
    go_on(&mut registry, run, 17);
    update(&mut registry, run, 18, Some(said("Four.", 400, 40)));

    assert!(claim(&mut registry, run, 19));
    start(&mut registry, run, 20);
    cut_and_read(&mut registry, run, 21, Some(said("Five.", 500, 50)));
    assert!(claim(&mut registry, run, 22));
    start(&mut registry, run, 23);
    let last = said("Six.", 600, 60);
    report(&mut registry, run, State::Succeeded, last, 24);

    let result = registry.agent_run(run).unwrap().result;
    assert_eq!(
        result.text,
        "One.\n\nTwo.\n\nThree.\n\nFour.\n\nFive.\n\nSix."
    );
    assert_went_on_by_itself(&result);
    let usage = &result.usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (2100, 210));
    assert!(left(&registry.db, run).unwrap().is_none());
}

/// It ends as the update stopped it, with what it did, where it can't go on.
#[test]
fn a_run_that_cannot_go_on_after_an_update_reports_its_work() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    update(&mut registry, run, 5, Some(said("Half of it.", 1, 1)));
    let agent = registry.agent_run(run).unwrap().agent;
    registry.forgo_update_continuations(agent, 6).unwrap();
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.text, "Half of it.");
    assert!(ended.result.diagnostic.is_some());
}

/// One whose prompt its provider never saved reports what is known, as does
/// one that did nothing before the cut.
#[test]
fn a_cut_turn_nobody_can_read_adds_nothing() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    cut_and_read(&mut registry, run, 5, Some(said("Read the code.", 100, 10)));
    for (now, turn) in [(6, None), (9, Some(ResultSummary::default()))] {
        assert!(claim(&mut registry, run, now));
        start(&mut registry, run, now + 1);
        cut_and_read(&mut registry, run, now + 2, turn);
    }
    assert!(claim(&mut registry, run, 12));
    start(&mut registry, run, 13);
    let last = said("Done.", 200, 20);
    report(&mut registry, run, State::Succeeded, last, 14);
    let result = registry.agent_run(run).unwrap().result;
    assert_eq!(result.text, "Read the code.\n\nDone.");
    let usage = &result.usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (300, 30));
}

/// Where not all of it fits, how it ended is kept.
#[test]
fn a_long_cut_turn_leaves_room_for_how_the_run_ended() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let long = said(&"a".repeat(MAX_RESULT_BYTES), 1, 1);
    cut_and_read(&mut registry, run, 5, Some(long));
    assert!(claim(&mut registry, run, 6));
    start(&mut registry, run, 7);
    report(&mut registry, run, State::Succeeded, said("done", 1, 1), 8);
    let result = registry.agent_run(run).unwrap().result;
    assert!(result.text.ends_with("a\n\ndone"));
    assert!(result.text.len() <= MAX_RESULT_BYTES && result.truncated);
}

/// Work that takes the computer down with it is left alone after a while. One
/// cut off now and then goes on each time.
#[test]
fn cuts_close_together_are_carried_on_only_so_often() {
    for (apart, carried) in [(60_000, MOST_CUTS), (CUT_AGAIN_WITHIN_MS, MOST_CUTS + 2)] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let mut goes_on = 0;
        for cut in 0..MOST_CUTS + 2 {
            let now = 5 + u64::from(cut) * apart;
            registry.interrupt_unproven_agent_runs(now).unwrap();
            if registry.agent_run(run).unwrap().state == State::Interrupted {
                break;
            }
            goes_on += 1;
            assert!(claim(&mut registry, run, now + 1));
            start(&mut registry, run, now + 2);
        }
        assert_eq!(goes_on, carried);
    }
}

/// Work under which the computer went down twice may be what does it, so the
/// run is left to someone then, whatever else stopped it in between. Being cut
/// off without that is no reason.
#[test]
fn a_run_the_computer_went_down_under_twice_is_left_to_someone() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Between {
        Nothing,
        Killed,
        Limit,
        Update,
    }
    fn went_on(registry: &Registry, run: RunId, at: u64) -> CutOff {
        let cut = registry.agent_run_cut(run).unwrap().unwrap();
        assert_eq!(cut.went_on_ms, Some(at));
        cut
    }
    let between = [
        Between::Nothing,
        Between::Killed,
        Between::Limit,
        Between::Update,
    ];
    for (between, down_again) in between
        .into_iter()
        .flat_map(|between| [(between, true), (between, false)])
    {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        WENT_DOWN.set(Some(true));
        registry.interrupt_unproven_agent_runs(5).unwrap();
        WENT_DOWN.set(None);
        let cut = registry.agent_run_cut(run).unwrap().unwrap();
        assert!(cut.went_down && cut.is_pending());
        assert!(claim(&mut registry, run, 6));
        start(&mut registry, run, 7);
        went_on(&registry, run, 7);
        match between {
            Between::Nothing => {}
            Between::Killed => {
                registry.interrupt_unproven_agent_runs(8).unwrap();
                assert!(claim(&mut registry, run, 9));
                start(&mut registry, run, 10);
                assert!(!went_on(&registry, run, 10).went_down);
            }
            Between::Limit => {
                report(&mut registry, run, State::Failed, limited(), 8);
                go_on(&mut registry, run, 9);
            }
            Between::Update => {
                update(&mut registry, run, 8, None);
                assert!(claim(&mut registry, run, 9));
                start(&mut registry, run, 10);
            }
        }

        WENT_DOWN.set(Some(down_again));
        registry.interrupt_unproven_agent_runs(20).unwrap();
        WENT_DOWN.set(None);
        let after = registry.agent_run(run).unwrap();
        if down_again {
            assert_eq!(after.state, State::Interrupted, "{between:?}");
            let why = after.result.diagnostic.unwrap();
            assert!(why.contains("the computer went down twice"), "{why}");
        } else {
            assert_eq!(after.state, State::Accepted, "{between:?}");
            let times = 2 + u32::from(between == Between::Killed);
            let cut = registry.agent_run_cut(run).unwrap().unwrap();
            assert_eq!((cut.times, cut.is_pending()), (times, true));
        }
    }
}

/// A computer that restarted while a run waited for its limit to end didn't go
/// down under it.
#[test]
fn only_a_start_since_the_run_last_went_on_is_the_computer_going_down() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let now = crate::chat::now_ms().unwrap();
    let down = |registry: &Registry| {
        went_down(&registry.db, &registry.agent_run(run).unwrap(), now).unwrap()
    };
    assert!(
        down(&registry),
        "it began long before this computer started"
    );
    report(&mut registry, run, State::Failed, limited(), 5);
    go_on(&mut registry, run, now);
    assert!(!down(&registry));
}

/// What to look for in the conversation is the run's own prompt, which later
/// turns only asked it to go on from, and only once the power failed.
#[test]
fn only_a_power_cut_puts_the_prompt_of_a_run_at_risk() {
    let began = |registry: &mut Registry, run: RunId, key: &str, at: u64| {
        assert!(claim(registry, run, at));
        let revision = registry.agent_run(run).unwrap().revision;
        let provider_key = key.to_owned();
        registry
            .report_agent_run(run, revision, Update::Started { provider_key }, at)
            .unwrap();
        assert_eq!(registry.agent_run_prompt_at_risk(run, at).unwrap(), None);
    };
    for between in ["nothing", "limit", "update", "kill"] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let first = registry.agent_run(run).unwrap().provider_key;
        assert!(first.is_some());
        match between {
            "limit" => {
                report(&mut registry, run, State::Failed, limited(), 5);
                let chat = chat(&registry, run);
                assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            }
            "update" => update(&mut registry, run, 5, Some(said("Half.", 1, 1))),
            "kill" => registry.interrupt_unproven_agent_runs(5).unwrap(),
            _ => {}
        }
        if between != "nothing" {
            assert_eq!(registry.agent_run_prompt_at_risk(run, 6).unwrap(), None);
            began(&mut registry, run, "asked to go on", 6);
        }
        registry.lose_power(10).unwrap();
        let at_risk = registry.agent_run_prompt_at_risk(run, 10).unwrap();
        let at_risk = at_risk.filter(|at_risk| at_risk.went_down);
        assert_eq!(at_risk.map(|at_risk| at_risk.key), first, "{between}");

        // It was gone, so the next turn has it.
        registry.ask_agent_run_again(run).unwrap();
        began(&mut registry, run, "asked again", 11);
        registry.interrupt_unproven_agent_runs(12).unwrap();
        assert_eq!(
            registry.agent_run_prompt_at_risk(run, 12).unwrap(),
            None,
            "a process that is killed has written out what it was asked"
        );
        began(&mut registry, run, "asked to go on again", 13);
        let left = left(&registry.db, run).unwrap().unwrap();
        assert_eq!(left.prompt_key.as_deref(), Some("asked again"));
    }
}

/// The power can fail before a run goes on from what stopped it, as in the
/// middle of an update. Nothing marks the run then, but the computer started
/// since. A shutdown writes out what the provider saved first.
#[test]
fn a_power_cut_before_a_run_goes_on_puts_its_prompt_at_risk() {
    // This computer started long after the runs here were stopped.
    let now = crate::chat::now_ms().unwrap();
    for (stop, risk) in [
        ("kill", true),
        ("kill, twice", true),
        ("update", true),
        ("update that heard nothing", true),
        ("shutdown", false),
        ("shutdown, then kill", false),
        ("limit", false),
    ] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let key = registry.agent_run(run).unwrap().provider_key.unwrap();
        match stop {
            "update" => update(&mut registry, run, 5, Some(said("Half.", 1, 1))),
            "update that heard nothing" => update(&mut registry, run, 5, None),
            "limit" => {
                report(&mut registry, run, State::Failed, limited(), 5);
                let chat = chat(&registry, run);
                assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
            }
            "shutdown" | "shutdown, then kill" => {
                assert_eq!(registry.cut_off_agent_runs(5, |_| false).unwrap(), 1);
            }
            _ => registry.interrupt_unproven_agent_runs(5).unwrap(),
        }
        if stop.starts_with("kill") {
            // What it said until then is read before it goes on.
            assert!(
                registry
                    .count_cut_turn(run, &key, said("Half.", 1, 1))
                    .unwrap()
            );
        }
        // The daemon that was to have it go on is killed first, after the
        // computer started.
        if stop.contains(',') {
            assert!(claim(&mut registry, run, now));
            registry.interrupt_unproven_agent_runs(now).unwrap();
        }
        assert_eq!(registry.agent_run_prompt_at_risk(run, 6).unwrap(), None);
        let at_risk = PromptAtRisk {
            key,
            went_down: false,
        };
        assert_eq!(
            registry.agent_run_prompt_at_risk(run, now).unwrap(),
            risk.then_some(at_risk),
            "{stop}"
        );
    }
}

/// What is known to have been there for minutes was on disk, so a conversation
/// that has nothing saved went some other way. How long the computer was down
/// says nothing of that.
#[test]
fn only_a_young_conversation_can_be_lost_with_the_power() {
    let long = 10 * WRITTEN_OUT_WITHIN_MS;
    let now = crate::chat::now_ms().unwrap();
    for (case, lost) in [
        ("killed soon", true),
        ("killed soon, from the history", false),
        ("killed later", false),
        ("power", true),
        ("power, found later", true),
        ("power in a later run", false),
        ("shutdown", false),
    ] {
        let (mut registry, _directory, mut spawn) = fixture();
        if case == "killed soon, from the history" {
            let Destination::New(mut spec) = spawn.destination else {
                unreachable!()
            };
            spec.account = Some(crate::account::Account::system(spec.provider).id());
            let saved = crate::agent_execution::Saved {
                conversation: "last-months".into(),
                transcript: "/fixture/last-months.jsonl".into(),
                title: None,
            };
            spawn.destination = Destination::Saved(spec, saved);
        }
        let (run, queued) = at_work(&mut registry, &spawn);
        let agent = registry.agent_run(run).unwrap().agent;
        let at_risk = |registry: &Registry| registry.agent_conversation_at_risk(agent, now);
        assert!(!at_risk(&registry).unwrap(), "{case}: it still runs");
        match case {
            "killed soon" | "killed soon, from the history" => {
                registry.interrupt_unproven_agent_runs(5).unwrap()
            }
            "killed later" => {
                WENT_DOWN.set(Some(false));
                registry.interrupt_unproven_agent_runs(long).unwrap();
                WENT_DOWN.set(None);
            }
            "power" => registry.lose_power(5).unwrap(),
            "power, found later" => registry.lose_power(long).unwrap(),
            "power in a later run" => {
                report(&mut registry, run, State::Succeeded, said("Done.", 1, 1), 5);
                assert!(claim(&mut registry, queued, long));
                let revision = registry.agent_run(queued).unwrap().revision;
                let provider_key = "a later turn".to_owned();
                registry
                    .report_agent_run(queued, revision, Update::Started { provider_key }, long)
                    .unwrap();
                registry.lose_power(long + 1).unwrap();
            }
            _ => assert_eq!(registry.cut_off_agent_runs(5, |_| false).unwrap(), 1),
        }
        assert_eq!(at_risk(&registry).unwrap(), lost, "{case}");
    }
}

/// Lost again before it went on, which its work can't have done.
#[test]
fn a_run_that_has_yet_to_go_on_did_not_take_the_computer_down() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    WENT_DOWN.set(Some(true));
    registry.interrupt_unproven_agent_runs(5).unwrap();
    assert!(claim(&mut registry, run, 6));
    registry.interrupt_unproven_agent_runs(7).unwrap();
    WENT_DOWN.set(None);
    assert_eq!(
        registry.agent_run_cut(run).unwrap(),
        Some(CutOff {
            times: 2,
            went_on_ms: None,
            went_down: true,
        })
    );
}

/// The process a run was cut off in is listed while the run waits to go on or
/// does so in another, and no longer than that.
#[test]
fn a_cut_off_session_goes_on_until_its_run_ends_or_a_person_takes_over() {
    for case in ["ends", "fails to go on", "taken over"] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let (agent, cut) = {
            let run = registry.agent_run(run).unwrap();
            (run.agent, chat(&registry, run.id))
        };
        let going_on = |registry: &Registry| registry.cut_off_sessions_going_on().unwrap();
        let waits = |registry: &Registry| {
            let runs = registry.cut_off_runs_going_on().unwrap();
            runs.iter().map(|cut| cut.waits).collect::<Vec<_>>()
        };
        assert!(going_on(&registry).is_empty(), "{case}");
        registry.interrupt_unproven_agent_runs(6).unwrap();
        assert_eq!(going_on(&registry), BTreeSet::from([cut]), "{case}");
        assert_eq!(waits(&registry), [true], "{case}");
        // One that a later version marked doesn't go on here, and can still be
        // stopped.
        registry
            .db
            .execute(
                "INSERT INTO holds(subject, feature) VALUES (?1, 'a later one')",
                [run.to_string()],
            )
            .unwrap();
        assert!(going_on(&registry).is_empty(), "{case}");
        assert_eq!(waits(&registry), [true], "{case}");
        registry.db.execute("DELETE FROM holds", []).unwrap();
        if case == "taken over" {
            registry.claim_agent_interaction(agent, None).unwrap();
            assert!(going_on(&registry).is_empty());
            continue;
        }

        let source = registry.agent(agent).unwrap().session.unwrap();
        let HostedSession::Chat(mut reopened) = source.clone() else {
            panic!("the agent runs in a chat");
        };
        reopened.id = TerminalId::new();
        registry
            .bind_agent(agent, Some(&source), HostedSession::Chat(reopened))
            .unwrap();
        assert!(claim(&mut registry, run, 7));
        assert_eq!(going_on(&registry), BTreeSet::from([cut]), "{case}");
        if case == "ends" {
            start(&mut registry, run, 8);
            assert_eq!(going_on(&registry), BTreeSet::from([cut]));
            assert_eq!(waits(&registry), [false], "it is under way");
        }
        let revision = registry.agent_run(run).unwrap().revision;
        let state = if case == "ends" {
            State::Succeeded
        } else {
            State::Failed
        };
        registry
            .update_agent_run(
                run,
                revision,
                Update::Finished {
                    state,
                    result: ResultSummary::default(),
                },
                9,
            )
            .unwrap();
        assert!(going_on(&registry).is_empty(), "{case}");
    }
}

/// An agent a usage limit stopped was not cut off.
#[test]
fn a_run_held_at_a_limit_is_no_cut_off_session() {
    let (mut registry, _directory, spawn) = fixture();
    stopped_at_limit(&mut registry, &spawn, 5);
    assert!(registry.cut_off_sessions_going_on().unwrap().is_empty());
}

/// Whoever asked for it learns that nothing proves what it did, and why it
/// didn't go on.
#[test]
fn a_cut_off_run_that_cannot_go_on_is_left_to_look_at() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(6).unwrap();
    report(
        &mut registry,
        run,
        State::Failed,
        ResultSummary {
            diagnostic: Some("The folder is gone.".into()),
            ..Default::default()
        },
        7,
    );
    let ended = registry.agent_run(run).unwrap();
    // A report of the lost turn is not an answer about the one to come.
    assert_eq!(ended.state, State::Accepted);
    let revision = ended.revision;
    registry
        .update_agent_run(
            run,
            revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some("The folder is gone.".into()),
                    ..Default::default()
                },
            },
            8,
        )
        .unwrap();
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Interrupted);
    assert_eq!(
        ended.result.diagnostic,
        Some(format!(
            "{CUT_OFF}. {CUT_NOT_CARRIED_ON}: The folder is gone"
        ))
    );
    assert!(registry.agent_has_unverified_run(ended.agent).unwrap());
}

/// A daemon that ends before it took up a session leaves it at work in its
/// helper, so its run isn't cut off either.
#[test]
fn a_run_whose_session_stays_with_its_helper_is_not_cut_off() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let session = chat(&registry, run).to_string();
    let before = registry.agent_run(run).unwrap();
    assert_eq!(
        registry.cut_off_agent_runs(5, |id| id == session).unwrap(),
        0
    );
    assert_eq!(registry.agent_run(run).unwrap(), before);
    assert_eq!(registry.cut_off_agent_runs(6, |_| false).unwrap(), 1);
}

/// A person who wrote to the agent decides what it does next, and one that may
/// never have had its prompt has nothing to go on with.
#[test]
fn a_run_someone_else_decides_about_is_only_interrupted() {
    for case in ["taken over", "never sent"] {
        let (mut registry, _directory, spawn) = fixture();
        let run = if case == "never sent" {
            let accepted = registry.submit_agent(&Origin::User, &spawn, 1).unwrap();
            assert!(registry.claim_agent_dispatch(&accepted, 2).unwrap());
            accepted.run.id
        } else {
            at_work(&mut registry, &spawn).0
        };
        let agent = registry.agent_run(run).unwrap().agent;
        if case == "taken over" {
            registry.claim_agent_interaction(agent, None).unwrap();
        }
        assert_eq!(
            registry.cut_off_agent_runs(5, |_| false).unwrap(),
            0,
            "{case}"
        );
        registry.interrupt_unproven_agent_runs(6).unwrap();
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, State::Interrupted, "{case}");
        assert!(!registry.agent_run_was_cut_off(run).unwrap(), "{case}");
    }
}

/// Work someone asked to stop doesn't start again because its process ended
/// before it had. One whose provider refused to stop still goes on.
#[test]
fn a_run_asked_to_stop_does_not_go_on_after_a_cut() {
    for refused in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let chat = chat(&registry, run);
        registry.ask_agent_to_stop(chat, true).unwrap();
        if refused {
            registry.ask_agent_to_stop(chat, false).unwrap();
        }
        registry.interrupt_unproven_agent_runs(6).unwrap();
        assert_eq!(registry.agent_run_was_cut_off(run).unwrap(), refused);
        let state = registry.agent_run(run).unwrap().state;
        assert_eq!(state == State::Interrupted, !refused);
    }
}

fn crashed() -> ResultSummary {
    ResultSummary {
        diagnostic: Some(crate::agent_execution::ProviderExit::Status(3).diagnostic()),
        ..said("Half of it.", 1, 1)
    }
}

/// A provider that ends with a failure instead of confirming a stop did what
/// it was asked. One that refused to stop, or nobody asked to, failed.
#[test]
fn a_run_asked_to_stop_is_cancelled_when_its_provider_exits_instead() {
    for (asked, refused, expected) in [
        (true, false, State::Cancelled),
        (true, true, State::Failed),
        (false, false, State::Failed),
    ] {
        let (mut registry, _directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let chat = chat(&registry, run);
        if asked {
            registry.ask_agent_to_stop(chat, true).unwrap();
        }
        if refused {
            registry.ask_agent_to_stop(chat, false).unwrap();
        }
        report(&mut registry, run, State::Failed, crashed(), 6);
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, expected);
        // How the process ended stays known either way.
        assert_eq!(ended.result, crashed());
    }

    // A failure the provider reports itself is no exit.
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    registry
        .ask_agent_to_stop(chat(&registry, run), true)
        .unwrap();
    let result = ResultSummary {
        diagnostic: Some("API Error: Connection error.".into()),
        ..crashed()
    };
    report(&mut registry, run, State::Failed, result, 6);
    assert_eq!(registry.agent_run(run).unwrap().state, State::Failed);
}

/// Nor does a crash keep the turn an update stopped from going on after it.
#[test]
fn a_run_an_update_stopped_goes_on_though_its_provider_exits() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, queued) = at_work(&mut registry, &spawn);
    let agent = registry.agent_run(run).unwrap().agent;
    registry.mark_update_suspension(agent, 5).unwrap();
    report(&mut registry, run, State::Failed, crashed(), 6);
    assert_carries_on(&registry, &registry.agent_run(run).unwrap(), queued);
    assert!(registry.agent_run_resumes_after_update(run).unwrap());
}

fn stop_kept(registry: &Registry, run: RunId) -> u8 {
    registry
        .db
        .query_row(
            "SELECT stop_asked FROM agent_runs WHERE id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

/// A run already dispatched to its provider before `Started` arrives is marked
/// asked to stop, while a follow-up still queued unsent behind it is left alone.
#[test]
fn ask_agent_to_stop_marks_dispatched_accepted_run_without_touching_unsent_queue() {
    let (mut registry, _directory, spawn) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &spawn);
    report(
        &mut registry,
        first.run.id,
        State::Succeeded,
        Default::default(),
        3,
    );
    let chat = chat(&registry, first.run.id);
    let dispatched = registry
        .submit_agent(&Origin::User, &follow_up(first.agent.id, "dispatched"), 4)
        .unwrap()
        .run
        .id;
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(first.agent.id, "queued"), 5)
        .unwrap()
        .run
        .id;
    assert!(claim(&mut registry, dispatched, 6));
    assert_eq!(
        registry.agent_run(dispatched).unwrap().state,
        State::Accepted
    );
    assert_eq!(registry.agent_run(queued).unwrap().state, State::Accepted);

    registry.ask_agent_to_stop(chat, true).unwrap();
    assert_eq!(stop_kept(&registry, dispatched), 1);
    assert_eq!(stop_kept(&registry, queued), 0);

    // Refusing the stop clears it on the dispatched run too.
    registry.ask_agent_to_stop(chat, false).unwrap();
    assert_eq!(stop_kept(&registry, dispatched), 0);
    assert_eq!(stop_kept(&registry, queued), 0);

    // Returning a claimed run unsent to the queue clears stale `stop_asked`,
    // both for unstaged and claim-fenced releases.
    registry.ask_agent_to_stop(chat, true).unwrap();
    assert_eq!(stop_kept(&registry, dispatched), 1);
    assert!(registry.release_agent_dispatch(dispatched).unwrap());
    assert_eq!(stop_kept(&registry, dispatched), 0);

    let proof = match &source {
        HostedSession::Chat(session) => session.proof.as_ref().unwrap(),
        HostedSession::Terminal(_) => unreachable!(),
    };
    let accepted = Accepted {
        agent: registry.agent(first.agent.id).unwrap(),
        run: registry.agent_run(dispatched).unwrap(),
        created: true,
    };
    let staged = registry
        .claim_agent_dispatch_staged(&accepted, proof, 7)
        .unwrap()
        .unwrap();
    registry.ask_agent_to_stop(chat, true).unwrap();
    assert_eq!(stop_kept(&registry, dispatched), 1);
    assert!(
        registry
            .release_agent_dispatch_for_claim(dispatched, Some(&staged))
            .unwrap()
    );
    assert_eq!(stop_kept(&registry, dispatched), 0);
    assert!(
        !registry
            .release_agent_dispatch_for_claim(dispatched, Some(&staged))
            .unwrap()
    );
    assert!(claim(&mut registry, dispatched, 8));

    // A stop kept before `Started` survives into the running turn and keeps it
    // from auto-continuing if the daemon dies.
    registry.ask_agent_to_stop(chat, true).unwrap();
    assert_eq!(stop_kept(&registry, dispatched), 1);
    start(&mut registry, dispatched, 9);
    registry.interrupt_unproven_agent_runs(10).unwrap();
    assert!(!registry.agent_run_was_cut_off(dispatched).unwrap());
    assert_eq!(
        registry.agent_run(dispatched).unwrap().state,
        State::Interrupted
    );
    assert_eq!(registry.agent_run(queued).unwrap().state, State::Accepted);
    assert_eq!(stop_kept(&registry, queued), 0);
}

/// An older daemon kept no stop and no permission mode, so what was under way
/// there doesn't go on by itself. What starts afterwards does.
#[test]
fn a_run_from_before_stops_were_kept_does_not_go_on_after_a_cut() {
    let (mut registry, directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    crate::host::model::schema::downgrade(&path, 65).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(registry.agent_run(run).unwrap().state, State::Running);
    let other = Submit {
        idempotency_key: "another".into(),
        ..spawn
    };
    let (later, _source) = agent_in_a_turn(&mut registry, &other);
    assert_eq!(stop_kept(&registry, run), STOP_NOT_KNOWN);
    assert_eq!(stop_kept(&registry, later.run.id), 0);
    registry.interrupt_unproven_agent_runs(6).unwrap();
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Interrupted);
    assert!(!registry.agent_run_was_cut_off(run).unwrap());
    assert!(registry.agent_run_was_cut_off(later.run.id).unwrap());
}

/// A Stop, or a provider that refuses one, settles what wasn't known.
#[test]
fn a_run_from_before_stops_were_kept_can_be_asked_to_stop() {
    for asked in [true, false] {
        let (mut registry, directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        crate::host::model::schema::downgrade(&path, 65).unwrap();
        let mut registry = Registry::at(&path).unwrap();
        let chat = chat(&registry, run);
        registry.ask_agent_to_stop(chat, asked).unwrap();
        assert_eq!(stop_kept(&registry, run), u8::from(asked));
    }
}

/// Nobody is known to have stopped it, so it ends as its provider did.
#[test]
fn a_run_from_before_stops_were_kept_is_not_taken_for_a_stopped_one() {
    for (stopping, state, result, said) in [
        (
            false,
            State::Failed,
            crashed(),
            crashed().diagnostic.unwrap(),
        ),
        (
            true,
            State::Cancelled,
            ResultSummary::default(),
            super::super::STOPPED_WITH_DAEMON.to_owned(),
        ),
    ] {
        let (mut registry, directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        crate::host::model::schema::downgrade(&path, 65).unwrap();
        let mut registry = Registry::at(&path).unwrap();
        if stopping {
            registry.set_stopping();
        }
        report(&mut registry, run, state, result, 6);
        let ended = registry.agent_run(run).unwrap();
        assert_eq!(ended.state, state);
        assert_eq!(ended.result.diagnostic, Some(said));
    }
}

/// Nor does not knowing keep the turn an update stopped from going on after it.
#[test]
fn a_run_from_before_stops_were_kept_goes_on_after_an_update_though_its_provider_exits() {
    let (mut registry, directory, spawn) = fixture();
    let (run, queued) = at_work(&mut registry, &spawn);
    let agent = registry.agent_run(run).unwrap().agent;
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    crate::host::model::schema::downgrade(&path, 65).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(stop_kept(&registry, run), STOP_NOT_KNOWN);
    assert_eq!(
        registry.mark_update_suspension(agent, 5).unwrap(),
        Some(run)
    );
    report(&mut registry, run, State::Failed, crashed(), 6);
    assert_carries_on(&registry, &registry.agent_run(run).unwrap(), queued);
    assert!(registry.agent_run_resumes_after_update(run).unwrap());
}

/// Before it killed a daemon that keeps neither, an update noted that the run
/// was at work, which nobody had asked it to stop, and in which mode.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_run_a_killed_daemon_had_at_work_goes_on_in_its_permission_mode() {
    let (mut registry, directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let chat = chat(&registry, run);
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    crate::host::model::schema::downgrade(&path, 65).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    for ended in [TerminalId::new(), chat] {
        registry
            .continue_ended_agent(ended, Some("plan"), 5)
            .unwrap();
    }
    registry.interrupt_unproven_agent_runs(6).unwrap();
    let went_on = registry.agent_run(run).unwrap();
    assert_eq!(went_on.state, State::Accepted);
    assert!(registry.agent_run_resumes_after_update(run).unwrap());
    assert_eq!(
        registry.agent_chosen_mode(went_on.agent).unwrap(),
        Some("plan".into())
    );
}

/// It noted of a Codex agent that works on without that daemon that nobody was
/// seen stopping it. Its turn is known by when it was asked for.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_run_codex_works_on_without_its_killed_daemon_waits_for_that_turn() {
    for noted in [true, false] {
        let (mut registry, directory, spawn) = fixture();
        let (run, _queued) = at_work(&mut registry, &spawn);
        let chat = chat(&registry, run);
        let key = "UPDATE agent_runs SET record =
                       json_set(record, '$.provider_key', 'codex-request:cagents-10')
                   WHERE id = ?1";
        registry.db.execute(key, [run.to_string()]).unwrap();
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        crate::host::model::schema::downgrade(&path, 65).unwrap();
        let mut registry = Registry::at(&path).unwrap();
        if noted {
            for stayed in [TerminalId::new(), chat] {
                registry
                    .follow_codex_that_stayed(stayed, Some("plan"), 5)
                    .unwrap();
            }
        }
        registry.interrupt_unproven_agent_runs(6).unwrap();
        let after = registry.agent_run(run).unwrap();
        let turn = registry.uncounted_cut_turn(run).unwrap();
        let mode = registry.agent_chosen_mode(after.agent).unwrap();
        if noted {
            let asked_ms = after.started_ms.unwrap();
            assert_eq!(after.state, State::Accepted);
            assert_eq!(turn, Some(format!("codex-asked:{asked_ms}:5")));
            assert_eq!(mode.as_deref(), Some("plan"));
        } else {
            assert_eq!(after.state, State::Interrupted);
            assert_eq!((turn, mode), (None, None));
        }
    }
}

/// A turn that Codex has a name for keeps it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_codex_turn_that_has_a_name_is_not_told_by_its_time() {
    let (mut registry, _directory, spawn) = fixture();
    let (run, _queued) = at_work(&mut registry, &spawn);
    let chat = chat(&registry, run);
    let before = registry.agent_run(run).unwrap();
    registry
        .follow_codex_that_stayed(chat, Some("plan"), 5)
        .unwrap();
    assert_eq!(registry.agent_run(run).unwrap(), before);
}

/// An older daemon would send a cut off run on as one a limit stopped.
#[test]
fn downgrading_interrupts_a_cut_off_run_and_keeps_a_held_one() {
    let (mut registry, directory, spawn) = fixture();
    let (cut, _queued) = at_work(&mut registry, &spawn);
    cut_and_read(&mut registry, cut, 6, Some(said("Half of it.", 1, 1)));
    let other = Submit {
        idempotency_key: "another".into(),
        ..spawn
    };
    let (held, _source) = agent_in_a_turn(&mut registry, &other);
    report(&mut registry, held.run.id, State::Failed, limited(), 7);
    registry
        .choose_agent_mode(held.agent.id, Some("plan"))
        .unwrap();
    assert_eq!(
        registry.agent_chosen_mode(held.agent.id).unwrap(),
        Some("plan".into())
    );
    let other = Submit {
        idempotency_key: "a third".into(),
        ..other
    };
    let (updated, _source) = agent_in_a_turn(&mut registry, &other);
    let updated = updated.run.id;
    update(&mut registry, updated, 8, Some(said("Some.", 1, 1)));
    let before = registry.agent_run(cut).unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        crate::host::model::schema::downgrade(&path, 68).unwrap(),
        Some(crate::host::model::SCHEMA_VERSION)
    );
    let registry = Registry::at(&path).unwrap();
    let ended = registry.agent_run(cut).unwrap();
    assert_eq!(ended.state, State::Interrupted);
    assert_eq!(ended.revision, before.revision + 1);
    assert_eq!(ended.result.diagnostic, Some(format!("{CUT_OFF}.")));
    assert_eq!(ended.result.text, "Half of it.");
    assert!(registry.agent_run_is_held(held.run.id).unwrap());
    assert_eq!(registry.agent_chosen_mode(held.agent.id).unwrap(), None);
    let state = registry.agent_run(updated).unwrap().state;
    assert_eq!(state, State::Accepted);
    assert!(!registry.agent_run_is_held(updated).unwrap());
}

#[test]
fn a_run_that_could_not_be_sent_on_says_why() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, _queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let run = head.run.id;
    let chat = chat(&registry, run);
    assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
    assert!(claim(&mut registry, run, 6));
    let revision = registry.agent_run(run).unwrap().revision;
    registry
        .update_agent_run(
            run,
            revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some("its conversation is no longer open".into()),
                    ..Default::default()
                },
            },
            7,
        )
        .unwrap();
    let ended = registry.agent_run(run).unwrap();
    assert_eq!(ended.state, State::Failed);
    assert_eq!(ended.result.text, "partial");
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(
            "Stopped at a usage limit, and cagents could not carry it on: its conversation is no longer open"
        )
    );
}

/// An older daemon can't tell a held run from one an update stopped, so
/// downgrading ends it as the limit did.
#[test]
fn downgrading_fails_a_held_run_with_its_limit() {
    let (mut registry, directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    let held = registry.agent_run(head.run.id).unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        crate::host::model::schema::downgrade(&path, 65).unwrap(),
        Some(crate::host::model::SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    let left: u32 = db
        .query_row(
            "SELECT (SELECT count(*) FROM sqlite_schema WHERE name LIKE 'agent_run_limit%')
                 + (SELECT count(*) FROM agent_run_update_resumptions)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    drop(db);
    let registry = Registry::at(&path).unwrap();
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Failed);
    assert_eq!(ended.revision, held.revision + 1);
    assert_eq!(ended.result, limited());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// Older versions (both 0.2.19 and the release immediately preceding this one)
/// decode records that carry `ended_turn`, and if an older version writes one
/// back without the field this version reads it cleanly and behaves as before.
#[test]
fn older_and_newer_records_with_ended_turn_interoperate_cleanly() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
    struct SubmitBefore {
        #[serde(default)]
        name: Option<String>,
        destination: Destination,
        prompt: String,
        idempotency_key: String,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct LeftBefore {
        #[serde(flatten)]
        result: ResultSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trouble: Option<Trouble>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        went_on_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_key: Option<String>,
    }

    let (mut registry, directory, spawn) = fixture();
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let HostedSession::Chat(chat_session) = source else {
        unreachable!()
    };
    let instance = uuid::Uuid::new_v4();
    let turn = EndedTurn {
        instance,
        turn: 1,
        finished_at: Some(500),
    };
    let failed = Update::Finished {
        state: State::Failed,
        result: limited(),
    };
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &chat_session,
                head.run.id,
                &failed,
                500,
                false,
                Some(turn),
            )
            .unwrap(),
        (true, false)
    );
    assert!(registry.agent_run_is_held(head.run.id).unwrap());

    // The prior release's `Left` reads `agent_run_limits.result` with
    // `ended_turn` present, and writing it back without `ended_turn` leaves a
    // valid record this version handles as today.
    let raw_left: String = registry
        .db
        .query_row(
            "SELECT result FROM agent_run_limits WHERE run = ?1",
            [head.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(raw_left.contains("\"ended_turn\""), "{raw_left}");
    let decoded_old_left: LeftBefore = decode(&raw_left).unwrap();
    assert_eq!(decoded_old_left.result, limited());
    assert_eq!(decoded_old_left.trouble, None);
    assert_eq!(decoded_old_left.went_on_ms, None);
    assert!(decoded_old_left.prompt_key.is_some());
    let decoded_old_result: ResultSummary = decode(&raw_left).unwrap();
    assert_eq!(decoded_old_result, limited());
    let rewritten_old_left = encode(&decoded_old_left).unwrap();
    assert!(
        !rewritten_old_left.contains("ended_turn"),
        "{rewritten_old_left}"
    );
    registry
        .db
        .execute(
            "UPDATE agent_run_limits SET result = ?2 WHERE run = ?1",
            params![head.run.id.to_string(), rewritten_old_left],
        )
        .unwrap();
    let held = registry.held_agent_runs().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].ended_turn, None);
    // Giving up a held row rewritten without `ended_turn` uses caller fallback
    // when given, or behaves as before when None.
    assert!(
        registry
            .give_up_held_run(head.run.id, None, Some(turn), 600)
            .unwrap()
    );

    // Both 0.2.19 and the prior release decode `agent_runs.request` with
    // `$.ended_turn` present.
    let raw_request: String = registry
        .db
        .query_row(
            "SELECT request FROM agent_runs WHERE id = ?1",
            [head.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(raw_request.contains("\"ended_turn\""), "{raw_request}");
    let decoded_old_submit: SubmitBefore = decode(&raw_request).unwrap();
    assert_eq!(decoded_old_submit.name, spawn.name);
    assert_eq!(decoded_old_submit.destination, spawn.destination);
    assert_eq!(decoded_old_submit.prompt, spawn.prompt);
    assert_eq!(decoded_old_submit.idempotency_key, spawn.idempotency_key);
    let rewritten_old_request = encode(&decoded_old_submit).unwrap();
    assert!(!rewritten_old_request.contains("ended_turn"));

    // Also hold a second run with `ended_turn` and downgrade to schema 65
    // (0.2.19): downgrade succeeds and 0.2.19's `ResultSummary` and `Submit`
    // decode cleanly.
    let second_submit = Submit {
        idempotency_key: "second-held-downgrade".into(),
        ..spawn.clone()
    };
    let (second, second_source) = agent_in_a_turn(&mut registry, &second_submit);
    let HostedSession::Chat(second_chat) = second_source else {
        unreachable!()
    };
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &second_chat,
                second.run.id,
                &failed,
                700,
                false,
                Some(EndedTurn {
                    instance: uuid::Uuid::new_v4(),
                    turn: 3,
                    finished_at: Some(700),
                }),
            )
            .unwrap(),
        (true, false)
    );
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        crate::host::model::schema::downgrade(&path, 65).unwrap(),
        Some(crate::host::model::SCHEMA_VERSION)
    );
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.agent_run(second.run.id).unwrap().result, limited());
    let first_request: String = registry
        .db
        .query_row(
            "SELECT request FROM agent_runs WHERE id = ?1",
            [head.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let _: SubmitBefore = decode(&first_request).unwrap();
    let _: Submit = decode(&first_request).unwrap();
}

/// A repeated submit with the same idempotency key still matches the original
/// request after `$.ended_turn` is stamped on `agent_runs.request`.
#[test]
fn repeated_submit_matches_idempotency_key_with_ended_turn_present() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let HostedSession::Chat(chat_session) = source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(head.agent.id, None)
        .unwrap();
    let ended = EndedTurn {
        instance: uuid::Uuid::new_v4(),
        turn: 1,
        finished_at: Some(420),
    };
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &chat_session,
                head.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                420,
                false,
                Some(ended),
            )
            .unwrap(),
        (true, false)
    );
    let stamped: Option<String> = registry
        .db
        .query_row(
            "SELECT json_extract(request, '$.ended_turn') FROM agent_runs WHERE id = ?1",
            [head.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stamped.is_some(), "ended_turn should be stamped on request");

    let previous = registry
        .previous_agent_acceptance(&Origin::User, &spawn)
        .unwrap()
        .expect("repeated submit must find its original acceptance");
    assert!(!previous.created);
    assert_eq!(previous.run.id, head.run.id);

    let replayed = registry.submit_agent(&Origin::User, &spawn, 500).unwrap();
    assert!(!replayed.created);
    assert_eq!(replayed.run.id, head.run.id);

    let different = Submit {
        prompt: "different task".into(),
        ..spawn
    };
    assert!(
        registry
            .submit_agent(&Origin::User, &different, 501)
            .is_err()
    );
}

/// A legacy ended run without `$.ended_turn` behaves as before.
#[test]
fn legacy_ended_run_without_ended_turn_behaves_as_before() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let HostedSession::Chat(chat_session) = source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(head.agent.id, None)
        .unwrap();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &chat_session,
                head.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                500,
                false,
                None,
            )
            .unwrap(),
        (true, false)
    );
    let stamped: Option<String> = registry
        .db
        .query_row(
            "SELECT json_extract(request, '$.ended_turn') FROM agent_runs WHERE id = ?1",
            [head.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamped, None);
    assert!(
        !registry
            .agent_turn_ended(head.agent.id, uuid::Uuid::new_v4(), 1, 500, false)
            .unwrap()
    );
}

/// `agent_turn_ended` decides by `(instance, turn)`, ignores clock steps when
/// turns differ or match on a counted turn, uses `finished_at` only for a
/// refused-before-it-began turn with no newer turn number, skips stamping a
/// person's own console run, and stamps `stop_asked` cancellations.
#[test]
fn agent_turn_ended_decides_by_instance_and_turn_and_respects_console_runs() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let HostedSession::Chat(chat_session) = source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(head.agent.id, None)
        .unwrap();
    let instance = uuid::Uuid::new_v4();
    let other_instance = uuid::Uuid::new_v4();
    let ended = EndedTurn {
        instance,
        turn: 2,
        finished_at: Some(1_000_000),
    };
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &chat_session,
                head.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                1_000_000,
                false,
                Some(ended),
            )
            .unwrap(),
        (true, false)
    );
    // Different instance never matches.
    assert!(
        !registry
            .agent_turn_ended(head.agent.id, other_instance, 2, 1_000_000, false)
            .unwrap()
    );
    // Same or older turn stays ended regardless of forward or backward clock step.
    assert!(
        registry
            .agent_turn_ended(head.agent.id, instance, 1, 9_999_999, false)
            .unwrap()
    );
    assert!(
        registry
            .agent_turn_ended(head.agent.id, instance, 2, 9_999_999, false)
            .unwrap()
    );
    assert!(
        registry
            .agent_turn_ended(head.agent.id, instance, 2, 1, false)
            .unwrap()
    );
    // Newer turn goes on even after a huge backward clock step.
    assert!(
        !registry
            .agent_turn_ended(head.agent.id, instance, 3, 1, false)
            .unwrap()
    );
    // When refused before a turn began (same turn number), `finished_at` breaks the tie.
    assert!(
        registry
            .agent_turn_ended(head.agent.id, instance, 2, 1_000_000, true)
            .unwrap()
    );
    assert!(
        !registry
            .agent_turn_ended(head.agent.id, instance, 2, 1_000_001, true)
            .unwrap()
    );

    // A person's own console run (`interactive_run = Some(run)`) is NOT stamped.
    let console_submit = Submit {
        idempotency_key: "console-submit".into(),
        ..spawn.clone()
    };
    let (console_head, console_source) = agent_in_a_turn(&mut registry, &console_submit);
    let HostedSession::Chat(console_chat) = console_source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(console_head.agent.id, Some(console_head.run.id))
        .unwrap();
    let console_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &console_chat,
                console_head.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                2_000,
                false,
                Some(EndedTurn {
                    instance: console_instance,
                    turn: 1,
                    finished_at: Some(2_000),
                }),
            )
            .unwrap(),
        (true, false)
    );
    assert!(
        !registry
            .agent_turn_ended(console_head.agent.id, console_instance, 1, 2_000, false)
            .unwrap()
    );

    // A stop_asked cancellation of a usage-limit failure stamps `$.ended_turn`
    // in the same transaction.
    let stopped_submit = Submit {
        idempotency_key: "stop-asked-limit".into(),
        ..spawn
    };
    let (stopped_head, stopped_source) = agent_in_a_turn(&mut registry, &stopped_submit);
    let HostedSession::Chat(stopped_chat) = stopped_source else {
        unreachable!()
    };
    registry.ask_agent_to_stop(stopped_chat.id, true).unwrap();
    let stopped_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &stopped_chat,
                stopped_head.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                3_000,
                false,
                Some(EndedTurn {
                    instance: stopped_instance,
                    turn: 1,
                    finished_at: Some(3_000),
                }),
            )
            .unwrap(),
        (true, false)
    );
    assert_eq!(
        registry.agent_run(stopped_head.run.id).unwrap().state,
        State::Cancelled
    );
    assert!(
        registry
            .agent_turn_ended(stopped_head.agent.id, stopped_instance, 1, 3_000, false)
            .unwrap()
    );
}

/// `apply_run_update` merges caller `finished_at` on matching `(instance, turn)`,
/// prefers a new provider instance when a moved held run fails before starting,
/// skips stamping ordinary non-limit failures, and `note_*_turn_finished_at`
/// backfills `finished_at` once without overwriting an existing timestamp.
#[test]
fn ended_turn_backfill_moved_provider_failure_and_non_limit_exclusions() {
    let (mut registry, _directory, spawn) = fixture();

    // 1. Merging caller `finished_at` into a held run whose `Left.ended_turn`
    // was recorded before `publish_activity` populated `finished_at`.
    let (held, held_source) = agent_in_a_turn(&mut registry, &spawn);
    let HostedSession::Chat(held_chat) = held_source else {
        unreachable!()
    };
    let held_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &held_chat,
                held.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                500,
                false,
                Some(EndedTurn {
                    instance: held_instance,
                    turn: 1,
                    finished_at: None,
                }),
            )
            .unwrap(),
        (true, false)
    );
    assert!(
        registry
            .give_up_held_run(
                held.run.id,
                None,
                Some(EndedTurn {
                    instance: held_instance,
                    turn: 1,
                    finished_at: Some(555),
                }),
                600,
            )
            .unwrap()
    );
    assert!(
        registry
            .agent_turn_ended(held.agent.id, held_instance, 1, 555, true)
            .unwrap()
    );
    assert!(
        !registry
            .agent_turn_ended(held.agent.id, held_instance, 1, 556, true)
            .unwrap()
    );

    // 2. Backfilling `finished_at` on an ended run and on a held run once,
    // without overwriting an existing `finished_at`.
    let backfill_submit = Submit {
        idempotency_key: "backfill-ended".into(),
        ..spawn.clone()
    };
    let (backfill, backfill_source) = agent_in_a_turn(&mut registry, &backfill_submit);
    let HostedSession::Chat(backfill_chat) = backfill_source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(backfill.agent.id, None)
        .unwrap();
    let backfill_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &backfill_chat,
                backfill.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                700,
                false,
                Some(EndedTurn {
                    instance: backfill_instance,
                    turn: 1,
                    finished_at: None,
                }),
            )
            .unwrap(),
        (true, false)
    );
    let initial_finished: Option<i64> = registry
        .db
        .query_row(
            "SELECT json_extract(request, '$.ended_turn.finished_at') FROM agent_runs WHERE id = ?1",
            [backfill.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(initial_finished, None);
    registry
        .note_ended_turn_finished_at(backfill.agent.id, backfill_instance, 1, 777)
        .unwrap();
    registry
        .note_ended_turn_finished_at(backfill.agent.id, backfill_instance, 1, 888)
        .unwrap();
    let noted_finished: Option<i64> = registry
        .db
        .query_row(
            "SELECT json_extract(request, '$.ended_turn.finished_at') FROM agent_runs WHERE id = ?1",
            [backfill.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(noted_finished, Some(777));

    let held_backfill_submit = Submit {
        idempotency_key: "backfill-held".into(),
        ..spawn.clone()
    };
    let (held_backfill, held_backfill_source) =
        agent_in_a_turn(&mut registry, &held_backfill_submit);
    let HostedSession::Chat(held_backfill_chat) = held_backfill_source else {
        unreachable!()
    };
    let held_backfill_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &held_backfill_chat,
                held_backfill.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                900,
                false,
                Some(EndedTurn {
                    instance: held_backfill_instance,
                    turn: 2,
                    finished_at: None,
                }),
            )
            .unwrap(),
        (true, false)
    );
    registry
        .note_held_turn_finished_at(held_backfill.run.id, held_backfill_instance, 2, 999)
        .unwrap();
    registry
        .note_held_turn_finished_at(held_backfill.run.id, held_backfill_instance, 2, 1111)
        .unwrap();
    assert_eq!(
        registry
            .held_agent_runs()
            .unwrap()
            .into_iter()
            .find(|row| row.run == held_backfill.run.id)
            .and_then(|row| row.ended_turn),
        Some(EndedTurn {
            instance: held_backfill_instance,
            turn: 2,
            finished_at: Some(999),
        })
    );

    // 3. A moved held run that fails from a new provider instance before
    // `Update::Started` stamps the new instance rather than the retired one.
    let moved_submit = Submit {
        idempotency_key: "moved-held-provider-fail".into(),
        ..spawn.clone()
    };
    let (moved, moved_source) = agent_in_a_turn(&mut registry, &moved_submit);
    let HostedSession::Chat(moved_chat) = moved_source else {
        unreachable!()
    };
    let old_instance = uuid::Uuid::new_v4();
    let new_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &moved_chat,
                moved.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                1000,
                false,
                Some(EndedTurn {
                    instance: old_instance,
                    turn: 1,
                    finished_at: Some(1000),
                }),
            )
            .unwrap(),
        (true, false)
    );
    assert!(
        registry
            .carry_on_held_run(moved.run.id, moved_chat.id, "Go on")
            .unwrap()
    );
    assert!(claim(&mut registry, moved.run.id, 1001));
    registry
        .claim_agent_interaction(moved.agent.id, None)
        .unwrap();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &moved_chat,
                moved.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: limited(),
                },
                1100,
                false,
                Some(EndedTurn {
                    instance: new_instance,
                    turn: 0,
                    finished_at: Some(1100),
                }),
            )
            .unwrap(),
        (true, false)
    );
    assert!(
        registry
            .agent_turn_ended(moved.agent.id, new_instance, 0, 1100, true)
            .unwrap()
    );
    assert!(
        !registry
            .agent_turn_ended(moved.agent.id, old_instance, 1, 1000, false)
            .unwrap()
    );

    // 4. Ordinary non-limit failures do not stamp `$.ended_turn`.
    let non_limit_submit = Submit {
        idempotency_key: "ordinary-failure".into(),
        ..spawn
    };
    let (non_limit, non_limit_source) = agent_in_a_turn(&mut registry, &non_limit_submit);
    let HostedSession::Chat(non_limit_chat) = non_limit_source else {
        unreachable!()
    };
    registry
        .claim_agent_interaction(non_limit.agent.id, None)
        .unwrap();
    let non_limit_instance = uuid::Uuid::new_v4();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &non_limit_chat,
                non_limit.run.id,
                &Update::Finished {
                    state: State::Failed,
                    result: ResultSummary {
                        diagnostic: Some("tool execution failed".into()),
                        ..Default::default()
                    },
                },
                1200,
                false,
                Some(EndedTurn {
                    instance: non_limit_instance,
                    turn: 1,
                    finished_at: None,
                }),
            )
            .unwrap(),
        (true, false)
    );
    let stamped: Option<String> = registry
        .db
        .query_row(
            "SELECT json_extract(request, '$.ended_turn') FROM agent_runs WHERE id = ?1",
            [non_limit.run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamped, None);
    assert!(
        !registry
            .agent_turn_ended(non_limit.agent.id, non_limit_instance, 1, 1200, true)
            .unwrap()
    );
}

/// Non-automation `agent send` queued behind sign-in stays held across all 5
/// providers, surfaces the wait reason on both the held head and the queued
/// prompt behind it, and resumes once when released.
#[test]
fn non_automation_agent_send_behind_sign_in_stays_held_for_all_providers() {
    use crate::chat::{ACP_SIGN_IN_PREFIX, waiting_work::For};

    let cases = [
        (
            Provider::Claude,
            "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again",
            "Waiting for Claude Code sign-in",
        ),
        (
            Provider::Codex,
            "Your access token could not be refreshed. Please log in again.",
            "Waiting for Codex sign-in",
        ),
        (
            Provider::Antigravity,
            ACP_SIGN_IN_PREFIX,
            "Waiting for Antigravity sign-in",
        ),
        (
            Provider::Muse,
            ACP_SIGN_IN_PREFIX,
            "Waiting for Muse sign-in",
        ),
        (
            Provider::Omp,
            "authentication_error: invalid credentials",
            "Waiting for Oh My Pi sign-in",
        ),
    ];
    for (provider, diagnostic, expected_wait) in cases {
        let (mut registry, _directory, mut spawn) = fixture();
        let Destination::New(spec) = &mut spawn.destination else {
            unreachable!()
        };
        spec.provider = provider;
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
            .unwrap();
        report(
            &mut registry,
            head.run.id,
            State::Failed,
            ResultSummary {
                diagnostic: Some(diagnostic.into()),
                ..Default::default()
            },
            5,
        );

        assert!(
            registry.agent_run_is_held(head.run.id).unwrap(),
            "{provider:?}"
        );
        assert!(
            registry.queued_agent_runs().unwrap().is_empty(),
            "{provider:?}"
        );
        assert_eq!(
            registry.run_ahead_of(queued.run.id).unwrap(),
            Some(head.run.id),
            "{provider:?}"
        );
        let held = registry.held_agent_runs().unwrap();
        assert_eq!(held.len(), 1, "{provider:?}");
        assert_eq!(held[0].cause, Cause::SignIn, "{provider:?}");
        assert!(held[0].may_go_on, "{provider:?}");

        // The held head already started on the provider, so it stays marked
        // for continuation rather than re-sending its original prompt.
        assert!(
            registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap(),
            "{provider:?}"
        );
        let head_run = registry.agent_run(head.run.id).unwrap();
        let head_wait = registry
            .agent_run_wait_diagnostic(&head_run)
            .unwrap()
            .expect("held head has wait diagnostic");
        assert!(
            head_wait.contains(expected_wait),
            "{provider:?}: {head_wait}"
        );

        // `standing_agent_run` returns the latest queued run, and its wait
        // diagnostic surfaces the blocking head reason.
        let standing = registry.standing_agent_run(head.agent.id).unwrap();
        assert_eq!(standing.id, queued.run.id, "{provider:?}");
        let queued_wait = registry
            .agent_run_wait_diagnostic(&standing)
            .unwrap()
            .expect("queued run behind held head surfaces wait diagnostic");
        assert!(
            queued_wait.starts_with("Queued behind an earlier run: ")
                && queued_wait.contains(expected_wait),
            "{provider:?}: {queued_wait}"
        );

        // Waiting work behind sign-in is classified as For::Access and stays
        // withdrawable.
        let waiting = registry.waiting_agent_runs(head.agent.id).unwrap();
        assert_eq!(waiting.len(), 1, "{provider:?}");
        assert_eq!(
            (waiting[0].id, waiting[0].waits),
            (queued.run.id, For::Access)
        );

        // Releasing carries on the head once, then lets the queued prompt go.
        let chat_id = chat(&registry, head.run.id);
        assert!(
            registry
                .carry_on_held_run(head.run.id, chat_id, crate::chat::CONTINUE_SIGNED_IN)
                .unwrap()
        );
        assert!(claim(&mut registry, head.run.id, 6));
        assert!(!claim(&mut registry, head.run.id, 6));
        start(&mut registry, head.run.id, 7);
        report(
            &mut registry,
            head.run.id,
            State::Succeeded,
            Default::default(),
            8,
        );
        assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);
        assert_eq!(registry.agent_run_wait_diagnostic(&standing).unwrap(), None);
    }
}

/// Non-automation `agent send` behind AccountLimit or NoAllowance stays held
/// for Antigravity, Muse (402 NoAllowance), and Oh My Pi even when no reset
/// timestamp is reported.
#[test]
fn non_automation_agent_send_behind_usage_or_no_allowance_stays_held_for_other_providers() {
    use crate::chat::{ACP_NO_ALLOWANCE_PREFIX, waiting_work::For};

    let muse_no_allowance =
        format!("{ACP_NO_ALLOWANCE_PREFIX}No active subscription on this account");
    let cases = [
        (
            Provider::Antigravity,
            "quota exceeded for this model",
            false,
            "Waiting for Antigravity usage",
        ),
        (
            Provider::Muse,
            muse_no_allowance.as_str(),
            true,
            "has no usage allowance",
        ),
        (
            Provider::Omp,
            "rate_limit_error: quota exceeded",
            false,
            "Waiting for Oh My Pi usage",
        ),
    ];
    for (provider, diagnostic, expected_no_allowance, expected_wait) in cases {
        let (mut registry, _directory, mut spawn) = fixture();
        let Destination::New(spec) = &mut spawn.destination else {
            unreachable!()
        };
        spec.provider = provider;
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
            .unwrap();
        report(
            &mut registry,
            head.run.id,
            State::Failed,
            ResultSummary {
                diagnostic: Some(diagnostic.into()),
                ..Default::default()
            },
            5,
        );

        assert!(
            registry.agent_run_is_held(head.run.id).unwrap(),
            "{provider:?}"
        );
        assert!(
            registry.queued_agent_runs().unwrap().is_empty(),
            "{provider:?}"
        );
        let held = registry.held_agent_runs().unwrap();
        assert_eq!(held.len(), 1, "{provider:?}");
        assert_eq!(held[0].cause, Cause::Usage, "{provider:?}");
        assert_eq!(held[0].no_allowance, expected_no_allowance, "{provider:?}");

        let standing = registry.standing_agent_run(head.agent.id).unwrap();
        assert_eq!(standing.id, queued.run.id, "{provider:?}");
        let wait = registry
            .agent_run_wait_diagnostic(&standing)
            .unwrap()
            .expect("queued run surfaces usage/no-allowance wait diagnostic");
        assert!(wait.contains(expected_wait), "{provider:?}: {wait}");

        let waiting = registry.waiting_agent_runs(head.agent.id).unwrap();
        assert_eq!(waiting.len(), 1, "{provider:?}");
        assert_eq!(
            (waiting[0].id, waiting[0].waits),
            (queued.run.id, For::Usage)
        );
    }
}

/// A launch or reopen failure (`Settler::Daemon` / `Cause::Start`) holds Run 1
/// unsent with a clear wait diagnostic instead of cascading Run 2+, remains
/// withdrawable, and runs once when released.
#[test]
fn non_automation_launch_failure_holds_unsent_run_and_is_withdrawable_or_resumable() {
    use crate::chat::{failure::provider_not_installed, waiting_work::For};

    // Case 1: Reopen failure on an existing agent (with bound chat session).
    let (mut registry, _directory, spawn) = fixture();
    let (first, _source) = agent_in_a_turn(&mut registry, &spawn);
    report(
        &mut registry,
        first.run.id,
        State::Succeeded,
        Default::default(),
        3,
    );
    let head = registry
        .submit_agent(&Origin::User, &follow_up(first.agent.id, "reopen-1"), 4)
        .unwrap();
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(first.agent.id, "reopen-2"), 5)
        .unwrap();
    let reopen_err = format!(
        "Cannot reopen the agent's conversation: {}",
        provider_not_installed("claude")
    );
    let rev = registry.agent_run(head.run.id).unwrap().revision;
    registry
        .update_agent_run(
            head.run.id,
            rev,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some(reopen_err),
                    ..Default::default()
                },
            },
            6,
        )
        .unwrap();

    assert!(registry.agent_run_is_held(head.run.id).unwrap());
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert_eq!(registry.agent_run(head.run.id).unwrap().provider_key, None);
    assert!(registry.queued_agent_runs().unwrap().is_empty());
    assert_eq!(
        registry.run_ahead_of(queued.run.id).unwrap(),
        Some(head.run.id)
    );
    let held = registry.held_agent_runs().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].cause, Cause::Start);
    assert!(held[0].session.is_some());

    // Both the held unsent head and the queued follow-up appear in
    // `waiting_agent_runs` as For::Access and are withdrawable.
    let waiting = registry.waiting_agent_runs(first.agent.id).unwrap();
    assert_eq!(
        waiting
            .iter()
            .map(|run| (run.id, run.waits))
            .collect::<Vec<_>>(),
        vec![(head.run.id, For::Access), (queued.run.id, For::Access)]
    );

    let standing = registry.standing_agent_run(first.agent.id).unwrap();
    let wait = registry
        .agent_run_wait_diagnostic(&standing)
        .unwrap()
        .expect("queued run behind held start failure says why");
    assert!(
        wait.starts_with(
            "Queued behind an earlier run: Waiting because Claude Code could not start"
        ),
        "{wait}"
    );

    // Releasing clears the pinned session (`goes_on_in == None`) so the queue
    // dispatcher can reopen the conversation and send the prompt once.
    assert!(registry.release_held_run(head.run.id, "").unwrap());
    assert!(!registry.agent_run_is_held(head.run.id).unwrap());
    assert_eq!(registry.held_run_goes_on_in(head.run.id).unwrap(), None);
    assert_eq!(registry.held_run_prompt(head.run.id).unwrap(), None);
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert!(claim(&mut registry, head.run.id, 7));
    assert!(!claim(&mut registry, head.run.id, 7));
    start(&mut registry, head.run.id, 8);
    report(
        &mut registry,
        head.run.id,
        State::Succeeded,
        Default::default(),
        9,
    );
    assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);

    // Case 2: Initial launch failure before any session is bound, withdrawn
    // via `drop_waiting_run`.
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(head.agent.id, "after"), 11)
        .unwrap();
    registry
        .update_agent_run(
            head.run.id,
            1,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some("Cannot start claude: Permission denied (os error 13)".into()),
                    ..Default::default()
                },
            },
            12,
        )
        .unwrap();
    assert!(registry.agent_run_is_held(head.run.id).unwrap());
    let held = registry.held_agent_runs().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].cause, Cause::Start);
    assert_eq!(held[0].session, None);
    assert!(held[0].may_go_on);

    // Withdrawing the held head cancels it cleanly and unblocks the queue.
    let dropped = registry
        .drop_waiting_run(
            head.agent.id,
            head.run.id,
            false,
            "Withdrawn by user",
            "agent",
            None,
            None,
            13,
        )
        .unwrap();
    assert!(dropped.is_some());
    assert_eq!(
        registry.agent_run(head.run.id).unwrap().state,
        State::Cancelled
    );
    assert!(!registry.agent_run_is_held(head.run.id).unwrap());
    assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);

    // Case 3: A single brand-new agent launch failure with nothing else queued
    // behind it settles immediately as Failed instead of staying held.
    let (mut registry, _directory, spawn) = fixture();
    let solo = registry.submit_agent(&Origin::User, &spawn, 20).unwrap();
    registry
        .update_agent_run(
            solo.run.id,
            1,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some(provider_not_installed("claude")),
                    ..Default::default()
                },
            },
            21,
        )
        .unwrap();
    assert!(!registry.agent_run_is_held(solo.run.id).unwrap());
    assert_eq!(
        registry.agent_run(solo.run.id).unwrap().state,
        State::Failed
    );
    assert!(registry.held_agent_runs().unwrap().is_empty());
}

/// Ordinary failures, provider crashes, and Stop MUST still settle immediately
/// and let queued `agent send` prompts behind them advance as before.
#[test]
fn ordinary_failure_crash_and_stop_still_advance_the_queue() {
    for (label, state, stop_asked, diagnostic) in [
        (
            "ordinary failure",
            State::Failed,
            false,
            "The model rejected the request",
        ),
        (
            "provider crash",
            State::Failed,
            false,
            "Provider exited with exit status: 1\nProvider stderr (last 16 KiB): fatal boom",
        ),
        ("user stop", State::Cancelled, true, "Stopped by user"),
    ] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
            .unwrap();
        if stop_asked {
            let chat_id = chat(&registry, head.run.id);
            registry.ask_agent_to_stop(chat_id, true).unwrap();
        }
        report(
            &mut registry,
            head.run.id,
            state,
            ResultSummary {
                diagnostic: Some(diagnostic.into()),
                ..Default::default()
            },
            5,
        );
        assert!(
            !registry.agent_run_is_held(head.run.id).unwrap(),
            "{label} must not hold the run"
        );
        assert_eq!(
            registry.agent_run(head.run.id).unwrap().state,
            state,
            "{label}"
        );
        assert_eq!(
            registry.run_ahead_of(queued.run.id).unwrap(),
            None,
            "{label} must advance queued work"
        );
    }
}

/// An unsent OMP prompt refusal holds as unsent (no double-send), while a
/// started run on any provider never reverts to unsent.
#[test]
fn omp_refused_before_turn_holds_unsent_while_started_run_never_double_sends() {
    let (mut registry, _directory, mut spawn) = fixture();
    let Destination::New(spec) = &mut spawn.destination else {
        unreachable!()
    };
    spec.provider = Provider::Omp;
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    report(
        &mut registry,
        head.run.id,
        State::Failed,
        ResultSummary {
            diagnostic: Some(format!(
                "{OMP_PROMPT_REFUSED} authentication_error: invalid api key"
            )),
            ..Default::default()
        },
        5,
    );
    assert!(registry.agent_run_is_held(head.run.id).unwrap());
    let held = registry.agent_run(head.run.id).unwrap();
    assert_eq!(held.provider_key, None);
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );

    // Once it starts a real turn and later hits sign-in, it must stay in
    // continuation mode (`resumes_after_update == true`) and never re-send its
    // original prompt.
    let chat_id = chat(&registry, head.run.id);
    assert!(
        registry
            .carry_on_held_run(head.run.id, chat_id, crate::chat::CONTINUE_SIGNED_IN)
            .unwrap()
    );
    assert!(claim(&mut registry, head.run.id, 6));
    start(&mut registry, head.run.id, 7);
    report(
        &mut registry,
        head.run.id,
        State::Failed,
        ResultSummary {
            text: "partial answer".into(),
            diagnostic: Some("authentication_error: token expired".into()),
            ..Default::default()
        },
        8,
    );
    assert!(registry.agent_run_is_held(head.run.id).unwrap());
    assert!(
        registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert!(
        registry
            .agent_run(head.run.id)
            .unwrap()
            .provider_key
            .is_some()
    );
}

/// A held run marked `WAITS_FOR_NEWER` must never have `agent_run_wait_diagnostic`
/// contradict it by claiming it goes on by itself once usage/sign-in returns.
#[test]
fn wait_diagnostic_respects_waits_for_newer_holds() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued) = stopped_at_limit(&mut registry, &spawn, 5);
    registry
        .db
        .execute(
            "INSERT INTO holds(subject, feature) VALUES (?1, 'a later one')",
            [head.run.id.to_string()],
        )
        .unwrap();

    let held_run = registry.agent_run(head.run.id).unwrap();
    assert_eq!(
        registry.agent_run_wait_diagnostic(&held_run).unwrap(),
        None,
        "note_cut already reports WAITS_FOR_NEWER for the held run itself"
    );

    let standing = registry.standing_agent_run(head.agent.id).unwrap();
    assert_eq!(standing.id, queued);
    let queued_wait = registry
        .agent_run_wait_diagnostic(&standing)
        .unwrap()
        .expect("queued run behind newer-held head says why");
    assert!(
        queued_wait.contains(crate::agent_execution::WAITS_FOR_NEWER),
        "{queued_wait}"
    );
    assert!(
        !queued_wait.contains("once usage is back"),
        "must not claim automatic continuation on this version: {queued_wait}"
    );
}
