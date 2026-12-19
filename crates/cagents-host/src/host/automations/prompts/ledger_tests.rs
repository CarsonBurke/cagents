use super::*;

const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

fn request(id: &str, title: &str) -> chat::Request {
    chat::Request {
        kind: chat::RequestKind::Approval,
        id: id.into(),
        title: title.into(),
        description: String::new(),
        fields: Vec::new(),
        actions: vec![chat::Choice {
            id: "allow".into(),
            label: "Allow".into(),
            description: String::new(),
        }],
    }
}

fn none() -> std::iter::Empty<(TerminalId, chat::Request)> {
    std::iter::empty()
}

fn nothing() -> std::iter::Empty<Routed> {
    std::iter::empty()
}

/// Prompts waiting in `session`, all going to automation `A`.
fn to_a(prompts: impl IntoIterator<Item = (TerminalId, chat::Request)>) -> Vec<Routed> {
    prompts
        .into_iter()
        .map(|(session, request)| (A, session, request))
        .collect()
}

fn due_for(ledger: &Ledger, owner: Uuid, now_ms: u64) -> Vec<(Key, chat::Request)> {
    ledger.due(now_ms).remove(&owner).unwrap_or_default()
}

fn start(ledger: &mut Ledger, owner: Uuid, now_ms: u64) -> Turn {
    let prompts = due_for(ledger, owner, now_ms)
        .into_iter()
        .enumerate()
        .map(|(index, (key, request))| (format!("P{}", index + 1), key, request))
        .collect();
    let turn = Turn {
        firing: Uuid::new_v4(),
        prompts,
    };
    ledger.begin(owner, turn.clone());
    turn
}

#[test]
fn the_persons_answer_first_drops_the_automations() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let turn = start(&mut ledger, A, 0);
    assert_eq!(turn.prompts.len(), 1);
    // The person answers while the automation thinks: the prompt is gone
    // from the session before the automation's turn ends.
    ledger.observe(nothing(), none(), 5_000);
    assert!(
        !ledger.turn_is_live(A),
        "nothing left for the turn to answer"
    );
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 6_000), Claim::Gone);
    // An answered prompt is not reported as left for the person.
    assert_eq!(
        ledger.observe(nothing(), none(), ANSWER_WINDOW_MS),
        Observed::default()
    );
}

#[test]
fn a_replaced_prompt_with_the_same_id_is_not_answered_with_the_old_decision() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, request("1", "Read a file"))]), none(), 0);
    let turn = start(&mut ledger, A, 0);
    // The provider restarted and reused the ID for another request.
    ledger.observe(
        to_a([(session, request("1", "Delete the branch"))]),
        none(),
        1_000,
    );
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Gone);
    // The new request is a prompt of its own, decided afresh.
    let due = due_for(&ledger, A, 1_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1.title, "Delete the branch");
}

#[test]
fn a_prompt_not_decided_within_the_window_stays_for_the_person() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    let shown = || [(session, prompt.clone())];
    assert_eq!(
        ledger.observe(to_a(shown()), none(), 0),
        Observed::default()
    );
    let turn = start(&mut ledger, A, 0);
    assert_eq!(
        ledger.observe(to_a(shown()), none(), ANSWER_WINDOW_MS - 1),
        Observed::default()
    );
    let observed = ledger.observe(to_a(shown()), none(), ANSWER_WINDOW_MS);
    assert_eq!(
        observed.expired,
        vec![(A, (session, "r1".into()), prompt.clone())]
    );
    assert_eq!(
        observed.settled,
        vec![((session, "r1".into()), prompt.clone())]
    );
    assert!(!ledger.turn_is_live(A));
    // A late verdict finds it already left for the person.
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(
        ledger.claim(key, expected, ANSWER_WINDOW_MS),
        Claim::Expired
    );
    // It is never taken up again while it waits.
    ledger.observe(to_a(shown()), none(), ANSWER_WINDOW_MS * 3);
    assert!(due_for(&ledger, A, ANSWER_WINDOW_MS * 3).is_empty());
    assert!(!ledger.is_active());
}

