use super::{
    super::{
        test_support::{a11y_nodes, announced, bring_in_sight, button_bounds, laid_out},
        tests::{
            chat_runtime, limited_automatic_chat, live_chat, live_chat_for_provider,
            report_codex_quota,
        },
    },
    *,
};
use crate::ui_controls::Calendar;
use jiff::{Timestamp, tz::TimeZone};

const NOW: &str = "2026-12-02T12:00:00Z";
const NOW_MS: u64 = 1_796_212_800_000;
/// At 15:30 that day.
const RESET_MS: u64 = 1_796_225_400_000;

fn calendar(now: &str) -> Calendar {
    Calendar::new(now.parse::<Timestamp>().unwrap(), TimeZone::UTC)
}

fn view(app: &Cagents, target: Target) -> LimitWaitView {
    LimitWaitView {
        chat: app.chat_runtime(target).unwrap().session.id,
        state: LimitWaitState::Waiting,
        until_ms: Some(RESET_MS),
        back: false,
        own: false,
        account: Some("Work".into()),
    }
}

/// The daemon answers the question asked last.
fn answer(app: &mut Cagents, target: Target, answer: Result<Vec<LimitWaitView>, String>) {
    let asked = app
        .chat_runtime(target)
        .unwrap()
        .limit_wait
        .asked
        .clone()
        .expect("a question under way");
    let answer = answer.map(|waits| Some(LimitWaitsReply { waits }));
    drop(app.handle_chat_ui(Action::LimitWaitRead(target, asked, answer)));
}

/// What the notice announces at `now`, with the names of the buttons it can be
/// answered by.
fn notice(app: &Cagents, target: Target, now: &str, width: f32) -> Option<(String, Vec<String>)> {
    let runtime = app.chat_runtime(target).unwrap();
    // The whole of it, as someone hears who comes to the chat now.
    runtime.limit_wait.heard.take();
    let mut view = runtime.limit_wait_notice(None, &calendar(now))?;
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut view, &renderer, iced::Size::new(width, 800.0));
    let accessible = view.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let mut words = Vec::new();
    let mut buttons = Vec::new();
    for node in a11y_nodes(&accessible) {
        let node = node.node();
        if node.role() == iced_accessibility::accesskit::Role::Button {
            let label = node.label().unwrap_or_default().to_owned();
            let bounds = button_bounds(&accessible, &label).unwrap();
            assert!(
                bounds.x1 <= f64::from(width) + 0.1,
                "{label} fits {width} px: {bounds:?}"
            );
            buttons.push(label);
        } else if node.live().is_some()
            && let Some(text) = node.value().or(node.label())
        {
            // A button's own text is no part of what the notice announces.
            words.push(text.to_owned());
        }
    }
    Some((words.join(" "), buttons))
}

fn asked(app: &mut Cagents) -> Target {
    let (_, target) = limited_automatic_chat(app, "");
    drop(app.ask_limit_wait(target));
    target
}

#[test]
fn a_waiting_conversation_says_when_it_continues_and_what_can_change_that() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    assert_eq!(notice(&app, target, NOW, 700.0), None);
    let waiting = view(&app, target);
    let own = LimitWaitView {
        own: true,
        ..waiting.clone()
    };
    let with = |state| LimitWaitView {
        state,
        ..waiting.clone()
    };
    let later = "2026-12-02T15:31:00Z";
    for (view, now, says, offers) in [
        (
            waiting.clone(),
            NOW,
            "Every Codex account is out of usage. Continues by itself today at 15:30, when Work resets.",
            &["Try now", "Don’t continue"][..],
        ),
        (
            own.clone(),
            NOW,
            "Work is out of usage. Continues by itself today at 15:30, when it resets.",
            &["Try now", "Don’t continue"],
        ),
        (
            LimitWaitView {
                account: None,
                until_ms: None,
                ..own
            },
            NOW,
            "This chat’s account is out of usage. When it resets isn’t known",
            &["Try now", "Don’t continue"],
        ),
        (
            waiting.clone(),
            later,
            "Continues by itself in a moment.",
            &["Start now", "Don’t continue"],
        ),
        (
            with(LimitWaitState::Ended),
            NOW,
            "Usage resets today at 15:30. This chat won’t continue by itself, but a message from another agent can start it.",
            &["Resume when back"],
        ),
        (
            with(LimitWaitState::Ended),
            later,
            "stays stopped until you or another agent writes to it, or you start it.",
            &["Start now"],
        ),
        (
            with(LimitWaitState::Overdue),
            "2026-12-03T17:00:00Z",
            "Usage came back yesterday at 15:30. This chat waits for you to start it, or for a message.",
            &["Start now"],
        ),
        (
            with(LimitWaitState::Unsure),
            later,
            "can’t tell whether this chat was already asked to continue.",
            &["Start now"],
        ),
    ] {
        drop(app.ask_limit_wait(target));
        answer(&mut app, target, Ok(vec![view]));
        for width in [700.0, 320.0] {
            let (words, buttons) = notice(&app, target, now, width).unwrap();
            assert!(words.contains(says), "{words}");
            assert_eq!(buttons, offers, "{words}");
        }
    }
    // One that went on takes the notice away.
    drop(app.ask_limit_wait(target));
    answer(&mut app, target, Ok(Vec::new()));
    assert_eq!(notice(&app, target, NOW, 700.0), None);
}

