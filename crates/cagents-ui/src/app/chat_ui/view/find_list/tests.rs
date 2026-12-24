use super::*;
use crate::app::chat_ui::test_support::{
    a11y_nodes, centre, click, laid_out, mounted_chat, operated, said,
};
use iced::advanced::{Layout, widget::Operation, widget::operation};
use iced::mouse::Cursor;
use iced_accessibility::accesskit::Role;

/// Where the field and the transcript of a chat are.
struct Places {
    field: widget::Id,
    transcript: widget::Id,
    field_at: Option<iced::Rectangle>,
    transcript_at: Option<iced::Rectangle>,
}
impl Operation for Places {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: &mut dyn operation::Focusable,
    ) {
        if id == Some(&self.field) {
            self.field_at = Some(bounds);
        }
    }
    fn text_input(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: &mut dyn operation::TextInput,
    ) {
        if id == Some(&self.field) {
            self.field_at = Some(bounds);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: iced::Rectangle,
        _: iced::Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&self.transcript) {
            self.transcript_at = Some(bounds);
        }
    }
}

fn view_in(runtime: &Runtime, size: iced::Size) -> Element<'_, Message> {
    runtime.view_with_resets(
        None,
        false,
        true,
        crate::settings::AccountUsageDisplay::default(),
        crate::settings::ComposerStatusBar::default(),
        &crate::settings::KeyboardShortcuts::default(),
        size.width,
        size.height,
        0.0,
        Place::default(),
        true,
        None,
        vec![],
        None,
        None,
        true,
        None,
        false,
        false,
        None,
        true,
        None,
        vec![],
        None,
        1.0,
    )
}

/// A chat of `turns` in which each prompt holds "needle", as does every
/// answer, with Find open on it.
fn searched(turns: usize) -> (Cagents, Target, Arc<ClientHandle>) {
    let items: Vec<_> = (0..turns)
        .flat_map(|turn| {
            [
                said(
                    &format!("prompt-{turn}"),
                    chat::Role::User,
                    format!("Look for needle {turn}"),
                ),
                said(
                    &format!("answer-{turn}"),
                    chat::Role::Assistant,
                    format!("Here is needle {turn}"),
                ),
            ]
        })
        .collect();
    let (mut app, target, handle) = mounted_chat(&items);
    drop(app.open_find(target));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "needle".into(),
    ));
    (app, target, handle)
}

/// The transcript begins where the list ends, so no match is behind it, and
/// keeps room to show one in a pane that is short or narrow.
#[test]
fn the_list_never_covers_the_transcript_and_leaves_it_room() {
    let renderer = crate::app::tests::headless_renderer();
    let (mut app, target, _handle) = searched(12);
    for (width, height, rows) in [
        (900.0, 900.0, 8),
        (900.0, 420.0, 2),
        (300.0, 420.0, 2),
        (300.0, 300.0, 1),
        (900.0, 220.0, 0),
    ] {
        let size = iced::Size::new(width, height);
        let places = |app: &Cagents| {
            let mut element = view_in(app.chat_runtime(target).unwrap(), size);
            let (mut tree, node) = laid_out(&mut element, &renderer, size);
            let places = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Places {
                    field: card_control_id(target.card, "chat-find"),
                    transcript: card_control_id(target.card, "chat-transcript"),
                    field_at: None,
                    transcript_at: None,
                },
            );
            (places.field_at.unwrap(), places.transcript_at.unwrap())
        };
        let (field, below) = places(&app);
        let runtime = app.chat_runtime(target).unwrap();
        assert_eq!(
            runtime.find_list().map_or(0, |(rows, _)| rows),
            rows,
            "{size:?}"
        );
        let list = runtime
            .find_list_view(height, width)
            .map_or(0.0, |(_, height)| height);
        assert_eq!(list > 0.0, rows > 0, "{size:?}");
        assert!(
            below.y >= field.y + field.height + list,
            "{size:?}: {below:?} begins under the list"
        );

        // Taking a match gives the transcript the place the list had.
        drop(app.handle_chat_ui(Action::FindEnter(target)));
        assert_eq!(app.chat_runtime(target).unwrap().find_list(), None);
        let (_, alone) = places(&app);
        let taken = if rows > 0 { list + space::S } else { 0.0 };
        assert!(
            (below.y - alone.y - taken).abs() < 1.0,
            "{size:?}: {below:?} {alone:?} {taken}"
        );
        assert!(
            below.height * 3.0 >= alone.height,
            "{size:?}: {below:?} of {alone:?}"
        );
        // Typing opens the list again.
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "needle".into(),
        ));
    }
}

/// A pane that grows makes the list longer, over the match the reader is at,
/// and they are brought to it again without searching for anything.
#[test]
fn a_list_that_a_taller_pane_makes_longer_leaves_the_match_in_view() {
    let renderer = crate::app::tests::headless_renderer();
    let (mut app, target, _handle) = searched(12);
    let mut drawn = |height: f32| {
        let size = iced::Size::new(900.0, height);
        let mut messages = vec![];
        let mut element = view_in(app.chat_runtime(target).unwrap(), size);
        let (mut tree, node) = laid_out(&mut element, &renderer, size);
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(size),
        );
        drop(element);
        let was = app
            .chat_runtime(target)
            .unwrap()
            .find_navigation
            .intent_epoch();
        let mut told = 0;
        for message in messages {
            if let Message::ChatUi(shown @ Action::FindListShown(_)) = message {
                told += 1;
                drop(app.handle_chat_ui(shown));
            }
        }
        assert_eq!(told, 1, "the list says it is drawn at another height");
        let runtime = app.chat_runtime(target).unwrap();
        assert_eq!(runtime.find_count(), "1 of 24");
        assert!(find_navigation::lands_on_for_test(runtime, "answer-11"));
        runtime.find_navigation.intent_epoch() != was
    };
    assert!(!drawn(300.0), "a short list covers nothing more");
    assert!(drawn(900.0), "a longer one does");
    assert!(!drawn(900.0), "they are brought to it once");
}

/// A screen reader hears what each row is, which one the reader is at and of
/// how many, and a press on a row goes to its match.
#[test]
fn rows_are_named_and_a_press_goes_to_one() {
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(900.0, 900.0);
    let (app, target, _handle) = searched(12);
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find_count(), "1 of 24");
    let mut element = view_in(runtime, size);
    let (mut tree, node) = laid_out(&mut element, &renderer, size);
    let accessible = element
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    let options: Vec<_> = a11y_nodes(&accessible)
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == Role::ListBoxOption)
        .collect();
    assert_eq!(options.len(), ROWS, "only the rows in view are made");
    assert_eq!(options[0].is_selected(), Some(true));
    assert!(
        options[1..]
            .iter()
            .all(|option| option.is_selected() == Some(false))
    );

    let row = "You: Look for needle 11";
    let named = options.iter().find(|option| option.label() == Some(row));
    let bounds = named
        .and_then(|option| option.bounds())
        .expect("a row says who wrote what");
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        Cursor::Available(centre(bounds)),
        &iced::Rectangle::with_size(size),
        &mut messages,
    );
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::ChatUi(Action::FindChoose(found, item))
            if *found == target && item == "prompt-11"
    )));
}
