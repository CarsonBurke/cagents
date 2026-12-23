use super::*;
use crate::{
    github_identity::{GitHubRepoKey, PullRequestKey},
    model::AgentId,
    work::next_step::Ready,
};

const NOW: u64 = 1_800_000_000_000;
/// Since when an agent at rest has been.
const RESTED: u64 = NOW - 10 * 60_000;

fn subject(number: u64) -> Subject {
    let repository = GitHubRepoKey::new("github.com", None, "acme", "app").unwrap();
    Subject::Issue(PullRequestKey::new(repository, number).unwrap())
}

fn asked(start: Started) -> Asked {
    Asked {
        id: Uuid::from_u128(1),
        project: "/app/.git".into(),
        words: "Fix this".into(),
        added: None,
        goal: Goal::PullRequest,
        subject: Some(subject(812)),
        agent: Some(AgentId::new()),
        start,
        asked_at_unix_ms: 1,
        seen_at_unix_ms: None,
    }
}

const READY: NextStep = NextStep::ReadyToMerge(Ready {
    reviewed: false,
    checked: true,
});

fn pull_request(step: NextStep) -> PullRequestNow {
    PullRequestNow {
        number: 840,
        state: PullRequestState::Open,
        draft: false,
        head: "3f2c1ab09d".into(),
        closes: true,
        step: Some(step),
        sent_back: true,
        against: Vec::new(),
    }
}

fn with(step: NextStep, change: impl FnOnce(&mut PullRequestNow)) -> PullRequestNow {
    let mut pull_request = pull_request(step);
    change(&mut pull_request);
    pull_request
}

fn issue(pull_requests: Vec<PullRequestNow>) -> Option<Facts> {
    Some(Facts {
        read_at_unix_ms: NOW - 1_000,
        subject: SubjectNow::OpenIssue,
        pull_requests,
    })
}

fn settled(subject: SubjectNow) -> Option<Facts> {
    Some(Facts {
        subject,
        ..issue(Vec::new()).unwrap()
    })
}

const RESTS: Agent = Agent::Rests {
    since_unix_ms: RESTED,
    ended_at_unix_ms: RESTED,
};

/// An open issue nobody is on, whose turn hasn't come.
fn unstarted() -> Seen {
    Seen {
        request: Asked {
            agent: None,
            ..asked(Started::Waiting { until: None })
        },
        facts: issue(Vec::new()),
        agent: Agent::Unread,
        hold: Hold::Free,
        answered_at_unix_ms: None,
    }
}

/// An issue whose agent was started, with what GitHub says of it.
fn started(agent: Agent, facts: Option<Facts>) -> Seen {
    Seen {
        request: asked(Started::Started),
        facts,
        agent,
        hold: Hold::Free,
        answered_at_unix_ms: None,
    }
}

fn fresh() -> Item {
    Item::new(Uuid::new_v4())
}

fn at_work() -> Item {
    Item {
        state: State::Working { waits: None },
        turn_at_unix_ms: Some(1),
        ..fresh()
    }
}

fn at(state: State) -> Item {
    Item { state, ..at_work() }
}

fn told(facts: &str, at_unix_ms: u64) -> FollowUp {
    FollowUp {
        message: MessageId::new(),
        at_unix_ms,
        facts: facts.into(),
        posted: true,
    }
}

fn batch(items: Vec<Item>) -> Batch {
    Batch {
        id: Uuid::from_u128(9),
        at_unix_ms: 1,
        at_a_time: DEFAULT_AT_A_TIME,
        items,
        paused: false,
        fruitless: 0,
        stopped_at_unix_ms: None,
    }
}

fn step(item: Item, seen: Seen) -> Step {
    let mut plan = plan(&batch(vec![item]), &[seen], NOW);
    plan.steps.remove(0)
}

fn state(item: Item, seen: Seen) -> State {
    let step = step(item, seen);
    assert_eq!(step.act, None, "{:?}", step.state);
    step.state
}

fn sent(step: &Step) -> &str {
    match &step.act {
        Some(Act::FollowUp { facts }) => facts,
        act => panic!("{act:?} at {:?}", step.state),
    }
}

