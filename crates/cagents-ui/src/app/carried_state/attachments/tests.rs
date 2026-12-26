use super::*;
use crate::agent::Provider;
use chat_ui::{
    Action, add_project,
    kept_draft_tests::{close, saved, switch_to_terminal},
    tests::{attach_start, chat_runtime, live_chat, live_chat_for_provider, live_chat_in, write},
};
use chats::tests::{Window, open_panes, replaced};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

/// A conversation that can go on in a terminal.
const THREAD: &str = "68f91b66-a707-41cc-8a69-d55bc9fc1d2e";

/// What is offered to be sent again in `card`, pictures by what they hold.
fn offered(app: &Cagents, card: CardId) -> Vec<String> {
    let mut chats = app.owed_to_devices().filter(|(chat, _)| *chat == card);
    let sources = chats.next().map(|(_, owed)| owed.sources);
    assert!(chats.next().is_none(), "one place has it");
    describe_sources(sources.into_iter().flatten())
}

/// What is offered to be sent again in the quick chat, pictures by what they
/// hold.
fn quick_chat_offered(app: &Cagents) -> Vec<String> {
    let sources = app.quick_chat_owed_to_device().map(|owed| owed.sources);
    describe_sources(sources.into_iter().flatten())
}

fn describe_sources<'a>(sources: impl IntoIterator<Item = &'a Source>) -> Vec<String> {
    sources
        .into_iter()
        .map(|source| match source {
            Source::Image(picture) => String::from_utf8(picture.bytes_for_test()).unwrap(),
            Source::Files(files) => files[0].display().to_string(),
        })
        .collect()
}

/// How the message that waits for what is offered goes with it.
fn waits(app: &Cagents) -> Option<PromptMode> {
    let (_, owed) = app.owed_to_devices().next().unwrap();
    owed.send
}

fn quick_chat_waits(app: &Cagents) -> Option<PromptMode> {
    app.quick_chat_owed_to_device().unwrap().send
}

/// Opens `window` as its next process does, restoring unsent quick-chat text
/// and (when `reopen` is true) open overlays such as the quick chat box.
fn open_with_quick_chat(window: &Window, reopen: bool) -> Cagents {
    let mut app = window.open();
    let _ = add_project(&mut app, "acme-api", "/workspace/acme-api");
    app.restore_unsent_text(app.durable.unsent_text.clone());
    if reopen {
        drop(app.reopen_carried());
    }
    app.carry_changes();
    app
}

fn files() -> Source {
    Source::Files(vec!["/fixture/notes.txt".into()])
}

fn picture(app: &Cagents, holds: &str) -> Source {
    let files = app.carried.files().unwrap();
    Source::Image(Picture::for_test(holds.as_bytes(), Some(&files)))
}

/// Waits for `window` to have `count` pictures: they go on a thread of their
/// own.
fn has_pictures(window: &Window, count: usize) {
    for _ in 0..500 {
        if window.pictures().len() == count {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{:?} instead of {count}", window.pictures());
}

#[test]
fn what_a_device_has_not_received_is_offered_after_a_kill() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    window.save(&mut app);
    let waits = |app: &Cagents| {
        (app.pane_update_blocker(&app.cards[&card]))
            .is_some_and(|reason| reason.contains("attachment"))
    };
    assert!(!waits(&app));
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk, files()], false);
    assert!(waits(&app), "nothing carries it yet");
    let shown = ["a picture", "/fixture/notes.txt"];
    // Also through a process in which nobody touches it.
    for _ in 0..3 {
        window = window.killed(&mut app);
        assert!(!waits(&app), "an update need not wait for it");
        assert!(app.window_close_transient_blocker().is_some());
        app = window.open();
        attach_start(&mut app, card, Some("a thread"));
        assert_eq!(offered(&app, card), shown);
        assert_eq!(window.pictures().len(), 1);
    }

    // One that can't be put on disk, or that a value can't name, is all that a
    // kill loses, and an update waits for it.
    let in_memory = Source::Image(Picture::for_test(b"another", None));
    let unnamed = Path::new(OsStr::from_bytes(b"/fixture/\xff"));
    app.owe_device_for_test(
        card,
        vec![in_memory, Source::Files(vec![unnamed.into()])],
        false,
    );
    let next = window.killed(&mut app);
    assert!(waits(&app));
    assert_eq!(offered(&next.open(), card), shown);

    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(target))));
    has_pictures(&window, 0);
    window = window.killed(&mut app);
    assert!(offered(&window.open(), card).is_empty());
}

