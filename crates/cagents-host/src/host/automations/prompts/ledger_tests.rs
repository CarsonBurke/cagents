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
        subject: None,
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

fn due_for(ledger: &Ledger, owner: Uuid) -> Vec<(Key, chat::Request)> {
    due_at(ledger, owner, 0)
}

fn due_at(ledger: &Ledger, owner: Uuid, now_ms: u64) -> Vec<(Key, chat::Request)> {
    ledger.due(now_ms).remove(&owner).unwrap_or_default()
}

fn start(ledger: &mut Ledger, owner: Uuid) -> Turn {
    start_at(ledger, owner, 0)
}

fn start_at(ledger: &mut Ledger, owner: Uuid, now_ms: u64) -> Turn {
    let prompts = due_at(ledger, owner, now_ms)
        .into_iter()
        .enumerate()
        .map(|(index, (key, request))| (format!("P{}", index + 1), key, request))
        .collect();
    let turn = Turn {
        firing: Uuid::new_v4(),
        prompts,
        shown: BTreeMap::new(),
    };
    ledger.begin(owner, turn.clone(), now_ms);
    turn
}

#[test]
fn the_persons_answer_first_drops_the_automations() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let turn = start(&mut ledger, A);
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
    assert!(ledger.observe(nothing(), none(), 7_000).is_empty());
    assert!(!ledger.is_active());
}

#[test]
fn a_prompt_goes_back_to_be_decided_anew_only_once() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let shown = || to_a([(session, prompt.clone())]);
    let mut ledger = Ledger::default();
    ledger.observe(shown(), none(), 0);
    let turn = start(&mut ledger, A);
    let (_, key, expected) = &turn.prompts[0];
    ledger.end_turn(A);
    assert!(ledger.decide_anew(key, expected, Shown::default(), Why::Person));
    assert!(
        !ledger.decide_anew(key, expected, Shown::default(), Why::Person),
        "it waits on no turn"
    );
    assert!(ledger.is_active());

    // A failed run in between, or another look at the sessions, gives it no
    // further chance.
    start(&mut ledger, A);
    ledger.end_turn(A);
    assert!(ledger.retry(key, expected, 0));
    ledger.observe(shown(), none(), 1_000);
    let later = 60 * 60 * 1000;
    assert_eq!(start_at(&mut ledger, A, later).prompts.len(), 1);
    ledger.end_turn(A);
    assert!(!ledger.decide_anew(key, expected, Shown::default(), Why::Person));
    assert_eq!(ledger.claim(key, expected, later), Claim::Current);
}

#[test]
fn a_replaced_prompt_with_the_same_id_is_not_answered_with_the_old_decision() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, request("1", "Read a file"))]), none(), 0);
    let turn = start(&mut ledger, A);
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
    let due = due_for(&ledger, A);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1.title, "Delete the branch");
}

#[test]
fn a_prompt_waits_as_long_as_its_decision_takes() {
    let session = TerminalId::new();
    let (first, second) = (request("r1", "Push"), request("r2", "Tag"));
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, first.clone())]), none(), 0);
    let turn = start(&mut ledger, A);
    let deciding = [PromptRef {
        session,
        request_id: "r1".into(),
    }];
    // An hour on, the first is still being decided and one behind it waits.
    let later = 60 * 60 * 1000;
    let shown = || to_a([(session, first.clone()), (session, second.clone())]);
    assert!(ledger.observe(shown(), none(), 1_000).is_empty());
    assert!(ledger.observe(shown(), none(), later).is_empty());
    assert_eq!(ledger.deciding(), deciding);
    assert!(ledger.turn_is_live(A));
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, later), Claim::Current);
    assert_eq!(ledger.claim(key, expected, later), Claim::Settled);
    let due = due_for(&ledger, A);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1, second);
}

