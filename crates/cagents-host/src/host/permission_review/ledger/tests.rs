use super::*;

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

fn start(ledger: &mut Ledger, now_ms: u64) -> Turn {
    let prompts = ledger
        .due(now_ms)
        .into_iter()
        .enumerate()
        .map(|(index, (key, request))| (format!("P{}", index + 1), key, request))
        .collect();
    let turn = Turn {
        run: RunId::new(),
        agent: AgentId::new(),
        prompts,
    };
    ledger.begin(turn.clone());
    turn
}

#[test]
fn the_persons_answer_first_drops_the_reviewers() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe([(session, prompt.clone())], 0);
    let turn = start(&mut ledger, 0);
    assert_eq!(turn.prompts.len(), 1);
    // The person answers while the reviewer thinks: the prompt is gone
    // from the session before the reviewer's turn ends.
    ledger.observe([], 5_000);
    assert!(
        !ledger.turn_is_live(),
        "nothing left for the turn to answer"
    );
    ledger.end_turn();
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected), Claim::Gone);
}

#[test]
fn a_replaced_prompt_with_the_same_id_is_not_answered_with_the_old_decision() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe([(session, request("1", "Read a file"))], 0);
    let turn = start(&mut ledger, 0);
    // The provider restarted and reused the ID for another request.
    ledger.observe([(session, request("1", "Delete the branch"))], 1_000);
    ledger.end_turn();
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected), Claim::Gone);
    // The new request is a prompt of its own, decided afresh.
    let due = ledger.due(1_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1.title, "Delete the branch");
}

#[test]
fn a_prompt_not_decided_within_the_window_stays_for_the_person() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    assert!(ledger.observe([(session, prompt.clone())], 0).is_empty());
    let turn = start(&mut ledger, 0);
    assert!(
        ledger
            .observe([(session, prompt.clone())], ANSWER_WINDOW_MS - 1)
            .is_empty()
    );
    let expired = ledger.observe([(session, prompt.clone())], ANSWER_WINDOW_MS);
    assert_eq!(expired, vec![((session, "r1".into()), prompt.clone())]);
    assert!(!ledger.turn_is_live());
    // A late verdict finds it already left for the person.
    ledger.end_turn();
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected), Claim::Expired);
    // It is never taken up again while it waits.
    ledger.observe([(session, prompt.clone())], ANSWER_WINDOW_MS * 3);
    assert!(ledger.due(ANSWER_WINDOW_MS * 3).is_empty());
    assert!(!ledger.is_active());
}

#[test]
fn a_claimed_prompt_is_decided_once() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe([(session, prompt.clone())], 0);
    let turn = start(&mut ledger, 0);
    assert!(ledger.turn_is_live());
    ledger.end_turn();
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected), Claim::Current);
    // The answer was refused, so the prompt still waits: it stays the
    // person's rather than going to the reviewer again.
    ledger.observe([(session, prompt.clone())], 2_000);
    assert!(ledger.due(2_000).is_empty());
    assert_ne!(ledger.claim(key, expected), Claim::Current);
}

#[test]
fn a_turn_starts_only_with_time_left_and_takes_the_oldest_first() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe([(session, request("old", "a"))], 0);
    ledger.observe(
        [
            (session, request("old", "a")),
            (session, request("new", "b")),
        ],
        10_000,
    );
    let due = ledger.due(10_000);
    assert_eq!(
        due.iter()
            .map(|(key, _)| key.1.as_str())
            .collect::<Vec<_>>(),
        ["old", "new"]
    );
    // With less than the least time to decide left, the oldest waits out
    // its window instead of starting a turn that cannot finish.
    let late = ANSWER_WINDOW_MS - LEAST_TIME_TO_DECIDE_MS + 1;
    let due = ledger.due(late);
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
    ledger.observe(pending.clone(), 0);
    let turn = start(&mut ledger, 0);
    assert_eq!(turn.prompts.len(), MAX_PROMPTS_PER_TURN);
    assert_eq!(ledger.due(0).len(), 3, "the rest wait for the next turn");
}

#[test]
fn turning_off_forgets_every_prompt_and_the_turn() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe([(session, request("r1", "x"))], 0);
    let turn = start(&mut ledger, 0);
    assert_eq!(ledger.clear(), Some(turn.clone()));
    assert!(!ledger.is_active());
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected), Claim::Gone);
}
