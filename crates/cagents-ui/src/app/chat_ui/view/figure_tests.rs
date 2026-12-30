//! Markdown images in the actual transcript view.

use super::*;
use crate::app::chat_ui::test_support::{Texts, operated};
use iced::advanced::{
    Layout, Shell, clipboard, layout,
    widget::{Operation, Tree},
};
use iced::{Event, Rectangle, Size, mouse};

/// An answer long enough that its blocks are laid out one by one, with an
/// image among them.
fn document() -> chat::Item {
    let mut text = String::new();
    for index in 0..6 {
        text.push_str(&format!("Paragraph {index} before the mockup.\n\n"));
    }
    text.push_str("![Mockup](/var/tmp/mockup.png)\n\nAnd one after it.\n");
    crate::app::chat_ui::test_support::said("answer", chat::Role::Assistant, text)
}

pub(super) fn view(runtime: &Runtime) -> Element<'_, Message> {
    super::tests::view_at(runtime, 620.0)
}

/// What the transcript asks for when it is drawn once.
pub(super) fn redraw(runtime: &Runtime) -> Vec<Message> {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = view(runtime);
    let mut tree = Tree::new(&element);
    let size = Size::new(620.0, 720.0);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, size),
    );
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        )),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &Rectangle::with_size(size),
    );
    messages
}

#[test]
fn an_answer_on_screen_asks_for_its_local_image() {
    let (runtime, _handle) = prepared_runtime_for_test(&[document()]);
    let names: Vec<_> = redraw(&runtime)
        .iter()
        .filter_map(|message| match message {
            Message::ChatUi(action) => Some(action.name()),
            _ => None,
        })
        .collect();
    assert!(
        names.contains(&"LoadFigure"),
        "the transcript asked for {names:?}"
    );
}

/// The text the transcript shows, read from a tree kept across frames.
pub(super) fn texts(runtime: &Runtime, tree: &mut Option<Tree>) -> Vec<String> {
    read(runtime, tree, Texts(Vec::new())).0
}

/// What `operation` collects of the transcript, from a tree kept across
/// frames.
pub(super) fn read<O: Operation>(runtime: &Runtime, tree: &mut Option<Tree>, operation: O) -> O {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = view(runtime);
    let tree = match tree {
        Some(tree) => {
            tree.diff(element.as_widget_mut());
            tree
        }
        None => tree.insert(Tree::new(&element)),
    };
    let size = Size::new(620.0, 720.0);
    let node =
        element
            .as_widget_mut()
            .layout(tree, &renderer, &layout::Limits::new(Size::ZERO, size));
    operated(&mut element, tree, &node, &renderer, operation)
}

/// A figure in a pane on another device is answered without reading this
/// computer's file: its loading line gives way to why it can't be shown.
#[test]
fn a_figure_elsewhere_says_why_instead_of_loading() {
    let (mut runtime, _handle) = prepared_runtime_for_test(&[document()]);
    let mut tree = None;
    drop(texts(&runtime, &mut tree));
    let id = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadFigure(_, id)) => Some(id),
            _ => None,
        })
        .expect("asked for the image");
    drop(images::figure::refuse(
        &mut runtime,
        id,
        &crate::app::chat_ui::images_elsewhere("another computer"),
    ));
    let after = texts(&runtime, &mut tree);
    assert!(
        !after.iter().any(|text| text == "Loading image…"),
        "{after:?}"
    );
    assert!(
        after.iter().any(|text| text == "Not shown in this window"),
        "{after:?}"
    );
}

/// A window holding `runtime`'s conversation in a pane on another device
/// than its primary, and the pane's target.
pub(super) fn app_elsewhere(runtime: Runtime) -> (crate::app::Cagents, Target) {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let target = runtime.target;
    runtime.visible.store(true, Ordering::Relaxed);
    app.cards.insert(
        target.card,
        crate::app::CardRuntime::Chat(Box::new(runtime)),
    );
    crate::app::device_keys::place_card_on(&mut app, target.card, crate::app::device_keys::away());
    drop(app.reconcile_chat_file_devices());
    assert!(app.chat_runtime(target).unwrap().files_elsewhere.is_some());
    (app, target)
}

/// Puts `target`'s pane back on the window's primary, as the primary named
/// by its own ID is once its handshake reports that ID, and lets the window
/// notice, as it does after every update.
pub(super) fn back_on_the_primary(app: &mut crate::app::Cagents, target: Target) {
    crate::app::device_keys::place_card_on(app, target.card, crate::device::DeviceKey::Primary);
    assert!(!app.card_elsewhere(target.card));
    drop(app.reconcile_chat_file_devices());
    assert!(app.chat_runtime(target).unwrap().files_elsewhere.is_none());
}