#[test]
fn a_prompt_whose_runs_keep_failing_waits_longer_each_time() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let mut now = 0;
    // The last wait repeats: nothing says the prompt is at fault.
    for wait in RETRY_AFTER_MS.into_iter().chain([RETRY_AFTER_MS[2]; 9]) {
        let turn = start_at(&mut ledger, A, now);
        let (_, key, expected) = &turn.prompts[0];
        ledger.end_turn(A);
        assert!(ledger.retry(key, expected, now));
        assert!(!ledger.is_active(), "it needs no close watch meanwhile");
        assert_eq!(ledger.retrying().len(), 1);
        assert!(ledger.deciding().is_empty());
        assert!(due_at(&ledger, A, now + wait - 1).is_empty());
        now += wait;
    }
    // Runs on other prompts work, and this one's still fail: now its own
    // doing, it is soon left for the person.
    for failure in 1..=MAX_OWN_FAILURES {
        ledger.recovered(A, now);
        let turn = start_at(&mut ledger, A, now);
        assert!(ledger.retrying().is_empty(), "it is being decided");
        let (_, key, expected) = &turn.prompts[0];
        ledger.end_turn(A);
        let again = ledger.retry(key, expected, now);
        assert_eq!(again, failure < MAX_OWN_FAILURES, "failure {failure}");
        now += 1_000;
    }
    let key = &(session, "r1".to_owned());
    let expected = &prompt;
    assert_eq!(ledger.claim(key, expected, now), Claim::Current);
    // One settled, or replaced by another request of its ID, isn't tried.
    assert!(!ledger.retry(key, expected, now));
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, request("r1", "Force push"))]), none(), 0);
    assert!(!ledger.retry(key, &prompt, 0));
    assert_eq!(due_for(&ledger, A).len(), 1);
}

#[test]
fn prompts_of_a_failed_run_are_tried_one_at_a_time_and_hold_up_no_new_one() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    let shown = |ids: &[&str]| to_a(ids.iter().map(|id| (session, request(id, "Push"))));
    let ids = |due: Vec<(Key, chat::Request)>| -> Vec<String> {
        due.into_iter().map(|((_, id), _)| id).collect()
    };
    let fail = |ledger: &mut Ledger, now| {
        let turn = start_at(ledger, A, now);
        ledger.end_turn(A);
        for (_, key, request) in &turn.prompts {
            assert!(ledger.retry(key, request, now));
        }
    };
    ledger.observe(shown(&["a", "b", "c"]), none(), 0);
    fail(&mut ledger, 0);
    // One that arrives meanwhile is decided at once, and by itself.
    ledger.observe(shown(&["a", "b", "c", "new"]), none(), 1);
    assert_eq!(ids(due_at(&ledger, A, 1)), ["new"]);
    ledger.observe(shown(&["a", "b", "c"]), none(), 2);

    // Each gets a try of its own before any gets another.
    let mut now = RETRY_AFTER_MS[0];
    assert_eq!(ids(due_at(&ledger, A, now)), ["a"]);
    fail(&mut ledger, now);
    assert!(due_at(&ledger, A, now + RETRY_AFTER_MS[0]).is_empty());
    now += RETRY_AFTER_MS[1];
    assert_eq!(ids(due_at(&ledger, A, now)), ["b"]);

    // A run that works shows the outage is over, so the rest follow at once.
    let turn = start_at(&mut ledger, A, now);
    ledger.end_turn(A);
    ledger.recovered(A, now);
    let (_, key, request) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, request, now), Claim::Current);
    assert_eq!(ids(due_at(&ledger, A, now)), ["c"]);
}

#[test]
fn new_prompts_and_those_of_a_failed_run_take_turns() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    let mut waiting = vec!["a".to_owned(), "b".to_owned()];
    let observe = |ledger: &mut Ledger, waiting: &[String], now| {
        let shown = waiting.iter().map(|id| (session, request(id, "Push")));
        ledger.observe(to_a(shown), none(), now);
    };
    observe(&mut ledger, &waiting, 0);
    let turn = start_at(&mut ledger, A, 0);
    ledger.end_turn(A);
    for (_, key, request) in &turn.prompts {
        assert!(ledger.retry(key, request, 0));
    }
    // However many arrive, one before every run, the two take turns.
    let mut decided = Vec::new();
    let mut now = RETRY_AFTER_MS[0];
    for round in 0..5 {
        waiting.push(format!("new{round}"));
        observe(&mut ledger, &waiting, now + 1);
        let turn = start_at(&mut ledger, A, now + 1);
        now += 1_000;
        ledger.end_turn(A);
        ledger.recovered(A, now);
        for (_, key, request) in &turn.prompts {
            assert_eq!(ledger.claim(key, request, now), Claim::Current);
            waiting.retain(|id| *id != key.1);
        }
        decided.push(
            turn.prompts
                .into_iter()
                .map(|(_, (_, id), _)| id)
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    assert_eq!(decided, ["a", "new0 new1", "b", "new2 new3", "new4"]);
}

#[test]
fn a_prompt_whose_run_an_update_stopped_is_not_held_against_it() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt)]), none(), 0);
    let turn = start(&mut ledger, A);
    let (_, key, expected) = &turn.prompts[0];
    ledger.end_turn(A);
    assert!(ledger.give_back(key, expected));
    assert_eq!(due_for(&ledger, A).len(), 1);
    // One answered meanwhile isn't given back.
    start(&mut ledger, A);
    ledger.observe(nothing(), none(), 1_000);
    ledger.end_turn(A);
    assert!(!ledger.give_back(key, expected));
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Gone);
}

