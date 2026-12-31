use super::{
    super::tests::{chat_runtime, live_chat},
    *,
};

pub(in crate::app::chat_ui) fn entry(from: Option<Sender>, text: &str) -> Entry {
    Entry {
        id: uuid::Uuid::new_v4(),
        from,
        text: text.into(),
        files: 0,
        waits: For::Turn,
        after_person: false,
        slots: None,
    }
}

fn titled(title: &str) -> Option<Sender> {
    Some(Sender::Chat {
        title: Some(title.into()),
    })
}

#[test]
fn a_row_names_its_sender_and_files() {
    let line = |entry| Row::new(entry).line;
    for (from, says) in [
        (Some(Sender::Person), "You: Check the build"),
        (Some(Sender::Cagents), "cagents: Check the build"),
        (titled("Lead"), "Lead: Check the build"),
        (
            Some(Sender::Chat { title: None }),
            "Another agent: Check the build",
        ),
        (None, "Check the build"),
    ] {
        assert_eq!(line(entry(from, "Check the build\n")), says);
    }
    let files = |from, text, files| {
        line(Entry {
            files,
            ..entry(from, text)
        })
    };
    assert_eq!(
        files(titled("Lead"), "Compare", 2),
        "Lead, 2 files: Compare"
    );
    assert_eq!(files(titled("Lead"), "", 1), "Lead, 1 file");
    assert_eq!(files(None, "", 2), "2 files");
}

#[test]
fn a_long_sender_and_message_stay_within_a_row() {
    let name = "é".repeat(400);
    let row = Row::new(entry(titled(&name), &"ü".repeat(1000)));
    assert!(
        row.line.len() <= prompt::QUEUE_PREVIEW_BYTES,
        "{}",
        row.line
    );
    assert!(row.line.contains("…: ü"), "{}", row.line);
    assert_eq!(row.text.chars().count(), 1000, "hovering shows more of it");
}

/// What was read before may have gone since, and an older daemon never says so.
#[test]
fn an_unanswered_question_lists_nothing() {
    assert!(answered(Ok(None)).is_empty());
    assert!(answered(Err(ControlError::ConnectionClosed)).is_empty());
    assert_eq!(answered(Ok(Some(vec![entry(None, "Go on")]))).len(), 1);
}

/// A row's Remove takes it away once the daemon has dropped it, and says why
/// where it couldn't.
#[test]
fn a_removed_row_leaves_and_a_refusal_is_told() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, None);
    let target = chat_runtime(&app, card).target;
    let waiting = Waiting::of(vec![
        entry(titled("Lead"), "First"),
        entry(titled("Lead"), "Second"),
    ]);
    let [first, second] = [waiting.rows[0].id, waiting.rows[1].id];
    app.chat_runtime_mut(target).unwrap().waiting_work = waiting;
    let shown = |app: &Cagents| {
        let waiting = &chat_runtime(app, card).waiting_work;
        waiting.rows().iter().map(|row| row.id).collect::<Vec<_>>()
    };

    drop(app.handle_chat_ui(Action::RemoveWaitingWork(target, first)));
    assert_eq!(shown(&app), [first, second], "it stays until it is dropped");
    assert!(chat_runtime(&app, card).waiting_work.is_leaving(first));
    drop(app.handle_chat_ui(Action::WaitingWorkRemoved(target, first, Ok(()))));
    assert_eq!(shown(&app), [second]);
    assert_eq!(chat_runtime(&app, card).composer_note(), None);

    drop(app.handle_chat_ui(Action::RemoveWaitingWork(target, second)));
    let why = "That message was already sent to the agent, so it can't be removed.";
    let refused = removed(Err(ControlError::Remote {
        code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
        message: why.into(),
        retryable: false,
    }));
    drop(app.handle_chat_ui(Action::WaitingWorkRemoved(target, second, refused)));
    assert_eq!(shown(&app), [second]);
    assert!(!chat_runtime(&app, card).waiting_work.is_leaving(second));
    assert_eq!(chat_runtime(&app, card).composer_note(), Some(why));
}

/// Two reads can finish out of order; the queue shows what the later found.
#[test]
fn an_older_answer_does_not_replace_a_newer_one() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, None);
    let runtime = chat_runtime(&app, card);
    let (target, chat) = (runtime.target, runtime.session.id);
    let ask = |app: &mut Cagents| {
        drop(app.read_waiting_work(&HashSet::from([chat])));
        chat_runtime(app, card)
            .waiting_work
            .asked
            .clone()
            .expect("a question under way")
    };
    let read = |app: &mut Cagents, asked: Arc<()>, text: &str| {
        let answer = Answer {
            target,
            asked,
            entries: vec![entry(None, text)],
        };
        drop(app.handle_chat_ui(Action::WaitingWorkRead(vec![answer])));
        chat_runtime(app, card)
            .waiting_work
            .rows()
            .iter()
            .map(|row| row.line.clone())
            .collect::<Vec<_>>()
    };
    let older = ask(&mut app);
    let newer = ask(&mut app);
    assert_eq!(read(&mut app, newer, "Newer"), ["Newer"]);
    assert_eq!(read(&mut app, older, "Older"), ["Newer"]);
    let unanswered = ask(&mut app);
    let answer = Answer {
        target,
        asked: unanswered,
        entries: answered(Ok(None)),
    };
    drop(app.handle_chat_ui(Action::WaitingWorkRead(vec![answer])));
    assert!(chat_runtime(&app, card).waiting_work.rows().is_empty());
}

#[test]
fn unsupported_remove_uses_plain_background_service_copy() {
    let error = removed(Ok(None)).unwrap_err();
    assert!(
        error.contains("background service"),
        "must refer to the background service, got: {error}"
    );
    assert!(
        !error.contains("daemon"),
        "must not leak daemon jargon to users: {error}"
    );
}
