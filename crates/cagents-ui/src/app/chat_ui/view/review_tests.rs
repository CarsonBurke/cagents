//! The chat of an automation that answers permission prompts: each message a
//! run was sent reads as its requests and what came of each.

use super::*;
use crate::app::chat_reviews::Rest;
use crate::app::chat_ui::review::{self, Press};
use crate::app::chat_ui::test_support::{TextsAndProse, laid_out, operated};
use crate::automations::prompts::{
    Decision, Outcome,
    runs::{Asked, Prompt, PromptRun, Stand, Waits, sent_digest},
};
use crate::chat::request_summary::AskForm;
use uuid::Uuid;

const SENT: &str = "Decide the prompts below.\n\n## Prompt P1\n\nrm -rf ~/builds";
const REPLY: &str = r#"{"answers":[{"prompt":"P1","answer":"defer"}]}"#;

fn said(id: &str, role: chat::Role, words: &str, at: u64) -> chat::Item {
    chat::Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: words.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(at),
        at: Some(at),
    }
}

fn sent(id: &str, words: &str, at: u64) -> chat::Item {
    said(id, chat::Role::User, words, at)
}

fn replied(id: &str, at: u64) -> chat::Item {
    said(id, chat::Role::Assistant, REPLY, at)
}

fn asked(form: AskForm, text: &str) -> Asked {
    Asked {
        session: crate::model::TerminalId::new(),
        request_id: "request".into(),
        form,
        text: text.into(),
        besides: String::new(),
        cut: false,
        project: Some("project".into()),
        chat: Some("Fix the login tests".into()),
        device: None,
    }
}

fn decided(outcome: Outcome, reason: &str) -> Stand {
    Stand::Decided(Box::new(Decision {
        id: Uuid::new_v4(),
        device: None,
        session: crate::model::TerminalId::new(),
        request_id: "request".into(),
        prompt: "Run a command".into(),
        outcome,
        action: None,
        reason: reason.into(),
        at_ms: 2_000,
        reviewer: None,
        summary: String::new(),
        automation: None,
        firing: None,
    }))
}

fn run(message: &str, at_ms: u64, prompts: Vec<(Asked, Stand)>) -> PromptRun {
    let prompts: Vec<_> = prompts
        .into_iter()
        .map(|(asked, stand)| Prompt {
            asked,
            stand,
            waits: Waits::No,
            again: false,
        })
        .collect();
    PromptRun {
        firing: Uuid::new_v4(),
        at_ms,
        sent: Some(sent_digest(message)),
        mark: format!("{prompts:?}"),
        prompts,
    }
}

fn builds(stand: Stand) -> PromptRun {
    run(
        SENT,
        1_000,
        vec![(asked(AskForm::Command, "rm -rf ~/builds"), stand)],
    )
}

fn shown(items: &[chat::Item], runs: Vec<PromptRun>) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = prepared_runtime_for_test(items);
    read(&mut runtime, runs);
    (runtime, handle)
}

/// Shows `runs` as read up to the newest message.
fn read(runtime: &mut Runtime, runs: Vec<PromptRun>) {
    let newest = runtime.newest_sent().map(str::to_owned);
    runtime.show_runs(runs, None, newest);
}

fn rows(runtime: &Runtime) -> Vec<String> {
    let items = &runtime.snapshot.items;
    let mut rows = Vec::new();
    for turn in runtime.turns.iter() {
        runtime.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, _) = placement {
                rows.push(match part {
                    TurnPart::Asked(at) => format!("asked {at}"),
                    TurnPart::Prompt(index) => items[index].id.clone(),
                    TurnPart::Prose(at) => items[turn.prose[at].index].id.clone(),
                    other => format!("{other:?}"),
                });
            }
        });
    }
    rows
}

fn open(runtime: &mut Runtime, at: usize) {
    let fold = runtime.turns[0].fold.as_ref().unwrap().key.clone();
    runtime.press_request(Press::Sent { fold, at });
}

/// Everything the transcript draws, in the controls and in the prose.
fn texts(runtime: &Runtime) -> Vec<String> {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = super::tests::view_at(runtime, 620.0);
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(620.0, 720.0));
    let drawn = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        TextsAndProse::default(),
    );
    drawn.0
}