#[test]
fn a_prompt_left_long_before_a_restart_stays_the_persons_while_it_waits() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    ledger.restore(
        [((session, "r1".into()), SettledRequest::of(&prompt), 0)],
        0,
    );
    let now = 3 * SETTLED_RETENTION_MS;
    let kept = ledger.observe(to_a([(session, prompt)]), none(), now);
    assert_eq!(kept.len(), 1, "kept fresh in the store again");
    assert!(due_for(&ledger, A).is_empty());
}

/// As a release before digests kept `request`.
fn whole(request: chat::Request) -> SettledRequest {
    SettledRequest::Whole(Box::new(request))
}

/// A Codex command approval as 0.2.19 kept it, and as this version shows it.
fn reworded(command: &str) -> (chat::Request, chat::Request) {
    let record = serde_json::json!({
        "kind": "Approval",
        "id": "7",
        "title": "Command approval",
        "description": format!("Publish it\n{command}\nWorking directory: /work"),
        "fields": [],
        "actions": [
            {"id": "accept", "label": "Allow once", "description": ""},
            {"id": "acceptForSession", "label": "Allow for session", "description": ""},
        ],
    });
    let kept: chat::Request = serde_json::from_value(record).unwrap();
    let mut shown = kept.clone();
    shown.actions[1].label = "Allow in this chat".into();
    shown.subject = Some(Box::new(chat::Subject {
        heading: "Codex wants to run a command".into(),
        reason: "Publish it".into(),
        literal: command.into(),
        ..chat::Subject::default()
    }));
    (kept, shown)
}