const fn needs_you(why: Why) -> State {
    State::NeedsYou { why }
}

const NO_PULL_REQUEST: &str = "#812 is open. No open pull request would close it.";

fn starts(plan: &Plan) -> Vec<usize> {
    let steps = plan.steps.iter().enumerate();
    steps
        .filter(|(_, step)| step.act == Some(Act::Start))
        .map(|(position, _)| position)
        .collect()
}

#[test]
fn as_many_start_as_there_are_places_and_in_order() {
    let fill = |mut items: Vec<Item>, mut seen: Vec<Seen>| {
        items.extend((0..5).map(|_| fresh()));
        seen.extend((0..5).map(|_| unstarted()));
        starts(&plan(&batch(items), &seen, NOW))
    };
    assert_eq!(fill(vec![], vec![]), [0, 1, 2]);

    let working = || started(Agent::Working, issue(vec![]));
    let waits = |on| {
        let since_unix_ms = RESTED;
        started(Agent::Waits { on, since_unix_ms }, issue(vec![]))
    };
    let rests = |step| started(RESTS, issue(vec![pull_request(step)]));
    // One that will go on by itself keeps its place, and so do its checks.
    for (seen, holds) in [
        (working(), true),
        (waits(Wait::Background), true),
        (waits(Wait::Usage), true),
        (waits(Wait::Wakeup), false),
        (rests(NextStep::UnderWay(Going::ChecksRunning(1))), true),
        (rests(NextStep::UnderWay(Going::SentBack)), true),
        (rests(NextStep::UnderWay(Going::AwaitsReview)), false),
        (rests(READY), false),
        (started(Agent::Asks, issue(vec![])), false),
        (
            Seen {
                request: asked(Started::Starting),
                ..unstarted()
            },
            true,
        ),
        // Its turn came, and it waits for usage to start with.
        (
            Seen {
                request: asked(Started::Waiting {
                    until: Some(NOW + 1),
                }),
                ..unstarted()
            },
            true,
        ),
    ] {
        let expected: &[usize] = if holds { &[1, 2] } else { &[1, 2, 3] };
        let says = format!("{seen:?}");
        assert_eq!(fill(vec![at_work()], vec![seen]), expected, "{says}");
    }
}

#[test]
fn a_ready_one_that_conflicts_goes_before_those_not_started() {
    let ready = at(State::Ready {
        pull_requests: vec![840],
    });
    let conflicts = pull_request(NextStep::NeedsYou(Need::Conflicts));
    let mut items = vec![fresh(), fresh(), fresh()];
    items.push(ready);
    let mut seen = vec![unstarted(), unstarted(), unstarted()];
    seen.push(started(RESTS, issue(vec![conflicts])));
    let plan = plan(&batch(items), &seen, NOW);
    assert_eq!(plan.steps[3].state, State::working(Wait::SendBack));
    assert_eq!(starts(&plan), [0, 1]);
}

#[test]
fn nothing_new_starts_while_six_questions_wait() {
    let look = |questions: usize| {
        let mut items: Vec<_> = (0..questions).map(|_| at_work()).collect();
        let mut seen: Vec<_> = items
            .iter()
            .map(|_| started(Agent::Asks, issue(vec![])))
            .collect();
        items.push(fresh());
        seen.push(unstarted());
        let mut batch = batch(items);
        let plan = plan(&batch, &seen, NOW);
        for (item, step) in batch.items.iter_mut().zip(&plan.steps) {
            item.take(step, NOW);
        }
        (starts(&plan).len(), batch.line())
    };
    assert_eq!(look(5).0, 1);
    assert_eq!(
        look(6),
        (
            0,
            "0 of 7 finished · 6 need you · 1 waiting · starts more once you answer".into()
        )
    );
}