#[test]
fn a_press_is_answered_before_an_older_question() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    let waiting = view(&app, target);
    let older = chat_runtime(&app, target.card)
        .limit_wait
        .asked
        .clone()
        .unwrap();
    drop(app.change_limit_wait(target, LimitWaitChange::Stop));
    drop(app.handle_chat_ui(Action::LimitWaitRead(
        target,
        older,
        Ok(Some(LimitWaitsReply {
            waits: vec![waiting.clone()],
        })),
    )));
    assert_eq!(notice(&app, target, NOW, 700.0), None);
    // Nor does a question the daemon's news raises replace the press.
    drop(app.ask_limit_wait(target));
    assert!(chat_runtime(&app, target.card).limit_wait.changing);

    let refusal = "This chat is going on already.";
    answer(&mut app, target, Err(refusal.into()));
    answer(&mut app, target, Ok(vec![waiting]));
    let (words, buttons) = notice(&app, target, NOW, 700.0).unwrap();
    assert!(words.contains(refusal), "{words}");
    assert_eq!(buttons, ["Try now", "Don’t continue"]);
}

/// The answer to a press is addressed to the pane it was pressed in. One that
/// reconnects meanwhile asks anew, rather than waiting for it for good.
#[test]
fn a_press_the_chat_reconnected_during_does_not_hold_up_the_line() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    let waiting = view(&app, target);
    answer(&mut app, target, Ok(vec![waiting.clone()]));
    drop(app.change_limit_wait(target, LimitWaitChange::Stop));
    let pressed = chat_runtime(&app, target.card).limit_wait.asked.clone();

    let moved = app.chat_ui.next_target(target.card);
    app.chat_runtime_mut(target).unwrap().retarget(moved);
    drop(app.handle_chat_ui(Action::LimitWaitRead(
        target,
        pressed.unwrap(),
        Ok(Some(LimitWaitsReply { waits: Vec::new() })),
    )));
    assert!(!chat_runtime(&app, target.card).limit_wait.changing);
    drop(app.ask_limit_wait(moved));
    let ended = LimitWaitView {
        state: LimitWaitState::Ended,
        ..waiting
    };
    answer(&mut app, moved, Ok(vec![ended]));
    let (words, buttons) = notice(&app, moved, NOW, 700.0).unwrap();
    assert!(words.contains("won’t continue by itself"), "{words}");
    assert_eq!(buttons, ["Resume when back"]);
}

/// Why a press was refused goes with the wait it was about.
#[test]
fn a_refusal_is_not_said_of_a_later_limit() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    let waiting = view(&app, target);
    drop(app.change_limit_wait(target, LimitWaitChange::Stop));
    let refusal = "This chat is going on already.";
    answer(&mut app, target, Err(refusal.into()));
    answer(&mut app, target, Ok(Vec::new()));

    drop(app.ask_limit_wait(target));
    answer(&mut app, target, Ok(vec![waiting]));
    let (words, _) = notice(&app, target, NOW, 700.0).unwrap();
    assert!(!words.contains(refusal), "{words}");
}

/// A chat with one message queued, whose stopped turn the person had finished.
fn queued_behind_start(app: &mut Cagents) -> Target {
    let card = live_chat(app, Some("stopped"));
    let target = chat_runtime(app, card).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .hold_followup("next task".into());
    drop(app.change_limit_wait(target, LimitWaitChange::Start));
    drop(app.dispatch_queued(target));
    assert!(
        chat_runtime(app, card).commands.is_idle(),
        "Start goes first"
    );
    target
}