#[test]
fn a_prompt_left_for_the_person_before_an_update_reworded_it_stays_theirs() {
    let session = TerminalId::new();
    let key = || (session, "7".to_owned());
    let (kept, shown) = reworded("git push");
    let mut ledger = Ledger::default();
    ledger.restore([(key(), whole(kept.clone()), 0)], 0);
    let stored = ledger.observe(to_a([(session, shown.clone())]), none(), 1);
    assert!(due_for(&ledger, A).is_empty());
    assert_eq!(stored, [(key(), shown.clone())], "kept as it reads now");
    let again = ledger.observe(to_a([(session, shown.clone())]), none(), 2);
    assert!(again.is_empty(), "and only once");

    // A file change without its patches in the old words, and one whose kind
    // this version doesn't know.
    for (literal, unshown) in [("", ""), ("a patch", "An unknown kind of change.")] {
        let (kept, mut shown) = (kept.clone(), shown.clone());
        shown.description = "Publish it, in other words".into();
        let subject = shown.subject.as_mut().unwrap();
        subject.literal = literal.into();
        subject.unshown = unshown.into();
        let mut ledger = Ledger::default();
        ledger.restore([(key(), whole(kept), 0)], 0);
        ledger.observe(to_a([(session, shown)]), none(), 1);
        assert!(due_for(&ledger, A).is_empty(), "{literal:?}");
    }

    // A tool approval, which has no subject: an answer has another name, one
    // is new, and a line was added.
    let mut renamed = kept.clone();
    renamed.actions[1].label = "Allow in this chat".into();
    renamed.actions.push(chat::Choice {
        id: "always".into(),
        label: "Allow and remember".into(),
        description: String::new(),
    });
    renamed.description.push_str("\nAsked for by a server.");
    let mut ledger = Ledger::default();
    ledger.restore([(key(), whole(kept.clone()), 0)], 0);
    ledger.observe(to_a([(session, renamed)]), none(), 1);
    assert!(due_for(&ledger, A).is_empty());

    // Another command under the same ID is a prompt of its own.
    let (_, other) = reworded("git tag");
    let mut ledger = Ledger::default();
    ledger.restore([(key(), whole(kept), 0)], 0);
    ledger.observe(to_a([(session, other)]), none(), 1);
    assert_eq!(due_for(&ledger, A).len(), 1);
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_in_another_versions_words() {
    let session = TerminalId::new();
    let key = || (session, "r1".to_owned());
    for kept in [
        r#"{"sha256":"00","version":"0.2.20"}"#,
        r#"{"sha256":"00"}"#,
    ] {
        let mut ledger = Ledger::default();
        ledger.restore([(key(), serde_json::from_str(kept).unwrap(), 0)], 0);
        let shown = request("r1", "Push");
        let stored = ledger.observe(to_a([(session, shown.clone())]), none(), 1);
        assert!(due_for(&ledger, A).is_empty(), "{kept}");
        assert_eq!(stored, [(key(), shown)], "kept as this version words it");
        // From then on another request that takes its ID is a new prompt.
        ledger.observe(to_a([(session, request("r1", "Tag"))]), none(), 2);
        assert_eq!(due_for(&ledger, A).len(), 1, "{kept}");
    }
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_under_the_id_an_update_gives_it() {
    let digest = serde_json::from_str(r#"{"sha256":"00","version":"0.2.20"}"#).unwrap();
    for kept in [
        whole(request("0", "Push")),
        digest,
        SettledRequest::of(&request("0", "Push")),
    ] {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let mut ledger = Ledger::default();
        ledger.restore([((session, "0".into()), kept.clone(), 0)], 0);
        let left = request(&made("a"), "Push");
        let asked = request(&made("b"), "Push");
        // Long after, as when the daemon was down meanwhile.
        let now = 3 * SETTLED_RETENTION_MS;
        let stored = ledger.observe(
            to_a([(session, left.clone()), (other, asked.clone())]),
            none(),
            now,
        );
        assert_eq!(
            stored,
            [((session, left.id.clone()), left.clone())],
            "{kept:?}"
        );
        assert_eq!(due_for(&ledger, A), [((other, asked.id.clone()), asked)]);
        // Another in the same words may be the one kept, shown a little later.
        let twin = request(&made("c"), "Push");
        let both = [(session, left.clone()), (session, twin.clone())];
        ledger.observe(to_a(both.clone()), none(), now + 1);
        assert!(due_for(&ledger, A).is_empty(), "{kept:?}");
        // They stay the person's, and what the chat asks later is decided.
        let next = request(&made("d"), "Push");
        let all = both.into_iter().chain([(session, next.clone())]);
        ledger.observe(to_a(all), none(), now + RENAMED_FOR_MS);
        assert_eq!(due_for(&ledger, A), [((session, next.id.clone()), next)]);
    }
    // One that is plainly another prompt was never left to the person.
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.restore([((session, "0".into()), whole(request("0", "Push")), 0)], 0);
    ledger.observe(to_a([(session, request(&made("a"), "Tag"))]), none(), 1);
    assert_eq!(due_for(&ledger, A).len(), 1);
}

/// An ID of cagents' own.
fn made(digit: &str) -> String {
    format!("r{}", digit.repeat(32))
}

/// `command` asked under `id`, in the words `heading`.
fn runs(id: &str, heading: &str, command: &str) -> chat::Request {
    let mut subject = chat::Subject {
        heading: heading.into(),
        literal: command.into(),
        ..chat::Subject::default()
    };
    subject.detail(chat::subject::FOLDER, "/work");
    about(id, subject)
}

fn about(id: &str, subject: chat::Subject) -> chat::Request {
    chat::Request {
        subject: Some(Box::new(subject)),
        ..request(id, "Approval")
    }
}

/// `request` as another version of cagents kept it.
fn kept_by_another(request: &chat::Request) -> SettledRequest {
    let mut kept = serde_json::to_value(SettledRequest::of(request)).unwrap();
    kept["version"] = "0.2.20".into();
    serde_json::from_value(kept).unwrap()
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_when_an_update_rewords_it() {
    let session = TerminalId::new();
    let before = runs(&made("a"), "Command approval", "git push");
    let now = runs(&made("b"), "Codex wants to run a command", "git push");
    let after_update = |kept: SettledRequest| {
        let mut ledger = Ledger::default();
        ledger.restore([((session, before.id.clone()), kept, 0)], 0);
        ledger
    };
    // Also when its session is slow to return.
    for at in [1, SETTLED_RETENTION_MS / 4] {
        let mut ledger = after_update(kept_by_another(&before));
        ledger.observe(nothing(), none(), 1);
        let stored = ledger.observe(to_a([(session, now.clone())]), none(), at);
        assert_eq!(stored, [((session, now.id.clone()), now.clone())]);
        ledger.observe(to_a([(session, now.clone())]), none(), at + RENAMED_FOR_MS);
        assert!(due_for(&ledger, A).is_empty());
    }
    // Where cagents words what is asked, nothing tells whether it is the same.
    let changes = |paths: &[&str]| -> Vec<chat::FileChange> {
        let change = |path: &&str| chat::FileChange {
            path: (*path).into(),
            kind: chat::ChangeKind::Updated,
            diff: "@@ -1 +1 @@\n-a\n+b\n".into(),
            lines: Default::default(),
            patch_too_large: false,
        };
        paths.iter().map(change).collect()
    };
    let unknown_kind = chat::Subject {
        literal: "link: a.rs".into(),
        unshown: chat::subject::UNKNOWN_CHANGE.into(),
        ..chat::Subject::default()
    };
    let known_kind = chat::Subject {
        changes: changes(&["a.rs"]),
        ..chat::Subject::default()
    };
    let input = |literal: &str| chat::Subject {
        literal: literal.into(),
        ..chat::Subject::default()
    };
    let mut cut = runs(&made("a"), "Command approval", "git pu");
    cut.subject.as_mut().unwrap().unshown = chat::subject::TOO_LONG.into();
    let mut cut_now = cut.clone();
    cut_now.id = made("b");
    for (kept, shown) in [
        (request(&made("a"), "Push"), now.clone()),
        (cut, now.clone()),
        (before.clone(), cut_now),
        (
            about(&made("a"), unknown_kind),
            about(&made("b"), known_kind.clone()),
        ),
        (
            about(&made("a"), input("berth: 1")),
            about(&made("b"), input("berth = 1")),
        ),
    ] {
        let mut ledger = after_update(kept_by_another(&kept));
        ledger.observe(to_a([(session, shown.clone())]), none(), 1);
        assert!(due_for(&ledger, A).is_empty(), "{kept:?}");
    }
    // An update holds up no other command, nor does what this version kept:
    // it words a prompt it still shows as before.
    let other = runs(&made("c"), "Codex wants to run a command", "cargo test");
    for (kept, asked) in [
        (kept_by_another(&before), other),
        (
            kept_by_another(&about(&made("a"), known_kind)),
            about(
                &made("b"),
                chat::Subject {
                    changes: changes(&["b.rs"]),
                    ..chat::Subject::default()
                },
            ),
        ),
        (SettledRequest::of(&before), now),
    ] {
        let mut ledger = after_update(kept);
        ledger.observe(to_a([(session, asked.clone())]), none(), 1);
        assert_eq!(due_for(&ledger, A), [((session, asked.id.clone()), asked)]);
    }
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_after_another_was_taken_for_it() {
    let session = TerminalId::new();
    let left = runs(&made("a"), "Command approval", "git push");
    let alike = runs(&made("b"), "Command approval", "git push");
    let mut ledger = Ledger::default();
    let key = (session, left.id.clone());
    ledger.restore([(key, kept_by_another(&left), 0)], 0);
    ledger.observe(to_a([(session, alike.clone())]), none(), 1);
    // The one that was kept is shown a little later, in the same words.
    let both = || to_a([(session, alike.clone()), (session, left.clone())]);
    ledger.observe(both(), none(), 2);
    ledger.observe(both(), none(), 2 + RENAMED_FOR_MS);
    assert!(due_for(&ledger, A).is_empty());
}

#[test]
fn a_tool_approval_left_for_the_person_stays_theirs_once_it_names_the_tool() {
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    // As 0.2.19 kept it, and as this version words the same frame.
    let kept = chat::Request {
        kind: chat::RequestKind::Consent,
        title: "MCP server request".into(),
        description: "Allow deploy?".into(),
        actions: ["accept", "cancel", "decline"].map(choice).into(),
        ..request("0", "")
    };
    let shown = |reason: &str| chat::Request {
        kind: chat::RequestKind::Approval,
        title: "MCP tool deploy".into(),
        description: format!("{reason}\nTool: deploy"),
        actions: ["accept", chat::ALLOW_TOOL_IN_CHAT, "cancel", "decline"]
            .map(choice)
            .into(),
        subject: Some(Box::new(chat::Subject {
            reason: reason.into(),
            ..chat::Subject::default()
        })),
        ..request(&format!("r{}", "a".repeat(32)), "")
    };
    for (now, left) in [("Allow deploy?", true), ("Allow another?", false)] {
        let session = TerminalId::new();
        let mut ledger = Ledger::default();
        ledger.restore([((session, "0".into()), whole(kept.clone()), 0)], 0);
        ledger.observe(to_a([(session, shown(now))]), none(), 1);
        assert_eq!(due_for(&ledger, A).is_empty(), left, "{now}");
    }
}

#[test]
fn what_was_settled_before_a_long_stop_waits_for_a_session_slow_to_return() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let start = 3 * SETTLED_RETENTION_MS;
    let mut ledger = Ledger::default();
    ledger.restore(
        [((session, "r1".into()), SettledRequest::of(&prompt), 0)],
        start,
    );
    ledger.observe(nothing(), none(), start);
    let kept = ledger.observe(to_a([(session, prompt)]), none(), start + 1);
    assert_eq!(kept.len(), 1, "kept fresh in the store again");
    assert!(due_for(&ledger, A).is_empty());
}

#[test]
fn a_large_change_left_for_the_person_stays_theirs_in_its_new_file() {
    let session = TerminalId::new();
    let in_file = |name: &str| {
        let mut request = request("r1", "File change approval");
        request.subject = Some(Box::new(chat::Subject {
            whole: Some(format!("/var/tmp/{name}.diff")),
            ..chat::Subject::default()
        }));
        request
    };
    let before = in_file("before");
    for kept in [SettledRequest::of(&before), whole(before)] {
        let mut ledger = Ledger::default();
        ledger.restore([((session, "r1".into()), kept, 0)], 0);
        ledger.observe(to_a([(session, in_file("after"))]), none(), 1);
        assert!(due_for(&ledger, A).is_empty());
    }
}

/// How much of a large request is shown depends on what else waits.
#[test]
fn a_prompt_left_for_the_person_cut_short_stays_theirs_when_shown_whole() {
    let session = TerminalId::new();
    let id = format!("r{}", "a".repeat(32));
    let described = |description: &str| chat::Request {
        description: description.into(),
        ..request(&id, "File change approval")
    };
    let cut = described("The first lines");
    let shown_whole = described("The first lines and the rest");
    for kept in [SettledRequest::of(&cut), whole(cut)] {
        let mut ledger = Ledger::default();
        ledger.restore([((session, id.clone()), kept, 0)], 0);
        ledger.observe(to_a([(session, shown_whole.clone())]), none(), 1);
        assert!(due_for(&ledger, A).is_empty());
    }
}

#[test]
fn what_waits_at_turning_on_is_the_persons_though_its_id_was_settled_before() {
    let session = TerminalId::new();
    let waiting = request("1", "Delete the branch");
    let mut ledger = Ledger::default();
    ledger.restore(
        [((session, "1".into()), whole(request("1", "Read a file")), 0)],
        0,
    );
    let settled = ledger.settle_untracked([(session, waiting.clone())], 1);
    assert_eq!(settled.len(), 1);
    ledger.observe(to_a([(session, waiting)]), none(), 2);
    assert!(due_for(&ledger, A).is_empty());
}

#[test]
fn a_prompt_left_for_the_person_stays_theirs_when_it_reappears() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    let shown = || to_a([(session, prompt.clone())]);
    ledger.observe(shown(), none(), 0);
    let turn = start(&mut ledger, A);
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Current);
    // The session drops out for a moment, as across a handover, or the
    // automation is turned off and on: the prompt it left is not reviewed.
    ledger.observe(nothing(), none(), 2_000);
    ledger.disarm(A, 2_000);
    ledger.observe(shown(), none(), 3_000);
    assert!(due_for(&ledger, A).is_empty());
    // Nor after the daemon restarts, from what the store kept.
    let mut restarted = Ledger::default();
    restarted.restore(
        [((session, "r1".into()), SettledRequest::of(&prompt), 1_000)],
        0,
    );
    // Another request that took its ID is a new prompt.
    let mut reused = Ledger::default();
    reused.restore(
        [((session, "r1".into()), SettledRequest::of(&prompt), 1_000)],
        0,
    );
    reused.observe(to_a([(session, request("r1", "Tag"))]), none(), 4_000);
    assert_eq!(due_for(&reused, A).len(), 1);
    restarted.observe(shown(), none(), 4_000);
    assert!(due_for(&restarted, A).is_empty());
}

#[test]
fn a_prompt_that_reappears_undecided_is_decided_afresh() {
    let session = TerminalId::new();
    let (blinks, stays) = (request("r1", "Push"), request("r2", "Tag"));
    let mut ledger = Ledger::default();
    let both = || to_a([(session, blinks.clone()), (session, stays.clone())]);
    ledger.observe(both(), none(), 0);
    let turn = start(&mut ledger, A);
    ledger.observe(to_a([(session, stays.clone())]), none(), 1_000);
    ledger.observe(both(), none(), 2_000);
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(expected, &blinks);
    assert_eq!(ledger.claim(key, expected, 3_000), Claim::Gone);
    let due = due_for(&ledger, A);
    assert_eq!(due.len(), 1, "it waits for the next turn rather than none");
    assert_eq!(due[0].1, blinks);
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
    let due = due_for(&ledger, A);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0.1, "new");
}

#[test]
fn a_session_the_automation_is_off_for_keeps_its_prompts_when_turned_back_on() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let mut ledger = Ledger::default();
    let observed = ledger.observe(nothing(), [(session, prompt.clone())], 0);
    assert_eq!(observed.len(), 1);
    // Turned back on for the session: the prompt that waited stays.
    ledger.observe(to_a([(session, prompt.clone())]), none(), 1_000);
    assert!(due_for(&ledger, A).is_empty());
    // A new one is reviewed.
    ledger.observe(
        to_a([(session, prompt), (session, request("r2", "Test"))]),
        none(),
        2_000,
    );
    assert_eq!(due_for(&ledger, A).len(), 1);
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
    assert_eq!(observed, vec![((session, "r1".into()), prompt.clone())]);
    assert!(due_for(&ledger, A).is_empty());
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
    let turn = start(&mut ledger, A);
    assert!(ledger.turn_is_live(A));
    ledger.end_turn(A);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Current);
    // The answer was refused, so the prompt still waits: it stays the
    // person's rather than going to the automation again.
    ledger.observe(to_a([(session, prompt.clone())]), none(), 2_000);
    assert!(due_for(&ledger, A).is_empty());
    assert_ne!(ledger.claim(key, expected, 2_000), Claim::Current);
}

