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
    (sources.into_iter().flatten())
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

/// The window's next process opens its message as another card, which wouldn't
/// be offered it.
#[test]
fn an_update_waits_for_what_a_device_has_not_received_from_the_quick_chat() {
    let window = Window::new();
    let mut app = window.open();
    let _ = add_project(&mut app, "acme-api", "/workspace/acme-api");
    drop(app.open_quick_chat());
    let card = app.quick_chat.shown_card().expect("the box is open");
    assert_eq!(app.pane_update_blocker(&app.cards[&card]), None);
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk], false);
    let next = window.killed(&mut app);
    assert!(next.carried_cards(ATTACHMENTS).is_empty());
    assert!(app.pane_update_blocker(&app.cards[&card]).is_some());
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
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "Look at this");
    let on_disk = picture(&app, "a picture");
    app.owe_device_for_test(card, vec![on_disk], true);
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    window.save(&mut app);
    // The process in which the chat started carries its pane too, which would
    // open again. The next one finds the chat in the window's store.
    window = window.killed(&mut app);
    let mut app = window.open();
    window = window.killed(&mut app);
    assert!(window.carried_cards(chats::PANE).is_empty());
    assert_eq!(window.pictures().len(), 1);
    let before = window
        .carried_json(CarriedKey::Card(card), ATTACHMENTS)
        .unwrap();
    assert!(before["closed_at_unix_ms"].is_null());
    assert!(before.get("send").is_some_and(|value| !value.is_null()));

    // An older version removes the chat from the window's store.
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