fn queue_sent(app: &Cagents, target: Target) -> bool {
    let sending = chat_runtime(app, target.card).commands.in_flight();
    sending.is_some_and(|sending| {
        sending
            .sent
            .as_deref()
            .is_some_and(|text| text.trim() == "next task")
    })
}

/// Start puts the stopped turn ahead of what is queued here, also where the
/// conversation gets another process and pane for it.
#[test]
fn the_queue_follows_the_turn_the_person_had_finished() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = queued_behind_start(&mut app);
    let handle = chat_runtime(&app, target.card).handle().unwrap().clone();

    // The conversation is in another process, which has begun nothing yet
    // and counts its turns anew.
    let start = app.chat_ui.start_first.get_mut(&target.card).unwrap();
    start.chat = TerminalId::new();
    start.turn += 7;
    drop(app.dispatch_queued(target));
    assert!(chat_runtime(&app, target.card).commands.is_idle());

    super::super::tests::publish(&mut app, target, &handle, |snapshot| {
        snapshot.busy = true;
        snapshot.turn_generation += 1;
    });
    drop(app.dispatch_queued(target));
    assert!(!queue_sent(&app, target), "it waits for that turn's end");
    super::super::tests::publish(&mut app, target, &handle, |snapshot| {
        snapshot.busy = false;
    });
    drop(app.dispatch_queued(target));
    assert!(queue_sent(&app, target));
}

/// The queue isn't kept for a turn that never begins, nor for one that came
/// and went unseen.
#[test]
fn the_queue_goes_without_the_turn_the_person_had_finished() {
    let ways: [fn(&mut Cagents, Target); 3] = [
        |app, target| answer(app, target, Err("This chat is going on already.".into())),
        |app, target| {
            let start = app.chat_ui.start_first.get_mut(&target.card).unwrap();
            start.until = Instant::now();
            drop(app.dispatch_queued(target));
        },
        |app, target| {
            let handle = chat_runtime(app, target.card).handle().unwrap().clone();
            super::super::tests::publish(app, target, &handle, |snapshot| {
                snapshot.turn_generation += 1;
            });
            drop(app.dispatch_queued(target));
        },
    ];
    for goes in ways {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = queued_behind_start(&mut app);
        goes(&mut app, target);
        assert!(queue_sent(&app, target));
        assert!(app.chat_ui.start_first.is_empty());
    }
}

const REPORT: &str = "You've hit your weekly limit · resets Dec 2, 3:30pm (UTC)";

fn said_item(id: &str, role: chat::Role, text: &str) -> Arc<chat::Item> {
    Arc::new(chat::Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::default(),
        },
        started_at: None,
        at: None,
    })
}

/// The turn of a chat on screen ends at [`NOW`] on a usage limit, which its
/// agent also says.
fn stopped_by_limit(app: &mut Cagents, target: Target) {
    // A chat nobody sees works out no notices.
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.show(true);
    let handle = runtime.handle().unwrap().clone();
    super::super::tests::publish(app, target, &handle, |snapshot| {
        snapshot.busy = false;
        snapshot.finished_at = Some(NOW_MS);
        snapshot.error = Some(REPORT.into());
        snapshot.items = vec![
            said_item("ask", chat::Role::User, "Carry on"),
            said_item("answer", chat::Role::Assistant, REPORT),
        ];
    });
}

fn notices(app: &Cagents, target: Target) -> usize {
    let runtime = chat_runtime(app, target.card);
    runtime
        .turns
        .iter()
        .map(|turn| runtime.placed_turn_notices(turn).len())
        .sum()
}

/// A wait that goes on for another hour, whatever the time is.
fn waits_an_hour(app: &Cagents, target: Target) -> LimitWaitView {
    LimitWaitView {
        until_ms: chat::now_ms().map(|now| now + 3_600_000),
        ..view(app, target)
    }
}

/// The daemon hasn't said in time that the chat waits.
fn answer_is_late(app: &mut Cagents, target: Target) {
    let waits = &app.chat_runtime(target).unwrap().limit_wait;
    let awaited = waits.awaited.clone().expect("an answer waited for");
    drop(app.handle_chat_ui(Action::LimitAnswerLate(target, awaited)));
}

