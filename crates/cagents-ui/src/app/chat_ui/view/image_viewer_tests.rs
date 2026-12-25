//! An image opens over its own pane's transcript rather than as a dialog over
//! the window (#3191). The pane's composer stays usable below it, sending
//! leaves it open, the rest of the workspace stays interactive, and a key
//! goes to whatever holds the keyboard.
use super::super::tests::{chat_runtime, draft_chat, live_chat, task_focuses};
use super::*;
use crate::app::chat_ui::test_support::{laid_out, texts};
use crate::app::dialog_ui::tests::{key_control, key_press};
use images::{External, Gallery, ViewerFocus, ViewerHost, viewer_focus};
use keyboard::key::Named;

/// Shows `count` more decoded images in `runtime`'s transcript, after any it
/// shows already and so in the same gallery, returning their item ids and the
/// pixels each is drawn with.
fn show_images(runtime: &mut Runtime, count: u8) -> Vec<(String, iced::advanced::image::Id)> {
    show_images_stored(runtime, count, false)
}

/// As [`show_images`], with each image the app's own stored one when
/// `stored`, its digest its index.
fn show_images_stored(
    runtime: &mut Runtime,
    count: u8,
    stored: bool,
) -> Vec<(String, iced::advanced::image::Id)> {
    let shown = runtime
        .snapshot
        .items
        .iter()
        .filter(|item| matches!(item.content, ItemContent::Image { .. }))
        .count() as u8;
    let images = (shown..shown + count)
        .map(|index| {
            let id = format!("image-{index}");
            let content = ItemContent::Image {
                path: format!("/fixture/image-{index}.png"),
                description: format!("Chart {index}"),
                reference: stored.then(|| chat::ImageReference {
                    id: uuid::Uuid::new_v4(),
                    number: u64::from(index) + 1,
                    device: uuid::Uuid::new_v4(),
                    name: format!("image-{index}.png"),
                    sha256: format!("{index:064x}"),
                    extension: "png".into(),
                }),
                steered: false,
            };
            let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![index, 0, 0, 255]);
            let item = Arc::new(chat::Item {
                id: id.clone(),
                role: chat::Role::Assistant,
                started_at: None,
                at: None,
                content: content.clone(),
            });
            // Decoded for its item, as a read leaves it, so a snapshot that
            // carries the item over keeps its pixels.
            let mut cached = CachedItem::new(&content, runtime.syntax_theme);
            cached.image = Some(handle.clone());
            cached.image_item = Some(item.clone());
            runtime.cache.edit().insert(id.clone(), cached);
            Arc::make_mut(&mut runtime.snapshot).items.push(item);
            (id, handle.id())
        })
        .collect();
    // As a snapshot regroups them, so a gallery holds its pictures.
    runtime.turns = runtime.transcript_turns(&runtime.snapshot).into();
    images
}

/// A focused live conversation, shown on screen, with two images, the first
/// one open.
fn viewing(app: &mut Cagents) -> (CardId, Target, Vec<(String, iced::advanced::image::Id)>) {
    let card = live_chat(app, Some("session"));
    let target = chat_runtime(app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    runtime.visible.store(true, Ordering::Relaxed);
    let images = show_images(runtime, 2);
    drop(app.update(Message::ChatUi(Action::OpenImage(
        target,
        images[0].0.clone().into(),
    ))));
    (card, target, images)
}

fn shown(app: &Cagents, target: Target) -> Option<images::ImageRef> {
    let host = ViewerHost::Pane(target);
    app.image_viewer(host)
        .and_then(|gallery| gallery.selected_image(host))
}

fn press(
    app: &mut Cagents,
    key: keyboard::Key,
    modifiers: keyboard::Modifiers,
    text: Option<&str>,
    captured: bool,
) {
    drop(app.update(Message::KeyEvent {
        event: keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat: false,
        },
        captured,
    }));
}

fn named(app: &mut Cagents, key: Named, captured: bool) {
    press(
        app,
        keyboard::Key::Named(key),
        keyboard::Modifiers::empty(),
        None,
        captured,
    );
}

#[test]
fn an_open_image_blocks_nothing_outside_its_own_transcript() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let other = draft_chat(&mut app);
    let (card, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "the viewer reuses the transcript's pixels"
    );
    assert!(!app.modal_is_open() && !app.workspace_inputs_blocked());
    assert!(!app.pane_content_inputs_blocked(card));
    assert!(app.dialog().is_none(), "nothing covers the window");
    // Its controls are the pane's, so a dialog over the pane holds them too.
    assert!(Action::ImageNext(host, true).is_from_reader());
    assert!(Action::CloseImage(host).is_from_reader());
    assert!(!Action::CloseImage(ViewerHost::Dialog).is_from_reader());

    // Another pane takes the keyboard as usual, and its keys are its own.
    drop(app.workspace.focus(other));
    assert_eq!(app.workspace.focused(), Some(other));
    let draft = chat_runtime(&app, other).composer.text();
    press(
        &mut app,
        keyboard::Key::Character("y".into()),
        keyboard::Modifiers::empty(),
        Some("y"),
        false,
    );
    assert_eq!(
        chat_runtime(&app, other).composer.text().trim_end(),
        format!("{}y", draft.trim_end())
    );
    named(&mut app, Named::ArrowRight, false);
    named(&mut app, Named::Escape, false);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "keys in another pane leave this viewer alone"
    );
}

#[test]
fn keys_go_to_the_composer_or_the_viewer_by_where_the_keyboard_is() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let at = |index: usize| Some(images::ImageRef::Viewer(host, images[index].1));

    // Typing with no text field holding the keyboard, as when the viewer
    // has it, starts the draft; nothing is swallowed.
    press(
        &mut app,
        keyboard::Key::Character("W".into()),
        keyboard::Modifiers::SHIFT,
        Some("W"),
        false,
    );
    assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "W");
    assert_eq!(shown(&app, target), at(0));

    // An arrow the composer took moves its caret, not the gallery.
    named(&mut app, Named::ArrowRight, true);
    assert_eq!(shown(&app, target), at(0));
    // One nothing took browses, wrapping, and chords are left alone.
    named(&mut app, Named::ArrowRight, false);
    assert_eq!(shown(&app, target), at(1));
    named(&mut app, Named::ArrowRight, false);
    assert_eq!(shown(&app, target), at(0));
    named(&mut app, Named::ArrowLeft, false);
    assert_eq!(shown(&app, target), at(1));
    press(
        &mut app,
        keyboard::Key::Named(Named::ArrowLeft),
        keyboard::Modifiers::CTRL,
        None,
        false,
    );
    assert_eq!(shown(&app, target), at(1));

    // Escape a control claimed, such as the composer's, or a menu's over the
    // image, keeps the viewer; the next one closes it, keeping the draft.
    named(&mut app, Named::Escape, true);
    assert_eq!(shown(&app, target), at(1));
    named(&mut app, Named::Escape, false);
    assert!(shown(&app, target).is_none());
    assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "W");
}

/// Escape in the composer closes the topmost layer first (#3435): an open
/// image goes before a running turn, which the next Escape interrupts. With
/// neither, Escape only leaves the draft.
#[test]
fn escape_in_the_composer_closes_the_image_before_interrupting() {
    for busy in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target, _) = viewing(&mut app);
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot).busy = busy;
        let composer = card_control_id(card, "chat-composer");
        let (messages, captured) = key_control(
            app.chat_view(card),
            composer.clone(),
            key_press(Named::Escape),
        );
        assert!(captured, "busy {busy}: the press goes no further");
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::CloseImage(ViewerHost::Pane(found)))] if *found == target
            ),
            "busy {busy}: {messages:?}"
        );
        for message in messages {
            let task = app.update(message);
            assert!(
                task_focuses(task, &composer).0,
                "busy {busy}: the keyboard stays in the composer"
            );
        }
        assert!(shown(&app, target).is_none(), "busy {busy}");
        // The next is one of its own, not the first pressed twice.
        chat_runtime(&app, card).composer_rests.set(None);

        let (messages, captured) =
            key_control(app.chat_view(card), composer, key_press(Named::Escape));
        if busy {
            assert!(captured);
            assert!(
                matches!(messages.as_slice(), [Message::ChatUi(Action::Interrupt(found))] if *found == target),
                "{messages:?}"
            );
        } else {
            assert!(!captured && messages.is_empty(), "{messages:?}");
        }
    }
}

/// The Escape that closed the image, pressed twice, doesn't stop the turn.
#[test]
fn an_escape_that_closed_an_image_stops_nothing_pressed_again() {
    use crate::app::tests::Keyboard;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot).busy = true;
    drop(app.workspace.resize_viewport(1600.0));
    let composer = card_control_id(card, "chat-composer");
    let mut window = Keyboard::new(&mut app);
    let asks_for_a_stop = |window: &mut Keyboard<'_>| {
        let (messages, _) = window.deliver(Named::Escape);
        messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(..))))
    };
    window.focus(&composer);
    window.press(Named::Escape);
    assert!(shown(window.app, target).is_none());
    assert_eq!(window.focused(), Some(composer));
    assert!(!asks_for_a_stop(&mut window), "it closed the image");

    chat_runtime(window.app, card).composer_rests.set(None);
    assert!(asks_for_a_stop(&mut window), "the next is one of its own");
}