#[test]
fn a_claimed_answer_carries_its_original_deadline() {
    let session = TerminalId::new();
    let (first, second) = (request("r1", "Push"), request("r2", "Tag"));
    let mut ledger = Ledger::default();
    ledger.observe(
        to_a([(session, first.clone()), (session, second.clone())]),
        none(),
        0,
    );
    let turn = start(&mut ledger, A, 0);
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(
        ledger.claim(key, expected, ANSWER_WINDOW_MS - 1),
        Claim::Current {
            deadline_ms: ANSWER_WINDOW_MS
        }
    );
    // The second claim came after the same deadline.
    let (_, key, expected) = &turn.prompts[1];
    assert_eq!(ledger.claim(key, expected, ANSWER_WINDOW_MS), Claim::Late);
    assert_eq!(
        ledger.claim(key, expected, ANSWER_WINDOW_MS),
        Claim::Expired
    );
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_when_it_reappears() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    ledger.observe(to_a([(session, prompt.clone())]), none(), ANSWER_WINDOW_MS);
    // The session drops out for a moment, as across a handover, or the
    // automation is turned off and on: the prompt it left is not reviewed.
    ledger.observe(nothing(), none(), ANSWER_WINDOW_MS + 1_000);
    ledger.disarm(A, ANSWER_WINDOW_MS + 1_000);
    ledger.observe(
        to_a([(session, prompt.clone())]),
        none(),
        ANSWER_WINDOW_MS + 2_000,
    );
    assert!(due_for(&ledger, A, ANSWER_WINDOW_MS + 2_000).is_empty());
    // Nor after the daemon restarts, from what the store kept.
    let mut restarted = Ledger::default();
    restarted.restore([((session, "r1".into()), prompt.clone(), ANSWER_WINDOW_MS)]);
    restarted.observe(
        to_a([(session, prompt.clone())]),
        none(),
        ANSWER_WINDOW_MS * 5,
    );
    assert!(due_for(&restarted, A, ANSWER_WINDOW_MS * 5).is_empty());
}

#[test]
fn a_prompt_that_reappears_keeps_its_first_window() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    ledger.observe(nothing(), none(), 10_000);
    assert!(
        due_for(&ledger, A, 10_000).is_empty(),
        "only a prompt shown is decided"
    );
    ledger.observe(to_a([(session, prompt.clone())]), none(), 30_000);
    assert_eq!(due_for(&ledger, A, 30_000).len(), 1);
    let observed = ledger.observe(to_a([(session, prompt.clone())]), none(), ANSWER_WINDOW_MS);
    assert_eq!(
        observed.expired.len(),
        1,
        "its window began when first seen"
    );
}

#[test]
fn what_waits_when_the_automation_is_turned_on_stays_for_the_person() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    let settled = ledger.settle_untracked([(session, request("old", "a"))], 0);
    assert_eq!(settled.len(), 1);
    ledger.observe(
        to_a([
            (session, request("old", "a")),
            (session, request("new", "b")),
        ]),
        none(),
        1_000,
    );
    let due = due_for(&ledger, A, 1_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0.1, "new");
}

#[test]
fn a_session_the_automation_is_off_for_keeps_its_prompts_when_turned_back_on() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    let observed = ledger.observe(nothing(), [(session, prompt.clone())], 0);
    assert_eq!(observed.settled.len(), 1);
    assert!(observed.expired.is_empty());
    // Turned back on for the session: the prompt that waited stays.
    ledger.observe(to_a([(session, prompt.clone())]), none(), 1_000);
    assert!(due_for(&ledger, A, 1_000).is_empty());
    // A new one is reviewed.
    ledger.observe(
        to_a([(session, prompt), (session, request("r2", "Test"))]),
        none(),
        2_000,
    );
    assert_eq!(due_for(&ledger, A, 2_000).len(), 1);
}

#[test]
fn a_settled_prompt_stays_the_persons_while_it_waits_and_is_forgotten_once_gone() {
    let session = TerminalId::new();
    let prompt = request("r1", "a");
    let mut ledger = Ledger::default();
    ledger.settle_untracked([(session, prompt.clone())], 0);
    // Left open for days, it is still never taken up, and the store is
    // told to keep it.
    let later = SETTLED_RETENTION_MS * 3;
    let observed = ledger.observe(to_a([(session, prompt.clone())]), none(), later);
    assert_eq!(
        observed.settled,
        vec![((session, "r1".into()), prompt.clone())]
    );
    assert!(observed.expired.is_empty());
    assert!(due_for(&ledger, A, later).is_empty());
    assert!(!ledger.is_active());
    // Once gone, it is forgotten a while after it was last seen waiting.
    ledger.observe(nothing(), none(), later + SETTLED_RETENTION_MS - 1);
    assert_eq!(ledger.settled.len(), 1);
    ledger.observe(nothing(), none(), later + SETTLED_RETENTION_MS);
    assert!(ledger.settled.is_empty());
    let mut recent = Ledger::default();
    recent.settle_untracked([(session, prompt)], 0);
    recent.observe(nothing(), none(), SETTLED_RETENTION_MS - 1);
    assert_eq!(recent.settled.len(), 1, "kept in case it reappears");
    recent.observe(nothing(), none(), SETTLED_RETENTION_MS);
    assert!(recent.settled.is_empty());
}