#[test]
fn a_prompt_no_turn_could_start_for_is_not_retried() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    let due = due_for(&ledger, A);
    let (key, expected) = &due[0];
    assert!(ledger.settle(key, expected, 0));
    assert!(due_for(&ledger, A).is_empty());
    assert!(!ledger.settle(key, expected, 1_000), "settled once");
    assert!(!ledger.is_active());
}

#[test]
fn a_turn_takes_the_oldest_first() {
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
    let due = due_for(&ledger, A);
    assert_eq!(
        due.iter()
            .map(|(key, _)| key.1.as_str())
            .collect::<Vec<_>>(),
        ["old", "new"]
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
    let turn = start(&mut ledger, A);
    assert_eq!(turn.prompts.len(), MAX_PROMPTS_PER_TURN);
    assert!(
        due_for(&ledger, A).is_empty(),
        "one turn at a time for each automation"
    );
    ledger.end_turn(A);
    assert_eq!(
        due_for(&ledger, A).len(),
        3,
        "the rest wait for the next turn"
    );
}

#[test]
fn a_turn_takes_no_more_than_it_can_read_and_a_long_prompt_goes_alone() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    let sized = |id: &str, bytes: usize| {
        let mut request = request(id, "x");
        request.description = "+".repeat(bytes);
        (session, request)
    };
    ledger.observe(
        to_a([
            sized("r1", MAX_DETAILS_BYTES * 2),
            sized("r2", MAX_DETAILS_BYTES / 2),
            sized("r3", MAX_DETAILS_BYTES / 2),
            sized("r4", 1),
        ]),
        none(),
        0,
    );
    let ids = |turn: &Turn| -> Vec<String> {
        turn.prompts
            .iter()
            .map(|(_, key, _)| key.1.clone())
            .collect()
    };
    let mut turns = Vec::new();
    for _ in 0..3 {
        let turn = start(&mut ledger, A);
        turns.push(ids(&turn));
        ledger.end_turn(A);
        for (_, key, expected) in &turn.prompts {
            assert!(ledger.settle(key, expected, 0));
        }
    }
    assert_eq!(turns, [vec!["r1"], vec!["r2", "r3"], vec!["r4"]]);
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
    let turn = start(&mut ledger, A);
    let (ended, settled) = ledger.disarm(A, 1_000);
    assert_eq!(ended, Some(turn.clone()));
    assert_eq!(settled, vec![((session, "r1".into()), request("r1", "x"))]);
    let (_, key, expected) = &turn.prompts[0];
    assert_eq!(ledger.claim(key, expected, 1_000), Claim::Settled);
    // Turned back on, it does not take up what it left.
    ledger.observe(
        vec![
            (A, session, request("r1", "x")),
            (B, session, request("r2", "y")),
        ],
        none(),
        2_000,
    );
    assert!(due_for(&ledger, A).is_empty());
    // The other automation's prompt is untouched.
    assert_eq!(due_for(&ledger, B).len(), 1);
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
    let turn = start(&mut ledger, A);
    assert_eq!(turn.prompts.len(), 1);
    assert!(due_for(&ledger, A).is_empty(), "one turn at a time");
    assert_eq!(due_for(&ledger, B).len(), 1, "another's turn may start");
    let other = start(&mut ledger, B);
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
    assert_eq!(due_for(&ledger, A).len(), 1);
    assert!(due_for(&ledger, B).is_empty());
}