#[test]
fn sending_and_new_activity_leave_the_viewer_open() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    named(&mut app, Named::ArrowRight, false);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.replace_draft(text_editor::Content::with_text(
        "What does this chart show?",
    ));
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    let runtime = chat_runtime(&app, card);
    assert!(runtime.commands.in_flight().is_some(), "the message went");
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );

    // The conversation moving on, a reply and all, doesn't close it either.
    let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
    snapshot.busy = true;
    for (id, role, text) in [
        ("sent", chat::Role::User, "What does this chart show?"),
        ("reply", chat::Role::Assistant, "Weekly totals, rising."),
    ] {
        snapshot.items.push(Arc::new(chat::Item {
            id: id.into(),
            role,
            started_at: None,
            at: None,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
        }));
    }
    super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );

    // An image in the reply is another gallery's: the shown image stays, and
    // the viewer still browses its own.
    let runtime = app.chat_runtime_mut(target).unwrap();
    let (_, arrived) = show_images(runtime, 1).pop().unwrap();
    images::sync(runtime);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );
    named(&mut app, Named::ArrowRight, false);
    assert_eq!(app.image_viewer(host).unwrap().position(), (1, 2));
    assert_ne!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, arrived))
    );
}

/// Sending from the composer hands the keyboard back to the image, so the
/// Escape that follows closes the viewer rather than interrupt the reply.
#[test]
fn sending_hands_the_keyboard_back_to_the_image() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let composer = card_control_id(card, "chat-composer");
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Why does it drop?"));
    let (messages, captured) = key_control(
        app.chat_view(card),
        composer.clone(),
        key_press(Named::Enter),
    );
    assert!(captured);
    assert!(
        matches!(
            messages.as_slice(),
            [
                Message::ChatUi(Action::Submit(sent, _)),
                Message::ChatUi(Action::FocusImage(focused)),
            ] if *sent == target && *focused == target
        ),
        "{messages:?}"
    );

    // Ctrl+End, or Cmd+End on macOS, stays in the draft instead of scrolling
    // the covered transcript.
    let mut end = key_press(Named::End);
    if let keyboard::Event::KeyPressed { modifiers, .. } = &mut end {
        *modifiers = keyboard::Modifiers::COMMAND;
    }
    let (messages, _) = key_control(app.chat_view(card), composer.clone(), end);
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::Latest(_)))),
        "{messages:?}"
    );

    // So does the Send button, which otherwise hands it to the composer.
    let task = app.handle_chat_ui(Action::SubmitControl(target, PromptMode::Send));
    assert!(
        chat_runtime(&app, card).commands.in_flight().is_some(),
        "the message went"
    );
    assert!(task_focuses(task, &viewer_focus(card)).0);
}

/// The viewer moves `steps` images forward and returns the one it shows.
fn step(app: &mut Cagents, target: Target, steps: usize) -> Option<images::ImageRef> {
    for _ in 0..steps {
        named(app, Named::ArrowRight, false);
    }
    shown(app, target)
}

/// An Open that finds a stored image's copy gone withholds it from other
/// apps in the viewer showing it, as the transcript changes around it and
/// the reader browses away and back, until a read finds it.
#[test]
fn a_stored_image_that_could_not_be_opened_stays_withheld() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("session"));
    let target = chat_runtime(&app, card).target;
    let host = ViewerHost::Pane(target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    runtime.visible.store(true, Ordering::Relaxed);
    let images = show_images_stored(runtime, 2, true);
    drop(app.update(Message::ChatUi(Action::OpenImage(
        target,
        images[0].0.clone().into(),
    ))));
    let external = |app: &Cagents| app.image_viewer(host).unwrap().external();
    let Some(External::Stored { reference, .. }) = external(&app) else {
        panic!("a stored image opens in another app");
    };
    drop(app.stored_image_kept(
        "Image 1".into(),
        reference.clone(),
        Err(images::StoredCopyFailure::Unreadable(
            images::Unreadable::missing("Image 1"),
        )),
    ));
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some(
            "Couldn't open Image 1 in another app. Its stored copy is missing or has changed. Attach the image again."
        )
    );
    assert_eq!(
        app.status
            .as_ref()
            .and_then(|notice| notice.details.as_deref()),
        None,
        "the store's words would only repeat it"
    );
    assert_eq!(external(&app), None, "Open is withheld at once");
    // The other image still opens.
    step(&mut app, target, 1);
    assert!(matches!(external(&app), Some(External::Stored { .. })));
    // A picture joining the gallery rebuilds the entries it doesn't show,
    // the unreadable one from the transcript's whole preview, which is no
    // read of its stored copy.
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime
        .cache
        .edit()
        .get_mut(&images[0].0)
        .unwrap()
        .image_whole = true;
    show_images_stored(runtime, 1, true);
    images::sync(runtime);
    assert_eq!(app.image_viewer(host).unwrap().position(), (2, 3));
    // Back on it, a read starts again, and Open waits for what it finds.
    named(&mut app, Named::ArrowLeft, false);
    assert_eq!(app.image_viewer(host).unwrap().position(), (1, 3));
    assert_eq!(external(&app), None);
    let (serial, reading) = app.image_viewer(host).unwrap().awaiting();
    assert!(
        serial != 0 && reading == images[0].0,
        "its stored copy is read again despite the whole preview"
    );
    // An open that does read it offers it again.
    drop(app.stored_image_kept(
        "Image 1".into(),
        reference.clone(),
        Ok(PathBuf::from("/fixture/copy.png")),
    ));
    assert!(matches!(
        external(&app),
        Some(External::Stored { reference: offered, .. }) if offered == reference
    ));
}

/// A reply's image usually finishes decoding after the snapshot that brought
/// it. It joins the open viewer's gallery at once, so the count and the steps
/// don't change under the reader, and shows as loading until its pixels
/// arrive, then shows them in the same place.
#[test]
fn an_image_decoded_after_its_snapshot_joins_the_viewer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let (id, _) = show_images(runtime, 1).pop().unwrap();
    let item = runtime.snapshot.items.last().unwrap().clone();
    let cached = runtime.cache.edit().get_mut(&id).unwrap();
    cached.image = None;
    cached.image_source = Some(item.clone());
    cached.image_item = Some(item.clone());
    images::sync(runtime);
    let attempt = runtime.cache[&id].image_attempt;
    let position = |app: &Cagents| app.image_viewer(host).unwrap().position();
    assert_eq!(position(&app), (1, 3), "it joins while still decoding");
    assert_eq!(
        step(&mut app, target, 2),
        None,
        "it is browsed to, and shows as loading"
    );
    assert_eq!(position(&app), (3, 3));

    let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![9, 0, 0, 255]);
    let decoded = handle.id();
    drop(app.handle_chat_ui(Action::ImageLoaded(
        target,
        item,
        attempt,
        images::Loaded::Ready(handle).into(),
    )));
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, decoded)),
        "its pixels show once decoded"
    );
    assert_eq!(position(&app), (3, 3), "in the same place");
    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, images[0].1))
    );
}

/// The viewer holds the pixels of the image it shows, even once newer items
/// page it out of the transcript, and borrows the rest from the transcript:
/// a paged-out image leaves the viewer once it moves off it, and one whose
/// pixels the transcript let go holds none in the viewer either, until it is
/// shown and read again whole.
#[test]
fn the_viewer_keeps_its_image_and_borrows_the_rest() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let (_, arrived) = show_images(runtime, 1).pop().unwrap();
    Arc::make_mut(&mut runtime.snapshot)
        .items
        .retain(|item| item.id != images[0].0);
    runtime.turns = runtime.transcript_turns(&runtime.snapshot).into();
    images::sync(runtime);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "the paged-out image stays shown"
    );
    assert_eq!(
        app.image_viewer(host).unwrap().position(),
        (1, 3),
        "in its place"
    );
    assert_eq!(
        step(&mut app, target, 2),
        Some(images::ImageRef::Viewer(host, arrived)),
        "and newer images still join after it"
    );

    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, images[1].1)),
        "the paged-out image left as the viewer moved off it"
    );
    step(&mut app, target, 1);

    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.cache.edit().get_mut(&images[1].0).unwrap().image = None;
    images::sync(runtime);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, arrived))
    );
    assert_eq!(
        step(&mut app, target, 1),
        None,
        "the image the transcript let go has no pixels in the viewer"
    );
    assert_eq!(app.image_viewer(host).unwrap().position(), (1, 2));
}