#[test]
fn a_claimed_prompt_is_decided_once() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let turn = start(&mut ledger, A, 0);
    assert!(ledger.turn_is_live(A));
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(
        ledger.claim(key, expected, 1_000),
        Claim::Current {
            deadline_ms: ANSWER_WINDOW_MS
        }
    );
    // The answer was refused, so the prompt still waits: it stays the
    // person's rather than going to the automation again.
    ledger.observe(to_a([(session, prompt.clone())]), none(), 2_000);
    assert!(due_for(&ledger, A, 2_000).is_empty());
    assert_ne!(
        ledger.claim(key, expected, 2_000),
        Claim::Current {
            deadline_ms: ANSWER_WINDOW_MS
        }
    );
}

#[test]
fn a_prompt_no_turn_could_start_for_is_not_retried() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let due = due_for(&ledger, A, 0);
    let (key, expected) = &due[0];
    assert!(ledger.settle(key, expected, 0));
    assert!(due_for(&ledger, A, 1_000).is_empty());
    assert!(!ledger.settle(key, expected, 1_000), "settled once");
    assert!(!ledger.is_active());
}

#[test]
fn a_turn_starts_only_with_time_left_and_takes_the_oldest_first() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, request("old", "a"))]), none(), 0);
    ledger.observe(
        to_a([
            (session, request("old", "a")),
            (session, request("new", "b")),
        ]),
        none(),
        10_000,
    );
    let due = due_for(&ledger, A, 10_000);
    assert_eq!(
        due.iter()
            .map(|(key, _)| key.1.as_str())
            .collect::<Vec<_>>(),
        ["old", "new"]
    );
    // With less than the least time to decide left, the oldest waits out
    // its window instead of starting a turn that cannot finish.
    let late = ANSWER_WINDOW_MS - LEAST_TIME_TO_DECIDE_MS + 1;
    let due = due_for(&ledger, A, late);
    assert_eq!(
        due.iter()
            .map(|(key, _)| key.1.as_str())
            .collect::<Vec<_>>(),
        ["new"]
    );
}

#[test]
fn a_turn_decides_a_bounded_number_and_leaves_the_rest_for_the_next() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    let pending: Vec<_> = (0..MAX_PROMPTS_PER_TURN + 3)
        .map(|index| (session, request(&format!("r{index:02}"), "x")))
        .collect();
    ledger.observe(to_a(pending), none(), 0);
    let turn = start(&mut ledger, A, 0);
    assert_eq!(turn.prompts.len(), MAX_PROMPTS_PER_TURN);
    assert!(
        due_for(&ledger, A, 0).is_empty(),
        "one turn at a time for each automation"
    );
    ledger.end_turn(A);
    assert_eq!(
        due_for(&ledger, A, 0).len(),
        3,
        "the rest wait for the next turn"
    );
}

#[test]
fn turning_an_automation_off_leaves_its_prompts_for_the_person() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe(
        vec![
            (A, session, request("r1", "x")),
            (B, session, request("r2", "y")),
        ],
        none(),
        0,
    );
    let turn = start(&mut ledger, A, 0);
    let (ended, settled) = ledger.disarm(A, 1_000);
    assert_eq!(ended, Some(turn.clone()));
    assert_eq!(settled, vec![((session, "r1".into()), request("r1", "x"))]);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Expired);
    // Turned back on, it does not take up what it left.
    ledger.observe(
        vec![
            (A, session, request("r1", "x")),
            (B, session, request("r2", "y")),
        ],
        none(),
        2_000,
    );
    assert!(due_for(&ledger, A, 2_000).is_empty());
    // The other automation's prompt is untouched.
    assert_eq!(due_for(&ledger, B, 2_000).len(), 1);
}

#[test]
fn each_automation_decides_its_own_prompts_in_its_own_turn() {
    let (first, second) = (TerminalId::new(), TerminalId::new());
    let mut ledger = Ledger::default();
    ledger.observe(
        vec![
            (A, first, request("r1", "x")),
            (B, second, request("r2", "y")),
        ],
        none(),
        0,
    );
    let turn = start(&mut ledger, A, 0);
    assert_eq!(turn.prompts.len(), 1);
    assert!(due_for(&ledger, A, 0).is_empty(), "one turn at a time");
    assert_eq!(due_for(&ledger, B, 0).len(), 1, "another's turn may start");
    let other = start(&mut ledger, B, 0);
    assert_eq!(ledger.turns().len(), 2);
    ledger.end_turn(A);
    assert_eq!(ledger.turn(B), Some(&other));
}

#[test]
fn a_prompt_keeps_the_automation_it_went_to_first() {
    let session = TerminalId::new();
    let prompt = request("r1", "x");
    let mut ledger = Ledger::default();
    ledger.observe(vec![(A, session, prompt.clone())], none(), 0);
    // Another automation now covers the session, as when one scoped to the
    // project is turned on: what already went to the first stays with it.
    ledger.observe(vec![(B, session, prompt.clone())], none(), 1_000);
    assert_eq!(due_for(&ledger, A, 1_000).len(), 1);
    assert!(due_for(&ledger, B, 1_000).is_empty());
}