/// It goes there before the chat in that pane has started, as what was written
/// does.
#[test]
fn what_a_device_has_not_received_is_in_one_pane_as_it_moves() {
    let project = tempfile::tempdir().unwrap();
    for reopened in [false, true] {
        let mut window = Window::new();
        let mut app = window.open();
        let thread = Some("a thread");
        let from = live_chat_in(&mut app, Provider::Claude, project.path(), thread);
        let on_disk = picture(&app, "a picture");
        app.owe_device_for_test(from, vec![on_disk], false);
        window.save(&mut app);
        if reopened {
            close(&mut app, from);
            window.save(&mut app);
            drop(app.resume_saved_conversation(saved(&app, from)));
        } else {
            replaced(&mut app, from);
        }
        let [to] = open_panes(&app)[..] else {
            panic!("{:?}", open_panes(&app));
        };
        for saved in [false, true] {
            if saved {
                window.save(&mut app);
            }
            let mut next = window.killed(&mut app);
            for _ in 0..2 {
                let mut opened = next.open();
                // The one that was replaced opens again, with nothing in it,
                // where the window's store hasn't heard that it is gone.
                assert!(open_panes(&opened).contains(&to), "{reopened} {saved}");
                assert_eq!(offered(&opened, to), ["a picture"]);
                assert_eq!(opened.owed_to_devices().count(), 1);
                next = next.killed(&mut opened);
            }
        }
    }
}

/// Another version can carry what this one doesn't know.
#[test]
fn what_cannot_be_read_stays_for_a_version_that_can() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    window.save(&mut app);
    let elsewhere = CardId::new();
    let foreign = serde_json::json!({ "draft": true, "things": [{ "recording": "a.ogg" }] });
    let readable = serde_json::json!({ "draft": true, "things": [{ "files": ["/notes.txt"] }] });
    let store = app.carried.store.clone().unwrap();
    store.keep(CarriedKey::Card(card), ATTACHMENTS, &foreign);
    store.keep(CarriedKey::Card(elsewhere), ATTACHMENTS, &readable);
    let mut cards = [card, elsewhere];
    cards.sort_unstable();
    for _ in 0..3 {
        window = window.killed(&mut app);
        assert_eq!(window.carried_cards(ATTACHMENTS), cards);
        app = window.open();
        assert!(app.owed_to_devices().next().is_none());
    }
}

/// It may have arrived or not, and so may the message that waits for it, which
/// goes with it once the person says so.
#[test]
fn what_was_on_its_way_to_a_device_is_offered_after_a_kill() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "Look at this");
    let going = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![going], true);
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    window.save(&mut app);
    assert_eq!(waits(&app), Some(PromptMode::Send));
    window = window.killed(&mut app);
    let mut app = window.open();
    assert_eq!(offered(&app, card), ["a picture"]);
    assert_eq!(app.unsent_in_pane(card).text, "Look at this");
    assert_eq!(waits(&app), Some(PromptMode::Send));

    // An older version shows only the text, and the person changed it there.
    window = window.killed(&mut app);
    window.older(card, "Never mind");
    let app = window.open();
    assert_eq!(app.unsent_in_pane(card).text, "Never mind");
    assert_eq!(offered(&app, card), ["a picture"]);
    assert_eq!(waits(&app), None);
}

#[test]
fn a_message_does_not_go_without_a_picture_that_was_lost() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "Compare these");
    let on_disk = picture(&app, "a picture");
    let in_memory = Source::Image(Picture::for_test(b"another", None));
    app.owe_device_for_test(card, vec![on_disk, in_memory], true);
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    window.save(&mut app);
    assert_eq!(waits(&app), Some(PromptMode::Send));
    let next = window.killed(&mut app);
    let opened = next.open();
    assert_eq!(offered(&opened, card), ["a picture"]);
    assert_eq!(opened.unsent_in_pane(card).text, "Compare these");
    assert_eq!(waits(&opened), None);
}