#[test]
fn one_starts_only_on_what_is_known_and_when_nobody_has_it() {
    let waiting = State::Waiting {
        on: None,
        until: None,
    };
    let stale = || {
        let mut facts = issue(vec![]).unwrap();
        facts.read_at_unix_ms = NOW - FRESH_FOR_MS - 1;
        Some(facts)
    };
    let but = |change: fn(&mut Seen)| {
        let mut seen = unstarted();
        change(&mut seen);
        state(fresh(), seen)
    };
    assert_eq!(but(|seen| seen.facts = None), waiting);
    assert_eq!(but(|seen| seen.hold = Hold::Unread), waiting);
    assert_eq!(but(|seen| seen.request.goal = Goal::Unknown), waiting);
    let old = Seen {
        facts: stale(),
        ..unstarted()
    };
    assert_eq!(state(fresh(), old), waiting);
    assert_eq!(
        but(|seen| seen.hold = Hold::By(HeldBy::PullRequest { number: 7 })),
        State::LeftOut {
            by: HeldBy::PullRequest { number: 7 },
            closed: false
        }
    );
    assert_eq!(
        but(|seen| seen.facts = settled(SubjectNow::ClosedByCommit)),
        State::Finished {
            by: FinishedBy::Commit
        }
    );
    // An answer is still wanted about a closed issue.
    let mut question = unstarted();
    question.request.goal = Goal::Answer;
    question.facts = settled(SubjectNow::ClosedOtherwise);
    assert_eq!(step(fresh(), question).act, Some(Act::Start));
}

#[test]
fn a_start_that_was_cut_short_is_asked_for_again_and_no_other_is_made() {
    // Its turn was written down, and then the daemon stopped.
    let starting = || at(State::Starting);
    let again = step(starting(), unstarted());
    assert_eq!(again.act, Some(Act::Start));
    let mut seen = unstarted();
    // The start has it from here.
    seen.request.start = Started::Starting;
    assert_eq!(state(starting(), seen.clone()), State::Starting);
    seen.request.start = Started::Waiting {
        until: Some(NOW + 1),
    };
    assert_eq!(
        state(starting(), seen.clone()),
        State::Waiting {
            on: Some(Wait::Usage),
            until: Some(NOW + 1)
        }
    );
    seen.request.start = Started::Failed {
        reason: "Signed out".into(),
    };
    assert_eq!(
        state(starting(), seen),
        needs_you(Why::NotStarted {
            reason: "Signed out".into()
        })
    );
}

#[test]
fn github_says_when_an_item_is_finished_whatever_its_agent_does() {
    for (subject, expected) in [
        (
            SubjectNow::ClosedByPullRequest(840),
            State::Finished {
                by: FinishedBy::PullRequest { number: 840 },
            },
        ),
        (
            SubjectNow::ClosedByCommit,
            State::Finished {
                by: FinishedBy::Commit,
            },
        ),
        (SubjectNow::ClosedOtherwise, State::ClosedUnmerged),
        (SubjectNow::Missing, needs_you(Why::Missing)),
    ] {
        for agent in [Agent::Working, Agent::Asks, RESTS, Agent::Unread] {
            let seen = started(agent, settled(subject));
            assert_eq!(state(at_work(), seen), expected);
        }
    }
    let itself = |now| {
        let facts = Facts {
            subject: SubjectNow::PullRequest,
            ..issue(vec![with(READY, |it| it.state = now)]).unwrap()
        };
        state(at_work(), started(RESTS, Some(facts)))
    };
    assert_eq!(
        itself(PullRequestState::Merged),
        State::Finished {
            by: FinishedBy::PullRequest { number: 840 }
        }
    );
    assert_eq!(itself(PullRequestState::Closed), State::ClosedUnmerged);
}

