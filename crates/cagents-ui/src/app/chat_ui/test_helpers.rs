//! Test-only helpers for inspecting and driving chat panes.

use super::*;

/// The permission mode draft `card` shows in its footer, and the launch its
/// first message would start.
#[cfg(test)]
pub(in crate::app) fn draft_launch_for_test(
    app: &Cagents,
    card: CardId,
) -> (Option<String>, chat::Session) {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a draft has a chat runtime");
    };
    assert!(runtime.choosing(), "the draft can still change its options");
    (
        runtime.snapshot.permission_mode.clone(),
        runtime.session.clone(),
    )
}

/// Opens a prepared live chat on `card` whose `turns` answers each link to
/// three pull requests, from #1000 up in `acme/widgets`, shown or not.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn open_linked_chat_for_test(
    app: &mut Cagents,
    card: CardId,
    turns: usize,
    shown: bool,
) {
    let mut runtime = view::linked_runtime_for_test(turns);
    runtime.target.card = card;
    runtime.visible.store(shown, Ordering::Relaxed);
    app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
}

/// Runs every chat's queued preparation and installs what it prepared.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn drain_preparation_for_test(app: &mut Cagents) {
    for runtime in app.cards.values_mut() {
        if let CardRuntime::Chat(runtime) = runtime {
            preparation::drain_fixture(runtime);
        }
    }
}

/// Attaches a live fixture chat runtime on `target` for unit tests without
/// requiring the `measurements` feature.
#[cfg(test)]
pub(in crate::app) fn attach_fixture_chat_for_test(
    app: &mut Cagents,
    target: Target,
    session: chat::Session,
    visible: bool,
) -> Arc<ClientHandle> {
    let handle = Arc::new(ClientHandle::fixture(
        session.clone(),
        Snapshot {
            session_id: session.launch.session_id.clone(),
            ready: true,
            ..Snapshot::default()
        },
    ));
    let runtime = Runtime::new(
        target,
        session,
        Connection::Live(handle.clone()),
        visible,
        app.settings.syntax_theme(),
    );
    app.chat_ui.phases.remove(&target.card);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    app.set_residency(target.card, Residency::Hot);
    handle
}

/// The current composer text of `card` for unit tests.
#[cfg(test)]
pub(in crate::app) fn composer_text_for_test(app: &Cagents, card: CardId) -> String {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.composer.text(),
        _ => panic!("the card holds a chat"),
    }
}

/// Opens a live chat for `session`, not shown yet and with nothing parsed, on
/// a transcript of `turns` exchanges, the last still being answered if `busy`.
/// Returns the connection that publishes to it.
///
/// The workspace may already have begun connecting the card. The chat opened
/// here is that connection's answer, so the start ends as it does when the
/// daemon answers: a chat still starting ignores what its connection says.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn open_long_chat_for_test(
    app: &mut Cagents,
    target: Target,
    session: chat::Session,
    turns: usize,
    busy: bool,
) -> Arc<ClientHandle> {
    let (runtime, handle) = view::long_runtime_for_test(target, session, turns, busy);
    app.chat_ui.phases.remove(&target.card);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    handle
}

/// Parses what the visible chats wait for, as the application's parsers do
/// while the window draws. Returns the messages that tell the window, one for
/// each chat, and how many were parsed.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn parse_for_test(app: &Cagents) -> (Vec<super::Message>, usize) {
    let mut told = Vec::new();
    let mut parsed = 0;
    for card in app.cards.values() {
        if let CardRuntime::Chat(runtime) = card
            && runtime.visible.load(Ordering::Relaxed)
        {
            let ready = preparation::parse_staged_for_test(runtime);
            if ready > 0 {
                told.push(super::Message::ChatUi(Action::MarkdownPrepared(
                    runtime.target,
                )));
                parsed += ready;
            }
        }
    }
    (told, parsed)
}