/// What someone else wrote sends a prompt back once, whether or not what the
/// person wrote did.
#[test]
fn a_prompt_goes_back_once_for_the_person_and_once_for_others() {
    let session = TerminalId::new();
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, request("r1", "Push"))]), none(), 0);
    let mut anew = |why| {
        let turn = start(&mut ledger, A);
        ledger.end_turn(A);
        let (_, key, expected) = &turn.prompts[0];
        ledger.decide_anew(key, expected, Shown::default(), why)
    };
    assert!(anew(Why::Other));
    assert!(anew(Why::Person));
    assert!(!anew(Why::Other));
}

/// A session that can't be read is tried after each wait, and then left for
/// the person.
#[test]
fn a_prompt_whose_session_stays_unreadable_is_given_up() {
    let session = TerminalId::new();
    let prompt = request("r1", "Push");
    let key = (session, prompt.id.clone());
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    for _ in RETRY_AFTER_MS {
        assert!(ledger.retry_unread(&key, &prompt, 0));
    }
    assert!(!ledger.retry_unread(&key, &prompt, 0));
    assert!(ledger.settle(&key, &prompt, 0));
}

#[test]
fn restored_decisions_fence_reemitted_prompts_without_blocking_new_ones() {
    let session = TerminalId::new();
    let decided = request(&made("a"), "Push");
    let fresh = request(&made("b"), "Push");
    let mut ledger = Ledger::default();
    ledger.restore_decided(
        [(
            (session, decided.id.clone()),
            shared::title(&decided),
            shared::summary(&decided),
            100,
        )],
        1_000,
    );
    // The re-emitted prompt stays fenced, while a new prompt in the same
    // session with a different ID is never swallowed by `take_renamed`.
    let observed = ledger.observe(
        to_a([(session, decided.clone()), (session, fresh.clone())]),
        none(),
        1_000,
    );
    assert_eq!(observed, [((session, decided.id.clone()), decided)]);
    assert_eq!(due_for(&ledger, A), [((session, fresh.id.clone()), fresh)]);

    // A raw provider ID blocks the same prompt, but allows a different prompt
    // that later reuses the raw ID.
    let same_raw = request("1", "Push");
    let reused_raw = request("1", "Delete the branch");
    let mut raw_ledger = Ledger::default();
    raw_ledger.restore_decided(
        [(
            (session, "1".into()),
            shared::title(&same_raw),
            shared::summary(&same_raw),
            100,
        )],
        1_000,
    );
    raw_ledger.observe(to_a([(session, same_raw)]), none(), 1_000);
    assert!(due_for(&raw_ledger, A).is_empty());

    let mut reused_ledger = Ledger::default();
    let previous = request("1", "Push");
    reused_ledger.restore_decided(
        [(
            (session, "1".into()),
            shared::title(&previous),
            shared::summary(&previous),
            100,
        )],
        1_000,
    );
    reused_ledger.observe(to_a([(session, reused_raw.clone())]), none(), 1_000);
    assert_eq!(
        due_for(&reused_ledger, A),
        [((session, "1".into()), reused_raw)]
    );
}