/// A pending picture in the quick chat is carried under its own window facet,
/// survives kills (open or closed, even through untouched restarts), opens on
/// the next process's new card, and cleans up once discarded.
#[test]
fn what_the_quick_chat_owes_a_device_is_offered_after_a_kill() {
    let mut window = Window::new();
    let mut app = window.open();
    let _ = add_project(&mut app, "acme-api", "/workspace/acme-api");
    drop(app.open_quick_chat());
    let first_card = app.quick_chat.shown_card().expect("the box is open");
    assert_eq!(app.pane_update_blocker(&app.cards[&first_card]), None);
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(first_card, vec![on_disk, files()], false);
    assert!(
        app.pane_update_blocker(&app.cards[&first_card]).is_some(),
        "nothing carries it yet"
    );
    let shown = ["a picture", "/fixture/notes.txt"];

    // Once carried, an update need not wait for it, and the next process
    // reopens the box on a new card with the picture offered.
    let first_killed = window.killed(&mut app);
    assert!(first_killed.carried_cards(ATTACHMENTS).is_empty());
    assert!(
        first_killed
            .carried_json(CarriedKey::Window, QUICK_CHAT)
            .is_some()
    );
    assert_eq!(
        app.pane_update_blocker(&app.cards[&first_card]),
        None,
        "an update need not wait for a carried quick-chat picture"
    );
    assert!(app.window_close_transient_blocker().is_some());
    assert_eq!(first_killed.pictures().len(), 1);

    // An in-memory-only picture in the quick chat still blocks an update.
    let in_memory = Source::Image(Picture::for_test(b"another", None));
    app.owe_device_for_test(first_card, vec![in_memory], false);
    let with_memory = window.killed(&mut app);
    assert!(app.pane_update_blocker(&app.cards[&first_card]).is_some());
    assert_eq!(
        quick_chat_offered(&open_with_quick_chat(&with_memory, true)),
        shown
    );

    // Through processes where the box reopens on a new card each time.
    window = first_killed;
    let mut previous = first_card;
    for _ in 0..2 {
        app = open_with_quick_chat(&window, true);
        let reopened = app.quick_chat.shown_card().expect("the box reopens");
        assert_ne!(reopened, previous);
        assert_eq!(quick_chat_offered(&app), shown);
        assert_eq!(window.pictures().len(), 1);
        previous = reopened;
        window = window.killed(&mut app);
    }

    // Closing the box (Escape) and getting killed—even across an untouched
    // process where the box stays closed—still offers the picture when opened.
    app = open_with_quick_chat(&window, true);
    drop(app.close_quick_chat());
    assert!(!app.quick_chat.is_shown());
    window = window.killed(&mut app);
    app = open_with_quick_chat(&window, true);
    assert!(!app.quick_chat.is_shown());
    assert_eq!(quick_chat_offered(&app), shown);
    assert!(
        app.window_close_transient_blocker().is_some(),
        "closing waits for unopened quick-chat attachments"
    );
    assert_eq!(
        app.parked_chat_update_blocker(),
        None,
        "an update need not wait once unopened quick-chat attachments are carried"
    );
    window = window.killed(&mut app);

    // Without a carried store on disk, an update still waits for unopened
    // quick-chat attachments.
    let mut uncarried = open_with_quick_chat(&window, true);
    uncarried.carried.store = None;
    assert!(uncarried.parked_chat_update_blocker().is_some());

    app = open_with_quick_chat(&window, true);
    assert!(!app.quick_chat.is_shown());
    drop(app.open_quick_chat());
    let opened = app.quick_chat.shown_card().expect("the box opens");
    assert_eq!(quick_chat_offered(&app), shown);

    // Discarding removes both the window facet and the picture file on disk.
    let target = chat_runtime(&app, opened).target;
    drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(target))));
    app.carry_changes();
    has_pictures(&window, 0);
    window = window.killed(&mut app);
    assert!(
        window
            .carried_json(CarriedKey::Window, QUICK_CHAT)
            .is_none()
    );
    let mut after = open_with_quick_chat(&window, false);
    drop(after.open_quick_chat());
    assert!(quick_chat_offered(&after).is_empty());
}