fn says(drawn: &[String], words: &str) -> bool {
    drawn.iter().any(|text| text.contains(words))
}

#[test]
fn a_run_reads_as_its_request_and_what_came_of_it() {
    let (mut runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000), replied("a1", 2_000)],
        vec![builds(decided(
            Outcome::Deferred,
            "It deletes files outside the worktree.",
        ))],
    );
    assert_eq!(rows(&runtime), ["asked 0"]);
    let drawn = texts(&runtime);
    for words in [
        "project · Fix the login tests",
        "rm -rf ~/builds",
        "Left for you. It deletes files outside the worktree.",
        "What it was sent",
    ] {
        assert!(says(&drawn, words), "{words}: {drawn:?}");
    }
    assert!(!says(&drawn, "Decide the prompts"), "{drawn:?}");
    assert!(!says(&drawn, "answers"), "{drawn:?}");

    // Everything sent and said is a press away, beneath the request.
    open(&mut runtime, 0);
    assert_eq!(rows(&runtime), ["asked 0", "p1", "a1"]);
    let drawn = texts(&runtime);
    assert!(says(&drawn, "Decide the prompts below."), "{drawn:?}");
    open(&mut runtime, 0);
    assert_eq!(rows(&runtime), ["asked 0"]);
}

#[test]
fn the_message_a_run_was_sent_opens_beneath_the_request_pressed() {
    let (mut runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000), replied("a1", 2_000)],
        vec![run(
            SENT,
            1_000,
            vec![
                (asked(AskForm::Command, "one"), Stand::Deciding),
                (asked(AskForm::Command, "two"), Stand::Deciding),
            ],
        )],
    );
    open(&mut runtime, 0);
    assert_eq!(rows(&runtime), ["asked 0", "p1", "a1", "asked 1"]);
    open(&mut runtime, 1);
    assert_eq!(rows(&runtime), ["asked 0", "asked 1", "p1", "a1"]);
    open(&mut runtime, 1);
    assert_eq!(rows(&runtime), ["asked 0", "asked 1"]);
}

/// What the person writes in the chat, and what the agent answers them, stay
/// as in any other, as does all of a chat without such runs.
#[test]
fn what_the_person_writes_stays_theirs() {
    let items = [
        sent("p1", SENT, 1_000),
        replied("a1", 2_000),
        sent("p2", "Why did you leave that one?", 3_000),
        said("a2", chat::Role::Assistant, "It deletes files.", 4_000),
    ];
    let (runtime, _handle) = shown(&items, vec![builds(Stand::Unknown)]);
    assert_eq!(rows(&runtime), ["asked 0", "p2", "a2"]);

    let (runtime, _handle) = shown(&items, Vec::new());
    assert_eq!(rows(&runtime), ["p1", "a1", "p2", "a2"]);
}

#[test]
fn runs_sent_the_same_words_keep_their_own_outcomes() {
    let mut first = builds(decided(Outcome::Denied, "First."));
    let mut second = builds(decided(Outcome::Approved, "Second."));
    (first.at_ms, second.at_ms) = (1_000, 100_000);
    let (runtime, _handle) = shown(
        &[
            sent("p1", SENT, 1_100),
            replied("a1", 2_000),
            sent("p2", SENT, 100_100),
            replied("a2", 101_000),
        ],
        vec![second.clone(), first.clone()],
    );
    let runs: Vec<_> = runtime
        .turns
        .iter()
        .filter_map(|turn| Some(turn.review.as_ref()?.run.firing))
        .collect();
    assert_eq!(runs, [first.firing, second.firing]);

    // Where only the later message is loaded, it still shows its own.
    let (runtime, _handle) = shown(&[sent("p2", SENT, 100_100)], vec![first, second.clone()]);
    assert_eq!(
        runtime.turns[0].review.as_ref().unwrap().run.firing,
        second.firing
    );
}

