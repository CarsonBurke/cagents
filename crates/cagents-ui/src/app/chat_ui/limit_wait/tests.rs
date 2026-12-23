use super::{
    super::{
        test_support::{a11y_nodes, button_bounds, laid_out},
        tests::{chat_runtime, limited_automatic_chat},
    },
    *,
};
use crate::ui_controls::Calendar;
use jiff::{Timestamp, tz::TimeZone};

const NOW: &str = "2026-12-02T12:00:00Z";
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

/// What the notice says at `now`, with the buttons it can be answered by.
fn notice(app: &Cagents, target: Target, now: &str, width: f32) -> Option<(String, Vec<String>)> {
    let mut view = app
        .chat_runtime(target)
        .unwrap()
        .limit_wait_notice(&calendar(now))?;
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
        } else if let Some(text) = node.value().or(node.label()) {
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
            "This conversation’s account is out of usage. When it resets isn’t known",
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
            "This conversation won’t continue by itself.",
            &["Continue by itself again"],
        ),
        (
            with(LimitWaitState::Ended),
            later,
            "stays stopped until you start it.",
            &["Start now"],
        ),
        (
            with(LimitWaitState::Overdue),
            "2026-12-03T17:00:00Z",
            "Usage came back yesterday at 15:30, so this conversation waits for you to start it.",
            &["Start now"],
        ),
        (
            with(LimitWaitState::Unsure),
            later,
            "can’t tell whether this conversation was already asked to continue.",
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

    let refusal = "This conversation is going on already.";
    answer(&mut app, target, Err(refusal.into()));
    answer(&mut app, target, Ok(vec![waiting]));
    let (words, buttons) = notice(&app, target, NOW, 700.0).unwrap();
    assert!(words.ends_with(refusal), "{words}");
    assert_eq!(buttons, ["Try now", "Don’t continue"]);
}