/// A new chat sent from the quick chat whose start or transfer is refused
/// moves its message and pictures back into the quick chat; from then on they
/// are carried with the quick chat and survive a kill.
#[test]
fn what_a_refused_chat_returns_to_the_quick_chat_survives_a_kill() {
    let mut window = Window::new();
    let mut app = window.open();
    let _ = add_project(&mut app, "acme-api", "/workspace/acme-api");
    drop(app.open_quick_chat());
    drop(app.update(Message::QuickChat(
        chat_ui::composer_box::BoxAction::Clipboard(1, None),
    )));
    let initial = app.quick_chat.shown_card().expect("the box is open");
    write(&mut app, initial, "Fix the checkout");
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(initial, vec![on_disk], true);
    let target = chat_runtime(&app, initial).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    assert!(!app.quick_chat.is_shown());

    // While it is a regular off-screen card, it is carried under its CardId.
    let while_sent = window.killed(&mut app);
    assert_eq!(while_sent.carried_cards(ATTACHMENTS), [initial]);
    assert!(
        while_sent
            .carried_json(CarriedKey::Window, QUICK_CHAT)
            .is_none()
    );

    // The device transfer fails / is refused; opening the quick chat takes the
    // message and its picture back into the box as a new card.
    let sent_target = chat_runtime(&app, initial).target;
    drop(
        app.update(Message::ChatUi(Action::CancelAttachmentTransfers(
            sent_target,
        ))),
    );
    assert!(app.refused_start_reason(initial).is_some());
    drop(app.open_quick_chat());
    let boxed = app.quick_chat.shown_card().expect("the box takes it back");
    assert_ne!(boxed, initial);
    assert_eq!(quick_chat_offered(&app), ["a picture"]);
    assert_eq!(quick_chat_waits(&app), Some(PromptMode::Send));
    assert_eq!(app.unsent_in_pane(boxed).text, "Fix the checkout");
    assert!(app.owed_to_devices().next().is_none());

    // A kill after moving back to the quick chat preserves the picture under
    // the window facet and forgets the retired card's record.
    window = window.killed(&mut app);
    assert!(window.carried_cards(ATTACHMENTS).is_empty());
    assert!(
        window
            .carried_json(CarriedKey::Window, QUICK_CHAT)
            .is_some()
    );
    assert_eq!(app.pane_update_blocker(&app.cards[&boxed]), None);
    assert_eq!(window.pictures().len(), 1);

    let mut reopened_app = open_with_quick_chat(&window, true);
    let reopened = reopened_app
        .quick_chat
        .shown_card()
        .expect("the box reopens with the returned message");
    assert_ne!(reopened, boxed);
    assert_ne!(reopened, initial);
    assert_eq!(quick_chat_offered(&reopened_app), ["a picture"]);
    assert_eq!(quick_chat_waits(&reopened_app), Some(PromptMode::Send));
    assert_eq!(
        reopened_app.unsent_in_pane(reopened).text,
        "Fix the checkout"
    );

    // Closing the box and killing again still brings both message and picture
    // back when the box is next opened.
    drop(reopened_app.close_quick_chat());
    window = window.killed(&mut reopened_app);
    let mut later = open_with_quick_chat(&window, true);
    assert!(!later.quick_chat.is_shown());
    drop(later.open_quick_chat());
    let again = later.quick_chat.shown_card().expect("the box opens");
    assert_eq!(quick_chat_offered(&later), ["a picture"]);
    assert_eq!(quick_chat_waits(&later), Some(PromptMode::Send));
    assert_eq!(later.unsent_in_pane(again).text, "Fix the checkout");
}

