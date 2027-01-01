use super::*;
use crate::app::chat_ui::test_support::{
    a11y_nodes, button_bounds, centre, click, laid_out, mounted_chat, operated, said,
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
    view_in_with_clearance(runtime, size, 0.0)
}

fn view_in_with_clearance(
    runtime: &Runtime,
    size: iced::Size,
    transcript_clearance: f32,
) -> Element<'_, Message> {
    runtime.view_with_resets(
        None,
        false,
        true,
        crate::settings::AccountUsageDisplay::default(),
        crate::settings::ComposerStatusBar::default(),
        &crate::settings::KeyboardShortcuts::default(),
        size.width,
        size.height,
        transcript_clearance,
        Place::default(),
        true,
        None,
        vec![],
        None,
        None,
        true,
        None,
        MissingCliAction::OpenAccounts,
        false,
        false,
        None,
        true,
        None,
        vec![],
        None,
        1.0,
        None,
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

/// A request to answer or a long draft takes room from the list first, so
/// that the match stays in view under it.
#[test]
fn the_list_gives_way_to_what_the_pane_holds_below() {
    let rows = |left| room(900.0, left).rows;
    assert_eq!(rows(None), 8);
    assert_eq!(rows(Some(2000.0)), 8, "never more than the pane has");
    assert_eq!(rows(Some(0.0)), 0);

    let (mut app, target, _handle) = searched(12);
    let shown = |app: &Cagents| {
        let runtime = app.chat_runtime(target).unwrap();
        runtime.find_list_view(900.0, 900.0).map(|(_, tall)| tall)
    };
    let full = shown(&app).unwrap();
    // The same request each time: the list settles at a height and keeps it.
    let left = 300.0;
    let mut heights = vec![];
    for _ in 0..4 {
        let list = shown(&app).unwrap_or(0.0);
        let transcript = iced::Size::new(900.0, (left - list).max(0.0));
        drop(app.handle_chat_ui(Action::FindRoomChanged(target, transcript, list)));
        heights.push(shown(&app).unwrap_or(0.0));
    }
    assert_eq!(heights[1], heights[3], "{heights:?}");
    assert!(heights[3] > 0.0 && heights[3] <= left * SHARE_LEFT && heights[3] < full);
}

/// Scrolling by the keyboard leaves the match as the wheel does.
#[test]
fn a_resize_leaves_a_reader_who_went_on_by_the_keyboard() {
    let (mut app, target, _handle) = searched(12);
    fn navigation(app: &mut Cagents, target: Target) -> &mut find_navigation::State {
        &mut app.chat_runtime_mut(target).unwrap().find_navigation
    }
    navigation(&mut app, target).land_for_test();
    navigation(&mut app, target).cancel();
    drop(app.find_steps(target));
    let was = navigation(&mut app, target).intent_epoch();
    for height in [600.0, 300.0] {
        let size = iced::Size::new(900.0, height);
        drop(app.handle_chat_ui(Action::FindRoomChanged(target, size, 0.0)));
    }
    drop(app.handle_chat_ui(Action::FindRoomSettled(target)));
    assert_eq!(navigation(&mut app, target).intent_epoch(), was);
}

/// A transcript drawn at another size, as in a smaller window or under a
/// longer list, has the reader brought to their match again, once, unless they
/// moved on from it.
#[test]
fn a_transcript_of_another_size_keeps_the_match_in_view() {
    let renderer = crate::app::tests::headless_renderer();
    let (mut app, target, _handle) = searched(12);
    let drawn = |app: &mut Cagents, width: f32, height: f32| {
        let size = iced::Size::new(width, height);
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
        let runtime = app.chat_runtime(target).unwrap();
        let was = runtime.find_navigation.intent_epoch();
        let at = runtime.find_count();
        let mut told = 0;
        for message in messages {
            if let Message::ChatUi(changed @ Action::FindRoomChanged(..)) = message {
                told += 1;
                drop(app.handle_chat_ui(changed));
            }
        }
        assert_eq!(told, 1, "the transcript says how large it is");
        let navigation = &app.chat_runtime(target).unwrap().find_navigation;
        assert_eq!(navigation.intent_epoch(), was, "a drag asks for nothing");
        if navigation.settling() {
            drop(app.handle_chat_ui(Action::FindRoomSettled(target)));
        }
        let runtime = app.chat_runtime(target).unwrap();
        assert_eq!(runtime.find_count(), at);
        let item = &runtime.find_navigation.whole.current().unwrap().item;
        let went = runtime.find_navigation.intent_epoch() != was;
        assert!(!went || find_navigation::lands_on_for_test(runtime, item));
        went
    };
    let landed = |app: &mut Cagents| {
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find_navigation.land_for_test();
    };
    landed(&mut app);
    assert!(!drawn(&mut app, 900.0, 900.0), "it was drawn at no other");
    assert!(drawn(&mut app, 900.0, 420.0), "a shorter one");
    landed(&mut app);
    assert!(
        !drawn(&mut app, 900.0, 420.0),
        "they are brought to it once"
    );
    assert!(drawn(&mut app, 420.0, 420.0), "a narrower one");
    landed(&mut app);
    assert!(drawn(&mut app, 900.0, 900.0), "one under a longer list");

    // One still on the way isn't sent there from the start.
    assert!(!drawn(&mut app, 900.0, 600.0));
    let runtime = app.chat_runtime(target).unwrap();
    assert!(find_navigation::lands_on_for_test(runtime, "answer-11"));

    // A window that is resized takes nobody from their match.
    let guard = |app: &Cagents| app.chat_runtime(target).unwrap().find_navigation.guard();
    guard(&app).outdate();
    assert!(drawn(&mut app, 900.0, 420.0));

    // The wheel does, until they step to another.
    guard(&app).cancel();
    assert!(!drawn(&mut app, 900.0, 900.0), "they read elsewhere");
    drop(app.find_step(target, false));
    landed(&mut app);
    assert!(drawn(&mut app, 900.0, 420.0));
}

/// A screen reader hears what each row is, which one the reader is at and of
/// how many, and a press on a row goes to its match.
#[test]
fn rows_are_named_and_a_press_goes_to_one() {
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(900.0, 900.0);
    let (app, target, _handle) = searched(12);
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find_count(), "message 1 of 24");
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

/// When Find is the top block beside the pane toggle, the bar and its results
/// dropdown share the same left and right edges.
#[test]
fn find_bar_and_list_share_edges_with_transcript_clearance() {
    let renderer = crate::app::tests::headless_renderer();
    let (app, target, _handle) = searched(6);
    let runtime = app.chat_runtime(target).unwrap();
    let clearance = step::GAP_M + 38.0;
    for width in [600.0, 900.0] {
        let size = iced::Size::new(width, 900.0);
        let mut element = view_in_with_clearance(runtime, size, clearance);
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
        let field = places.field_at.expect("find field laid out");
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
        let close =
            button_bounds(&accessible, "Close find and stay here").expect("find bar close button");
        let listbox = a11y_nodes(&accessible)
            .map(iced_accessibility::A11yNode::node)
            .find(|node| node.role() == Role::ListBox)
            .and_then(|node| node.bounds())
            .expect("find results listbox");

        let list_left = listbox.x0 as f32 - PADDING;
        let list_right = listbox.x1 as f32 + PADDING;
        assert!(
            (field.x - list_left).abs() < 0.5,
            "width={width}: bar left {} != list left {list_left}",
            field.x
        );
        assert!(
            (close.x1 as f32 - list_right).abs() < 0.5,
            "width={width}: bar right {} != list right {list_right}",
            close.x1
        );
        if width <= cagents_ui_transcript::chat_ui::layout::READING_COLUMN {
            assert!(
                width - list_right >= clearance - 0.5,
                "width={width}: list right {list_right} did not clear {clearance}"
            );
        }
    }
}

/// The author column sizes to the authors present in the listed matches, and
/// is omitted when no listed match carries an author.
#[test]
fn author_column_fits_listed_authors_and_omits_when_absent() {
    // Only Author::Person matches -> fits "You" instead of the provider label.
    let items = [
        said("prompt-0", chat::Role::User, "Look for needle here"),
        said("answer-0", chat::Role::Assistant, "Nothing matching here"),
    ];
    let (mut app, target, _handle) = mounted_chat(&items);
    drop(app.open_find(target));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "needle".into(),
    ));
    let runtime = app.chat_runtime(target).unwrap();
    let you = design::caption_width_bound("You");
    let agent = design::caption_width_bound(runtime.find_author(Author::Agent));
    assert_eq!(runtime.find_columns(900.0).author, Some(you));
    assert!(
        you < agent,
        "You ({you}) should be narrower than agent ({agent})"
    );
    assert_eq!(runtime.find_columns(SIGNED - 1.0).author, None);

    // Adding Author::Agent matches widens the column to the agent's label.
    let (app, target, _handle) = searched(2);
    let runtime = app.chat_runtime(target).unwrap();
    let expected = you.max(design::caption_width_bound(
        runtime.find_author(Author::Agent),
    ));
    assert_eq!(runtime.find_columns(900.0).author, Some(expected));

    // When no listed match carries an author (e.g. an older daemon), the
    // author column is omitted rather than reserving blank space.
    let (mut app, target, _handle) =
        mounted_chat(&[said("prompt-0", chat::Role::User, "Nothing matching")]);
    drop(app.open_find(target));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "needle".into(),
    ));
    let epoch = find_navigation::query_epoch_for_test(app.chat_runtime(target).unwrap());
    let ask = find_navigation::whole::Ask {
        from: chat::find::Start::Newest,
        retry: false,
        after: std::time::Duration::ZERO,
    };
    let found = chat::find::Found {
        matches: vec![chat::find::Match {
            item: "older-5".into(),
            index: 5,
            author: None,
            ..chat::find::Match::default()
        }],
        start: 6,
        end: 0,
        next: chat::find::Place::default(),
        known: None,
        newest: None,
        since: None,
        done: true,
        earlier: chat::find::Earlier::None,
        words: false,
    };
    drop(app.handle_chat_ui(Action::FindWhole(
        target,
        epoch,
        ask,
        Some(Ok(Some(Box::new(found)))),
    )));
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find_navigation.whole.len(), 1);
    assert_eq!(runtime.find_columns(900.0).author, None);
    assert!(runtime.find_list_view(900.0, 900.0).is_some());
}