#[test]
fn an_agent_at_rest_waits_is_ready_or_needs_the_person_by_its_pull_request() {
    use NextStep::{NeedsYou, UnderWay};
    let base = SendBack::FailsOnBase {
        check: "test".into(),
        base: "main".into(),
    };
    let problem = SendBack::Fails {
        check: "clippy".into(),
        tries: 2,
    };
    let working = State::working;
    let ready = State::Ready {
        pull_requests: vec![840],
    };
    let on_base = needs_you(Why::FailsOnBase { number: 840 });
    for (says, expected) in [
        (READY, ready),
        (UnderWay(Going::ChecksRunning(2)), working(Wait::Checks)),
        (UnderWay(Going::ChecksMayStart), working(Wait::Checks)),
        (UnderWay(Going::Unread), working(Wait::GitHub)),
        (UnderWay(Going::Comparing), working(Wait::GitHub)),
        (UnderWay(Going::Limited(None)), working(Wait::Usage)),
        (UnderWay(Going::SentBack), working(Wait::SendBack)),
        // Those that are sent back are never written about here.
        (NeedsYou(Need::ChecksFailed(1)), working(Wait::SendBack)),
        (NeedsYou(Need::Conflicts), working(Wait::SendBack)),
        (NeedsYou(Need::ChangesRequested), working(Wait::SendBack)),
        (
            NeedsYou(Need::Problem(problem.clone())),
            needs_you(Why::Problem { problem }),
        ),
        (NeedsYou(Need::Answer), State::Asks),
        (UnderWay(Going::FailsOnBase(base)), on_base.clone()),
        (
            UnderWay(Going::AwaitsReview),
            needs_you(Why::AwaitsReview { number: 840 }),
        ),
    ] {
        let facts = issue(vec![pull_request(says)]);
        assert_eq!(state(at_work(), started(RESTS, facts)), expected);
    }
    // Nobody sends this one back, and all that fails does so on its base.
    let failing = with(NeedsYou(Need::ChecksFailed(1)), |it| it.sent_back = false);
    let seen = started(RESTS, issue(vec![failing]));
    assert_eq!(state(at_work(), seen), on_base);

    let merged = with(READY, |it| it.state = PullRequestState::Merged);
    let seen = started(RESTS, issue(vec![merged.clone()]));
    assert_eq!(
        state(at_work(), seen),
        needs_you(Why::MergedIssueOpen { number: 840 })
    );
    // Another of its pull requests is still open.
    let seen = started(RESTS, issue(vec![merged, pull_request(READY)]));
    assert!(matches!(state(at_work(), seen), State::Ready { .. }));
}

#[test]
fn a_draft_with_nothing_else_against_it_is_done_and_waits_for_a_look() {
    let draft = |step| issue(vec![with(step, |it| it.draft = true)]);
    let ready = |seen| State::DraftReady {
        pull_requests: vec![840],
        result_at_unix_ms: RESTED,
        seen,
    };
    let mut seen = started(RESTS, draft(READY));
    assert_eq!(state(at_work(), seen.clone()), ready(false));
    seen.request.seen_at_unix_ms = Some(RESTED);
    assert_eq!(state(at_work(), seen.clone()), ready(true));
    seen.facts = draft(NextStep::UnderWay(Going::AwaitsReview));
    assert_eq!(state(at_work(), seen.clone()), ready(true));
    // One that is to land has further to go.
    seen.request.goal = Goal::Landed;
    assert_eq!(
        sent(&step(at_work(), seen)),
        "#812 is open. Pull request #840 is open at 3f2c1ab; it is a draft."
    );
    let failing = with(NextStep::NeedsYou(Need::ChecksFailed(1)), |it| {
        it.draft = true;
        it.sent_back = false;
        it.against = vec![Against::Failed {
            check: "clippy".into(),
        }];
    });
    assert_eq!(
        sent(&step(at_work(), started(RESTS, issue(vec![failing])))),
        "#812 is open. Pull request #840 is open at 3f2c1ab; it is a draft; its check `clippy` failed."
    );
}

#[test]
fn an_answer_or_a_mockup_is_its_ended_turn() {
    let mut seen = started(RESTS, None);
    seen.request.goal = Goal::Answer;
    let look = State::Look {
        result_at_unix_ms: RESTED,
    };
    assert_eq!(state(at_work(), seen.clone()), look);
    seen.request.seen_at_unix_ms = Some(NOW);
    assert_eq!(
        state(at_work(), seen),
        State::Finished {
            by: FinishedBy::Look
        }
    );
}