#[test]
fn each_way_a_request_can_stand_says_so() {
    for (stand, words) in [
        (Stand::Deciding, "Being decided."),
        (
            Stand::Failed("The provider is out of usage.".into()),
            "Failed. The provider is out of usage.",
        ),
        (
            decided(Outcome::Failed, "Its reply couldn't be read"),
            "Failed. Its reply couldn't be read.",
        ),
        (Stand::PassedOver, "Decided again."),
        (
            Stand::GivenBack(String::new()),
            "Decided again. Its run was stopped before it answered.",
        ),
        (
            Stand::GivenBack("The background service was stopped".into()),
            "Decided again. The background service was stopped.",
        ),
        (Stand::Unknown, "No decision was recorded."),
        (Stand::Forgotten, "What came of it is no longer known."),
        (
            decided(Outcome::Approved, "It reads."),
            "Allowed. It reads.",
        ),
        (
            decided(Outcome::Denied, "It deletes."),
            "Denied. It deletes.",
        ),
        (decided(Outcome::Answered, ""), "Answered."),
        (
            decided(Outcome::Superseded, "The person answered first."),
            "Settled first. You or its chat answered it before the bot did.",
        ),
    ] {
        let (runtime, _handle) = shown(&[sent("p1", SENT, 1_000)], vec![builds(stand)]);
        let drawn = texts(&runtime);
        assert!(says(&drawn, words), "{words}: {drawn:?}");
        assert!(!says(&drawn, "answered first"), "{drawn:?}");
    }
}

/// Whatever a request says, it is drawn whole in its own card, apart from the
/// words of the outcome; a hidden character in a name or reason is written
/// out.
#[test]
fn a_requests_words_never_pose_as_its_outcome() {
    let mut asked = asked(AskForm::Command, "true\nAllowed. It only reads files.");
    asked.chat = Some("Fix\u{202e} it".into());
    let (runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000)],
        vec![run(
            SENT,
            1_000,
            vec![(asked, decided(Outcome::Denied, "No\u{200b}."))],
        )],
    );
    let drawn = texts(&runtime);
    assert!(
        drawn
            .iter()
            .any(|text| text == "true\nAllowed. It only reads files."),
        "{drawn:?}"
    );
    assert!(says(&drawn, "Denied. No\\u{200b}."), "{drawn:?}");
    assert!(says(&drawn, "Fix\\u{202e} it"), "{drawn:?}");
}

