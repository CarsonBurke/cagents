use super::super::tests::{
    chat_runtime, chat_runtime_mut, history_app_for, item, presentation_text, publish, text,
    visible_text,
};
use super::*;
use crate::{
    app::notification_ui,
    chat::unfinished::{Chat, FAILED, Reply},
};

const COMMANDS: &str = "1 command was still running: Run the whole suite";

/// A chat whose agent had answered and left a command running.
fn answered() -> (Cagents, CardId, Target, Arc<ClientHandle>) {
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false;
        snapshot.turn_generation = 1;
        snapshot.items = vec![
            item("ask:0", chat::Role::User, text("Run the suite")),
            presentation_text("answer", "It is running."),
        ];
        snapshot.finished_at = chat::now_ms();
    });
    (app, card, target, handle)
}

/// The daemon says the chat left `kind`, or nothing.
fn told(app: &mut Cagents, card: CardId, kind: Option<&str>, detail: Option<&str>) {
    told_since(app, card, kind, detail, None);
}

/// As [`told`], by a computer that started at `restarted_at` since.
fn told_since(
    app: &mut Cagents,
    card: CardId,
    kind: Option<&str>,
    detail: Option<&str>,
    restarted_at: Option<u64>,
) {
    let session = chat_runtime(app, card).session.clone();
    let chats = kind.map(|kind| Chat {
        session: session.id,
        provider: session.launch.provider,
        conversation: None,
        title: None,
        fact: Fact {
            kind: kind.into(),
            words: "cut off".into(),
            unfinished: true,
            at_ms: Some(1),
            detail: detail.map(str::to_owned),
            restarted_at_ms: restarted_at,
            pull_request: None,
        },
    });
    drop(
        app.update_notifications(notification_ui::Action::Unfinished(Reply {
            chats: chats.into_iter().collect(),
            ..Reply::default()
        })),
    );
}

fn offers(app: &Cagents, card: CardId) -> bool {
    visible_text(app, card)
        .iter()
        .any(|text| text == view::CHECK_AND_CONTINUE_LABEL)
}

/// The sidebar marks a chat whose background command was lost with its
/// daemon. Its pane says which command, and one press has the agent look at it.
/// Nothing is asked before that press.
#[test]
fn a_chat_that_lost_its_background_command_says_so_and_goes_on_once_asked() {
    let (mut app, card, target, _handle) = answered();
    assert!(!visible_text(&app, card).join("\n").contains("cut off"));

    told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
    let shown = visible_text(&app, card).join("\n");
    assert!(shown.contains("Claude Code was cut off"), "{shown}");
    assert!(shown.contains(&format!("{COMMANDS}.")), "{shown}");
    assert!(offers(&app, card));
    let sent = |app: &Cagents| {
        chat_runtime(app, card)
            .commands
            .iter()
            .filter_map(|pending| pending.sent.clone())
            .collect::<Vec<_>>()
    };
    assert!(sent(&app).is_empty());

    drop(app.handle_chat_ui(Action::CheckAndContinue(target)));
    let asked = sent(&app);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains(COMMANDS), "{asked:?}");
    // Asked once: a second press finds nothing left to ask.
    drop(app.handle_chat_ui(Action::CheckAndContinue(target)));
    assert_eq!(sent(&app).len(), 1);
}

/// The button goes with its press. A key's leaves the keyboard in the message
/// box, where the key pressed twice sends nothing; a click moves no keyboard.
#[test]
fn a_key_that_has_it_go_on_leaves_the_keyboard_in_the_message_box() {
    for clicked in [false, true] {
        let (mut app, card, target, _handle) = answered();
        drop(app.workspace.resize_viewport(1600.0));
        told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
        let composer = card_control_id(card, "chat-composer");
        let mut window = crate::app::tests::Keyboard::new(&mut app);
        if clicked {
            window.click(&composer);
        } else {
            window.press(keyboard::key::Named::Shift);
        }
        let asked = app.handle_chat_ui(Action::CheckAndContinue(target));
        assert_eq!(chat_runtime(&app, card).composer_keys_rest(), !clicked);
        assert_eq!(
            crate::app::tests::task_focuses(asked, &composer).0,
            !clicked
        );
    }
}

/// One that goes on once its earlier agent has ended says so and asks nothing.
#[test]
fn a_chat_that_waits_for_its_earlier_agent_names_it_and_offers_nothing() {
    use crate::chat::unfinished::LEFT_RUNNING;
    const WHY: &str = "This chat's earlier agent is still running: claude (PID 42).";
    let (mut app, card, _, _handle) = answered();
    told(&mut app, card, Some(LEFT_RUNNING), Some(WHY));
    let shown = visible_text(&app, card).join("\n");
    assert!(shown.contains(WHY), "{shown}");
    assert!(!offers(&app, card));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.cut_off_request(), None);
    assert_eq!(runtime.cut_off_request_beside_draft(), None);

    // Nor does a pane that isn't connected ask for a message it can't send.
    chat_runtime_mut(&mut app, card).disconnected = true;
    let shown = visible_text(&app, card).join("\n");
    assert!(shown.contains("takes messages again once"), "{shown}");
    assert!(!shown.contains("Send a message"), "{shown}");
    assert!(!shown.contains("Reconnect"), "{shown}");
    assert!(!chat_runtime(&app, card).composer_submit_available());

    told(&mut app, card, None, None);
    let shown = visible_text(&app, card).join("\n");
    assert!(!shown.contains("PID 42"), "{shown}");
    assert!(shown.contains("Reconnect"), "{shown}");

    // Without what still runs there is nothing to say.
    told(&mut app, card, Some(LEFT_RUNNING), None);
    assert!(chat_runtime(&app, card).cut_off().is_none());
}