/// If a newer version leaves things this one can only partly read, changing
/// attachments in the open chat (or discarding all readable ones) preserves
/// the unreadable foreign entries.
#[test]
fn editing_an_open_chat_keeps_unreadable_entries_from_a_newer_version() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    window.save(&mut app);
    let mixed = serde_json::json!({
        "draft": true,
        "things": [
            { "files": ["/fixture/notes.txt"] },
            { "recording": "a.ogg" }
        ],
        "reason": "Stopped.",
        "send": "Send"
    });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &mixed);
    window = window.killed(&mut app);

    // Untouched: readable file is offered (without auto-send because of the
    // unreadable entry), and the carried record stays intact.
    let mut app = window.open();
    assert_eq!(offered(&app, card), ["/fixture/notes.txt"]);
    assert_eq!(waits(&app), None);
    window = window.killed(&mut app);
    let untouched = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert_eq!(untouched["things"][1]["recording"], "a.ogg");

    // Adding a picture in the open chat keeps the unreadable entry alongside
    // the readable ones.
    let mut app = window.open();
    attach_start(&mut app, card, Some("a thread"));
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk], false);
    window = window.killed(&mut app);
    let updated = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    let things = updated["things"].as_array().unwrap();
    assert_eq!(things.len(), 3);
    assert!(
        things.iter().any(|entry| entry["recording"] == "a.ogg"),
        "foreign entry survives adding an attachment: {things:?}"
    );
    assert!(updated["send"].is_null());

    // Discarding all readable attachments cleans up the readable picture file
    // while keeping the unreadable foreign entry for a newer version.
    let mut app = window.open();
    assert_eq!(offered(&app, card), ["/fixture/notes.txt", "a picture"]);
    attach_start(&mut app, card, Some("a thread"));
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(target))));
    app.carry_changes();
    has_pictures(&window, 0);
    window = window.killed(&mut app);
    let after_discard = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    let remaining = after_discard["things"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["recording"], "a.ogg");

    // Adding a new picture to a chat that only had an unreadable foreign entry
    // merges the new picture with the foreign entry instead of dropping it.
    let mut app = window.open();
    attach_start(&mut app, card, Some("a thread"));
    assert!(offered(&app, card).is_empty());
    let second = picture(&app, "second picture");
    app.owe_device_for_test(card, vec![second], false);
    window = window.killed(&mut app);
    let merged = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    let merged_things = merged["things"].as_array().unwrap();
    assert_eq!(merged_things.len(), 2);
    assert!(
        merged_things
            .iter()
            .any(|entry| entry["recording"] == "a.ogg"),
        "foreign entry survives later attachment on foreign-only record: {merged_things:?}"
    );
    let opened = window.open();
    assert_eq!(offered(&opened, card), ["second picture"]);

    // The same holds for partial unreadable entries in the quick chat facet.
    let mut app = window.open();
    let _ = add_project(&mut app, "acme-api", "/workspace/acme-api");
    let quick_mixed = serde_json::json!({
        "draft": true,
        "things": [
            { "files": ["/fixture/notes.txt"] },
            { "recording": "voice.ogg" }
        ],
        "reason": "Stopped."
    });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Window, QUICK_CHAT, &quick_mixed);
    window = window.killed(&mut app);

    let mut app = open_with_quick_chat(&window, false);
    drop(app.open_quick_chat());
    let qcard = app.quick_chat.shown_card().expect("the box opens");
    assert_eq!(quick_chat_offered(&app), ["/fixture/notes.txt"]);
    let qpic = picture(&app, "quick pic");
    app.owe_device_for_test(qcard, vec![qpic], false);
    window = window.killed(&mut app);
    let quick_updated = window.carried_json(CarriedKey::Window, QUICK_CHAT).unwrap();
    let quick_things = quick_updated["things"].as_array().unwrap();
    assert_eq!(quick_things.len(), 3);
    assert!(
        quick_things
            .iter()
            .any(|entry| entry["recording"] == "voice.ogg"),
        "quick-chat foreign entry survives edit: {quick_things:?}"
    );

    let mut app = open_with_quick_chat(&window, true);
    let qcard = app.quick_chat.shown_card().expect("the box reopens");
    let qtarget = chat_runtime(&app, qcard).target;
    drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(qtarget))));
    app.carry_changes();
    window = window.killed(&mut app);
    let quick_after = window.carried_json(CarriedKey::Window, QUICK_CHAT).unwrap();
    let quick_remaining = quick_after["things"].as_array().unwrap();
    assert_eq!(quick_remaining.len(), 1);
    assert_eq!(quick_remaining[0]["recording"], "voice.ogg");
}

