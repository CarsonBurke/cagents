use super::*;
use crate::app::chat_ui::test_support::{operated, texts};
use iced::advanced::{
    Layout, Shell, clipboard, layout, mouse,
    widget::{Operation, Tree, operation::Focusable},
};
use iced::{Event, Rectangle, Size};

fn image(id: &str, number: u64) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: ItemContent::Image {
            path: "/private/transcript/image-internal-digest.png".into(),
            description: format!("Image {number}"),
            reference: Some(chat::ImageReference {
                id: uuid::Uuid::new_v4(),
                number,
                device: uuid::Uuid::new_v4(),
                name: "Pasted image".into(),
                sha256: "a".repeat(64),
                extension: "png".into(),
            }),
        },
        started_at: None,
        at: None,
    }
}

fn ready(cached: &mut CachedItem) {
    ready_sized(cached, 640, 480);
}

fn ready_sized(cached: &mut CachedItem, width: u32, height: u32) {
    cached.image = Some(iced::widget::image::Handle::from_rgba(
        width,
        height,
        [12, 34, 56, 255].repeat((width * height) as usize),
    ));
    cached.image_source = None;
    cached.image_unavailable = false;
    cached.image_error = None;
}

/// What a click on each preview of a laid out prompt found.
struct Clicked {
    texts: Vec<String>,
    /// Plain text widgets, such as a preview's caption, where they are drawn.
    labels: Vec<(String, Rectangle)>,
    previews: Vec<Rectangle>,
    messages: Vec<Message>,
    /// The whole prompt's laid out size.
    size: Size,
}

/// Lay out the actual prompt widget, inspect its displayed text and
/// click its actual image button using its rendered focusable bounds. The
/// pinned Iced hover wrapper forwards operations/input, but not accessibility.
fn click_prompt(renderer: &cosmic::Renderer, runtime: &Runtime, item: &chat::Item) -> Clicked {
    #[derive(Default)]
    struct Prompt {
        texts: Vec<String>,
        labels: Vec<(String, Rectangle)>,
        controls: Vec<Rectangle>,
    }
    impl Operation for Prompt {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            self.texts.push(text.to_owned());
            self.labels.push((text.to_owned(), bounds));
        }
        fn custom(&mut self, _: Option<&widget::Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                self.texts.push(prose.plain.to_string());
            }
        }
        fn focusable(&mut self, _: Option<&widget::Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            self.controls.push(bounds);
        }
    }
    let item = runtime
        .active_item(&item.id)
        .expect("prompt fixture renders the actual active transcript source");
    let mut element = runtime.prompt_view(item);
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(600.0, 600.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let prompt = operated(&mut element, &mut tree, &node, renderer, Prompt::default());
    // The preview button hugs its rendered image. The message-copy footer is
    // a compact icon button, smaller than any fixture image.
    let previews: Vec<_> = prompt
        .controls
        .iter()
        .filter(|bounds| bounds.width > 48.0 && bounds.height > 48.0)
        .copied()
        .collect();
    let mut messages = Vec::new();
    for bounds in &previews {
        let point = bounds.center();
        for event in [
            mouse::Event::CursorMoved { position: point },
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(point),
                renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
    }
    let actions: Vec<_> = messages
        .iter()
        .map(|message| match message {
            Message::ChatUi(Action::OpenImage(target, id)) => {
                format!("OpenImage({target:?}, {})", id.id)
            }
            Message::ChatUi(Action::LoadImage(target, id)) => {
                format!("LoadImage({target:?}, {})", id.id)
            }
            message => format!("{message:?}"),
        })
        .collect();
    eprintln!(
        "rendered prompt {:?}: controls={:?}, preview bounds={previews:?}, actions={actions:?}",
        item.id, prompt.controls
    );
    Clicked {
        texts: prompt.texts,
        labels: prompt.labels,
        previews,
        messages,
        size: node.size(),
    }
}

#[test]
fn restored_user_image_opens_viewer_from_its_rendered_preview() {
    let item = image("restored-user-image", 17);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    ready(runtime.cache.get_mut(&item.id).unwrap());
    let renderer = crate::app::tests::headless_renderer();
    let Clicked {
        texts, messages, ..
    } = click_prompt(&renderer, &runtime, &item);
    // The picture is the control; it names itself in its tooltip rather
    // than in a caption repeated under every image.
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("Image 17") || text.contains("Click to enlarge")),
        "{texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("image-internal-digest"))
    );
    assert!(matches!(messages.as_slice(),
        [Message::ChatUi(Action::OpenImage(target, id))]
            if *target == runtime.target && id.id == item.id));
    let Message::ChatUi(open) = messages.into_iter().next().unwrap() else {
        unreachable!()
    };
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(open));
    let gallery = app
        .image_viewer(images::ViewerHost::Pane(target))
        .expect("clicked user image opens viewer");
    assert!(
        gallery.url().is_none(),
        "a managed hint is never an external-open target"
    );
}