/// When a visible transcript sheds its previews, the viewer keeps the
/// picture it shows and lets the other pixels go in the same update.
#[test]
fn the_viewer_lets_go_of_the_pixels_the_transcript_sheds() {
    // Each shed, and the gallery the viewer steps through after it, with
    // the place it steps to.
    let shed: [(fn(&mut Runtime), (usize, usize)); 2] = [
        (
            |runtime| assert_eq!(images::make_room([runtime], usize::MAX), usize::MAX - 8),
            (2, 2),
        ),
        // Released caches hold no grouping either, so until the pane shows
        // again the viewer holds just the picture it shows.
        (Runtime::release_transcript_caches, (1, 1)),
    ];
    for (shed, place) in shed {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (_, target, images) = viewing(&mut app);
        let host = ViewerHost::Pane(target);
        shed(app.chat_runtime_mut(target).unwrap());
        let gallery = app.image_viewer(host).unwrap();
        assert_eq!(
            gallery.selected_image(host),
            Some(images::ImageRef::Viewer(host, images[0].1))
        );
        let stepped = step(&mut app, target, 1);
        assert_eq!(app.image_viewer(host).unwrap().position(), place);
        // The image the viewer didn't show has no pixels in it: stepping
        // to it shows none until it is read again, and stepping round a
        // gallery of one keeps the one shown.
        let expected = (place.1 == 1).then(|| images::ImageRef::Viewer(host, images[0].1));
        assert_eq!(stepped, expected);
    }
}

#[test]
fn a_hidden_pane_keeps_the_image_selection_and_reloads_its_pixels_on_reveal() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, gallery_images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, gallery_images[1].1))
    );
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(false, Ordering::Relaxed);
    images::sync(runtime);
    assert_eq!(shown(&app, target), None);
    let gallery = app.image_viewer(host).unwrap();
    assert_eq!(gallery.position(), (2, 2));
    let (resume, item) = gallery.awaiting();
    assert_eq!(item, gallery_images[1].0);

    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    images::sync(runtime);
    let read = app.handle_chat_ui(Action::ResumeImageViewer(target, resume));
    assert!(iced::runtime::task::into_stream(read).is_some());
    assert_eq!(shown(&app, target), None);
    let (serial, shown_item) = app.image_viewer(host).unwrap().awaiting();
    assert_ne!(serial, resume);
    assert_eq!(shown_item, item);

    drop(
        app.handle_chat_ui(Action::ViewerLoaded(
            host,
            resume,
            item.clone(),
            images::Loaded::Ready(iced::widget::image::Handle::from_rgba(
                1,
                1,
                vec![255, 0, 0, 255],
            ))
            .into(),
        )),
    );
    assert_eq!(shown(&app, target), None);

    let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![32, 128, 0, 255]);
    let decoded = handle.id();
    drop(app.handle_chat_ui(Action::ViewerLoaded(
        host,
        serial,
        item,
        images::Loaded::Ready(handle).into(),
    )));
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, decoded))
    );
    assert_eq!(app.image_viewer(host).unwrap().position(), (2, 2));
}

/// A whole picture the reader opened outranks the previews transcripts read
/// on their own: when memory is short, other panes' previews make room for
/// it before the viewer's own pane's.
#[test]
fn a_whole_picture_waiting_for_memory_displaces_other_panes_previews_first() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let other = live_chat(&mut app, Some("other"));
    let other_target = chat_runtime(&app, other).target;
    let runtime = app.chat_runtime_mut(other_target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let (elsewhere, _) = show_images(runtime, 1).pop().unwrap();
    let (_, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let (serial, id) = app.image_viewer(host).unwrap().awaiting();
    // One 1x1 preview's pixels.
    drop(app.update(Message::ChatUi(Action::ViewerLoaded(
        host,
        serial,
        id,
        images::Loaded::Deferred(images::Pressure::on_pixels(4)).into(),
    ))));
    assert!(
        chat_runtime(&app, other).cache[&elsewhere].image.is_none(),
        "the other pane's preview made room"
    );
    let runtime = app.chat_runtime_mut(target).unwrap();
    for (id, _) in &images {
        assert!(runtime.cache[id].image.is_some(), "{id} stays in its pane");
    }
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "the preview shows while the whole picture waits"
    );
}

/// Making that room takes the previews nobody sees first, wherever they are:
/// one on screen in another pane stays while there are others to take.
#[test]
fn a_whole_picture_takes_the_room_of_previews_out_of_view_first() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let other = live_chat(&mut app, Some("other"));
    let other_target = chat_runtime(&app, other).target;
    let runtime = app.chat_runtime_mut(other_target).unwrap();
    runtime.visible.store(true, Ordering::Relaxed);
    let elsewhere = show_images(runtime, 2);
    // The older one, which would go first by age, is the one on screen.
    runtime.scroll_memory.save_window(None, &[&elsewhere[0].0]);
    let (card, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let (serial, id) = app.image_viewer(host).unwrap().awaiting();
    // Two 1x1 previews' pixels.
    drop(app.update(Message::ChatUi(Action::ViewerLoaded(
        host,
        serial,
        id,
        images::Loaded::Deferred(images::Pressure::on_pixels(8)).into(),
    ))));
    let cache = &chat_runtime(&app, other).cache;
    assert!(cache[&elsewhere[0].0].image.is_some(), "still on screen");
    assert!(cache[&elsewhere[1].0].image.is_none());
    let cache = &chat_runtime(&app, card).cache;
    assert!(
        cache[&images[0].0].image.is_none(),
        "the viewer's own pane gives up what is out of view too"
    );
    assert!(cache[&images[1].0].image.is_some());
}

/// A whole picture whose memory never comes free, as when another viewer
/// holds it, ends in words that say so rather than in loading for good.
#[test]
fn a_whole_picture_that_never_gets_its_memory_says_so() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let deferred = |app: &mut Cagents| {
        let (serial, id) = app.image_viewer(host).unwrap().awaiting();
        drop(app.update(Message::ChatUi(Action::ViewerLoaded(
            host,
            serial,
            id,
            images::Loaded::Deferred(images::Pressure::on_pixels(4)).into(),
        ))));
        serial
    };
    let caption = |app: &Cagents| {
        super::tests::lay_out(chat_runtime(app, card), 900.0, None, &[])
            .placed_text
            .into_iter()
            .map(|(_, text)| text)
            .find(|text| text.starts_with("Chart 0 · "))
            .expect("the shown picture's caption")
    };
    let first = deferred(&mut app);
    assert_eq!(caption(&app), "Chart 0 · Loading full size…");
    let second = deferred(&mut app);
    assert_ne!(first, second, "it waited for the room previews made");
    assert_eq!(caption(&app), "Chart 0 · Loading full size…");
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.image_viewer.as_mut().unwrap().wait_no_longer();
    let last = deferred(&mut app);
    assert!(
        caption(&app).starts_with("Chart 0 · Full-size copy unavailable."),
        "{}",
        caption(&app)
    );
    assert_eq!(
        app.image_viewer(host).unwrap().awaiting().0,
        last,
        "and no read goes on"
    );
    assert!(shown(&app, target).is_some(), "the preview stays");
}

/// A picture stepped to waits for memory as long as any does, however long the
/// one before it had waited, whose late answer says nothing of it.
#[test]
fn a_picture_stepped_to_waits_for_memory_a_while_of_its_own() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let awaiting = |app: &Cagents| app.image_viewer(host).unwrap().awaiting();
    let deferred = |app: &mut Cagents, (serial, id): (u64, String)| {
        drop(app.update(Message::ChatUi(Action::ViewerLoaded(
            host,
            serial,
            id,
            images::Loaded::Deferred(images::Pressure::on_pixels(4)).into(),
        ))));
    };
    let first = awaiting(&app);
    deferred(&mut app, first);
    let left = awaiting(&app);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.image_viewer.as_mut().unwrap().wait_no_longer();

    drop(app.update(Message::ChatUi(Action::ImageNext(host, true))));
    let stepped_to = awaiting(&app);
    deferred(&mut app, left);
    assert_eq!(awaiting(&app), stepped_to);
    deferred(&mut app, stepped_to.clone());
    assert_ne!(awaiting(&app), stepped_to, "it waits");
    let captions = super::tests::lay_out(chat_runtime(&app, card), 900.0, None, &[]).placed_text;
    assert!(
        captions
            .iter()
            .any(|(_, text)| text == "Chart 1 · Loading full size…"),
        "{captions:?}"
    );
}

/// The shown image keeps its pixels through memory pressure only while it is
/// shown: stepping off it lets them go, so they don't hold the budget a
/// newer image's decode waits on.
#[test]
fn stepping_off_an_evicted_image_lets_its_pixels_go() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    // The oldest image, the one shown, is the first to go.
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(images::make_room([&mut *runtime], 1), 0);
    assert!(runtime.cache[&images[0].0].image.is_none());
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "the viewer keeps the image it shows"
    );
    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );
    assert_eq!(
        step(&mut app, target, 1),
        None,
        "the evicted image's pixels left as the viewer moved off it"
    );
    assert_eq!(app.image_viewer(host).unwrap().position(), (1, 2));
}

#[test]
fn find_closes_the_viewer_over_the_transcript_it_searches() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    assert!(app.open_chat_find().is_some());
    assert!(chat_runtime(&app, card).find.is_some());
    assert!(shown(&app, target).is_none());
}