/// After a restart of the computer nothing the agent ran there is left, so it
/// needn't look for it, and the reader learns why the chat stopped.
#[test]
fn a_chat_cut_off_by_a_restart_of_the_computer_says_so() {
    let (mut app, card, _, _handle) = answered();
    let request = |app: &Cagents| chat_runtime(app, card).cut_off_request().unwrap();
    told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
    let shown = visible_text(&app, card).join("\n");
    assert!(!shown.contains("The computer restarted"), "{shown}");
    assert!(request(&app).contains("look at which still run"));
    assert!(request(&app).contains("cagents inbox --all"));

    let at = chat::now_ms().unwrap();
    told_since(&mut app, card, Some(CUT_OFF), Some(COMMANDS), Some(at));
    let restarted = format!("The computer restarted at {}", chat::clock_label(at));
    let shown = visible_text(&app, card).join("\n");
    assert!(
        shown.contains(&format!("{COMMANDS}. {restarted}.")),
        "{shown}"
    );
    let asked = request(&app);
    assert!(asked.contains(&restarted), "{asked}");
    assert!(!asked.contains("look at which still run"), "{asked}");
}

/// What the reader has written is theirs to send. A check goes in front of it
/// once, for them to send together.
#[test]
fn a_cut_off_chat_never_sets_a_draft_aside() {
    let (mut app, card, target, _handle) = answered();
    told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
    chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text("My own words"));
    let shown = visible_text(&app, card).join("\n");
    assert!(
        shown.contains("Send what you've written to continue."),
        "{shown}"
    );
    assert!(!offers(&app, card));
    assert!(shown.contains("Add a check first"), "{shown}");
    for _ in 0..2 {
        drop(app.handle_chat_ui(Action::CheckAndContinue(target)));
        let draft = chat_runtime(&app, card).composer.text();
        assert!(draft.starts_with("You were cut off."), "{draft}");
        assert_eq!(draft.matches("You were cut off.").count(), 1, "{draft}");
        assert!(draft.trim_end().ends_with("My own words"), "{draft}");
    }
    let shown = visible_text(&app, card).join("\n");
    assert!(!shown.contains("Add a check first"), "{shown}");
}

/// Nor does it take along a file that still waits for its device.
#[test]
fn a_cut_off_chat_leaves_a_file_waiting_for_its_device() {
    let (mut app, card, target, _handle) = answered();
    told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
    app.leave_attachment_unsent(card);
    assert!(!offers(&app, card));
    drop(app.handle_chat_ui(Action::CheckAndContinue(target)));
    let runtime = chat_runtime(&app, card);
    assert!(runtime.commands.is_idle());
    assert!(runtime.attachment_inserts.unsent.is_some());
    // The check waits beside the file, for the reader to send both.
    let draft = runtime.composer.text();
    assert!(draft.starts_with("You were cut off."), "{draft}");
}

/// It goes once the daemon no longer says so, as when the person marked the
/// chat as done, and a turn that failed is said by its own notice.
#[test]
fn a_chat_with_nothing_cut_off_closes_as_it_always_did() {
    let (mut app, card, ..) = answered();
    told(&mut app, card, Some(CUT_OFF), None);
    assert!(offers(&app, card));
    for kind in [None, Some(FAILED)] {
        told(&mut app, card, kind, None);
        let shown = visible_text(&app, card).join("\n");
        assert!(shown.contains("Finished "), "{shown}");
        assert!(!shown.contains("was cut off"), "{shown}");
        assert!(!offers(&app, card));
    }
}

/// One press has to send, so nothing is offered while the chat is opening.
#[test]
fn a_cut_off_chat_offers_to_go_on_once_it_is_open() {
    let (mut app, card, target, handle) = answered();
    told(&mut app, card, Some(CUT_OFF), Some(COMMANDS));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.items.clear();
        snapshot.ready = false;
    });
    assert!(!offers(&app, card));
    drop(app.handle_chat_ui(Action::CheckAndContinue(target)));
    assert!(chat_runtime(&app, card).composer.text().trim().is_empty());

    publish(&mut app, target, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.items = vec![presentation_text("answer", "It is running.")];
    });
    assert!(offers(&app, card));

    chat_runtime_mut(&mut app, card).connection = Connection::Connecting;
    assert!(!offers(&app, card));
}

/// A chat that runs again by itself still says so, with the way to what is
/// scheduled.
#[test]
fn a_crashed_chat_with_a_schedule_keeps_it_in_view() {
    let (mut app, card, target, handle) = answered();
    told(&mut app, card, Some(CRASHED), Some(COMMANDS));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.schedule = chat::Schedule {
            wakeup: Some(chat::Wakeup {
                at: chat::now_ms().unwrap() + 30 * 60_000,
                ..Default::default()
            }),
            ..Default::default()
        };
    });
    let shown = visible_text(&app, card);
    let has = |words: &str| shown.iter().any(|text| text.contains(words));
    assert!(has("Claude Code stopped unexpectedly"), "{shown:?}");
    assert!(has("This chat runs again at "), "{shown:?}");
    assert!(shown.iter().any(|text| text == "Scheduled"), "{shown:?}");
}