/// What a limit did is heard from the line above the composer or, where the
/// daemon has nothing go on or doesn't answer, from the transcript's region:
/// never from both. The daemon tells of the limit before it has decided, so
/// its first answer can be that nothing waits.
#[test]
fn a_limit_is_heard_from_one_place() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Daemon {
        Waits,
        DecidesToWait,
        LeavesIt,
        IsLate,
    }
    for daemon in [
        Daemon::Waits,
        Daemon::DecidesToWait,
        Daemon::LeavesIt,
        Daemon::IsLate,
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) = limited_automatic_chat(&mut app, "");
        let says = |app: &Cagents, words: &str| {
            announced(app, card).iter().any(|said| said.contains(words))
        };
        let said = |app: &Cagents| says(app, "weekly limit");
        bring_in_sight(&mut app, target);
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        super::super::tests::publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = true;
        });
        assert!(!said(&app));

        drop(app.await_limit_answer(target));
        drop(app.ask_limit_wait(target));
        super::super::tests::publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = false;
            snapshot.finished_at = chat::now_ms();
            snapshot.error = Some(REPORT.into());
            snapshot.items = vec![
                said_item("ask", chat::Role::User, "Carry on"),
                said_item("answer", chat::Role::Assistant, REPORT),
            ];
        });
        assert!(chat_runtime(&app, card).failure_closes());
        assert!(!said(&app), "the answer may say it");

        let waiting = waits_an_hour(&app, target);
        match daemon {
            Daemon::Waits => answer(&mut app, target, Ok(vec![waiting.clone()])),
            Daemon::DecidesToWait => {
                answer(&mut app, target, Ok(Vec::new()));
                assert!(!said(&app), "it may yet decide to");
                drop(app.ask_limit_wait(target));
                answer(&mut app, target, Ok(vec![waiting.clone()]));
            }
            Daemon::LeavesIt => {
                answer(&mut app, target, Ok(Vec::new()));
                assert!(!said(&app), "it may yet decide to");
                answer_is_late(&mut app, target);
            }
            Daemon::IsLate => {
                // An earlier limit's patience ends nothing.
                drop(app.handle_chat_ui(Action::LimitAnswerLate(target, Arc::new(()))));
                assert!(!said(&app));
                answer_is_late(&mut app, target);
            }
        }
        let by_the_line = matches!(daemon, Daemon::Waits | Daemon::DecidesToWait);
        assert_eq!(said(&app), !by_the_line, "{daemon:?}");
        assert_eq!(says(&app, "is out of usage"), by_the_line, "{daemon:?}");
        if by_the_line {
            assert!(chat_runtime(&app, card).limit_line_in_view());
            drop(app.ask_limit_wait(target));
            answer(&mut app, target, Ok(Vec::new()));
            assert!(!chat_runtime(&app, card).limit_line_in_view());
            assert!(!said(&app), "the line said it already");
        } else {
            // It decides after all, and only that is new.
            drop(app.ask_limit_wait(target));
            answer(&mut app, target, Ok(vec![waiting]));
            assert!(chat_runtime(&app, card).limit_line_in_view());
            assert!(says(&app, "Continues by itself"), "{daemon:?}");
            assert!(!says(&app, "is out of usage"), "{daemon:?}");
        }
    }
}

/// Beside others, the line says which chat it is about, and all of it.
#[test]
fn the_line_of_a_chat_beside_the_one_in_use_says_its_name() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    let card = target.card;
    drop(app.workspace.resize_viewport(1600.0));
    super::super::tests::draft_chat(&mut app);
    app.chat_runtime_mut(target).unwrap().show(true);
    assert!(!app.card_holds_keyboard(card));
    let waiting = waits_an_hour(&app, target);
    answer(&mut app, target, Ok(vec![waiting]));
    let title = app.card_display_title(app.card_state(card).unwrap());
    let begins = format!("{title}: Every Codex account is out of usage. Continues by itself ");
    let said = announced(&app, card);
    assert!(
        said.iter().any(|said| said.starts_with(&begins)),
        "{said:?}"
    );
}

/// What changes in the line is heard without the rest of it.
#[test]
fn only_what_changed_in_the_line_is_heard() {
    let mut heard = Heard::default();
    let out = "Work is out of usage.";
    let continues = "Continues by itself today at 15:30.";
    let whole = format!("{out} {continues}");
    assert_eq!(heard.say(out, continues, false, None), whole);
    assert_eq!(
        heard.say(out, continues, true, Some("Notes")),
        whole,
        "it stands"
    );
    let stays = "This chat won’t continue by itself.";
    assert_eq!(heard.say(out, stays, false, None), stays);
    let back = "Usage is due back.";
    assert_eq!(heard.say(back, stays, false, None), back);
}

