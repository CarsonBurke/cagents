use super::figure_tests::back_on_the_primary;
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
            steered: false,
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
    // The preview button hugs its rendered image. The message-copy footer is
    // a compact icon button, smaller than any fixture image.
    click_prompt_controls(renderer, runtime, item, |bounds| {
        bounds.width > 48.0 && bounds.height > 48.0
    })
}

/// [`click_prompt`] for the controls `clicked` picks out by their bounds.
fn click_prompt_controls(
    renderer: &cosmic::Renderer,
    runtime: &Runtime,
    item: &chat::Item,
    clicked: impl Fn(&Rectangle) -> bool,
) -> Clicked {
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
    let previews: Vec<_> = prompt
        .controls
        .iter()
        .filter(|bounds| clicked(bounds))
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
    ready(runtime.cache.edit().get_mut(&item.id).unwrap());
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
        ..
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
    let cached = runtime.cache.edit().get_mut(&item.id).unwrap();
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
            steered: false,
        },
        started_at: None,
        at: None,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let cached = runtime.cache.edit().get_mut(&item.id).unwrap();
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

/// A file the provider was handed by its path, such as a spreadsheet, is
/// that file in the transcript: its name and type, with nothing to preview
/// and no image read scheduled for it.
#[test]
fn a_file_attached_by_its_path_shows_its_name_and_type() {
    let item = chat::Item {
        id: "attached-spreadsheet".into(),
        role: chat::Role::User,
        content: ItemContent::Image {
            path: "/home/reader/Downloads/Q3 budget.xlsx".into(),
            description: "Q3 budget.xlsx".into(),
            reference: None,
            steered: false,
        },
        started_at: None,
        at: None,
    };
    assert!(!crate::app::chat_ui::is_picture(&item.content));
    assert!(!crate::app::chat_ui::images::tiles::joins(&item));
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let cached = &runtime.cache[&item.id];
    assert!(cached.image_source.is_none() && cached.image_item.is_none());
    let renderer = crate::app::tests::headless_renderer();
    // The chip is the control that opens the file: as wide as its name and
    // as tall as a chip, unlike the message's compact Copy.
    let Clicked {
        texts,
        messages,
        previews: chips,
        ..
    } = click_prompt_controls(&renderer, &runtime, &item, |bounds| {
        bounds.height >= ATTACHMENT_CHIP - 0.5 && bounds.width > ATTACHMENT_CHIP
    });
    assert_eq!(chips.len(), 1, "{chips:?}");
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::OpenAttachedFile(target, row))]
                if *target == runtime.target && row.id == item.id
        ),
        "{messages:?}"
    );
    assert!(texts.iter().any(|text| text == "XLSX"), "{texts:?}");
    assert!(
        texts.iter().any(|text| text.contains("Q3 budget")),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("Preview")),
        "{texts:?}"
    );
    assert_eq!(
        file_name_and_type("Q3 budget.xlsx"),
        ("Q3 budget", Some("XLSX".into()))
    );
    assert_eq!(file_name_and_type("Makefile"), ("Makefile", None));
    assert_eq!(file_name_and_type(".env"), (".env", None));
}