#[test]
fn the_viewer_holds_the_transcript_area_and_keeps_the_composer_in_place() {
    let roles = ["chat-composer", "image-viewer"];
    let (mut runtime, _handle) = super::tests::furnished_runtime();
    let images = show_images(&mut runtime, 2);
    runtime.composer = text_editor::Content::with_text("What does this chart show?").into();
    for width in [360.0_f32, 900.0] {
        runtime.image_viewer = None;
        let closed = super::tests::lay_out(&runtime, width, None, &roles);
        assert!(!closed.controls.contains_key("image-viewer"));
        runtime.image_viewer = Gallery::new(&runtime, &images[0].0);
        assert!(runtime.image_viewer.is_some());
        let open = super::tests::lay_out(&runtime, width, None, &roles);
        let composer = open.controls["chat-composer"];
        assert_eq!(
            composer, closed.controls["chat-composer"],
            "the composer doesn't move as the viewer opens at {width}"
        );
        assert!(
            open.controls.contains_key("image-viewer"),
            "it holds the keyboard"
        );
        // Everything the viewer draws, from its toolbar to its hint, fits the
        // pane above the composer.
        for needle in ["1 / 2", "Fit", "Scroll to zoom"] {
            let (bounds, _) = open
                .placed_text
                .iter()
                .find(|(_, text)| text.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} drawn at {width}"));
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
                "{needle:?} fits the pane at {width}: {bounds:?}"
            );
            assert!(
                bounds.y + bounds.height <= composer.y,
                "{needle:?} stays above the composer at {width}: {bounds:?}"
            );
        }
        assert!(open.text.iter().any(|text| text == "1 / 2"));
        // Every command is an icon at any width; only the zoom reads out.
        for word in ["Copy", "Open externally", "Open in another app"] {
            assert!(
                !open.text.iter().any(|text| text == word),
                "{width}: {:?}",
                open.text
            );
        }
    }
}

/// An open context menu over the image claims the Escape that closes it,
/// which is how the app's key handler knows to leave the viewer open.
#[test]
fn the_image_menu_claims_the_escape_that_closes_it() {
    use iced::advanced::layout::Layout;
    use iced::advanced::{Shell, clipboard, mouse};
    let (mut runtime, _handle) = super::tests::furnished_runtime();
    let images = show_images(&mut runtime, 1);
    let gallery = Gallery::new(&runtime, &images[0].0).unwrap();
    let renderer = crate::app::tests::headless_renderer();
    let window = iced::Size::new(900.0, 700.0);
    let viewport = iced::Rectangle::with_size(window);
    let mut element = gallery.pane_view(runtime.target, 0.0, true);
    let (mut tree, node) = laid_out(&mut element, &renderer, window);
    let pointer = mouse::Cursor::Available(viewport.center());
    let mut send = |element: &mut Element<'_, Message>, event: iced::Event| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            pointer,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        shell.is_event_captured()
    };
    let escape = iced::Event::Keyboard(key_press(Named::Escape));
    assert!(!send(&mut element, escape.clone()), "no menu, no claim");
    send(
        &mut element,
        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
    );
    assert!(send(&mut element, escape.clone()), "the menu takes Escape");
    assert!(!send(&mut element, escape), "and is gone");
}

/// The composer keeps its arrows while an image is open above it: they move
/// its caret rather than browse.
#[test]
fn a_focused_composer_keeps_its_arrows() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let composer = card_control_id(card, "chat-composer");
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Which chart"));
    for key in [Named::ArrowLeft, Named::ArrowRight] {
        let (messages, captured) =
            key_control(app.chat_view(card), composer.clone(), key_press(key));
        assert!(captured, "{key:?} stays in the draft");
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Message::ChatUi(Action::ImageNext(..)))),
            "{messages:?}"
        );
    }
}

/// The images belong to the transcript they came from, so showing a
/// subagent's transcript instead closes the viewer over it.
#[test]
fn switching_to_a_subagent_closes_the_viewer_of_its_parent() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, _) = viewing(&mut app);
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![super::tests::native_child_fixture()];
    let child = runtime.snapshot.subagents[0].id.clone();
    drop(app.update(Message::ChatUi(Action::SelectSubagent(target, None))));
    assert!(
        shown(&app, target).is_some(),
        "the same transcript keeps it"
    );
    drop(app.update(Message::ChatUi(Action::SelectSubagent(target, Some(child)))));
    assert!(shown(&app, target).is_none());
}

/// A device's file, which no conversation shows, still opens as a dialog over
/// the window, and that dialog answers Escape itself.
#[test]
fn a_device_file_opens_as_a_dialog_that_escape_closes() {
    use iced::advanced::layout::Layout;
    use iced::advanced::{Shell, clipboard, mouse};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.chat_ui.image_dialog = Some(Gallery::file(
        "/fixture/photo.png".into(),
        None,
        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
    ));
    assert!(app.modal_is_open() && app.dialog().is_some());
    let renderer = crate::app::tests::headless_renderer();
    let window = iced::Size::new(900.0, 700.0);
    let viewport = iced::Rectangle::with_size(window);
    let mut element = app.chat_ui.image_dialog.as_ref().unwrap().dialog_view();
    let (mut tree, node) = laid_out(&mut element, &renderer, window);
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Keyboard(key_press(Named::Escape)),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &viewport,
    );
    drop(element);
    assert!(
        matches!(messages.as_slice(), [Message::EscapeDialog]),
        "{messages:?}"
    );
    drop(app.update(messages.remove(0)));
    assert!(app.chat_ui.image_dialog.is_none() && !app.modal_is_open());
}

/// With the pane's inspector closed, its toggle floats over the pane's
/// top-right corner; the viewer's toolbar ends before it, as the transcript
/// does, so Close is never under the toggle.
#[test]
fn the_toolbar_clears_the_inspector_toggle() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, _) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    // Zoomed in on a small picture, the readout is at its widest.
    drop(app.update(Message::ChatUi(Action::ImageZoom(host, true))));
    drop(app.update(Message::ChatUi(Action::ImageZoomed(host, Some(10_000)))));
    let gallery = app.image_viewer(host).unwrap();
    assert_eq!(gallery.zoom_label(), "10000%");
    let renderer = crate::app::tests::headless_renderer();
    let clearance = crate::app::pane_inspector::TOGGLE_CLEARANCE;
    // A pane as narrow as the transcript allows keeps every command too.
    for width in [360.0_f32, 640.0] {
        let mut element = gallery.pane_view(target, clearance, true);
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 600.0));
        let accessible = element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        // Close ends the toolbar's row, and the row ends where the clearance
        // begins; every command before it is in the row too.
        let row_end = node.bounds().width - clearance;
        for label in ["Previous image", "Copy image", "Zoom in", "Close image"] {
            let button = crate::app::chat_ui::test_support::button_bounds(&accessible, label)
                .unwrap_or_else(|| panic!("the toolbar names {label:?} at {width}"));
            assert!(
                button.x0 >= 0.0 && button.x1 as f32 <= row_end + 0.5,
                "{label} {button:?} reaches past {row_end} at {width}"
            );
        }
        let toolbar = node.children()[0].bounds();
        assert!(
            toolbar.x + toolbar.width <= row_end + 0.5,
            "the toolbar {toolbar:?} reaches under the toggle at {row_end} at {width}"
        );
    }
}

/// The viewer browses the gallery the reader opened, not every picture of the
/// transcript: one that arrives after more of the reply's text is another
/// gallery's, and stays out of it.
#[test]
fn a_picture_of_another_gallery_stays_out_of_the_viewer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot)
        .items
        .push(Arc::new(chat::Item {
            id: "between".into(),
            role: chat::Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Text {
                text: "And here is another view:".into(),
                thinking: false,
                phase: Default::default(),
            },
        }));
    show_images(runtime, 1);
    images::sync(runtime);
    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );
    assert_eq!(
        step(&mut app, target, 1),
        Some(images::ImageRef::Viewer(host, images[0].1)),
        "the next picture after the gallery's last is its first again"
    );
}

/// A lone picture has nothing to browse to, so its toolbar draws no "1 / 1"
/// between arrows that could never be pressed; a gallery of two counts them.
#[test]
fn a_lone_picture_draws_no_gallery_counter() {
    let drawn = |count: u8| {
        let (mut runtime, _handle) = super::tests::furnished_runtime();
        let images = show_images(&mut runtime, count);
        let gallery = Gallery::new(&runtime, &images[0].0).unwrap();
        texts(
            &mut gallery.pane_view(runtime.target, 0.0, true),
            iced::Size::new(640.0, 600.0),
        )
    };
    let lone = drawn(1);
    assert!(lone.iter().any(|text| text == "Fit"), "{lone:?}");
    assert!(!lone.iter().any(|text| text.contains(" / ")), "{lone:?}");
    let pair = drawn(2);
    assert!(pair.iter().any(|text| text == "1 / 2"), "{pair:?}");
}