/// The limit is said once: by the line above the composer while the daemon
/// waits, else by the transcript, and never also as the agent's answer.
#[test]
fn a_limit_is_said_in_one_place() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    stopped_by_limit(&mut app, target);
    let runtime = chat_runtime(&app, target.card);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(
        runtime.failure_ui.item("answer").is_some(),
        "the agent's own line is part of the notice"
    );
    assert_eq!(notices(&app, target), 1);

    let waiting = LimitWaitView {
        own: true,
        ..view(&app, target)
    };
    answer(&mut app, target, Ok(vec![waiting]));
    assert_eq!(notices(&app, target), 0);
    assert!(
        chat_runtime(&app, target.card).failure_closes(),
        "nor does a caption say it a second time"
    );
    let (words, buttons) = notice(&app, target, NOW, 320.0).unwrap();
    assert_eq!(
        words,
        "Work has reached its weekly limit. Continues by itself today at 15:30, when it resets."
    );
    assert_eq!(
        buttons,
        [
            "Try now",
            "Don’t continue",
            "Show technical details for Codex weekly limit reached"
        ]
    );

    drop(app.ask_limit_wait(target));
    answer(&mut app, target, Ok(Vec::new()));
    assert_eq!(notices(&app, target), 1);
}

/// What the provider said of its reset is repeated only while it is still to
/// come, with advice that fits.
#[test]
fn a_reset_that_passed_is_not_shown_as_still_to_come() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    stopped_by_limit(&mut app, target);
    let runtime = chat_runtime(&app, target.card);
    let incident = &runtime.failure_ui.incidents[0];
    runtime.limit_ways.replace(Ways {
        another_account: true,
        ..Ways::default()
    });
    let words = |now| runtime.limit_words(incident, &calendar(now));
    assert_eq!(
        words(NOW),
        (
            "Codex weekly limit reached · resets today at 15:30".to_owned(),
            "Wait until it resets, or start a new chat on another account."
        )
    );
    assert_eq!(
        words("2026-12-02T15:31:00Z"),
        (
            "Codex weekly limit reached".to_owned(),
            "Its reset time has passed. Send a message to try again."
        )
    );
}

/// Antigravity counts some models' quota apart without always saying whose
/// ran out, so another model is worth trying after any of its limits.
#[test]
fn an_antigravity_limit_suggests_another_model() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Antigravity, Some("limited"));
    let target = chat_runtime(&app, card).target;
    stopped_by_limit(&mut app, target);
    let runtime = chat_runtime(&app, card);
    assert_eq!(
        runtime.limit_words(&runtime.failure_ui.incidents[0], &calendar(NOW)),
        (
            "Antigravity weekly limit reached · resets today at 15:30".to_owned(),
            "Choose another model, or wait until it resets."
        )
    );
}

/// Another account is suggested only to someone who has one.
#[test]
fn a_limit_on_the_only_account_suggests_no_other() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    stopped_by_limit(&mut app, target);
    assert!(
        app.limit_ways(chat_runtime(&app, target.card))
            .another_account
    );

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("only-account"));
    let target = chat_runtime(&app, card).target;
    stopped_by_limit(&mut app, target);
    let ways = app.limit_ways(chat_runtime(&app, card));
    assert_eq!(ways, Ways::default());
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.limit_ways.replace(ways);
    for (named, advice) in [
        (None, "Wait until it resets."),
        (Some("Codex weekly limit reached"), "Try again later."),
    ] {
        if let Some(summary) = named {
            runtime.failure_ui.incidents[0].summary = summary.into();
        }
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(runtime.limit_words(incident, &calendar(NOW)).1, advice);
    }
}