#[test]
fn consecutive_attached_files_group_into_one_wrapping_row_with_open_buttons() {
    let attached = |id: &str, name: &str| chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: ItemContent::Image {
            path: format!("/home/reader/docs/{name}"),
            description: name.into(),
            reference: None,
            steered: false,
        },
        started_at: None,
        at: None,
    };
    let items = vec![
        attached("f1", "Q1-budget.xlsx"),
        attached("f2", "Q2-budget.xlsx"),
        attached("f3", "Q3-budget.xlsx"),
        attached("f4", "Q4-budget.xlsx"),
        attached("f5", "summary.pdf"),
        attached("f6", "notes.txt"),
        chat::Item {
            id: "prompt-text".into(),
            role: chat::Role::User,
            content: ItemContent::Text {
                text: "Compare these six files.".into(),
                thinking: false,
                phase: chat::Phase::default(),
            },
            started_at: None,
            at: None,
        },
    ];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    assert_eq!(runtime.turns.len(), 1);
    let turn = &runtime.turns[0];
    // Six consecutive attached files collapse into one wrapping row, plus the
    // text prompt row — 2 rows instead of 7.
    let mut parts = Vec::new();
    runtime.for_each_turn_part(turn, |placement| {
        if let Placement::Row(part, _) = placement {
            parts.push(part);
        }
    });
    assert_eq!(
        parts,
        vec![
            TurnPart::AttachedFiles { start: 0, len: 6 },
            TurnPart::Prompt(6),
        ]
    );

    // Every chip in the group renders as its own button that opens its own
    // file, and six chips wrap compactly (far shorter than 6 separate rows).
    let renderer = crate::app::tests::headless_renderer();
    let files: Vec<&chat::Item> = items[..6].iter().collect();
    let mut group = runtime.attached_files_group(&files);
    let mut tree = Tree::new(&group);
    let node = group.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(640.0, 600.0)),
    );
    let size = node.size();
    assert!(
        size.height < 6.0 * (ATTACHMENT_CHIP + 20.0),
        "six grouped chips should wrap instead of stacking six full rows: {size:?}"
    );
    let mut controls = Vec::new();
    struct Buttons<'a>(&'a mut Vec<Rectangle>);
    impl Operation<()> for Buttons<'_> {
        fn focusable(
            &mut self,
            _id: Option<&iced::widget::Id>,
            bounds: Rectangle,
            _state: &mut dyn Focusable,
        ) {
            if bounds.height >= ATTACHMENT_CHIP - 0.5 && bounds.width > ATTACHMENT_CHIP {
                self.0.push(bounds);
            }
        }
        fn container(&mut self, _id: Option<&iced::widget::Id>, _bounds: Rectangle) {}
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
            operate(self);
        }
    }
    group.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut Buttons(&mut controls),
    );
    assert_eq!(controls.len(), 6, "every attached file stays a button");
    let viewport = Rectangle::with_size(Size::new(640.0, 600.0));
    let mut opened = Vec::new();
    let mut clipboard = clipboard::Null;
    for bounds in controls {
        let mut messages = Vec::new();
        let point = bounds.center();
        let cursor = mouse::Cursor::Available(point);
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: point }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            group.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        for message in messages {
            if let Message::ChatUi(Action::OpenAttachedFile(target, row)) = message {
                assert_eq!(target, runtime.target);
                opened.push(row.id);
            }
        }
    }
    assert_eq!(opened, ["f1", "f2", "f3", "f4", "f5", "f6"]);
}

#[test]
fn selected_child_user_image_uses_its_own_preview_despite_parent_id_collision() {
    let parent = image("same-image-id", 31);
    let child = image(&parent.id, 47);
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&parent));
    let cached = runtime.cache.edit().get_mut(&parent.id).unwrap();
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
    runtime.cache.edit().remove(&item.id);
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
    ready_sized(runtime.cache.edit().get_mut(&item.id).unwrap(), 2400, 300);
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
    ready_sized(runtime.cache.edit().get_mut(&item.id).unwrap(), 400, 2000);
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
    let thumbnails = thumbnails::Cache::default();
    let mut row = queue_row(
        QueueRow {
            key: [0; 32],
            timing: QueueTiming::NextTurn,
            text: "".into(),
            full: "",
            attachments: &attachments,
            copy: None,
            controls: Vec::new(),
        },
        QueueRowEnds {
            thumbnails: &thumbnails,
            place: None,
            status: None,
            reason: None,
            action: None,
            width: 600.0,
        },
    );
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
    let item = runtime.active_item(&item.id).unwrap();
    press_in(renderer, runtime.prompt_view(item), text)
}