/// What was left for the person goes back only to the automation asked, and
/// only while a session still shows it.
#[test]
fn a_prompt_left_for_the_person_is_taken_back_when_they_ask() {
    let session = TerminalId::new();
    let (left, gone) = (request("r1", "Run tests"), request("r2", "Push"));
    let mut ledger = Ledger::default();
    ledger.settle_untracked([(session, left.clone()), (session, gone)], 0);
    ledger.observe(to_a([(session, left.clone())]), none(), 1);
    assert!(due_for(&ledger, A).is_empty());

    let given = ledger.take_back(A, [(session, left.clone())], 2);
    assert_eq!(given, [(session, "r1".to_owned())]);
    assert_eq!(due_for(&ledger, A).len(), 1);
    // The next look finds it as it is, and deciding it settles it again.
    ledger.observe(to_a([(session, left.clone())]), none(), 3);
    start(&mut ledger, A);
    let key = (session, "r1".to_owned());
    assert!(ledger.take_back(A, [(session, left.clone())], 4).is_empty());
    assert_eq!(ledger.claim(&key, &left, 5), Claim::Current);
    ledger.observe(to_a([(session, left)]), none(), 6);
    assert!(due_for(&ledger, A).is_empty());
}

/// A prompt whose runs failed is tried at once rather than after its wait.
#[test]
fn asking_tries_a_failed_prompt_without_waiting() {
    let session = TerminalId::new();
    let prompt = request("r1", "Run tests");
    let mut ledger = Ledger::default();
    ledger.observe(to_a([(session, prompt.clone())]), none(), 0);
    start(&mut ledger, A);
    ledger.end_turn(A);
    let key = (session, "r1".to_owned());
    assert!(ledger.retry(&key, &prompt, 1_000));
    assert!(due_at(&ledger, A, 2_000).is_empty());
    ledger.take_back(A, [(session, prompt)], 2_000);
    assert_eq!(due_at(&ledger, A, 2_000).len(), 1);
}