/// Moving a card or quick chat that holds both a readable picture and an
/// unreadable foreign entry defers carried-store updates until
/// `carry_changes`, keeping both entries atomically on the destination.
#[test]
fn moving_a_draft_with_readable_and_unread_entries_writes_atomically_on_carry() {
    let mut window = Window::new();
    let mut app = window.open();
    let from = live_chat(&mut app, Some("a thread"));
    let pic = picture(&app, "a picture");
    let pic_name = match &pic {
        Source::Image(picture) => picture.file().unwrap().name().to_owned(),
        Source::Files(_) => unreachable!(),
    };
    let mixed = serde_json::json!({
        "draft": true,
        "things": [
            { "picture": pic_name, "mime": "image/png", "files": [] },
            { "recording": "a.ogg" }
        ],
        "reason": "Stopped."
    });
    window.save(&mut app);
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(from), ATTACHMENTS, &mixed);
    window = window.killed(&mut app);

    // Moving the unread entry alone must not touch carried.sqlite3 before
    // `carry_changes` runs, so a mid-update kill cannot drop the picture.
    let mut app = window.open();
    assert_eq!(offered(&app, from), ["a picture"]);
    replaced(&mut app, from);
    let [to] = open_panes(&app)[..] else {
        panic!("{:?}", open_panes(&app));
    };
    assert_ne!(to, from);
    assert!(app.carried.flush());
    let before_carry = window
        .carried_json(CarriedKey::Card(from), ATTACHMENTS)
        .expect("source record stays intact until carry_changes");
    assert_eq!(before_carry["things"].as_array().unwrap().len(), 2);
    assert!(
        window
            .carried_json(CarriedKey::Card(to), ATTACHMENTS)
            .is_none()
    );

    // Once `carry_changes` runs, `to` holds both the picture and the foreign
    // entry, and `from` is forgotten.
    window = window.killed(&mut app);
    assert_eq!(window.carried_cards(ATTACHMENTS), [to]);
    let moved = window
        .carried_json(CarriedKey::Card(to), ATTACHMENTS)
        .unwrap();
    let moved_things = moved["things"].as_array().unwrap();
    assert_eq!(moved_things.len(), 2);
    assert!(
        moved_things
            .iter()
            .any(|entry| entry["recording"] == "a.ogg")
    );
    assert_eq!(window.pictures().len(), 1);
    let reopened = window.open();
    assert_eq!(offered(&reopened, to), ["a picture"]);
}

/// Unreadable foreign entries follow a chat when it becomes a terminal (onto
/// the closed kept card with `closed_at_unix_ms` stamped), and closing a
/// foreign-only chat stamps `closed_at_unix_ms` immediately on carry.
#[test]
fn unread_entries_follow_terminal_return_and_stamp_close_time() {
    // 1. Chat with readable picture + foreign entry becomes a terminal.
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
    let pic = picture(&app, "a picture");
    let pic_name = match &pic {
        Source::Image(picture) => picture.file().unwrap().name().to_owned(),
        Source::Files(_) => unreachable!(),
    };
    let mixed = serde_json::json!({
        "draft": true,
        "things": [
            { "picture": pic_name, "mime": "image/png", "files": [] },
            { "recording": "a.ogg" }
        ],
        "reason": "Stopped."
    });
    window.save(&mut app);
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &mixed);
    window = window.killed(&mut app);

    let mut app = window.open();
    attach_start(&mut app, card, Some(THREAD));
    let (_, terminal) = switch_to_terminal(&mut app, card);
    let origin = app.terminal_return_draft(terminal.id, None).unwrap();
    assert_ne!(origin, card);
    window = window.killed(&mut app);
    assert_eq!(window.carried_cards(ATTACHMENTS), [origin]);
    let kept = window
        .carried_json(CarriedKey::Card(origin), ATTACHMENTS)
        .unwrap();
    assert!(kept["closed_at_unix_ms"].is_i64());
    let kept_things = kept["things"].as_array().unwrap();
    assert_eq!(kept_things.len(), 2);
    assert!(
        kept_things
            .iter()
            .any(|entry| entry["recording"] == "a.ogg")
    );

    // 2. Foreign-only chat becoming a terminal stamps `closed_at_unix_ms`
    // because the card is no longer an open chat.
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
    window.save(&mut app);
    let foreign = serde_json::json!({ "draft": true, "things": [{ "recording": "b.ogg" }] });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &foreign);
    window = window.killed(&mut app);

    let mut app = window.open();
    attach_start(&mut app, card, Some(THREAD));
    let _ = switch_to_terminal(&mut app, card);
    window = window.killed(&mut app);
    let stamped_terminal = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert_eq!(stamped_terminal["things"][0]["recording"], "b.ogg");
    assert!(stamped_terminal["closed_at_unix_ms"].is_i64());

    // 3. Closing a foreign-only chat stamps `closed_at_unix_ms` on carry
    // without waiting for a restart.
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    window.save(&mut app);
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &foreign);
    window = window.killed(&mut app);

    let mut app = window.open();
    drop(app.begin_chat_close(card));
    window = window.killed(&mut app);
    let stamped_closed = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert_eq!(stamped_closed["things"][0]["recording"], "b.ogg");
    assert!(stamped_closed["closed_at_unix_ms"].is_i64());
}