#[test]
fn unavailable_user_image_preserves_its_error_without_a_viewer_action() {
    let mut item = image("wrong-device-image", 23);
    let ItemContent::Image {
        path,
        description,
        reference,
    } = &mut item.content
    else {
        unreachable!()
    };
    path.clear();
    *description =
        "Image 23 is unavailable on this device: its owned image receipt could not be verified."
            .into();
    *reference = None;
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let cached = runtime.cache.get_mut(&item.id).unwrap();
    cached.image = None;
    cached.image_source = None;
    cached.image_unavailable = true;
    cached.image_error = Some("The attachment does not provide an image file path.".into());
    let renderer = crate::app::tests::headless_renderer();
    let Clicked {
        texts, messages, ..
    } = click_prompt(&renderer, &runtime, &item);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("owned image receipt could not be verified"))
    );
    assert!(!messages.iter().any(|message| matches!(
        message,
        Message::ChatUi(Action::OpenImage(..) | Action::LoadImage(..))
    )));
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("does not provide an image file path"))
    );
    assert!(!texts.iter().any(|text| text == "Load preview"));
}

#[test]
fn claude_document_placeholder_keeps_its_title_without_image_actions() {
    // Claude's document decoder represents non-pixel attachments with this
    // exact shape. A generic failed image read must not replace their title.
    let item = chat::Item {
        id: "recorded-claude-document".into(),
        role: chat::Role::User,
        content: ItemContent::Image {
            path: String::new(),
            description: "Claude document: release-notes.pdf".into(),
            reference: None,
        },
        started_at: None,
        at: None,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let cached = runtime.cache.get_mut(&item.id).unwrap();
    cached.image = None;
    cached.image_source = None;
    cached.image_unavailable = true;
    cached.image_error = Some("The attachment does not provide an image file path.".into());
    let renderer = crate::app::tests::headless_renderer();
    let Clicked {
        texts, messages, ..
    } = click_prompt(&renderer, &runtime, &item);
    assert!(
        texts
            .iter()
            .any(|text| text == "Claude document: release-notes.pdf")
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("does not provide an image file path"))
    );
    assert!(!texts.iter().any(|text| text == "Load preview"));
    assert!(!messages.iter().any(|message| matches!(
        message,
        Message::ChatUi(Action::OpenImage(..) | Action::LoadImage(..))
    )));
}

#[test]
fn selected_child_user_image_uses_its_own_preview_despite_parent_id_collision() {
    let parent = image("same-image-id", 31);
    let child = image(&parent.id, 47);
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&parent));
    let cached = runtime.cache.get_mut(&parent.id).unwrap();
    cached.image = None;
    cached.image_source = None;
    cached.image_unavailable = true;
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents.push(chat::Subagent {
        id: "native-child".into(),
        kind: "Scout".into(),
        description: "Image fixture".into(),
        status: chat::ToolStatus::Succeeded,
        model: None,
        waiting: false,
        detail: String::new(),
        background: false,
        items: vec![Arc::new(child.clone())],
    });
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    let renderer = crate::app::tests::headless_renderer();
    let runtime = app.chat_runtime_mut(target).unwrap();
    ready(runtime.child_cache.get_mut(&child.id).unwrap());
    let Clicked {
        texts, messages, ..
    } = click_prompt(&renderer, runtime, &child);
    assert!(
        !texts.iter().any(|text| text.contains("Click to enlarge")),
        "{texts:?}"
    );
    assert!(matches!(messages.as_slice(),
        [Message::ChatUi(Action::OpenImage(found, id))] if *found == target && id.id == child.id));
    let Message::ChatUi(open) = messages.into_iter().next().unwrap() else {
        unreachable!()
    };
    drop(app.handle_chat_ui(open));
    let host = images::ViewerHost::Pane(target);
    assert!(app.image_viewer(host).is_some());
    drop(app.handle_chat_ui(Action::CloseImage(host)));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let Clicked { messages, .. } = click_prompt(&renderer, runtime, &parent);
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::OpenImage(..)))),
        "child pixels never make the parent clickable"
    );
}

#[test]
fn uncached_managed_user_image_keeps_its_stable_label() {
    let item = image("uncached-user-image", 59);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.cache.remove(&item.id);
    let renderer = crate::app::tests::headless_renderer();
    let Clicked {
        texts, messages, ..
    } = click_prompt(&renderer, &runtime, &item);
    assert!(texts.iter().any(|text| text == "Image 59"));
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("image-internal-digest"))
    );
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::OpenImage(..))))
    );
}