#[test]
fn time_column_omits_when_absent_and_untimed_rows_reclaim_its_room() {
    use iced::advanced::{layout, widget::Tree};

    const STAMP: u64 = 1_760_000_000_000;

    // Saved Claude history items with `at: None` or `at: Some(0)` omit the time column.
    let mut untimed_zero = said("prompt-0", chat::Role::User, "Find needle in untimed row");
    untimed_zero.at = Some(0);
    let untimed_none = said(
        "answer-0",
        chat::Role::Assistant,
        "Another needle without time",
    );
    let (mut app, target, _handle) = mounted_chat(&[untimed_zero, untimed_none]);
    drop(app.open_find(target));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "needle".into(),
    ));
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find_navigation.whole.len(), 2);
    assert_eq!(runtime.find_columns(900.0).time, None);

    // Mixed chat (earlier untimed saved row + newer timed live row): the time
    // column is reserved for the timed row, while the untimed row omits the
    // blank cell and gives its passage the reclaimed width.
    let untimed_old = said(
        "old-0",
        chat::Role::Assistant,
        "Earlier needle without time",
    );
    let mut timed_new = said("new-1", chat::Role::User, "Newer needle with time");
    timed_new.at = Some(STAMP);
    let (mut app, target, _handle) = mounted_chat(&[untimed_old, timed_new]);
    drop(app.open_find(target));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "needle".into(),
    ));
    let runtime = app.chat_runtime(target).unwrap();
    let expected_time = design::caption_width_bound("yesterday 00:00");
    assert_eq!(runtime.find_columns(900.0).time, Some(expected_time));
    assert_eq!(runtime.find_columns(TIMED - 1.0).time, None);

    let columns = runtime.find_columns(900.0);
    let calendar = crate::ui_controls::Calendar::now();
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100.0));
    let hit_cells = |hit: &find_navigation::whole::Hit| -> Vec<f32> {
        let mut row = runtime.find_row(hit, false, columns, &calendar);
        let mut tree = Tree::new(row.as_widget());
        let node = row.as_widget_mut().layout(&mut tree, &renderer, &limits);
        // button -> container -> row -> cells
        node.children()[0].children()[0]
            .children()
            .iter()
            .map(|child| child.size().width)
            .collect()
    };
    let newest = runtime
        .find_navigation
        .whole
        .listed(0)
        .expect("timed newest hit");
    let oldest = runtime
        .find_navigation
        .whole
        .listed(1)
        .expect("untimed oldest hit");
    let timed_widths = hit_cells(newest);
    let untimed_widths = hit_cells(oldest);
    assert_eq!(
        timed_widths.len(),
        3,
        "author + passage + time: {timed_widths:?}"
    );
    assert_eq!(
        untimed_widths.len(),
        2,
        "author + passage only: {untimed_widths:?}"
    );
    let reclaimed = untimed_widths[1] - timed_widths[1];
    assert!(
        (reclaimed - (expected_time + design::list::GAP)).abs() <= 1.0,
        "expected untimed passage to reclaim ~{}, got {reclaimed} ({timed_widths:?} vs {untimed_widths:?})",
        expected_time + design::list::GAP
    );
}