/// An open chat whose carried foreign record still carries an expired
/// `closed_at_unix_ms` keeps its unreadable entries in both memory and
/// `carried.sqlite3` and clears the stale close timestamp.
#[test]
fn open_chat_with_expired_close_time_keeps_unread_entries() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    window.save(&mut app);
    let stale = serde_json::json!({
        "draft": true,
        "things": [{ "recording": "a.ogg" }],
        "closed_at_unix_ms": unix_millis() - KeptChatDraft::RETENTION_MS - 1
    });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &stale);
    window = window.killed(&mut app);

    let mut app = window.open();
    window = window.killed(&mut app);
    assert_eq!(window.carried_cards(ATTACHMENTS), [card]);
    let kept = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert_eq!(kept["things"][0]["recording"], "a.ogg");
    assert!(kept.get("closed_at_unix_ms").is_none());

    // Adding a readable picture later still merges with the preserved entry.
    let mut app = window.open();
    attach_start(&mut app, card, Some("a thread"));
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk], false);
    window = window.killed(&mut app);
    let merged = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    let merged_things = merged["things"].as_array().unwrap();
    assert_eq!(merged_things.len(), 2);
    assert!(
        merged_things
            .iter()
            .any(|entry| entry["recording"] == "a.ogg")
    );
}

/// Whether the window's store knows the chat, and that it was closed, or not.
#[test]
fn what_a_closed_chats_device_has_not_received_stays_with_it() {
    for (known, heard) in [(false, false), (true, false), (true, true)] {
        let mut window = Window::new();
        let mut app = window.open();
        window.save(&mut app);
        let card = live_chat(&mut app, Some("a thread"));
        if known {
            window.save(&mut app);
        }
        let on_disk = picture(&app, "a picture");
        app.owe_device_for_test(card, vec![on_disk], false);
        // The pane comes back with nothing but that in it.
        let next = window.killed(&mut app);
        let opened = next.open();
        assert_eq!(open_panes(&opened), [card]);
        assert_eq!(offered(&opened, card), ["a picture"]);

        drop(app.begin_chat_close(card));
        assert!(open_panes(&app).is_empty());
        if heard {
            window.save(&mut app);
        }
        for _ in 0..2 {
            window = window.killed(&mut app);
            app = window.open();
            assert_eq!(offered(&app, card), ["a picture"], "{known} {heard}");
            let kept = app.durable.kept_chat_drafts.get(&card);
            assert_eq!(
                kept.is_some_and(|draft| draft.unsent_attachments),
                !known || heard
            );
            assert_eq!(open_panes(&app).is_empty(), !known || heard);
        }
    }
}

/// A chat that becomes a terminal keeps what its device hasn't received with
/// the closed chat made for that terminal, and not on the terminal pane too.
#[test]
fn what_a_chat_owed_that_became_a_terminal_stays_with_its_kept_draft() {
    for provider in [Provider::Claude, Provider::Codex] {
        for saved in [false, true] {
            let mut window = Window::new();
            let mut app = window.open();
            let card = live_chat_for_provider(&mut app, provider, Some(THREAD));
            let on_disk = picture(&app, "a picture");
            app.owe_device_for_test(card, vec![on_disk], false);
            window.save(&mut app);
            let (_, terminal) = switch_to_terminal(&mut app, card);
            let origin = app.terminal_return_draft(terminal.id, None).unwrap();
            assert_eq!(offered(&app, origin), ["a picture"], "{provider:?}");
            assert_eq!(app.owed_to_devices().count(), 1, "{provider:?}");
            if saved {
                window.save(&mut app);
            }
            let mut next = window.killed(&mut app);
            for _ in 0..2 {
                let mut opened = next.open();
                assert_eq!(
                    opened.terminal_return_draft(terminal.id, None),
                    Some(origin),
                    "{provider:?} {saved}"
                );
                assert_eq!(
                    offered(&opened, origin),
                    ["a picture"],
                    "{provider:?} {saved}"
                );
                assert_eq!(opened.owed_to_devices().count(), 1, "{provider:?} {saved}");
                assert!(opened.durable.kept_chat_drafts[&origin].unsent_attachments);
                assert!(opened.kept_chat_entry(origin).is_some());
                next = next.killed(&mut opened);
            }
        }
    }
}