#[test]
fn a_wide_short_attachment_hugs_its_picture_with_no_caption_beneath() {
    let item = image("wide-user-image", 5);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    ready_sized(runtime.cache.get_mut(&item.id).unwrap(), 2400, 300);
    let renderer = crate::app::tests::headless_renderer();
    let Clicked {
        labels,
        previews,
        messages,
        ..
    } = click_prompt(&renderer, &runtime, &item);
    let [button] = previews.as_slice() else {
        panic!("one preview button: {previews:?}");
    };
    // The button rings the picture with its hover and focus highlight.
    let inset = f32::from(images::tiles::INSET);
    let preview = &button.shrink(inset);
    // The prompt draws within 600 px, less its own padding: the picture
    // fills that width at its own ratio, with no letterbox bands around it.
    assert!(
        preview.width <= 600.0 && preview.width > 400.0,
        "{preview:?}"
    );
    assert!(
        (preview.width / preview.height - 8.0).abs() < 0.05,
        "the button is the picture's own shape: {preview:?}"
    );
    assert!(
        !labels.iter().any(|(text, _)| text.contains("Image 5")),
        "the picture alone, with no caption: {labels:?}"
    );
    assert!(matches!(messages.as_slice(),
        [Message::ChatUi(Action::OpenImage(target, id))]
            if *target == runtime.target && id.id == item.id));
}

#[test]
fn a_tall_attachment_keeps_to_the_height_cap_at_its_own_ratio() {
    let item = image("tall-user-image", 6);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    ready_sized(runtime.cache.get_mut(&item.id).unwrap(), 400, 2000);
    let renderer = crate::app::tests::headless_renderer();
    let Clicked { previews, .. } = click_prompt(&renderer, &runtime, &item);
    let [button] = previews.as_slice() else {
        panic!("one preview button: {previews:?}");
    };
    // The picture, within the ring its focus and hover draw.
    let preview = &button.shrink(f32::from(images::tiles::INSET));
    assert!(
        (preview.height - images::preview::MAX_HEIGHT).abs() < 0.5
            && (preview.width - 72.0).abs() < 0.5,
        "{preview:?}"
    );
}

#[test]
fn an_attachment_read_again_keeps_its_room_until_its_pixels_return() {
    let item = image("returning-user-image", 7);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.visible.store(true, Ordering::Relaxed);
    images::sync(&mut runtime);
    let source = runtime.cache[&item.id]
        .image_source
        .clone()
        .expect("a visible recent attachment is read");
    let attempt = runtime.cache[&item.id].image_attempt;
    images::complete(
        &mut runtime,
        &source,
        attempt,
        images::Loaded::Ready(iced::widget::image::Handle::from_rgba(
            1200,
            300,
            [12, 34, 56, 255].repeat(1200 * 300),
        )),
    );
    let renderer = crate::app::tests::headless_renderer();
    let shown = click_prompt(&renderer, &runtime, &item).size;

    // Leaving the conversation releases the pixels; returning reads them again.
    runtime.visible.store(false, Ordering::Relaxed);
    images::sync(&mut runtime);
    runtime.visible.store(true, Ordering::Relaxed);
    images::sync(&mut runtime);
    let cached = &runtime.cache[&item.id];
    assert!(cached.image.is_none() && cached.image_source.is_some());
    let loading = click_prompt(&renderer, &runtime, &item);
    assert!(
        loading
            .texts
            .iter()
            .any(|text| text == "Image 7 · Loading preview…"),
        "{:?}",
        loading.texts
    );
    assert_eq!(
        loading.size, shown,
        "the prompt keeps the size the returning picture gives it"
    );
}

/// An image attachment is named by the `[Image N]` reference its message
/// holds and, beside that, where it came from, on the chip itself rather
/// than over the picture or in a tooltip; a queued message and the queue
/// use the same name, never the stored copy's file name.
#[test]
fn an_image_attachment_is_named_by_its_reference_and_its_source() {
    let reference = |name: &str| chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 243,
        device: uuid::Uuid::new_v4(),
        name: name.into(),
        sha256: "a".repeat(64),
        extension: "png".into(),
    };
    let pasted = Attachment {
        path: "/private/assets/3f9c-internal-digest.png".into(),
        reference: Some(reference("Pasted image")),
    };
    assert_eq!(attachment_title(&pasted), "Image 243");
    assert_eq!(attachment_source(&pasted), Some("Pasted image"));
    let attached = Attachment {
        reference: Some(reference("layout sketch.png")),
        ..pasted.clone()
    };
    assert_eq!(attachment_source(&attached), Some("layout sketch.png"));
    let file = Attachment::file("/work/notes.txt");
    assert_eq!(attachment_title(&file), "notes.txt");
    assert_eq!(attachment_source(&file), None);

    let attachments = [pasted, file];
    let mut row = queue_row(QueueTiming::NextTurn, "".into(), &attachments, Vec::new());
    assert_eq!(
        texts(&mut row, Size::new(600.0, 200.0)),
        ["Image 243, notes.txt"]
    );
}