/// A figure in a pane on another device, asked for through the window as
/// the transcript asks, is refused once and for good: it says why, isn't
/// looked at again, and Open and Open image source are refused while its
/// path and link can still be copied. Once the pane is found to be the
/// primary's, it is read like any other.
#[test]
fn a_figure_elsewhere_is_refused_through_the_window_until_it_is_the_primarys() {
    let (runtime, _handle) = prepared_runtime_for_test(&[document()]);
    let (mut app, target) = app_elsewhere(runtime);
    let mut tree = None;
    drop(texts(app.chat_runtime(target).unwrap(), &mut tree));
    let id = redraw(app.chat_runtime(target).unwrap())
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadFigure(_, id)) => Some(id),
            _ => None,
        })
        .expect("asked for the image");

    // Answered at once, with nothing to look at again after RETRY.
    assert_eq!(
        app.handle_chat_action(Action::LoadFigure(target, id))
            .units(),
        0
    );
    let shown = texts(app.chat_runtime(target).unwrap(), &mut tree);
    assert!(
        shown.iter().any(|text| text == "Not shown in this window"),
        "{shown:?}"
    );
    // Neither a look again nor the next sighting reads it.
    drop(app.handle_chat_action(Action::RecheckFigure(target, id)));
    assert_eq!(
        app.handle_chat_action(Action::LoadFigure(target, id))
            .units(),
        0
    );

    let refused = crate::app::device_refusals::elsewhere_notice(crate::app::device_keys::away());
    for (command, note) in [
        (
            images::figure::Command::Open { answer: 0 },
            Some(refused.as_str()),
        ),
        (images::figure::Command::OpenSource, Some(refused.as_str())),
        (images::figure::Command::CopyPath, None),
        (images::figure::Command::CopyLink, None),
    ] {
        app.status = None;
        drop(app.handle_chat_action(Action::Figure(target, id, command)));
        // What is allowed may say so itself, but never refuses.
        let shown = app.status.as_ref().map(|notice| notice.message.as_str());
        assert_eq!(
            shown == Some(refused.as_str()),
            note.is_some(),
            "{command:?}: {shown:?}"
        );
    }

    back_on_the_primary(&mut app, target);
    let shown = texts(app.chat_runtime(target).unwrap(), &mut tree);
    assert!(
        !shown.iter().any(|text| text == "Not shown in this window"),
        "{shown:?}"
    );
    assert!(
        redraw(app.chat_runtime(target).unwrap())
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::LoadFigure(_, asked)) if *asked == id)),
        "the figure is asked for again"
    );
    assert_eq!(
        app.handle_chat_action(Action::LoadFigure(target, id))
            .units(),
        1,
        "and read here"
    );
}

/// Figures gathered for a device's daemon in a pane on another device than
/// the window's primary are answered as refused, not asked about.
#[test]
fn figures_gathered_elsewhere_are_refused_through_the_window() {
    let (runtime, _handle) = prepared_runtime_for_test(&[document()]);
    let id = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadFigure(_, id)) => Some(id),
            _ => None,
        })
        .expect("asked for the image");
    let (mut app, target) = app_elsewhere(runtime);
    assert!(
        app.chat_runtime(target)
            .unwrap()
            .figures
            .gather_for_test(id)
    );
    assert_eq!(
        app.handle_chat_action(Action::ProbeFigures(target)).units(),
        0
    );
    let shown = texts(app.chat_runtime(target).unwrap(), &mut None);
    assert!(
        shown.iter().any(|text| text == "Not shown in this window"),
        "{shown:?}"
    );
}

#[test]
fn a_decoded_preview_replaces_its_loading_line_in_the_kept_exchange() {
    let (mut runtime, _handle) = prepared_runtime_for_test(&[document()]);
    let mut tree = None;
    let before = texts(&runtime, &mut tree);
    assert!(
        before.iter().any(|text| text == "Loading image…"),
        "{before:?}"
    );
    let id = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadFigure(_, id)) => Some(id),
            _ => None,
        })
        .expect("asked for the image");
    let attempt = runtime.figures.begin_for_test(id);
    drop(images::figure::complete(
        &mut runtime,
        id,
        attempt,
        images::figure::Outcome::ready_for_test(),
    ));
    let after = texts(&runtime, &mut tree);
    assert!(
        !after.iter().any(|text| text == "Loading image…"),
        "{after:?}"
    );
}
