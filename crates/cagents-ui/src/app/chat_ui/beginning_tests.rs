use super::super::tests::{chat_runtime, publish, settle, visible_text};
use super::*;
use crate::agent_execution::{Agent, Lineage, Origin};

const LONG: &str = "Tidy the release notes and check that every link in them works";

/// The message a chat named `from` sent.
fn sent(id: &str, from: &str, body: &str) -> chat::Item {
    let mut item = test_support::said(id, chat::Role::User, "");
    item.content = ItemContent::Delivery {
        kind: chat::DeliveryKind::Message,
        from: from.into(),
        sender: "a3d7ff73".into(),
        summary: String::new(),
        body: body.into(),
    };
    item
}

fn asked(id: &str, text: &str) -> chat::Item {
    test_support::said(id, chat::Role::User, text)
}

fn answered(id: &str, text: &str) -> chat::Item {
    test_support::said(id, chat::Role::Assistant, text)
}

/// Lists the chat's agent as one that `origin` started.
fn started_by(app: &mut Cagents, target: Target, origin: Origin) {
    let mut agent = Agent::fixture_placed_in(crate::model::ChannelId::new());
    agent.id = crate::model::AgentId::from_uuid(target.card.as_uuid());
    agent.origin = origin;
    app.workspace_model.agents.push(agent);
}

fn another_chat() -> Origin {
    Origin::Child {
        parent: Lineage(crate::model::TerminalId::new()),
    }
}

/// The chat's lines once its message `first` was scrolled out of view.
fn shown_after(first: &str, items: &[chat::Item]) -> Vec<String> {
    let (app, target, _handle) = test_support::mounted_chat(items);
    let runtime = chat_runtime(&app, target.card);
    runtime.start_passed.replace(Some(first.into()));
    visible_text(&app, target.card)
}

fn says(lines: &[String], text: &str) -> bool {
    lines.iter().any(|line| line.contains(text))
}

/// #12222: the start of a chat another chat had started read like any message
/// of one, and was taken for the place where history stopped loading.
#[test]
fn the_task_that_started_a_chat_heads_it_as_such() {
    let items = [
        sent("task", LONG, "Read the changelog first."),
        answered("answer", "Done."),
        sent("later", LONG, "Now the footer."),
    ];
    let (mut app, target, _handle) = test_support::mounted_chat(&items);
    // The person started this one, and had cleared it or not yet written.
    started_by(&mut app, target, Origin::User);
    let lines = visible_text(&app, target.card);
    assert!(!says(&lines, "Started by"), "{lines:?}");
    app.workspace_model.agents.clear();
    started_by(&mut app, target, another_chat());
    let lines = visible_text(&app, target.card);
    let opening = (lines.iter())
        .find(|line| line.starts_with("Started by"))
        .unwrap_or_else(|| panic!("no opening row in {lines:?}"));
    assert_eq!(
        opening,
        "Started by Tidy the release notes and check…: Read the changelog first."
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("Started by"))
            .count(),
        1,
        "only the first message started it: {lines:?}"
    );
    assert!(says(&lines, "Message from"), "{lines:?}");
}

#[test]
fn a_short_name_is_kept_whole() {
    let heading = opening_heading("Message from tester".into());
    assert_eq!(heading, "Started by tester");
    assert_eq!(short_opening(&heading), "Started by tester");
    assert_eq!(
        opening_heading("Report from tester".into()),
        "Report from tester"
    );
}

#[test]
fn a_long_name_is_cut_between_characters_as_they_read() {
    let family = "👨\u{200d}👩\u{200d}👧";
    let before = "a".repeat(STARTER_CHARS - 1);
    assert_eq!(
        short_opening(&format!("Started by {before}{family}")),
        format!("Started by {before}{family}")
    );
    assert_eq!(
        short_opening(&format!("Started by {before}{family}{family}")),
        format!("Started by {before}{family}…")
    );
}

#[test]
fn a_chat_begins_only_where_nothing_comes_before() {
    let items = [
        asked("first", "Look here"),
        answered("one", "Done."),
        asked("second", "And here"),
        answered("two", "Done too."),
    ];
    assert!(says(&shown_after("first", &items), "Beginning of chat"));
    // Another chat had this place before, or this one before it was cleared.
    assert!(!says(&shown_after("gone", &items), "Beginning of chat"));
    // The provider says itself that it left some out.
    let mut notice = test_support::said(
        "notice",
        chat::Role::System,
        "Earlier messages are not shown",
    );
    notice.at = None;
    let cut: Vec<_> = std::iter::once(notice)
        .chain(items.iter().cloned())
        .collect();
    assert!(!says(&shown_after("notice", &cut), "Beginning of chat"));

    let (mut app, target, handle) = test_support::mounted_chat(&items);
    let runtime = chat_runtime(&app, target.card);
    runtime.start_passed.replace(Some("first".into()));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = true
    });
    let lines = visible_text(&app, target.card);
    assert!(!says(&lines, "Beginning of chat"), "{lines:?}");
    assert!(says(&lines, "Load earlier history"), "{lines:?}");
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false;
        snapshot.history.before = 40;
    });
    assert!(chat_runtime(&app, target.card).beginning().is_none());
    // The last page arrived, and the rows say so though they are the same.
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.history.before = 0
    });
    let lines = visible_text(&app, target.card);
    assert!(says(&lines, "Beginning of chat"), "{lines:?}");
}

/// The row of a first message that was drawn while earlier ones were still to
/// come is drawn anew once there are none.
#[test]
fn the_first_row_changes_once_it_is_known_to_be_the_first() {
    let (mut app, target, handle) =
        test_support::mounted_chat(&[sent("task", "tester", "Check it."), answered("a", "Done.")]);
    started_by(&mut app, target, another_chat());
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = true
    });
    assert!(says(
        &visible_text(&app, target.card),
        "Message from tester"
    ));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false
    });
    let lines = visible_text(&app, target.card);
    assert!(says(&lines, "Started by tester: Check it."), "{lines:?}");
}