/// The viewer's commands are icons named for assistive technology, and one
/// that can't act says why rather than looking broken.
#[test]
fn the_toolbar_names_its_icons_and_explains_what_it_cannot_do() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    /// Each button the viewer draws: its name, whether it is disabled and
    /// its description.
    fn buttons(gallery: &Gallery, target: Target) -> Vec<(String, bool, Option<String>)> {
        let renderer = crate::app::tests::headless_renderer();
        let mut element = gallery.pane_view(target, 0.0, true);
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(640.0, 600.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        crate::app::chat_ui::test_support::a11y_nodes(&accessible)
            .map(|node| node.node())
            .filter(|node| node.role() == Role::Button)
            .filter_map(|node| {
                Some((
                    node.label()?.to_owned(),
                    node.is_disabled(),
                    node.description().map(str::to_owned),
                ))
            })
            .collect()
    }
    let find = |buttons: &[(String, bool, Option<String>)], label: &str| {
        buttons
            .iter()
            .find(|(name, ..)| name == label)
            .cloned()
            .unwrap_or_else(|| panic!("no {label:?} button in {buttons:?}"))
    };
    let (mut runtime, _handle) = super::tests::furnished_runtime();
    let images = show_images(&mut runtime, 2);
    let gallery = Gallery::new(&runtime, &images[0].0).unwrap();
    let shown = buttons(&gallery, runtime.target);
    for label in [
        "Previous image",
        "Next image",
        "Copy image",
        "Open in another app",
        "Zoom out",
        "Fit to the viewer",
        "Zoom in",
        "Close image",
    ] {
        assert!(!find(&shown, label).1, "{label} is enabled: {shown:?}");
    }
    // A draft's attachment the app stores itself opens in another app from
    // a copy of its verified bytes.
    chat::attachment_assets::with_test_image(|stored| {
        let attachment = Gallery::attachment(
            None,
            stored.clone(),
            iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
        );
        assert!(matches!(
            attachment.external(),
            Some(External::Stored { reference, .. }) if Some(&reference) == stored.reference.as_ref()
        ));
        let (_, disabled, _) = find(&buttons(&attachment, runtime.target), "Open in another app");
        assert!(!disabled, "a stored image opens in another app");
        // One whose stored copy the viewer couldn't read couldn't be given
        // to another app either, and the control says why.
        let mut unreadable = attachment;
        let aside = stored.path.with_extension("aside");
        std::fs::rename(&stored.path, &aside).unwrap();
        unreadable.read_again_here();
        assert!(unreadable.external().is_none());
        let (_, disabled, description) =
            find(&buttons(&unreadable, runtime.target), "Open in another app");
        assert!(disabled);
        assert_eq!(
            description.as_deref(),
            Some("Its stored copy is missing or has changed")
        );
        let (_, disabled, _) = find(&buttons(&unreadable, runtime.target), "Copy image");
        assert!(disabled);
        // Once a read finds it again, it opens in another app again.
        std::fs::rename(&aside, &stored.path).unwrap();
        unreadable.read_again_here();
        let (_, disabled, _) = find(&buttons(&unreadable, runtime.target), "Open in another app");
        assert!(!disabled);
    });
    // A draft's image with no stored copy has only the draft's path, which
    // it hands to no other app, and the control says so instead of looking
    // broken.
    let fileless = Gallery::attachment(
        None,
        chat::Attachment::file("/fixture/picture.png"),
        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
    );
    assert!(fileless.external().is_none());
    let (_, disabled, description) =
        find(&buttons(&fileless, runtime.target), "Open in another app");
    assert!(disabled);
    assert_eq!(
        description.as_deref(),
        Some("This image has no file another app can open")
    );
}

/// Zoom in and out step about the center within the viewer's range, the
/// readout shows the zoom the canvas reports, and Fit, or Ctrl+0, returns to
/// the fitted picture.
#[test]
fn the_zoom_controls_step_report_and_fit() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target, _) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let view = |app: &Cagents| {
        let gallery = app.image_viewer(host).unwrap();
        (gallery.zoom_scale(), gallery.zoom_label())
    };
    assert_eq!(view(&app), (1.0, "Fit".to_owned()));
    drop(app.update(Message::ChatUi(Action::ImageZoomed(host, Some(40)))));
    assert_eq!(view(&app), (1.0, "Fit".to_owned()), "fitted says so");
    drop(app.update(Message::ChatUi(Action::ImageZoom(host, true))));
    // The canvas reports the new size as it draws it.
    drop(app.update(Message::ChatUi(Action::ImageZoomed(host, Some(50)))));
    assert_eq!(view(&app), (1.25, "50%".to_owned()));
    // Zooming out stops at the viewer's least zoom.
    for _ in 0..40 {
        drop(app.update(Message::ChatUi(Action::ImageZoom(host, false))));
    }
    assert!((view(&app).0 - 0.1).abs() < 1e-6, "{:?}", view(&app));
    // Ctrl+0, or Cmd+0 on macOS, fits the picture again, wherever the
    // keyboard is not typing.
    press(
        &mut app,
        keyboard::Key::Character("0".into()),
        keyboard::Modifiers::COMMAND,
        Some("0"),
        false,
    );
    assert_eq!(view(&app).0, 1.0);
    press(
        &mut app,
        keyboard::Key::Character("=".into()),
        keyboard::Modifiers::COMMAND,
        Some("="),
        false,
    );
    assert_eq!(view(&app).0, 1.25);
    // A plain key is the draft's, not the viewer's.
    press(
        &mut app,
        keyboard::Key::Character("-".into()),
        keyboard::Modifiers::empty(),
        Some("-"),
        false,
    );
    assert_eq!(view(&app).0, 1.25);
}

/// `element` laid out in a window and driven as the app drives one: a key
/// reaches the widgets first, and a Tab that none of them claimed moves
/// focus as COSMIC's keyboard navigation does.
struct Window<'a> {
    element: Element<'a, Message>,
    tree: iced::advanced::widget::Tree,
    node: iced::advanced::layout::Node,
    renderer: cosmic::Renderer,
    viewport: iced::Rectangle,
}

impl<'a> Window<'a> {
    fn new(mut element: Element<'a, Message>) -> Self {
        let renderer = crate::app::tests::headless_renderer();
        let size = iced::Size::new(900.0, 700.0);
        let (tree, node) = laid_out(&mut element, &renderer, size);
        Self {
            element,
            tree,
            node,
            renderer,
            viewport: iced::Rectangle::with_size(size),
        }
    }

    /// `element` laid out over the widget state a previous window left, as
    /// the next frame's view is, so focus carries over where the tree
    /// matches.
    fn with_tree(
        mut element: Element<'a, Message>,
        mut tree: iced::advanced::widget::Tree,
    ) -> Self {
        let renderer = crate::app::tests::headless_renderer();
        let size = iced::Size::new(900.0, 700.0);
        element.as_widget_mut().diff(&mut tree);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, size),
        );
        Self {
            element,
            tree,
            node,
            renderer,
            viewport: iced::Rectangle::with_size(size),
        }
    }

    /// The widget state, for the next frame's window.
    fn into_tree(self) -> iced::advanced::widget::Tree {
        self.tree
    }

    /// Tabs forward until the button named `name` holds focus.
    fn tab_to(&mut self, name: &str) {
        for _ in 0..16 {
            if self.focused_name().as_deref() == Some(name) {
                return;
            }
            self.tab(false);
        }
        panic!("Tab never reaches {name}");
    }

    fn operate(&mut self, operation: &mut dyn iced::advanced::widget::Operation) {
        self.element.as_widget_mut().operate(
            &mut self.tree,
            iced::advanced::Layout::new(&self.node),
            &self.renderer,
            operation,
        );
    }

    fn focus(&mut self, id: iced::widget::Id) {
        self.operate(&mut iced::advanced::widget::operation::focusable::focus::<()>(id));
    }

    /// What `event` published, and whether a widget claimed it.
    fn send(&mut self, event: &iced::Event) -> (Vec<Message>, bool) {
        let mut messages = Vec::new();
        let mut shell = iced::advanced::Shell::new(&mut messages);
        self.element.as_widget_mut().update(
            &mut self.tree,
            event,
            iced::advanced::Layout::new(&self.node),
            iced::mouse::Cursor::Unavailable,
            &self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &self.viewport,
        );
        let captured = shell.is_event_captured();
        (messages, captured)
    }

    /// What the viewer says has the keyboard, where the app believes
    /// otherwise, as it says before each frame.
    fn keyboard_heard(&mut self) -> Vec<Option<ViewerFocus>> {
        let frame = iced::window::Event::RedrawRequested(std::time::Instant::now());
        self.send(&iced::Event::Window(frame))
            .0
            .into_iter()
            .filter_map(|message| match message {
                Message::ChatUi(Action::ImageKeyboard(_, keyboard)) => Some(keyboard),
                _ => None,
            })
            .collect()
    }

    /// What the key `event` published, and whether a widget claimed it. Where
    /// the viewer says the keyboard is comes beside any key, so it is left
    /// out: see [`Self::keyboard_heard`].
    fn key(&mut self, event: keyboard::Event) -> (Vec<Message>, bool) {
        use iced::advanced::widget::operation::focusable;
        let (mut messages, captured) = self.send(&iced::Event::Keyboard(event.clone()));
        messages.retain(|message| !matches!(message, Message::ChatUi(Action::ImageKeyboard(..))));
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modifiers,
            ..
        } = &event
            && !captured
            && !modifiers.control()
        {
            let mut step: Box<dyn iced::advanced::widget::Operation> = if modifiers.shift() {
                Box::new(focusable::focus_previous::<()>())
            } else {
                Box::new(focusable::focus_next::<()>())
            };
            // Each counts the stops before it moves focus.
            loop {
                self.operate(&mut iced::advanced::widget::operation::black_box(
                    step.as_mut(),
                ));
                match step.finish() {
                    iced::advanced::widget::operation::Outcome::Chain(next) => step = next,
                    _ => break,
                }
            }
        }
        (messages, captured)
    }

    /// Whether `event` reaches the app unclaimed, having published nothing.
    fn passes(&mut self, event: keyboard::Event) -> bool {
        let (messages, captured) = self.key(event);
        messages.is_empty() && !captured
    }

    fn tab(&mut self, backwards: bool) {
        let tab = crate::app::tests::KeyPress::named(Named::Tab)
            .shift(backwards)
            .event();
        assert!(!self.key(tab).1, "nothing in the viewer claims Tab");
    }

    /// The control holding focus, and where it is.
    fn focused(&mut self) -> Option<(Option<iced::widget::Id>, iced::Rectangle)> {
        #[derive(Default)]
        struct Focused(Option<(Option<iced::widget::Id>, iced::Rectangle)>);
        impl iced::advanced::widget::Operation for Focused {
            fn traverse(
                &mut self,
                operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&iced::widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn iced::advanced::widget::operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0 = Some((id.cloned(), bounds));
                }
            }
        }
        let mut focused = Focused::default();
        self.operate(&mut focused);
        focused.0
    }

    /// Each enabled button's accessible name and bounds.
    fn buttons(&self) -> Vec<(String, iced::Rectangle)> {
        use iced_accessibility::accesskit::Role;
        let accessible = self.element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&self.node),
            &self.tree,
            iced::mouse::Cursor::Unavailable,
        );
        crate::app::chat_ui::test_support::a11y_nodes(&accessible)
            .map(|node| node.node())
            .filter(|node| node.role() == Role::Button && !node.is_disabled())
            .filter_map(|node| {
                let bounds = node.bounds()?;
                Some((
                    node.label()?.to_owned(),
                    iced::Rectangle::new(
                        iced::Point::new(bounds.x0 as f32, bounds.y0 as f32),
                        iced::Size::new(bounds.width() as f32, bounds.height() as f32),
                    ),
                ))
            })
            .collect()
    }

    /// The accessible name of the focused button.
    fn focused_name(&mut self) -> Option<String> {
        let (_, focused) = self.focused()?;
        let near = |a: iced::Rectangle, b: iced::Rectangle| {
            (a.x - b.x).abs() < 0.5
                && (a.y - b.y).abs() < 0.5
                && (a.width - b.width).abs() < 0.5
                && (a.height - b.height).abs() < 0.5
        };
        self.buttons()
            .into_iter()
            .find(|(_, bounds)| near(*bounds, focused))
            .map(|(name, _)| name)
    }

    /// The viewer's enabled commands, left to right, as its toolbar draws
    /// them along the row that holds Close.
    fn toolbar(&self) -> Vec<String> {
        let buttons = self.buttons();
        let close = buttons
            .iter()
            .find(|(name, _)| name == "Close image")
            .expect("the viewer draws Close")
            .1;
        let mut row: Vec<_> = buttons
            .into_iter()
            .filter(|(_, bounds)| (bounds.center_y() - close.center_y()).abs() < 1.0)
            .collect();
        row.sort_by(|a, b| a.1.x.total_cmp(&b.1.x));
        row.into_iter().map(|(name, _)| name).collect()
    }
}