/// Attachments left for a chat whose place in the window is gone, and that
/// carried no close time, record a close time on open and expire once
/// `KeptChatDraft::RETENTION_MS` passes (including picture files and foreign
/// entries).
#[test]
fn what_was_left_for_a_gone_chat_without_a_close_time_expires() {
    let mut window = Window::new();
    let mut app = window.open();
    // Initialize sessions.sqlite3 without `card` so the card has no place in
    // the window's store once `chats::PANE` is gone.
    window.save(&mut app);
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "Look at this");
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk], true);
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    window = window.killed(&mut app);
    window.forget_carried(CarriedKey::Card(card), chats::PANE);
    assert!(window.carried_cards(chats::PANE).is_empty());
    assert_eq!(window.pictures().len(), 1);
    let before = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert!(before["closed_at_unix_ms"].is_null());
    assert!(before.get("send").is_some_and(|value| !value.is_null()));

    // An older version saves the window without `card` ever having been in its
    // store, so `card` has no place in the window and `missed` is true.
    window.remove_card(card);
    let mut app = window.open();
    assert!(app.owed_to_devices().next().is_none());
    window = window.killed(&mut app);
    assert_eq!(window.carried_cards(ATTACHMENTS), [card]);
    let stamped = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    let closed_at = stamped["closed_at_unix_ms"]
        .as_i64()
        .expect("missing close time is recorded");
    assert!(stamped.get("send").is_none());

    // Subsequent opens within retention do not reset the recorded close time.
    let mut app = window.open();
    window = window.killed(&mut app);
    let again = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert_eq!(again["closed_at_unix_ms"].as_i64(), Some(closed_at));

    // Once past retention, both the carried record and its picture file go.
    let mut app = window.open();
    let mut expired = again;
    expired["closed_at_unix_ms"] =
        serde_json::json!(unix_millis() - KeptChatDraft::RETENTION_MS - 1);
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), ATTACHMENTS, &expired);
    window = window.killed(&mut app);

    let mut app = window.open();
    has_pictures(&window, 0);
    window = window.killed(&mut app);
    assert!(window.carried_cards(ATTACHMENTS).is_empty());

    // A foreign entry for a card with no place in the window also keeps its
    // unknown payload while stamped, and expires once past retention.
    let mut app = window.open();
    let elsewhere = CardId::new();
    let foreign = serde_json::json!({ "draft": true, "things": [{ "recording": "a.ogg" }] });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(elsewhere), ATTACHMENTS, &foreign);
    window = window.killed(&mut app);

    let mut app = window.open();
    window = window.killed(&mut app);
    assert_eq!(window.carried_cards(ATTACHMENTS), [elsewhere]);
    let stamped_foreign = window
        .carried_json(CarriedKey::Card(elsewhere), ATTACHMENTS)
        .unwrap();
    assert_eq!(stamped_foreign["things"][0]["recording"], "a.ogg");
    assert!(stamped_foreign["closed_at_unix_ms"].is_i64());

    let mut app = window.open();
    let mut expired_foreign = stamped_foreign;
    expired_foreign["closed_at_unix_ms"] =
        serde_json::json!(unix_millis() - KeptChatDraft::RETENTION_MS - 1);
    app.carried.store.as_ref().unwrap().keep(
        CarriedKey::Card(elsewhere),
        ATTACHMENTS,
        &expired_foreign,
    );
    window = window.killed(&mut app);

    let mut app = window.open();
    window = window.killed(&mut app);
    assert!(window.carried_cards(ATTACHMENTS).is_empty());
}