#[test]
fn an_agent_is_told_how_things_stand_and_nothing_else() {
    let says = |goal, pull_requests| {
        let mut seen = started(RESTS, issue(pull_requests));
        seen.request.goal = goal;
        sent(&step(at_work(), seen)).to_owned()
    };
    assert_eq!(says(Goal::PullRequest, vec![]), NO_PULL_REQUEST);
    let failed = |names: &[&str]| {
        with(NextStep::NeedsYou(Need::ChecksFailed(1)), |it| {
            it.sent_back = false;
            it.closes = false;
            it.against = names
                .iter()
                .map(|name| Against::Failed {
                    check: (*name).into(),
                })
                .collect();
        })
    };
    assert_eq!(
        says(Goal::PullRequest, vec![failed(&["clippy"])]),
        "#812 is open. Pull request #840 is open at 3f2c1ab; its check `clippy` failed. \
         Merging it doesn't close #812."
    );
    assert!(
        says(
            Goal::PullRequest,
            vec![failed(&["a", "b", "c", "d", "e", "f", "g"])]
        )
        .contains("its checks `a`, `b`, `c`, `d`, `e` and 2 more failed")
    );
    assert_eq!(
        says(Goal::Landed, vec![pull_request(READY)]),
        "#812 is open. Pull request #840 is open at 3f2c1ab; nothing stands against merging it."
    );
    let several = with(NextStep::NeedsYou(Need::ChangesRequested), |it| {
        it.sent_back = false;
        it.against = vec![
            Against::ChangesRequested,
            Against::Conflicts {
                base: "main".into(),
            },
        ];
    });
    assert_eq!(
        says(Goal::PullRequest, vec![several]),
        "#812 is open. Pull request #840 is open at 3f2c1ab; a reviewer asked for changes; \
         it conflicts with `main`."
    );
}

#[test]
fn nothing_is_sent_on_what_is_unknown_old_or_from_before_the_rest() {
    let github = State::working(Wait::GitHub);
    assert_eq!(state(at_work(), started(RESTS, None)), github);
    for read_at_unix_ms in [RESTED, NOW - FRESH_FOR_MS - 1] {
        let facts = Facts {
            read_at_unix_ms,
            ..issue(vec![]).unwrap()
        };
        assert_eq!(state(at_work(), started(RESTS, Some(facts))), github);
    }
    let working = State::Working { waits: None };
    let seen = started(Agent::Unread, issue(vec![]));
    assert_eq!(state(at_work(), seen), working);
    let just_now = Agent::Rests {
        since_unix_ms: NOW - QUIET_MS + 1,
        ended_at_unix_ms: NOW - QUIET_MS + 1,
    };
    let seen = started(just_now, issue(vec![]));
    assert_eq!(state(at_work(), seen), working);
    // What it was before it stays, whoever is gone.
    let ready = State::Ready {
        pull_requests: vec![840],
    };
    for agent in [RESTS, Agent::Unread, Agent::Gone(Why::Undeliverable)] {
        assert_eq!(state(at(ready.clone()), started(agent, None)), ready);
    }
}

#[test]
fn an_item_is_given_up_after_three_or_once_nothing_changed() {
    let with_told = |follow_ups: Vec<FollowUp>| Item {
        follow_ups,
        ..at_work()
    };
    let seen = || started(RESTS, issue(vec![]));
    let changed = step(with_told(vec![told("a", 1), told("b", 2)]), seen());
    assert_eq!(sent(&changed), NO_PULL_REQUEST);

    let three = || vec![told("a", 1), told("b", 2), told("c", 3)];
    let after_three = step(with_told(three()), seen());
    let why = Why::AfterFollowUps { times: 3 };
    assert_eq!(after_three.state, needs_you(why.clone()));
    assert_eq!(after_three.act, None);

    let unchanged = step(with_told(vec![told(NO_PULL_REQUEST, 1)]), seen());
    assert_eq!(unchanged.state, needs_you(Why::NothingChanged));
    assert_eq!(unchanged.act, None);

    // It stays so, even when things change, until the person answers.
    let mut given_up = with_told(three());
    given_up.gave_up = Some(GaveUp {
        why: why.clone(),
        at_unix_ms: RESTED - 10,
    });
    assert_eq!(state(given_up.clone(), seen()), needs_you(why));
    let mut answered = seen();
    answered.answered_at_unix_ms = Some(RESTED - 5);
    let again = step(given_up.clone(), answered.clone());
    assert_eq!(sent(&again), NO_PULL_REQUEST);
    assert_eq!(again.gave_up, None);
    given_up.take(&again, NOW);
    given_up.follow_ups.extend([
        told("d", RESTED - 3),
        told("e", RESTED - 2),
        told("f", RESTED - 1),
    ]);
    assert_eq!(
        state(given_up, answered),
        needs_you(Why::AfterFollowUps { times: 3 })
    );
}