/// Codex says only that there are earlier messages, so no space stands for
/// them that could say that they failed.
#[test]
fn earlier_messages_that_could_not_be_read_say_so_and_can_be_asked_for_again() {
    let (mut app, target, handle) =
        test_support::mounted_chat(&[asked("second", "And here"), answered("two", "Done too.")]);
    let card = target.card;
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = true
    });
    drop(app.handle_chat_ui(Action::Command(target, Command::LoadEarlier)));
    settle(&mut app, card, Err("history unavailable".into()));
    let lines = visible_text(&app, card);
    assert!(
        says(&lines, "Earlier messages couldn’t be read."),
        "{lines:?}"
    );
    assert!(says(&lines, "Try again"), "{lines:?}");
    assert!(!says(&lines, "Load earlier history"), "{lines:?}");
    assert!(!says(&lines, "Beginning of chat"), "{lines:?}");
    assert!(chat_runtime(&app, card).error.is_none(), "it is said once");
    drop(app.handle_chat_ui(Action::RetryHistory(target)));
    assert_eq!(
        chat_runtime(&app, card).commands.in_flight().unwrap().page,
        Some(view::Page::Earlier)
    );
    assert!(!says(&visible_text(&app, card), "couldn’t be read"));
}

/// Codex and Oh My Pi take the request and refuse it only later, as an error
/// of the chat.
#[test]
fn earlier_messages_the_provider_refuses_are_missed_where_they_would_stand() {
    const REFUSED: &str = "history page unavailable";
    let (mut app, target, handle) =
        test_support::mounted_chat(&[asked("second", "And here"), answered("two", "Done too.")]);
    let card = target.card;
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = true
    });
    drop(app.handle_chat_ui(Action::Command(target, Command::LoadEarlier)));
    // Refused after the request was answered, again with the same words, and
    // then before it was.
    for late in [true, true, false] {
        if late {
            settle(&mut app, card, Ok(()));
        }
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.error = Some(REFUSED.into())
        });
        if !late {
            settle(&mut app, card, Ok(()));
        }
        let lines = visible_text(&app, card);
        assert!(
            says(&lines, "Earlier messages couldn’t be read."),
            "{lines:?}"
        );
        assert!(!says(&lines, REFUSED), "said once, above: {lines:?}");
        assert!(chat_runtime(&app, card).reported_errors().next().is_none());
        if late {
            // The last round hears of it anew.
            drop(app.handle_chat_ui(Action::RetryHistory(target)));
        }
        assert_eq!(
            chat_runtime(&app, card).commands.in_flight().is_some(),
            late
        );
    }
    // A turn that fails says so at the end as ever.
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.error = Some("the model is overloaded".into())
    });
    let lines = visible_text(&app, card);
    assert!(says(&lines, "overloaded"), "{lines:?}");
}

/// An agent that ends while earlier messages load ends the wait for them with
/// the reason it ended, which belongs at the chat's end.
#[test]
fn an_agent_that_ends_while_earlier_messages_load_says_why_at_the_end() {
    let ended = format!("{}exit status: 3", chat::failure::PROVIDER_EXITED);
    // What a fatal error says can also be told before the agent has ended.
    for (error, exits_later) in [(ended.as_str(), false), ("the session broke", true)] {
        let (mut app, target, handle) =
            test_support::mounted_chat(&[asked("second", "And here"), answered("two", "Done.")]);
        let card = target.card;
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = true
        });
        drop(app.handle_chat_ui(Action::Command(target, Command::LoadEarlier)));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true
        });
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = false;
            snapshot.error = Some(error.into());
        });
        if exits_later {
            publish(&mut app, target, &handle, |snapshot| snapshot.exited = true);
        }
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.provider_error(), Some(error));
        assert!(
            runtime.failures.iter().any(|note| note.text == error),
            "{error}: {:?}",
            runtime.failures.len()
        );
    }
}

/// Reported before the request was answered, it has already been put at the
/// end, which is no longer where it is said.
#[test]
fn a_refusal_reported_first_leaves_the_end_of_the_chat() {
    let (mut app, target, handle) =
        test_support::mounted_chat(&[asked("second", "And here"), answered("two", "Done too.")]);
    let card = target.card;
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = true
    });
    for answer in [Ok(()), Err("refused".to_owned())] {
        publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
        drop(app.handle_chat_ui(Action::Command(target, Command::LoadEarlier)));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.error = Some("refused".into())
        });
        settle(&mut app, card, answer);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.earlier_failed());
        assert!(runtime.failures.is_empty());
        assert!(runtime.reported_errors().next().is_none());
    }
}

#[test]
fn a_bots_run_begins_with_the_bots_name() {
    let (mut app, target, _handle) =
        test_support::mounted_chat(&[asked("task", "Look at the feed"), answered("a", "Done.")]);
    let mut bot = crate::automation_ui::test_support::automation();
    bot.definition.name = "Feed watch".into();
    started_by(&mut app, target, Origin::Automation { id: bot.id });
    let Some(crate::automation_ui::Effect::Request { sequence, .. }) =
        (app.automation_ui).update(crate::automation_ui::Action::ReadList)
    else {
        panic!("the list is read");
    };
    let listed = crate::automations::Response::Listed(vec![bot.summary(None)]);
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(Ok(listed)),
        receipt_source: None,
        open_from: None,
    }));
    let lines = visible_text(&app, target.card);
    assert!(says(&lines, "Started by Feed watch"), "{lines:?}");
}
