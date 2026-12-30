//! What a conversation shows in the first frame after it comes into view.
//!
//! The update that brings it there hands the messages seen first to the
//! parsers and waits a moment for them, so that the frame has them.
use super::tests::{
    answer_start, chat_runtime, chat_runtime_attempt, chat_runtime_mut, fixture_handle,
    history_app_for, item, live_app_for, publish, republish, subagent, text,
};
use super::*;

const THREAD: &str = "019c7714-3b77-74d1-9866-e1f484aae2ab";
const NEWEST: &str = "answer-5";

/// Runs blocking work beside a test, as the application's executor does.
pub(super) fn executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Whether the update that staged `row` saw to it that it is prepared, rather
/// than leave it to the frame after. How long that takes is the machine's.
pub(super) fn taken(runtime: &Runtime, row: &str) -> bool {
    runtime
        .presentation_cache()
        .get(row)
        .is_some_and(|cached| !cached.placeholder || runtime.preparation.handed_over_for_test(row))
}

/// `count` answers of `paragraphs` each.
fn answers(count: usize, paragraphs: usize) -> Vec<Arc<chat::Item>> {
    (0..count)
        .map(|index| {
            item(
                format!("answer-{index}"),
                chat::Role::Assistant,
                text(&"Some **bold** prose about the shed.\n\n".repeat(paragraphs)),
            )
        })
        .collect()
}

#[test]
fn messages_seen_first_are_waited_for_and_the_rest_follow() {
    let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
    let runtime = chat_runtime_mut(&mut app, card);
    let handle = runtime.handle().unwrap().clone();
    republish(&handle, |snapshot| snapshot.items = answers(60, 20));
    // No executor runs yet, so nothing takes them.
    runtime.set_visible(true).unwrap();
    assert!(runtime.first_rows_pending());

    let executor = executor();
    let _entered = executor.enter();
    runtime.settle_opening_within(Duration::from_secs(10));
    assert!(!runtime.first_rows_pending());
    assert!(!runtime.cache["answer-59"].placeholder);
    assert!(
        runtime.cache["answer-0"].placeholder,
        "nobody sees it yet, so nobody waits for it"
    );
    assert!(!runtime.preparation.subscriptions(target).is_empty());

    // A hidden chat has no first frame.
    runtime.set_visible(false).unwrap();
    assert!(!runtime.first_rows_pending());
}

#[test]
fn a_chat_that_kept_its_messages_shows_them_at_once() {
    let executor = executor();
    let _entered = executor.enter();
    let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
    let runtime = chat_runtime_mut(&mut app, card);
    let handle = runtime.handle().unwrap().clone();
    republish(&handle, |snapshot| snapshot.items = answers(6, 1));
    assert!(!runtime.is_visible());
    runtime.set_visible(true).unwrap();
    assert!(taken(runtime, NEWEST));
}

#[test]
fn a_chat_shows_its_messages_as_soon_as_they_are_read() {
    let executor = executor();
    let _entered = executor.enter();
    let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
    let runtime = chat_runtime_mut(&mut app, card);
    runtime.stop_holding();
    runtime.set_visible(true).unwrap();
    assert!(runtime.presentation_evicted, "there is nothing to show yet");
    let handle = runtime.handle().unwrap().clone();
    let mut read = (*handle.snapshot()).clone();
    read.generation += 1;
    // However long they are: a message that streams in isn't waited for once
    // it is this long.
    read.items = answers(6, 500);
    handle.deliver_snapshot_for_test(read);
    drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
    assert!(taken(chat_runtime(&app, card), NEWEST));
}

#[test]
fn a_chat_on_screen_shows_its_messages_as_soon_as_it_is_connected() {
    let executor = executor();
    let _entered = executor.enter();
    let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
    app.workspace.resize_viewport(1280.0);
    assert_eq!(
        app.workspace.visibility(card),
        Some(VisibilityClass::Visible)
    );
    let session = chat_runtime(&app, card).session.clone();
    app.chat_forget(card);
    app.cards.insert(card, CardRuntime::Loading);
    drop(app.open_chat(card, session, chat::Intent::Restore));
    let attempt = chat_runtime_attempt(&app, card);
    let handle = fixture_handle(&app, card, Some(THREAD));
    republish(&handle, |snapshot| snapshot.items = answers(6, 1));
    answer_start(&mut app, attempt, Ok(handle));
    assert!(taken(chat_runtime(&app, card), NEWEST));
}

#[test]
fn a_subagents_conversation_shows_its_messages_at_once() {
    let executor = executor();
    let _entered = executor.enter();
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.subagents = vec![subagent(
            "scout",
            chat::ToolStatus::Succeeded,
            answers(6, 1),
        )];
    });
    let runtime = chat_runtime_mut(&mut app, card);
    runtime.select_subagent(Some("scout".into()));
    assert!(taken(runtime, NEWEST));
}