#[test]
fn a_follow_up_the_agent_has_yet_to_take_up_is_not_followed_by_another() {
    let mut item = at_work();
    item.follow_ups = vec![told("a", RESTED)];
    let seen = || started(RESTS, issue(vec![]));
    assert_eq!(state(item.clone(), seen()), State::Working { waits: None });
    // Whether the mailbox has one that was cut short can't be found out.
    item.follow_ups = vec![FollowUp {
        posted: false,
        ..told("a", RESTED - 1)
    }];
    assert_eq!(state(item, seen()), needs_you(Why::Undeliverable));
}

#[test]
fn one_that_can_be_told_nothing_goes_to_the_person() {
    let closed = Why::Problem {
        problem: SendBack::AgentClosed,
    };
    let gone = || Agent::Gone(closed.clone());
    let seen = started(gone(), issue(vec![]));
    assert_eq!(state(at_work(), seen), needs_you(closed.clone()));
    let seen = started(gone(), issue(vec![pull_request(READY)]));
    assert!(matches!(state(at_work(), seen), State::Ready { .. }));
}

#[test]
fn nothing_is_waited_for_longer_than_a_day_but_usage() {
    let waits = |on, for_ms| {
        let agent = Agent::Waits {
            on,
            since_unix_ms: NOW - for_ms,
        };
        state(at_work(), started(agent, issue(vec![])))
    };
    let long = WAITS_AT_MOST_MS + 1;
    assert_eq!(
        waits(Wait::Wakeup, WAITS_AT_MOST_MS),
        State::working(Wait::Wakeup)
    );
    assert_eq!(
        waits(Wait::Wakeup, long),
        needs_you(Why::WaitedTooLong { on: Wait::Wakeup })
    );
    assert_eq!(waits(Wait::Usage, long), State::working(Wait::Usage));
}

#[test]
fn three_in_a_row_that_come_to_nothing_pause_the_batch() {
    let fruitless = || Item {
        follow_ups: vec![told(NO_PULL_REQUEST, 1)],
        ..at_work()
    };
    let rests = || started(RESTS, issue(vec![]));
    let mut batch = batch(vec![fruitless(), fruitless(), fruitless(), fresh()]);
    let seen = [rests(), rests(), rests(), unstarted()];
    let paused = plan(&batch, &seen, NOW);
    assert!(paused.paused);
    assert_eq!(starts(&paused), [0; 0]);

    // One of them came to something in between.
    let ready = started(RESTS, issue(vec![pull_request(READY)]));
    let seen = [rests(), rests(), ready, unstarted()];
    let goes_on = plan(&batch, &seen, NOW);
    assert_eq!((goes_on.paused, goes_on.fruitless), (false, 0));
    assert_eq!(starts(&goes_on), [3]);

    // A paused one sends nothing either, and is not counted twice.
    let seen = [rests(), rests(), rests(), unstarted()];
    for (item, step) in batch.items.iter_mut().zip(&paused.steps) {
        item.take(step, NOW);
    }
    batch.items[0] = at_work();
    batch.paused = true;
    batch.fruitless = 3;
    let still = plan(&batch, &seen, NOW);
    assert_eq!(still.steps[0].state, State::working(Wait::Paused));
    assert!(still.steps.iter().all(|step| step.act.is_none()));
    assert_eq!(still.fruitless, 3);
    batch.go_on();
    let after = plan(&batch, &seen, NOW);
    assert_eq!(sent(&after.steps[0]), NO_PULL_REQUEST);
    assert_eq!(starts(&after), [3]);
}