/// The notice says that the next message goes to another account exactly while
/// Send takes it there: not once the limit has lifted, nor for one model's.
#[test]
fn a_limit_promises_the_move_that_send_makes() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target) = limited_automatic_chat(&mut app, "Carry on");
    stopped_by_limit(&mut app, target);
    let moves = |app: &Cagents| {
        let ways = app.limit_ways(chat_runtime(app, target.card));
        assert!(ways.another_account, "the limit is still told of");
        let sent = app.automatic_chat_account(target, PromptMode::Send);
        assert_eq!(ways.next_message_moves, sent.is_some());
        ways.next_message_moves
    };
    assert!(moves(&app));

    report_codex_quota(&mut app, &Account::system(Provider::Codex).id(), true);
    assert!(!moves(&app));

    let hour = i64::try_from(chat::now_ms().unwrap() / 1000).unwrap() + 3600;
    for (summary, moved) in [
        ("Codex usage limit reached", true),
        ("Claude Opus limit reached", false),
    ] {
        app.chat_runtime_mut(target).unwrap().usage_limit =
            Some(crate::agent_execution::directory::UsageLimit {
                summary: summary.into(),
                reset: None,
                resets_at: Some(hour),
            });
        assert_eq!(moves(&app), moved, "{summary}");
    }
}

/// The daemon not knowing the reset doesn't have the line deny what the
/// provider said, unless that has passed.
#[test]
fn the_line_says_a_reset_only_the_provider_named() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    stopped_by_limit(&mut app, target);
    let unknown = LimitWaitView {
        own: true,
        until_ms: None,
        ..view(&app, target)
    };
    answer(&mut app, target, Ok(vec![unknown]));
    let (words, _) = notice(&app, target, NOW, 700.0).unwrap();
    assert!(words.contains("It should reset today at 15:30."), "{words}");
    let (words, _) = notice(&app, target, "2026-12-02T15:31:00Z", 700.0).unwrap();
    assert!(words.contains("When it resets isn’t known"), "{words}");
}

/// While the chat goes on by itself nothing about it reads as failed. Once
/// the person calls that off, it says again how the turn ended.
#[test]
fn a_turn_cut_short_by_a_limit_only_stopped_while_the_chat_goes_on_by_itself() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("limited"));
    let target = chat_runtime(&app, card).target;
    app.chat_runtime_mut(target).unwrap().show(true);
    let handle = chat_runtime(&app, card).handle().unwrap().clone();
    super::super::tests::publish(&mut app, target, &handle, |snapshot| {
        snapshot.busy = false;
        snapshot.turn_generation = 1;
        snapshot.finished_at = chat::now_ms();
        snapshot.detail = chat::TURN_FAILED.into();
        snapshot.items = vec![
            said_item("ask", chat::Role::User, "Carry on"),
            said_item("answer", chat::Role::Assistant, "Halfway there"),
        ];
    });
    let says = |app: &Cagents| {
        let runtime = chat_runtime(app, card);
        (
            runtime.closing_outcome().label(),
            runtime.conversation_status(false).1,
            runtime.unexplained_failure().is_some(),
        )
    };
    let failed = ("Failed", "Failed".to_owned(), true);
    assert_eq!(says(&app), failed);

    drop(app.ask_limit_wait(target));
    let waiting = view(&app, target);
    answer(&mut app, target, Ok(vec![waiting.clone()]));
    assert_eq!(
        says(&app),
        ("Stopped", "Waiting for usage".to_owned(), false)
    );

    drop(app.ask_limit_wait(target));
    let ended = LimitWaitView {
        state: LimitWaitState::Ended,
        ..waiting
    };
    answer(&mut app, target, Ok(vec![ended]));
    assert_eq!(says(&app), failed);
}

/// The ring under the composer doesn't say a second time that the account is
/// out, and comes back where the line says something else or isn't drawn.
#[test]
fn the_composers_ring_makes_way_for_the_line() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = asked(&mut app);
    let ring = |app: &Cagents| {
        app.composer_accounts(chat_runtime(app, target.card))
            .expect("two accounts")
            .gauge
            .is_some()
    };
    assert!(ring(&app), "nothing else says it");
    let waiting = view(&app, target);
    answer(&mut app, target, Ok(vec![waiting.clone()]));
    assert!(!ring(&app));
    app.chat_runtime_mut(target).unwrap().selected_subagent = Some("child".into());
    assert!(ring(&app), "a subagent's transcript has no line");
    app.chat_runtime_mut(target).unwrap().selected_subagent = None;
    drop(app.ask_limit_wait(target));
    let overdue = LimitWaitView {
        state: LimitWaitState::Overdue,
        ..waiting
    };
    answer(&mut app, target, Ok(vec![overdue]));
    assert!(ring(&app), "the line says that usage came back");
}