/// What stands between the chat `card` and a parsed transcript, for a failure
/// to print.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn opening_for_test(app: &Cagents, card: CardId) -> String {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        return "the card is not a chat".into();
    };
    let (entries, running) = runtime.preparation.counts_for_test();
    format!(
        "start pending {}, target {:?}, visible {}, evicted {}, connected {:?}, \
         resident {:?}, items {}, cached {}, preparing {entries} ({running} running)",
        app.chat_start_pending(card),
        runtime.target,
        runtime.visible.load(Ordering::Relaxed),
        runtime.presentation_evicted,
        runtime.handle().map(|handle| handle.is_connected()),
        runtime
            .handle()
            .map(|handle| handle.resident_snapshot_with_clock().is_some()),
        runtime.snapshot.items.len(),
        runtime.cache.len(),
    )
}

/// Whether `card` is a chat on screen.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn shown_for_test(app: &Cagents, card: CardId) -> bool {
    matches!(app.cards.get(&card), Some(CardRuntime::Chat(runtime))
        if runtime.visible.load(Ordering::Relaxed))
}

/// What the messages of the chat in `card` address it by.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn target_for_test(app: &Cagents, card: CardId) -> Target {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.target,
        _ => panic!("the card is not a chat"),
    }
}

/// Whether the window has the latest answer that `handle`, the connection of
/// the chat `card`, received.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn has_latest_answer_for_test(
    app: &Cagents,
    card: CardId,
    handle: &ClientHandle,
) -> bool {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => {
            runtime.snapshot.items.last() == handle.snapshot().items.last()
        }
        _ => panic!("the card is not a chat"),
    }
}

/// How far the transcript of the chat `card` is scrolled from its top.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn reading_offset_for_test(app: &Cagents, card: CardId) -> f32 {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.active_scroll().offset_from_top(),
        _ => panic!("the card is not a chat"),
    }
}

/// The command with which the chat `card` asked its daemon to hold the page
/// it reads or to follow the conversation's end again, and whether it is the
/// latter.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn page_command_for_test(app: &Cagents, card: CardId) -> Option<(u64, bool)> {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        return None;
    };
    let command = runtime.commands.in_flight()?;
    let follows = command.page == Some(view::Page::Latest);
    (follows || command.seeks()).then_some((command.id, follows))
}

/// What the composer of the chat `card` holds.
#[cfg(all(test, feature = "measurements"))]
pub(in crate::app) fn draft_for_test(app: &Cagents, card: CardId) -> String {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.persistent_draft().0,
        _ => panic!("the card is not a chat"),
    }
}

/// The reason draft `card` last failed to start, which it shows.
#[cfg(test)]
pub(in crate::app) fn draft_error_for_test(app: &mut Cagents, card: CardId) -> &mut Option<String> {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a draft has a chat runtime");
    };
    &mut runtime.error
}

/// Gives `card`, which has no chat runtime, `text` written but not sent, as
/// the last runtime it had left it.
#[cfg(test)]
pub(in crate::app) fn leave_unsent_for_test(app: &mut Cagents, card: CardId, text: &str) {
    assert!(!matches!(app.cards.get(&card), Some(CardRuntime::Chat(_))));
    app.chat_ui.drafts.insert(card, text.into());
}

/// Runs `during` while draft `card`'s file chooser is open, then dismisses the
/// chooser as its dialog would.
#[cfg(test)]
pub(in crate::app) fn with_attachment_chooser_open_for_test(
    app: &mut Cagents,
    card: CardId,
    during: impl FnOnce(&mut Cagents),
) {
    let _admission = attachment_draft::test_admission();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a draft has a chat runtime");
    };
    let ticket = runtime.begin_attachment_choice().unwrap();
    during(app);
    drop(app.update(Message::ChatUi(Action::Attached(ticket, Ok(None)))));
}

/// Sends draft `card`'s first message through its save, returning the launch it starts.
#[cfg(test)]
pub(in crate::app) fn start_draft_for_test(app: &mut Cagents, card: CardId) -> chat::Session {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a draft has a chat runtime");
    };
    let target = runtime.target;
    let (target, attempt, result) =
        first_start_checkpoint_tests::checkpoint(app.start_chat_draft(target));
    drop(app.handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a starting draft keeps its chat runtime");
    };
    runtime
        .queued
        .as_ref()
        .expect("the first message waits for its conversation")
        .draft
        .clone()
}