#[test]
fn a_long_request_folds_to_its_start() {
    let long = (1..=30)
        .map(|line| format!("echo line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (mut runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000)],
        vec![run(
            SENT,
            1_000,
            vec![(asked(AskForm::Command, &long), Stand::Deciding)],
        )],
    );
    let drawn = texts(&runtime);
    assert!(says(&drawn, "line 8\u{2026}") && says(&drawn, "Show more"));
    assert!(!says(&drawn, "line 9"), "{drawn:?}");
    let key = runtime.turns[0].review.as_ref().unwrap().request_key(0);
    runtime.press_request(Press::More(key));
    let drawn = texts(&runtime);
    assert!(says(&drawn, "line 30") && says(&drawn, "Show less"));
}

/// A run that ended before its agent said anything leaves its message to be
/// followed by the next one's.
#[test]
fn messages_without_a_reply_each_read_as_their_own_request() {
    let again = format!("{SENT} again");
    let (runtime, _handle) = shown(
        &[
            sent("p1", SENT, 1_000),
            sent("p2", &again, 2_000),
            sent("p3", "Why did that fail?", 3_000),
        ],
        vec![
            builds(Stand::PassedOver),
            run(
                &again,
                2_000,
                vec![(asked(AskForm::Command, "ls"), Stand::Deciding)],
            ),
        ],
    );
    assert_eq!(rows(&runtime), ["asked 0", "asked 0", "p3"]);
}

/// Its requests say how a run went, so nothing beneath them says it again.
#[test]
fn a_run_closes_with_what_came_of_its_requests() {
    let finished = |runs| {
        let (mut runtime, handle) = shown(&[sent("p1", SENT, 1_000), replied("a1", 2_000)], runs);
        runtime.finished_stamp = Some(FinishedStamp {
            at: runtime.snapshot.finished_at.unwrap_or_default(),
            outcome: TurnOutcome::Finished,
            when: "just now".into(),
            full: "Now".into(),
        });
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.finished_at = Some(Default::default());
        runtime.snapshot = Arc::new(snapshot);
        (runtime, handle)
    };
    let (runtime, _handle) = finished(Vec::new());
    assert!(runtime.closing().is_some());
    let (runtime, _handle) = finished(vec![builds(decided(Outcome::Approved, "It lists."))]);
    assert_eq!(runtime.closing(), None);
}

/// A reader at the end reads on from the request they opened rather than
/// being taken past it.
#[test]
fn a_request_opened_at_the_end_stays_in_place() {
    let words = |at: usize| format!("{SENT} {at}\n{}", "More of it.\n".repeat(20));
    let items: Vec<_> = (0..12)
        .map(|at| sent(&format!("p{at}"), &words(at), at as u64 * 1_000 + 1))
        .collect();
    let runs = (0..12)
        .map(|at| {
            run(
                &words(at),
                at as u64 * 1_000,
                vec![(asked(AskForm::Command, "ls"), Stand::Unknown)],
            )
        })
        .collect();
    let (mut runtime, _handle) = shown(&items, runs);
    texts(&runtime);
    let row = |runtime: &Runtime| {
        let key = runtime.turns[10].review.as_ref().unwrap().request_key(0);
        runtime.scroll_memory.offsets()[&key]
    };
    let before = row(&runtime);
    let fold = runtime.turns[10].fold.as_ref().unwrap().key.clone();
    runtime.press_request(Press::Sent { fold, at: 0 });
    texts(&runtime);
    assert!(
        (row(&runtime) - before).abs() <= 1.0,
        "{before} {}",
        row(&runtime)
    );
}

/// A message that arrives in view never shows as the person's before the
/// record says whose it is, and shows whatever comes of reading that.
#[test]
fn a_new_message_waits_for_the_record() {
    let words = format!("{SENT} again");
    let mut items = vec![sent("p1", SENT, 1_000), replied("a1", 2_000)];
    let (mut runtime, handle) = shown(&items, vec![builds(Stand::Unknown)]);
    items.push(sent("p2", &words, 9_000));
    items.push(replied("a2", 9_500));
    super::tests::publish(&mut runtime, &handle, &items, 2);
    assert_eq!(rows(&runtime), ["asked 0"]);
    // A read from before the message came says nothing of it.
    runtime.show_runs(Vec::new(), None, Some("p1".into()));
    assert_eq!(rows(&runtime), ["asked 0"]);
    let again = vec![(asked(AskForm::Command, "ls"), Stand::Deciding)];
    read(&mut runtime, vec![run(&words, 9_000, again)]);
    assert_eq!(rows(&runtime), ["asked 0", "asked 0"]);

    // Once it waited long enough it shows as it is.
    items.push(sent("p3", &format!("{SENT} once more"), 12_000));
    super::tests::publish(&mut runtime, &handle, &items, 3);
    assert_eq!(rows(&runtime), ["asked 0", "asked 0"]);
    read(&mut runtime, Vec::new());
    assert_eq!(rows(&runtime), ["asked 0", "asked 0", "p3"]);
}

/// A chat whose record was never read shows none of the words its runs were
/// sent before their requests can stand in their place, and all of them where
/// it has none.
#[test]
fn a_chat_first_opened_waits_for_the_record() {
    let items = [
        sent("p1", SENT, 1_000),
        replied("a1", 2_000),
        sent("p2", "And from me", 3_000),
    ];
    let (mut runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(
        rows(&runtime),
        ["p1", "a1", "p2"],
        "no such automation's chat"
    );
    runtime.expect_runs();
    assert_eq!(rows(&runtime), Vec::<String>::new());
    runtime.show_runs(vec![builds(Stand::Unknown)], Some(Rest::None), None);
    assert_eq!(rows(&runtime), ["asked 0", "p2"]);

    for (rest, newest) in [(Some(Rest::None), None), (None, Some("p2".to_owned()))] {
        let (mut runtime, _handle) = prepared_runtime_for_test(&items);
        runtime.expect_runs();
        runtime.show_runs(Vec::new(), rest, newest);
        assert_eq!(rows(&runtime), ["p1", "a1", "p2"]);
        runtime.expect_runs();
        assert_eq!(rows(&runtime), ["p1", "a1", "p2"], "once");
    }
}

/// What the person typed shows at once, also right after a request that is
/// itself waiting for its record.
#[test]
fn what_the_person_types_never_waits() {
    let mut items = vec![sent("p1", SENT, 1_000), replied("a1", 2_000)];
    let (mut runtime, handle) = shown(&items, vec![builds(Stand::Unknown)]);
    items.push(sent("p2", &format!("{SENT} again"), 9_000));
    items.push(sent("p3", "And from me", 9_100));
    super::tests::publish(&mut runtime, &handle, &items, 2);
    assert_eq!(rows(&runtime), ["asked 0", "p3"]);
}

/// Only a request that still waits for the person stands out.
#[test]
fn a_request_left_for_the_person_stands_out_while_it_waits() {
    let mut run = builds(decided(Outcome::Deferred, "It deletes files."));
    let theme = cosmic::theme::active();
    let color = |run: &PromptRun| (review::came_of(&run.prompts[0]).color)(&theme);
    assert_eq!(color(&run), design::muted_icon_color(&theme));
    run.prompts[0].waits = Waits::NotKnownYet;
    assert_eq!(color(&run), design::muted_icon_color(&theme));
    run.prompts[0].waits = Waits::Yes;
    assert_eq!(color(&run), design::warning_color(&theme));
}

/// A run the daemon no longer keeps stays as it was, asking for nothing.
#[test]
fn a_run_no_longer_kept_asks_for_nothing() {
    let mut run = builds(decided(Outcome::Deferred, "It deletes files."));
    run.prompts[0].waits = Waits::Yes;
    let firing = run.firing;
    let (mut runtime, _handle) = shown(&[sent("p1", SENT, 1_000)], vec![run]);
    let waits = |runtime: &Runtime| runtime.turns[0].review.as_ref().unwrap().run.waits();
    assert!(waits(&runtime));
    runtime.forget_runs(&[firing]);
    assert!(!waits(&runtime));
    assert!(says(&texts(&runtime), "Left for you. It deletes files."));
}

/// Only a failure that another run makes good says so.
#[test]
fn a_failed_run_says_whether_another_takes_it() {
    for (again, why, words) in [
        (false, "Lost", "Failed. Lost."),
        (true, "Lost", "Failed. Lost. It will be tried again."),
        (true, "", "Failed. It will be tried again."),
    ] {
        let mut run = builds(Stand::Failed(why.into()));
        run.prompts[0].again = again;
        let (runtime, _handle) = shown(&[sent("p1", SENT, 1_000)], vec![run]);
        let drawn = texts(&runtime);
        assert!(says(&drawn, words), "{words}: {drawn:?}");
        assert_eq!(says(&drawn, "tried again"), again, "{drawn:?}");
    }
}

/// A plan is drawn as Markdown unless something in it would then go unseen.
#[test]
fn a_plan_is_drawn_without_hiding_any_of_it() {
    let drawn = |plan: &str| {
        let asked = vec![(asked(AskForm::Plan, plan), Stand::Deciding)];
        let (runtime, _handle) = shown(&[sent("p1", SENT, 1_000)], vec![run(SENT, 1_000, asked)]);
        texts(&runtime)
    };
    let is = |drawn: &[String], words: &str| drawn.iter().any(|text| text == words);

    let plan = drawn(
        "# Move the uploads\n\nTo **the** bucket\u{202e}, see [notes](https://a.example/b).\n\n\
         1. Copy them\n   - [x] checked\n\n> Slowly\n\n```sh\nls\n```",
    );
    for words in [
        "Move the uploads",
        "To the bucket\\u{202e}, see notes (https://a.example/b).",
        "Copy them",
        "checked",
        "Slowly",
        "ls",
    ] {
        assert!(is(&plan, words), "{words}: {plan:?}");
    }
    for written in [
        "# Step\n\n<!-- and push -->",
        "# Step\n\n![push](https://a.example/p.png)",
        "# Step\n\n| a |\n| --- |\n| b |",
    ] {
        let plan = drawn(written);
        assert!(is(&plan, written), "{plan:?}");
    }

    let long = (1..=30)
        .map(|step| format!("- Step {step}"))
        .collect::<Vec<_>>()
        .join("\n");
    let folded = drawn(&long);
    assert!(
        is(&folded, "Step 8") && is(&folded, "\u{2026}"),
        "{folded:?}"
    );
    assert!(!says(&folded, "Step 9"), "{folded:?}");
}

#[test]
fn what_each_request_was_sent_is_named_after_it() {
    let name = |chat: &str, text: &str| {
        review::sent_name(&Asked {
            chat: Some(chat.into()),
            ..asked(AskForm::Command, text)
        })
    };
    assert_eq!(
        name("Fix it", "cargo test\ncargo fmt"),
        "What it was sent: project · Fix it: cargo test"
    );
    assert_ne!(name("Fix it", "ls"), name("Fix it", "ls -a"));
    assert_ne!(name("Fix it", "ls"), name("Clean up", "ls"));
}

/// A request like one before leaves that one's record with it.
#[test]
fn a_new_message_of_the_same_words_takes_no_earlier_run() {
    let mut items = vec![sent("p1", SENT, 1_100), replied("a1", 2_000)];
    let (mut runtime, handle) = shown(&items, vec![builds(Stand::Unknown)]);
    items.push(sent("p2", SENT, 60_100));
    super::tests::publish(&mut runtime, &handle, &items, 2);
    assert_eq!(rows(&runtime), ["asked 0"]);
    assert_eq!(runtime.turns[0].review.as_ref().unwrap().run.at_ms, 1_000);
    let again = vec![(asked(AskForm::Command, "rm -rf ~/builds"), Stand::Deciding)];
    read(&mut runtime, vec![run(SENT, 60_000, again)]);
    let ran: Vec<_> = runtime
        .turns
        .iter()
        .filter_map(|turn| Some(turn.review.as_ref()?.run.at_ms))
        .collect();
    assert_eq!(ran, [1_000, 60_000]);
}

/// A decision, or a new run, draws its own request again and no other's.
#[test]
fn rows_above_keep_as_new_requests_arrive() {
    let words = |at: usize| format!("{SENT} {at}");
    let items: Vec<_> = (0..200)
        .map(|at| sent(&format!("p{at}"), &words(at), at as u64 * 1_000 + 1))
        .collect();
    let mut runs: Vec<_> = (0..200)
        .map(|at| {
            run(
                &words(at),
                at as u64 * 1_000,
                vec![(asked(AskForm::Command, "ls"), Stand::Deciding)],
            )
        })
        .collect();
    let (mut runtime, _handle) = shown(&items, runs.clone());
    let fingerprints = |runtime: &Runtime| -> Vec<_> {
        runtime
            .turns
            .iter()
            .flat_map(|turn| runtime.turn_row_fingerprints(turn, true))
            .map(|(_, fingerprint)| fingerprint)
            .collect()
    };
    let before = fingerprints(&runtime);
    assert_eq!(before.len(), 200);
    runs[199].prompts[0].stand = decided(Outcome::Approved, "It lists files.");
    runs[199].mark = "allowed".into();
    read(&mut runtime, vec![runs.pop().unwrap()]);
    let after = fingerprints(&runtime);
    assert_eq!(before[..199], after[..199]);
    assert_ne!(before[199], after[199]);
}

/// A linked device's chat is named with its device, and can't be opened here.
#[test]
fn a_request_from_another_device_says_which() {
    let elsewhere = Asked {
        device: Some("Laptop".into()),
        project: None,
        ..asked(AskForm::Command, "ls")
    };
    let (runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000)],
        vec![run(SENT, 1_000, vec![(elsewhere, Stand::Deciding)])],
    );
    let drawn = texts(&runtime);
    assert!(says(&drawn, "Laptop · Fix the login tests"), "{drawn:?}");
}

#[test]
fn find_opens_what_a_run_was_sent() {
    let (runtime, _handle) = shown(
        &[sent("p1", SENT, 1_000), replied("a1", 2_000)],
        vec![builds(Stand::Unknown)],
    );
    let target = runtime.target;
    let key = runtime.turns[0].fold.as_ref().unwrap().key.clone();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "prompts below".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.opened.get(&key), Some(&true));
    assert_eq!(rows(runtime), ["asked 0", "p1", "a1"]);
}