/// Press the control drawn with `text` in `element`.
fn press_in(
    renderer: &cosmic::Renderer,
    mut element: Element<'_, Message>,
    text: &str,
) -> Vec<Message> {
    /// Each text drawn, and where.
    #[derive(Default)]
    struct Labels(Vec<(String, Rectangle)>);
    impl Operation for Labels {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(600.0, 600.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let Labels(labels) = operated(&mut element, &mut tree, &node, renderer, Labels::default());
    let point = labels
        .iter()
        .find(|(label, _)| label == text)
        .unwrap_or_else(|| panic!("no {text:?} among {labels:?}"))
        .1
        .center();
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
    let cached = runtime.cache.edit().get_mut(&item.id).unwrap();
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
    let cached = runtime.cache.edit().get_mut(&item.id).unwrap();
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
    runtime
        .cache
        .edit()
        .get_mut(&item.id)
        .unwrap()
        .image_unreadable = false;
    let Message::ChatUi(open) = messages.into_iter().next().unwrap() else {
        unreachable!()
    };
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(open));
    assert!(app.external_opens.stored_image_opens.contains_key(&digest));

    // The copy turned out to be gone, or the device didn't send it: the
    // preview stops offering it, and offers to read it again only where that
    // may help.
    for (unreadable, passing) in [
        (images::Unreadable::missing("Image 29"), false),
        (images::Unreadable::unsent("Image 29"), true),
    ] {
        let runtime = app.chat_runtime_mut(target).unwrap();
        let cached = runtime.cache.edit().get_mut(&item.id).unwrap();
        cached.image_unreadable = false;
        drop(app.stored_image_kept(
            "Image 29".into(),
            reference.clone(),
            Err(images::StoredCopyFailure::Unreadable(unreadable)),
        ));
        let cached = &app.chat_runtime(target).unwrap().cache[&item.id];
        assert!(cached.image_unreadable);
        assert_eq!(cached.image_passing, passing);
        assert!(!images::openable(&item, cached));
    }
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

/// A picture the device didn't send offers to read it again, alone and as a
/// tile beside another; one whose stored copy is gone doesn't.
#[test]
fn a_picture_the_device_did_not_send_can_be_tried_again() {
    let renderer = crate::app::tests::headless_renderer();
    let alone = [image("unsent-image", 47)];
    let beside = [image("unsent-image", 47), image("unsent-beside", 48)];
    for (pictures, passing) in [(&alone[..], true), (&beside[..], true), (&alone[..], false)] {
        let (mut runtime, _handle) = frame_cost::live_runtime(pictures);
        runtime.visible.store(true, Ordering::Relaxed);
        images::sync(&mut runtime);
        for item in pictures {
            let cached = &runtime.cache[&item.id];
            let source = cached
                .image_source
                .clone()
                .expect("a recent picture is read");
            let attempt = cached.image_attempt;
            let unreadable = if passing {
                images::Unreadable::unsent("Image 47")
            } else {
                images::Unreadable::missing("Image 47")
            };
            images::complete(
                &mut runtime,
                &source,
                attempt,
                images::Viewed::Unreadable(unreadable),
            );
        }
        let item = &pictures[0];
        if !passing {
            let Clicked { texts, .. } = click_prompt(&renderer, &runtime, item);
            assert!(!texts.iter().any(|text| text == "Try again"));
            continue;
        }
        let messages = if let [_, _] = pictures {
            let shown: Vec<&chat::Item> = pictures
                .iter()
                .map(|item| &**runtime.active_item(&item.id).unwrap())
                .collect();
            press_in(&renderer, runtime.gallery_view(&shown, true), "Try again")
        } else {
            press_text(&renderer, &runtime, item, "Try again")
        };
        let [Message::ChatUi(again @ Action::LoadImage(..))] = messages.as_slice() else {
            panic!("{messages:?}");
        };
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        drop(app.handle_chat_ui(again.clone()));
        let cached = &app.chat_runtime(target).unwrap().cache[&item.id];
        assert!(cached.image_source.is_some(), "read again");
        assert!(!cached.image_unavailable);
    }
}

/// A transcript image in a pane on another computer than the window's
/// primary is answered without being read, says why, and offers no other
/// app, which could only be refused.
#[test]
fn an_image_elsewhere_says_why_and_offers_no_other_app() {
    let item = image("elsewhere-image", 41);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.visible.store(true, Ordering::Relaxed);
    images::sync(&mut runtime);
    let source = runtime.cache[&item.id]
        .image_source
        .clone()
        .expect("a visible recent attachment is read");
    let attempt = runtime.cache[&item.id].image_attempt;
    let Some(Message::ChatUi(Action::ImageLoaded(_, answered, answered_attempt, viewed))) =
        images::answer_for_test(&runtime, source, attempt, Some("another computer"))
    else {
        panic!("the image is answered");
    };
    assert!(matches!(viewed, images::Viewed::Unreadable(_)));
    images::complete(&mut runtime, &answered, answered_attempt, viewed);
    let cached = &runtime.cache[&item.id];
    assert!(cached.image_unavailable && cached.image_unreadable);
    assert_eq!(
        cached.image_error.as_deref(),
        Some("Can't show Image 41. It's on another computer, so this window can't show it yet.")
    );
    assert!(!images::openable(&item, cached));
}

/// A pane another device's layout holds, in a window whose projects are
/// all the primary's, is elsewhere too: the device check records it, and
/// its transcript images and draft thumbnails are answered as on that
/// device without being read here.
#[test]
fn a_pane_held_by_another_device_s_layout_reads_no_image_here() {
    use iced::futures::{FutureExt, StreamExt};
    let id = "3c9a7e21-5b44-4d0f-8e16-2f7b9a4c6d83".parse().unwrap();
    crate::device::test_support::remember_saved_name(id, "garret");
    let item = image("held-by-a-layout", 44);
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.thumbnails.sync(&[chat::Attachment {
        path: "/fixture/held.png".into(),
        reference: None,
    }]);
    runtime.visible.store(true, Ordering::Relaxed);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards.insert(
        target.card,
        crate::app::CardRuntime::Chat(Box::new(runtime)),
    );
    crate::app::device_keys::hold_card_in_layout(&mut app, target.card, id);
    assert!(app.project_devices.is_empty() && !app.shows_one_device());

    drop(
        app.reconcile_chat_file_devices()
            .expect("the pane is elsewhere"),
    );
    assert_eq!(
        app.chat_runtime(target).unwrap().files_elsewhere.as_deref(),
        Some("garret")
    );
    let answers: Vec<Message> = iced::advanced::subscription::into_recipes(Subscription::batch(
        crate::app::Cagents::chat_image_subscriptions(app.chat_runtime(target).unwrap()),
    ))
    .into_iter()
    .map(|recipe| {
        recipe
            .stream(Box::pin(iced::futures::stream::empty()))
            .next()
            .now_or_never()
            .flatten()
            .expect("answered without being read")
    })
    .collect();
    assert_eq!(answers.len(), 2, "the image and the thumbnail");
    for answer in answers {
        match answer {
            Message::ChatUi(Action::ThumbnailLoaded(
                _,
                _,
                images::Viewed::Loaded(images::Loaded::Failed(reason)),
            )) => {
                assert_eq!(reason, crate::app::chat_ui::images_elsewhere("garret"));
            }
            Message::ChatUi(
                answer @ Action::ImageLoaded(_, _, _, images::Viewed::Unreadable(_)),
            ) => {
                drop(app.handle_chat_action(answer));
                let cached = &app.chat_runtime(target).unwrap().cache[&item.id];
                assert_eq!(
                    cached.image_error.as_deref(),
                    Some("Can't show Image 44. It's on garret, so this window can't show it yet.")
                );
            }
            other => panic!("read here: {other:?}"),
        }
    }
}

/// A transcript image in a pane on another device, read through the
/// window's own subscription, is answered without being read; opening or
/// copying it, or a file link beside it, is refused and says why, while
/// its path can still be copied. Once the pane is found to be the
/// primary's, the image is read again.
#[test]
fn an_image_elsewhere_is_refused_through_the_window_until_it_is_the_primarys() {
    use iced::futures::{FutureExt, StreamExt};
    let item = image("routed-elsewhere", 43);
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let (mut app, target) = super::figure_tests::app_elsewhere(runtime);
    let reads = |app: &crate::app::Cagents| {
        iced::advanced::subscription::into_recipes(Subscription::batch(
            crate::app::Cagents::chat_image_subscriptions(app.chat_runtime(target).unwrap()),
        ))
    };
    let mut answered: Vec<Message> = reads(&app)
        .into_iter()
        .filter_map(|recipe| {
            recipe
                .stream(Box::pin(iced::futures::stream::empty()))
                .next()
                .now_or_never()
                .flatten()
        })
        .collect();
    let Some(Message::ChatUi(answer @ Action::ImageLoaded(_, _, _, images::Viewed::Unreadable(_)))) =
        answered.pop().filter(|_| answered.is_empty())
    else {
        panic!("the image is answered as one on another computer");
    };
    drop(app.handle_chat_action(answer));
    assert!(app.chat_runtime(target).unwrap().cache[&item.id].image_unavailable);

    let row = app.chat_runtime(target).unwrap().row_target(&item);
    let shown = iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]).id();
    let transcript = |command| Action::Image(images::ImageRef::Transcript(target, shown), command);
    let refused = crate::app::device_refusals::elsewhere_notice(crate::app::device_keys::away());
    for (action, note) in [
        (
            Action::OpenImage(target, row.clone()),
            Some(refused.as_str()),
        ),
        (
            Action::OpenImageExternally(target, row.clone()),
            Some(refused.as_str()),
        ),
        (
            transcript(images::ImageCommand::Open),
            Some(refused.as_str()),
        ),
        (
            transcript(images::ImageCommand::Copy),
            Some(refused.as_str()),
        ),
        (
            transcript(images::ImageCommand::OpenExternally),
            Some(refused.as_str()),
        ),
        (transcript(images::ImageCommand::CopyPath), None),
        (
            Action::OpenSharedUrl(target, "file:///project/notes.md".into()),
            Some(refused.as_str()),
        ),
    ] {
        let name = action.name();
        app.status = None;
        drop(app.handle_chat_action(action));
        // What is allowed may say so itself, but never refuses.
        let shown = app.status.as_ref().map(|notice| notice.message.as_str());
        assert_eq!(
            shown == Some(refused.as_str()),
            note.is_some(),
            "{name}: {shown:?}"
        );
    }
    // A web link opens as it does anywhere.
    assert!(
        Action::OpenSharedUrl(target, "https://example.com/notes".into())
            .device_files_target()
            .is_none()
    );

    back_on_the_primary(&mut app, target);
    let cached = &app.chat_runtime(target).unwrap().cache[&item.id];
    assert!(!cached.image_unavailable && !cached.image_unreadable);
    assert!(cached.image_source.is_some(), "the image is read again");
    assert_eq!(reads(&app).len(), 1);
}