#[cfg(test)]
pub(in crate::app) fn refused_switch_message(
    app: &Cagents,
    card: CardId,
    message: &str,
) -> Message {
    failed_chat_start_message(app, card, chat::StartFailure::retry(message))
}

/// Opens the saved page of `card` under the start that goes back to its chat,
/// where the reader sends the draft it holds and leaves `text` beside it.
#[cfg(test)]
pub(in crate::app) fn send_on_page_for_test(app: &mut Cagents, card: CardId, text: &str) {
    app.show_page_while_starting(card, saved_view::Connect::Restoring);
    assert!(app.chat_opens_to_page(card));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a page is a chat runtime");
    };
    runtime.queue_written(true);
    tests::write(app, card, text);
}

/// Opens the saved page of `card` as [`send_on_page_for_test`] does, with a
/// draft that may have been sent before the window closed.
#[cfg(test)]
pub(in crate::app) fn page_with_doubted_draft_for_test(app: &mut Cagents, card: CardId) {
    app.chat_ui
        .sending_on_close
        .insert(card, crate::model::SentAfter::Different);
    app.show_page_while_starting(card, saved_view::Connect::Restoring);
    assert!(app.chat_opens_to_page(card));
}

#[cfg(test)]
pub(in crate::app) fn failed_chat_start_message(
    app: &Cagents,
    card: CardId,
    failure: chat::StartFailure,
) -> Message {
    Message::ChatUi(Action::Ready(
        pending_switch_target(app, card),
        Ready(Arc::new(Mutex::new(Some(Err(failure))))),
    ))
}

#[cfg(test)]
pub(in crate::app) fn chat_error_for_test(app: &Cagents, card: CardId) -> Option<&str> {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.error.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
pub(in crate::app) fn chat_composer_note_for_test(app: &Cagents, card: CardId) -> Option<&str> {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.composer_note(),
        _ => None,
    }
}

#[cfg(test)]
pub(in crate::app) fn pending_switch_target(app: &Cagents, card: CardId) -> Target {
    app.chat_ui
        .attempt(card)
        .expect("switch staged an attempt")
        .target
}

#[cfg(test)]
pub(in crate::app) fn ready_message_for_pending_switch(
    app: &Cagents,
    card: CardId,
    snapshot: chat::Snapshot,
) -> Message {
    let attempt = app.chat_ui.attempt(card).expect("switch staged an attempt");
    let handle = Arc::new(ClientHandle::fixture(attempt.session.clone(), snapshot));
    Message::ChatUi(Action::Ready(
        attempt.target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))
}

/// What Find looks for in the chat in `card`, while it is open.
#[cfg(test)]
pub(in crate::app) fn found_for_test(app: &Cagents, card: CardId) -> Option<&str> {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.find.as_deref(),
        _ => panic!("the card holds a chat"),
    }
}

#[cfg(test)]
pub(in crate::app) fn show_chat_snapshot_for_test(
    app: &mut Cagents,
    card: CardId,
    snapshot: chat::Snapshot,
) -> usize {
    let requests = snapshot.requests.len();
    let items = snapshot.items.len();
    let child_items: Vec<_> = snapshot
        .subagents
        .iter()
        .map(|agent| (agent.id.clone(), agent.items.len()))
        .collect();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("chat snapshot requires a chat runtime");
    };
    // A hidden client intentionally discards incoming bodies. Establish the
    // real presentation interest before publishing this visible fixture.
    runtime.show(true);
    runtime
        .handle()
        .expect("a chat snapshot is shown on a live conversation")
        .publish_snapshot_for_test(snapshot);
    runtime.show(true);
    preparation::drain_fixture(runtime);
    assert_eq!(
        runtime.snapshot.items.len(),
        items,
        "visible fixtures must retain their published parent body"
    );
    assert_eq!(
        runtime
            .snapshot
            .subagents
            .iter()
            .map(|agent| (agent.id.clone(), agent.items.len()))
            .collect::<Vec<_>>(),
        child_items,
        "visible fixtures must retain their published child bodies"
    );
    assert_eq!(
        runtime.snapshot.requests.len(),
        requests,
        "the drawn transcript has to be the snapshot just installed"
    );
    requests
}