/// Tab from the open viewer reaches its commands in the order they are
/// drawn, then the composer below; Shift+Tab walks back through them. A
/// focused command answers Enter and Space, and leaves the viewer's own keys
/// to the pane: the arrows browse, the zoom and copy chords act, and Escape
/// closes the viewer and gives the composer the keyboard (#7041).
#[test]
fn tab_walks_the_pane_viewer_toolbar_and_its_keys_still_route() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, images) = viewing(&mut app);
    let host = ViewerHost::Pane(target);
    let composer = card_control_id(card, "chat-composer");
    let first = shown(&app, target);
    let mut window = Window::new(app.chat_view(card));
    let toolbar = window.toolbar();
    for name in [
        "Previous image",
        "Next image",
        "Copy image",
        "Zoom out",
        "Fit to the viewer",
        "Zoom in",
        "Close image",
    ] {
        assert!(toolbar.iter().any(|drawn| drawn == name), "{toolbar:?}");
    }
    assert_eq!(toolbar[0], "Previous image", "{toolbar:?}");
    // The pane hands the viewer its keyboard as it opens.
    window.focus(viewer_focus(card));
    for name in &toolbar {
        window.tab(false);
        assert_eq!(window.focused_name().as_ref(), Some(name));
    }
    // Past Close, Tab leaves the viewer for the composer's row below it.
    let actions = card_control_id(card, "chat-actions");
    for control in [&actions, &composer] {
        window.tab(false);
        assert_eq!(
            window.focused().and_then(|(id, _)| id).as_ref(),
            Some(control)
        );
    }
    window.tab(true);
    assert_eq!(window.focused().and_then(|(id, _)| id), Some(actions));
    for name in toolbar.iter().rev() {
        window.tab(true);
        assert_eq!(window.focused_name().as_ref(), Some(name));
    }

    // Enter and Space press the focused command.
    while window.focused_name().as_deref() != Some("Zoom in") {
        window.tab(false);
    }
    for press in [
        key_press(Named::Enter),
        crate::app::dialog_ui::tests::space(),
    ] {
        let (messages, captured) = window.key(press);
        assert!(captured);
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::ImageZoom(zoomed, true))] if *zoomed == host
            ),
            "{messages:?}"
        );
    }
    // A held Space presses once, and its repeats aren't typed into the draft.
    let held = crate::app::tests::KeyPress::character(" ")
        .repeat(true)
        .event();
    let (messages, captured) = window.key(held);
    assert!(captured && messages.is_empty(), "{messages:?}");

    // The viewer's keys pass the focused command by, for the pane to answer.
    let chords = [
        key_press(Named::ArrowRight),
        crate::app::tests::KeyPress::character("=")
            .modifiers(keyboard::Modifiers::COMMAND)
            .event(),
        crate::app::tests::KeyPress::character("c")
            .modifiers(keyboard::Modifiers::COMMAND)
            .event(),
        key_press(Named::Escape),
    ];
    for chord in chords {
        assert!(window.passes(chord.clone()), "{chord:?}");
    }
    drop(window);
    named(&mut app, Named::ArrowRight, false);
    assert_eq!(
        shown(&app, target),
        Some(images::ImageRef::Viewer(host, images[1].1))
    );
    assert_ne!(shown(&app, target), first);
    press(
        &mut app,
        keyboard::Key::Character("=".into()),
        keyboard::Modifiers::COMMAND,
        Some("="),
        false,
    );
    assert_eq!(app.image_viewer(host).unwrap().zoom_scale(), 1.25);
    let escape = app.update(crate::app::tests::KeyPress::named(Named::Escape).message(false));
    assert!(shown(&app, target).is_none(), "Escape closes the viewer");
    assert!(
        task_focuses(escape, &composer).0,
        "and the composer takes the keyboard back"
    );
}

/// The viewer shows which keys act where the keyboard is (#3434): the ones on
/// the image while it or a command has the keyboard, and only Escape from the
/// composer, which keeps the others for the draft.
#[test]
fn the_viewers_hint_follows_the_keyboard() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let hints = |app: &Cagents| {
        let drawn = texts(&mut app.chat_view(card), iced::Size::new(900.0, 700.0));
        ["browse", "copy", "close"].map(|hint| drawn.iter().any(|text| text == hint))
    };
    assert_eq!(hints(&app), [false, false, true], "nothing in it has it");

    let mut window = Window::new(app.chat_view(card));
    assert!(window.keyboard_heard().is_empty(), "as the app believes");
    window.focus(viewer_focus(card));
    assert_eq!(
        window.keyboard_heard(),
        [Some(ViewerFocus::Image { ringed: true })]
    );
    let tree = window.into_tree();
    let heard = Action::ImageKeyboard(target, Some(ViewerFocus::Image { ringed: true }));
    drop(app.update(Message::ChatUi(heard)));
    assert_eq!(hints(&app), [true, true, true]);

    let mut window = Window::with_tree(app.chat_view(card), tree);
    assert!(window.keyboard_heard().is_empty(), "it is said once");
    window.tab_to("Zoom in");
    assert_eq!(window.keyboard_heard(), [Some(ViewerFocus::Command)]);
    window.focus(card_control_id(card, "chat-composer"));
    assert_eq!(window.keyboard_heard(), [None]);
    drop(window);
    let heard = Action::ImageKeyboard(target, Some(ViewerFocus::Command));
    drop(app.update(Message::ChatUi(heard)));
    assert_eq!(
        hints(&app),
        [true, true, true],
        "a command leaves it its keys"
    );
    drop(app.update(Message::ChatUi(Action::ImageKeyboard(target, None))));
    assert_eq!(hints(&app), [false, false, true]);
}