#[test]
fn a_stopped_batch_does_nothing_more_and_keeps_what_was_finished() {
    let finished = State::Finished {
        by: FinishedBy::Commit,
    };
    let mut batch = batch(vec![at(finished.clone()), at_work(), fresh()]);
    batch.stop(true, NOW);
    let states: Vec<_> = batch.items.iter().map(|item| item.state.clone()).collect();
    assert_eq!(states, [finished, State::Stopped, State::Stopped]);
    // Only one that has an agent can be interrupted.
    let interrupts: Vec<_> = batch.items.iter().map(|item| item.interrupt).collect();
    assert_eq!(interrupts, [false, true, false]);
    let seen = [
        started(RESTS, issue(vec![])),
        started(RESTS, issue(vec![])),
        unstarted(),
    ];
    let plan = plan(&batch, &seen, NOW);
    assert!(plan.steps.iter().all(|step| step.act.is_none()));
    assert!(batch.is_over());
}

#[test]
fn what_was_left_out_stays_with_the_batch_and_can_be_added_again() {
    let left_out = |closed| {
        at(State::LeftOut {
            by: HeldBy::Batch,
            closed,
        })
    };
    let finished = at(State::Finished {
        by: FinishedBy::Commit,
    });
    let mut batch = batch(vec![finished, left_out(false), left_out(false)]);
    let seen = [
        unstarted(),
        unstarted(),
        Seen {
            facts: settled(SubjectNow::ClosedByCommit),
            ..unstarted()
        },
    ];
    let plan = plan(&batch, &seen, NOW);
    for (item, step) in batch.items.iter_mut().zip(&plan.steps) {
        item.take(step, NOW);
    }
    assert!(batch.is_over());
    assert_eq!(batch.line(), "1 of 1 finished · 2 left out, 1 still open");
    let (again, was) = (Uuid::new_v4(), batch.items[1].request);
    batch.add(again, Some(was));
    batch.add(again, Some(was));
    assert!(!batch.is_over());
    assert_eq!(batch.line(), "1 of 2 finished · 1 waiting · 1 left out");
}

#[test]
fn the_line_tells_ready_from_finished() {
    let ready = || {
        at(State::Ready {
            pull_requests: vec![1],
        })
    };
    let finished = at(State::Finished {
        by: FinishedBy::Commit,
    });
    let batch = batch(vec![finished, ready(), ready(), at(State::Asks), at_work()]);
    assert_eq!(
        batch.line(),
        "1 of 5 finished · 2 ready to merge · 1 working · 1 needs you"
    );
}

/// Daemons and clients of other versions exchange these, and the daemon
/// stores them: a field can be added, but what is here keeps its name and
/// meaning.
#[test]
fn batches_keep_their_json_and_a_word_added_later_is_unknown() {
    let id = Uuid::from_u128(1);
    let id_json = "00000000-0000-0000-0000-000000000001";
    let mut item = Item::new(id);
    item.state = needs_you(Why::WaitedTooLong { on: Wait::GitHub });
    let mut batch = batch(vec![item]);
    batch.id = id;
    let json = serde_json::json!({
        "id": id_json,
        "at_unix_ms": 1,
        "at_a_time": 3,
        "items": [{
            "request": id_json,
            "state": {
                "is": "needs_you",
                "why": {"is": "waited_too_long", "on": "github"}
            }
        }],
        "paused": false,
        "fruitless": 0
    });
    assert_eq!(serde_json::to_value(&batch).unwrap(), json);
    assert_eq!(serde_json::from_value::<Batch>(json).unwrap(), batch);
    for (request, json) in [
        (Request::List, serde_json::json!("list")),
        (
            Request::Stop {
                id,
                interrupt: true,
            },
            serde_json::json!({"stop": {"id": id_json, "interrupt": true}}),
        ),
        (
            Request::GoOn { id },
            serde_json::json!({"go_on": {"id": id_json}}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&request).unwrap(), json);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
    }
    let later = serde_json::json!({"is": "added_later", "more": {"any": 1}});
    assert_eq!(
        serde_json::from_value::<State>(later.clone()).unwrap(),
        State::Unknown
    );
    assert_eq!(serde_json::from_value::<Why>(later).unwrap(), Why::Unknown);
    assert_eq!(
        serde_json::from_value::<Wait>("added_later".into()).unwrap(),
        Wait::Unknown
    );
}