/// The daemon says that `target`'s chat was cut off and waits to go on, or
/// waits no more.
fn told_waiting(app: &mut Cagents, target: Target, waits: bool) {
    use chat::unfinished::{CUT_OFF, Chat, Fact, Reply};
    let session = app.chat_runtime(target).unwrap().session.clone();
    let waiting = waits.then(|| Chat {
        session: session.id,
        provider: session.launch.provider,
        conversation: None,
        title: None,
        fact: Fact {
            kind: CUT_OFF.into(),
            words: "cut off".into(),
            unfinished: true,
            at_ms: Some(1),
            restarted_at_ms: None,
            detail: Some("1 command was still running: Run the suite".into()),
            pull_request: None,
        },
    });
    drop(
        app.update_notifications(crate::app::notification_ui::Action::Unfinished(Reply {
            waiting: waiting.into_iter().collect(),
            ..Reply::default()
        })),
    );
}

/// A chat whose run was cut off and goes on by itself says so, also where
/// nobody knows how its last turn ended, and one press leaves it stopped.
#[test]
fn a_chat_that_waits_to_go_on_after_it_was_cut_off_can_be_left_stopped() {
    use super::super::tests::{history_app_for, publish, text, visible_text};
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false;
        snapshot.turn_generation = 1;
        snapshot.items = vec![super::super::tests::item(
            "ask:0",
            chat::Role::User,
            text("Run the suite"),
        )];
        snapshot.finished_at = chat::now_ms();
        snapshot.detail = chat::TURN_OUTCOME_UNKNOWN.into();
    });
    let says = |app: &Cagents, words: &str| {
        visible_text(app, card)
            .iter()
            .any(|text| text.contains(words))
    };
    assert!(says(&app, "without reporting whether its work finished"));

    told_waiting(&mut app, target, true);
    assert!(says(&app, "Claude Code was cut off"));
    assert!(says(&app, "Run the suite. It continues by itself."));
    assert!(says(&app, "Don’t continue"));
    assert!(!says(&app, "without reporting whether its work finished"));
    assert!(!says(&app, view::CHECK_AND_CONTINUE_LABEL));
    // It is held up, which is no failure of its row.
    let session = app.chat_runtime(target).unwrap().session.clone();
    assert!(app.left_unfinished(&session).is_none());

    let stop = |app: &mut Cagents| {
        drop(app.handle_chat_ui(Action::ChangeLimitWait(target, LimitWaitChange::Stop)));
        assert!(app.chat_runtime(target).unwrap().limit_wait.is_changing());
    };
    stop(&mut app);
    answer(&mut app, target, Err("The daemon is busy".into()));
    answer(&mut app, target, Ok(Vec::new()));
    assert!(says(&app, "The daemon is busy"));
    stop(&mut app);
    assert!(!says(&app, "The daemon is busy"));
    answer(&mut app, target, Ok(Vec::new()));
    assert!(says(&app, "Claude Code won’t continue by itself."));
    assert!(!says(&app, "Don’t continue"));
    told_waiting(&mut app, target, false);
    assert!(says(&app, "without reporting whether its work finished"));
}

/// It says so only until it goes on.
#[test]
fn a_chat_that_went_on_after_it_was_cut_off_no_longer_waits() {
    use super::super::tests::{history_app_for, publish, visible_text};
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    told_waiting(&mut app, target, true);
    let waits = |app: &Cagents| {
        visible_text(app, card)
            .iter()
            .any(|text| text == "Don’t continue")
    };
    assert!(waits(&app));
    publish(&mut app, target, &handle, |snapshot| snapshot.busy = true);
    assert!(!waits(&app));
}

/// Someone there as it was cut off hears what its card says, and not that
/// nobody knows how its turn ended.
#[test]
fn a_reader_who_was_there_hears_that_a_cut_off_chat_continues() {
    use super::super::tests::{history_app_for, publish};
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    bring_in_sight(&mut app, target);
    publish(&mut app, target, &handle, |snapshot| snapshot.busy = true);
    announced(&app, card);
    told_waiting(&mut app, target, true);
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.busy = false;
        snapshot.finished_at = chat::now_ms();
        snapshot.detail = chat::TURN_OUTCOME_UNKNOWN.into();
    });
    let said = announced(&app, card);
    let continues = "Claude Code was cut off. It continues by itself.";
    assert!(said.iter().any(|words| words == continues), "{said:?}");
    assert!(
        !said.iter().any(|words| words.contains("without reporting")),
        "{said:?}"
    );
}