/// The image is ringed where a key brought the keyboard to it, and not where
/// the pointer did, as with any control. What brought it decides once.
#[test]
fn the_image_is_ringed_only_where_no_pointer_put_the_keyboard() {
    use iced::mouse;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let image = |ringed| Some(ViewerFocus::Image { ringed });
    let composer = || card_control_id(card, "chat-composer");
    let key = iced::Event::Keyboard(key_press(Named::Shift));
    let press = iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let motion = iced::Event::Mouse(mouse::Event::CursorMoved {
        position: iced::Point::new(9.0, 9.0),
    });
    // What the viewer says of the keyboard once it comes to the image from
    // the composer after `before`, and then again after `then`.
    let mut heard = |before: &iced::Event, then: &iced::Event| {
        drop(app.update(Message::ChatUi(Action::ImageKeyboard(target, None))));
        let view = crate::interaction::window_input(app.chat_view(card), true);
        let mut window = Window::new(view);
        window.focus(composer());
        window.send(before);
        window.focus(viewer_focus(card));
        let arrived = window.keyboard_heard();
        let tree = window.into_tree();
        for keyboard in &arrived {
            drop(app.update(Message::ChatUi(Action::ImageKeyboard(target, *keyboard))));
        }
        let view = crate::interaction::window_input(app.chat_view(card), true);
        let mut window = Window::with_tree(view, tree);
        window.send(then);
        window.focus(viewer_focus(card));
        (arrived, window.keyboard_heard())
    };
    assert_eq!(heard(&key, &motion), (vec![image(true)], vec![]));
    assert_eq!(heard(&press, &key), (vec![image(false)], vec![]));
    assert_eq!(heard(&motion, &key), (vec![image(false)], vec![]));
    assert_eq!(
        heard(&key, &press),
        (vec![image(true)], vec![image(false)]),
        "a press puts the ring away"
    );
}

/// The image stays the same node to an assistive technology from one view to
/// the next, or it would announce the focused image anew at every one.
#[test]
fn the_image_keeps_its_node_from_view_to_view() {
    use iced_accessibility::accesskit::{NodeId, Role};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, _, _) = viewing(&mut app);
    let node = |window: &Window<'_>| {
        let accessible = window.element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&window.node),
            &window.tree,
            iced::mouse::Cursor::Unavailable,
        );
        crate::app::chat_ui::test_support::a11y_nodes(&accessible)
            .find(|node| {
                node.node().role() == Role::Group
                    && node
                        .node()
                        .label()
                        .is_some_and(|name| name.starts_with("Image ") && name.contains(" of 2"))
            })
            .map(|node| NodeId::from(node.id().clone()))
            .expect("the image's node")
    };
    let window = Window::new(app.chat_view(card));
    let first = node(&window);
    let tree = window.into_tree();
    let window = Window::with_tree(app.chat_view(card), tree);
    assert_eq!(node(&window), first);
    let tree = window.into_tree();
    named(&mut app, Named::ArrowRight, false);
    let window = Window::with_tree(app.chat_view(card), tree);
    assert_eq!(node(&window), first, "showing the next image");
}

/// A dialog is all there is to use while it is open, so its hint says that
/// Escape closes it.
#[test]
fn the_dialogs_hint_says_that_escape_closes_it() {
    let gallery = Gallery::file(
        "/fixture/photo.png".into(),
        None,
        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
    );
    let drawn = texts(&mut gallery.dialog_view(), iced::Size::new(900.0, 700.0));
    for hint in ["copy", "close"] {
        assert!(drawn.iter().any(|text| text == hint), "{hint}: {drawn:?}");
    }
}

/// Nothing in the viewer moves as the keyboard comes and goes, at any width.
#[test]
fn the_viewer_keeps_its_place_as_the_keyboard_moves() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    for width in [360.0_f32, 900.0] {
        let mut placed = |keyboard| {
            drop(app.update(Message::ChatUi(Action::ImageKeyboard(target, keyboard))));
            let laid = super::tests::lay_out(chat_runtime(&app, card), width, None, &[]);
            ["1 / 2", "Scroll to zoom"].map(|needle| {
                laid.placed_text
                    .iter()
                    .find(|(_, text)| text.contains(needle))
                    .unwrap_or_else(|| panic!("{needle:?} drawn at {width}"))
                    .0
            })
        };
        let elsewhere = placed(None);
        for focus in [ViewerFocus::Image { ringed: true }, ViewerFocus::Command] {
            assert_eq!(placed(Some(focus)), elsewhere, "{focus:?} at {width}");
        }
    }
}

/// A screen reader hears which image the keyboard is on, and hears the next
/// one as the reader browses to it.
#[test]
fn the_viewer_is_named_by_the_image_it_shows() {
    use iced_accessibility::accesskit::Role;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, _, _) = viewing(&mut app);
    let named_so = |app: &Cagents, name: &str| {
        let window = Window::new(app.chat_view(card));
        let accessible = window.element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&window.node),
            &window.tree,
            iced::mouse::Cursor::Unavailable,
        );
        crate::app::chat_ui::test_support::a11y_nodes(&accessible)
            .map(|node| node.node())
            .any(|node| node.role() == Role::Group && node.label() == Some(name))
    };
    assert!(named_so(&app, "Image 1 of 2, Chart 0"));
    named(&mut app, Named::ArrowRight, false);
    assert!(named_so(&app, "Image 2 of 2, Chart 1"));
}

/// Closing an image with a key returns the keyboard to what a key opened it
/// from, such as its thumbnail (#3434): from the image or one of its
/// commands. From the composer the keyboard stays there, and after the pointer
/// it goes there, as it does once what opened the image is gone.
#[test]
fn a_key_closes_the_image_back_to_what_a_key_opened_it_from() {
    let opener = iced::widget::Id::new("the thumbnail");
    // Opens an image from `opener` with a key and closes it with the keyboard
    // where the viewer last said, after `then`.
    let closed = |keyboard, then: Option<iced::Event>| {
        let mut window = Window::new(crate::interaction::window_input(
            widget::button::custom(iced::widget::Space::new())
                .id(opener.clone())
                .on_press(Message::ChatUi(Action::Tick)),
            true,
        ));
        window.focus(opener.clone());
        assert!(window.key(key_press(Named::Enter)).1, "the button takes it");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target, _) = viewing(&mut app);
        drop(app.update(Message::ChatUi(Action::ImageKeyboard(target, keyboard))));
        if let Some(event) = then {
            window.send(&event);
        }
        let task = app.update(Message::ChatUi(Action::CloseImage(ViewerHost::Pane(
            target,
        ))));
        assert!(shown(&app, target).is_none());
        (task, card_control_id(card, "chat-composer"))
    };
    let escape = || Some(iced::Event::Keyboard(key_press(Named::Escape)));
    for focus in [ViewerFocus::Image { ringed: true }, ViewerFocus::Command] {
        let (task, _) = closed(Some(focus), escape());
        assert!(task_focuses(task, &opener).0, "{focus:?}");
    }
    let (task, composer) = closed(Some(ViewerFocus::Image { ringed: true }), escape());
    assert!(task_focuses(task, &composer).0, "the opener is gone");
    let (task, composer) = closed(None, escape());
    assert!(task_focuses(task, &composer).0, "closed from the composer");
    let click = iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left));
    let (task, composer) = closed(Some(ViewerFocus::Image { ringed: true }), Some(click));
    assert!(task_focuses(task, &composer).0, "closed with the pointer");
}

/// Space typed while the viewer holds the pane's keyboard presses nothing:
/// it goes on to the composer, as any typing there does.
#[test]
fn space_on_the_viewer_itself_is_left_for_typing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, _, _) = viewing(&mut app);
    let mut window = Window::new(app.chat_view(card));
    window.focus(viewer_focus(card));
    let (messages, _) = window.key(crate::app::dialog_ui::tests::space());
    assert!(
        !messages.is_empty()
            && messages
                .iter()
                .all(|message| matches!(message, Message::ChatUi(Action::Composer(..)))),
        "the composer takes it: {messages:?}"
    );
}

/// The device file's viewer dialog keeps Tab among its own commands, in the
/// order they are drawn, and a focused one answers Space.
#[test]
fn tab_walks_the_dialog_viewer_toolbar() {
    let gallery = Gallery::file(
        "/fixture/photo.png".into(),
        None,
        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
    );
    let mut window = Window::new(gallery.dialog_view());
    let toolbar = window.toolbar();
    for name in ["Copy image", "Zoom in", "Close image"] {
        assert!(toolbar.iter().any(|drawn| drawn == name), "{toolbar:?}");
    }
    // The modal dialog is all COSMIC's Tab traverses, so it wraps within it.
    for name in toolbar.iter().chain(toolbar.first()) {
        window.tab(false);
        assert_eq!(window.focused_name().as_ref(), Some(name));
    }
    window.tab(true);
    assert_eq!(window.focused_name().as_ref(), toolbar.last());
    while window.focused_name().as_deref() != Some("Zoom in") {
        window.tab(true);
    }
    let (messages, captured) = window.key(crate::app::dialog_ui::tests::space());
    assert!(captured);
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::ImageZoom(ViewerHost::Dialog, true))]
        ),
        "{messages:?}"
    );
    assert!(
        window.passes(key_press(Named::ArrowRight)),
        "the arrows stay the viewer's"
    );
}