/// Press the control drawn with `text` in the actual prompt widget.
fn press_text(
    renderer: &cosmic::Renderer,
    runtime: &Runtime,
    item: &chat::Item,
    text: &str,
) -> Vec<Message> {
    let Clicked { labels, .. } = click_prompt(renderer, runtime, item);
    let point = labels
        .iter()
        .find(|(label, _)| label == text)
        .unwrap_or_else(|| panic!("no {text:?} among {labels:?}"))
        .1
        .center();
    let item = runtime.active_item(&item.id).unwrap();
    let mut element = runtime.prompt_view(item);
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(600.0, 600.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut messages = Vec::new();
    for event in [
        mouse::Event::CursorMoved { position: point },
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    messages
}

/// A stored picture whose bytes were read but couldn't be drawn here opens
/// in another app from its preview; one whose stored copy couldn't be read
/// offers nothing another app could be given.
#[test]
fn an_undrawable_stored_image_opens_in_another_app_but_an_unreadable_one_does_not() {
    let item = image("undrawable-image", 29);
    let ItemContent::Image {
        reference: Some(reference),
        ..
    } = item.content.clone()
    else {
        unreachable!()
    };
    let digest = reference.sha256.clone();
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let cached = runtime.cache.get_mut(&item.id).unwrap();
    cached.image = None;
    cached.image_source = None;
    cached.image_unavailable = true;
    cached.image_error = Some(
        "Can't preview Image 29. It's unsupported, damaged, or larger than the 16 MiB preview limit."
            .into(),
    );
    let renderer = crate::app::tests::headless_renderer();
    let messages = press_text(&renderer, &runtime, &item, "Open in another app");
    assert!(
        matches!(messages.as_slice(),
            [Message::ChatUi(Action::OpenImageExternally(target, row))]
                if *target == runtime.target && row.id == item.id),
        "{messages:?}"
    );

    // Its stored copy couldn't be read: nothing to hand another app.
    let cached = runtime.cache.get_mut(&item.id).unwrap();
    cached.image_unreadable = true;
    cached.image_error = Some("Can't show Image 29. Its stored copy is missing.".into());
    let Clicked { texts, .. } = click_prompt(&renderer, &runtime, &item);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("stored copy is missing"))
    );
    assert!(!texts.iter().any(|text| text == "Open in another app"));

    // Pressed, it reads the stored copy for another app.
    runtime.cache.get_mut(&item.id).unwrap().image_unreadable = false;
    let Message::ChatUi(open) = messages.into_iter().next().unwrap() else {
        unreachable!()
    };
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(open));
    assert!(app.stored_image_opens.contains_key(&digest));

    // The copy turned out to be gone: the preview stops offering it and
    // says why.
    let images::Viewed::Unreadable(missing) = images::missing_for_test(&reference) else {
        unreachable!()
    };
    drop(app.stored_image_kept(
        "Image 29".into(),
        reference,
        Err(images::StoredCopyFailure::Unreadable(missing)),
    ));
    let CardRuntime::Chat(runtime) = &app.cards[&target.card] else {
        unreachable!()
    };
    let cached = &runtime.cache[&item.id];
    assert!(cached.image_unreadable);
    assert!(!images::openable(&item, cached));
}

/// A preview whose stored copy couldn't be read says so and offers no other
/// app, until the picture is read again.
#[test]
fn a_preview_whose_stored_copy_was_unreadable_offers_no_other_app_until_read_again() {
    let item = image("unreadable-image", 37);
    let ItemContent::Image {
        reference: Some(reference),
        ..
    } = &item.content
    else {
        unreachable!()
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.visible.store(true, Ordering::Relaxed);
    images::sync(&mut runtime);
    let source = runtime.cache[&item.id]
        .image_source
        .clone()
        .expect("a visible recent attachment is read");
    let attempt = runtime.cache[&item.id].image_attempt;
    images::complete(
        &mut runtime,
        &source,
        attempt,
        images::missing_for_test(reference),
    );
    let cached = &runtime.cache[&item.id];
    assert!(cached.image_unavailable && cached.image_unreadable);
    assert!(
        cached
            .image_error
            .as_deref()
            .is_some_and(|error| error.contains("stored copy is missing"))
    );
    assert!(!images::openable(&item, cached));
    images::request(&mut runtime, &item.id);
    assert!(!runtime.cache[&item.id].image_unreadable);
}