/// The viewer of a reply's lone picture, before any other joins it.
fn viewing_one(app: &mut Cagents) -> (CardId, Target) {
    let card = live_chat(app, Some("session"));
    let target = chat_runtime(app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    runtime.visible.store(true, Ordering::Relaxed);
    let (id, _) = show_images(runtime, 1).pop().unwrap();
    drop(app.update(Message::ChatUi(Action::OpenImage(target, id.into()))));
    (card, target)
}

/// A picture joining the gallery while a command holds focus adds the
/// browsing arrows without taking that focus, so Tab carries on from it.
#[test]
fn a_focused_command_keeps_focus_as_the_gallery_grows() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target) = viewing_one(&mut app);
    let host = ViewerHost::Pane(target);
    let mut window = Window::new(app.chat_view(card));
    assert!(!window.toolbar().iter().any(|name| name == "Next image"));
    window.focus(viewer_focus(card));
    window.tab_to("Zoom in");
    let tree = window.into_tree();

    let runtime = app.chat_runtime_mut(target).unwrap();
    show_images(runtime, 1);
    images::sync(runtime);
    assert_eq!(app.image_viewer(host).unwrap().position(), (1, 2));
    let mut window = Window::with_tree(app.chat_view(card), tree);
    assert!(window.toolbar().iter().any(|name| name == "Next image"));
    assert_eq!(window.focused_name().as_deref(), Some("Zoom in"));
    window.tab(false);
    assert_eq!(window.focused_name().as_deref(), Some("Close image"));
}

/// A focused command that can no longer act, such as Zoom in at its limit,
/// takes the Space pressed on it without acting or typing it into the draft.
#[test]
fn space_on_a_focused_command_that_cannot_act_does_nothing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, _) = viewing_one(&mut app);
    let mut window = Window::new(app.chat_view(card));
    window.focus(viewer_focus(card));
    window.tab_to("Zoom in");
    let mut tree = window.into_tree();
    let mut at_limit = false;
    for _ in 0..64 {
        let mut window = Window::with_tree(app.chat_view(card), tree);
        if !window.toolbar().iter().any(|name| name == "Zoom in") {
            assert!(
                window.focused().is_some(),
                "Zoom in keeps focus at its limit"
            );
            let (messages, captured) = window.key(crate::app::dialog_ui::tests::space());
            assert!(captured && messages.is_empty(), "{messages:?}");
            at_limit = true;
            break;
        }
        assert_eq!(window.focused_name().as_deref(), Some("Zoom in"));
        let (messages, _) = window.key(key_press(Named::Enter));
        tree = window.into_tree();
        for message in messages {
            drop(app.update(message));
        }
    }
    assert!(at_limit, "Enter zooms in up to the limit");
}

/// Enter held on Close closes the viewer once, and the repeats that follow
/// reach the composer it hands the keyboard to without sending the draft
/// there (#7283). The composer's own next Enter still sends.
#[test]
fn enter_held_on_close_leaves_the_draft_unsent() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.chat_enter_sends = true;
    let (card, target) = viewing_one(&mut app);
    app.chat_runtime_mut(target).unwrap().composer =
        text_editor::Content::with_text("Ship it").into();
    let enter =
        || crate::app::tests::KeyPress::named(Named::Enter).code(keyboard::key::Code::Enter);
    let release = keyboard::Event::KeyReleased {
        key: keyboard::Key::Named(Named::Enter),
        modified_key: keyboard::Key::Named(Named::Enter),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
    };
    let sends = |messages: &[Message]| {
        messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::Submit(..))))
    };

    let mut window = Window::new(app.chat_view(card));
    window.focus(viewer_focus(card));
    window.tab_to("Close image");
    let (messages, captured) = window.key(enter().event());
    assert!(captured && !sends(&messages), "{messages:?}");
    let tree = window.into_tree();
    for message in messages {
        drop(app.update(message));
    }
    assert!(app.image_viewer(ViewerHost::Pane(target)).is_none());

    // Closing gives the composer the keyboard while Enter is still down.
    let mut window = Window::with_tree(app.chat_view(card), tree);
    window.focus(card_control_id(card, "chat-composer"));
    for _ in 0..3 {
        let (messages, _) = window.key(enter().repeat(true).event());
        assert!(messages.is_empty(), "{messages:?}");
    }
    assert_eq!(chat_runtime(&app, card).composer.text(), "Ship it");
    window.key(release);
    // Pressed twice it would do nothing: this one comes later.
    chat_runtime(&app, card).composer_rests.set(None);
    let (messages, _) = window.key(enter().event());
    assert!(
        sends(&messages),
        "the composer's own Enter sends: {messages:?}"
    );
}

/// A key that closes an image, pressed twice, sends no draft from the message
/// box the keyboard goes to. After a click the next key is one of its own.
#[test]
fn a_key_that_closes_an_image_twice_sends_no_draft() {
    use crate::app::tests::Keyboard;
    for clicked in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.chat_enter_sends = true;
        let (card, target) = viewing_one(&mut app);
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Half a message"));
        let composer = card_control_id(card, "chat-composer");
        let mut window = Keyboard::new(&mut app);
        if clicked {
            window.click(&composer);
        }
        window.focus(&viewer_focus(card));
        // As the viewer says before the next frame.
        window.update(Message::ChatUi(Action::ImageKeyboard(
            target,
            Some(ViewerFocus::Command),
        )));
        if clicked {
            window.update(Message::ChatUi(Action::CloseImage(ViewerHost::Pane(
                target,
            ))));
        } else {
            let next = || iced::widget::operation::focus_next().map(cosmic::Action::App);
            let (messages, heard) = (0..16)
                .find_map(|_| {
                    window.run(next());
                    let (messages, heard) = window.deliver(Named::Enter);
                    let closes = |message: &Message| {
                        matches!(message, Message::ChatUi(Action::CloseImage(..)))
                    };
                    messages.iter().any(closes).then_some((messages, heard))
                })
                .expect("Tab reaches Close");
            for message in messages.into_iter().chain([heard]) {
                window.update(message);
            }
        }
        assert!(window.app.image_viewer(ViewerHost::Pane(target)).is_none());
        assert_eq!(window.focused(), Some(composer));
        let rests = chat_runtime(window.app, card).composer_keys_rest();
        assert_eq!(rests, !clicked);
        if clicked {
            continue;
        }

        window.press(Named::Enter);
        let runtime = chat_runtime(window.app, card);
        assert_eq!(runtime.composer.text().trim_end(), "Half a message");
        assert!(runtime.queued.is_none());
    }
}

/// A held Tab that reaches the composer moves on past it, as through any
/// other control: only the keys the composer would act on are held back.
#[test]
fn a_held_tab_moves_on_past_the_composer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("session"));
    let composer = card_control_id(card, "chat-composer");
    let mut window = Window::new(app.chat_view(card));
    window.focus(composer.clone());
    let tab = crate::app::tests::KeyPress::named(Named::Tab)
        .code(keyboard::key::Code::Tab)
        .repeat(true)
        .event();
    let (messages, captured) = window.key(tab);
    assert!(!captured && messages.is_empty(), "{messages:?}");
    assert_ne!(window.focused().and_then(|(id, _)| id), Some(composer));
}

/// A device image opened from a link, with no Files list behind it, closes
/// back to the pane that holds the keyboard (#7284).
#[test]
fn closing_a_linked_device_image_returns_to_the_pane() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("session"));
    assert!(app.card_holds_keyboard(card));
    app.chat_ui.image_dialog = Some(Gallery::file(
        "/fixture/photo.png".into(),
        None,
        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]),
    ));
    let task = app.update(Message::ChatUi(Action::CloseImage(ViewerHost::Dialog)));
    assert!(app.chat_ui.image_dialog.is_none());
    let pane = app.card_keyboard_focus(card);
    let control = widget::text_input("", "").id(pane.clone());
    assert_eq!(
        crate::app::tests::focused_element(control.into(), task),
        Some(pane)
    );
}

/// A request can wait under an open image. Its Escape is the image's while
/// that is open: the next one after it does nothing either, and only then
/// does one refuse.
#[test]
fn escape_on_a_request_closes_the_image_over_it_first() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target, _) = viewing(&mut app);
    let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
    snapshot.generation += 1;
    snapshot.requests = vec![chat::Request {
        kind: chat::RequestKind::Approval,
        id: "ask".into(),
        title: "Run the command?".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: ["allow", "decline"]
            .map(|id| chat::Choice {
                id: id.into(),
                label: id.into(),
                description: String::new(),
            })
            .to_vec(),
        subject: Some(Box::new(chat::Subject {
            heading: "Codex wants to run a command".into(),
            literal: "make".into(),
            allows: Some("allow".into()),
            refuses: Some("decline".into()),
            ..chat::Subject::default()
        })),
    }];
    super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
    assert!(shown(&app, target).is_some());
    let serial = chat_runtime(&app, card)
        .request_cards
        .get("ask")
        .unwrap()
        .serial;
    let escape = |app: &mut Cagents| {
        let (messages, captured) = key_control(
            crate::interaction::notes_input(app.chat_view(card)),
            card_answer_id(target, serial, "decline"),
            key_press(Named::Escape),
        );
        assert!(captured);
        for message in messages {
            drop(app.update(message));
        }
    };
    escape(&mut app);
    assert!(shown(&app, target).is_none());
    escape(&mut app);
    assert!(chat_runtime(&app, card).commands.is_idle());

    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.composer_rests.set(None);
    runtime.request_cards.settle(Duration::ZERO);
    escape(&mut app);
    assert!(!chat_runtime(&app, card).commands.is_idle());
}
