fn pane_menu_labels(app: &crate::app::Cagents, card: CardId) -> Vec<String> {
    app.pane_menu_entries(card, MenuFrom::Tab)
        .into_iter()
        .flatten()
        .map(|entry| entry.label.into_owned())
        .collect()
}

/// An application page's tab menu closes it like any pane, and offers
/// nothing that has no meaning for a page: no copy of it, no folder path,
/// no place in Projects and no channel to move it to (#5551).
#[test]
fn an_application_pages_tab_menu_offers_only_what_applies_to_it() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let terminal = app.workspace.focused().unwrap();
    assert!(pane_menu_labels(&app, terminal).contains(&"Clone pane".to_owned()));
    for kind in [
        CardKind::Settings,
        CardKind::Accounts,
        CardKind::Automations,
        CardKind::Work,
    ] {
        drop(app.open_utility_card(kind.clone()));
        let page = app.utility_card(&kind).unwrap();
        let labels = pane_menu_labels(&app, page);
        for absent in ["Clone pane", "Copy path", "Show in sidebar", "Move to"] {
            assert!(
                !labels.iter().any(|label| label.starts_with(absent)),
                "{kind:?} offers {absent}: {labels:?}"
            );
        }
        assert_eq!(labels.last().map(String::as_str), Some("Close pane"));
    }
}

/// What the palette offers of the tab menu does what the menu does (#1110).
#[test]
fn the_palette_sends_what_the_tab_menu_sends() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    crate::app::chat_ui::tests::draft_chat(&mut app);
    let chat = crate::app::chat_ui::tests::draft_chat(&mut app);
    crate::app::chat_ui::tests::set_forkable(&mut app, chat, false);
    assert_eq!(app.workspace.focused(), Some(chat));

    let offered = app.palette_entries();
    let menu = app.pane_menu_entries(chat, MenuFrom::Tab);
    // A chat's action is written without what it holds.
    let written = |message: &Message| match message {
        Message::ChatUi(chat_ui::Action::BranchPicker(target, open)) => {
            format!("BranchPicker({target:?}, {open})")
        }
        message => format!("{message:?}"),
    };
    for wanted in ["Copy path", "Close other panes", "Fork chat"] {
        let in_palette = offered
            .iter()
            .find(|(label, ..)| label.as_str() == wanted)
            .map(|(_, _, message)| written(message));
        let in_menu = menu
            .iter()
            .flatten()
            .find(|entry| entry.label == wanted)
            .map(|entry| written(&widget::menu::Action::message(&entry.does)));
        assert!(in_menu.is_some(), "the menu has {wanted}");
        assert_eq!(in_palette, in_menu, "{wanted}");
    }
}

/// A close that starts under a rename would have its message dropped, so the
/// pane stays queued until the rename ends.
#[test]
fn a_rename_holds_the_close_queue_until_it_ends() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.queue_card_close(card, false);
    app.chrome_ui.rename = Some((RenameTarget::Pane(card), String::new()));
    drop(app.next_queued_card_close());
    assert_eq!(app.terminal_close_state.queued.len(), 1);

    app.chrome_ui.rename = None;
    drop(app.next_queued_card_close());
    assert!(app.terminal_close_state.queued.is_empty());
}

/// The header `app` mounts in a window `width` wide: the bounds of its
/// identified containers and focusable controls, and of the tab strip's
/// scrolling viewport.
fn mounted_header(
    app: &Cagents,
    width: f32,
) -> (HashMap<String, iced::Rectangle>, iced::Rectangle) {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation::Focusable},
    };
    use iced::{Rectangle, Size};
    struct Bounds(HashMap<String, Rectangle>, Option<Rectangle>);
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
            if let Some(id) = id {
                self.0.insert(id.to_string(), bounds);
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            _: Rectangle,
            _: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            if id == Some(&widget::Id::new("workspace.tabs")) {
                self.1 = Some(bounds);
            }
        }
        fn focusable(&mut self, id: Option<&widget::Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            if let Some(id) = id {
                self.0.insert(id.to_string(), bounds);
            }
        }
    }
    let renderer = super::super::tests::headless_renderer();
    let mut element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::new(width, 600.0), Size::new(width, 600.0)),
    );
    let mut bounds = Bounds(HashMap::new(), None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
    (bounds.0, bounds.1.expect("native tab viewport"))
}

/// What `app`'s header, mounted in a window `width` wide, does with a pointer
/// that rests at the first of `path`, presses there, moves along the rest and
/// lets go at the last. A frame follows every event, as it does on screen.
fn pressed_along(app: &Cagents, width: f32, path: &[iced::Point]) -> Vec<Message> {
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, mouse, window};

    let mut renderer = super::super::tests::headless_renderer();
    let theme = cosmic::Theme::dark();
    let mut ui = UserInterface::build(
        app.workspace_chrome(widget::Space::new().height(Length::Fill).into()),
        iced::Size::new(width, 600.0),
        Cache::new(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let (first, last) = (path[0], path[path.len() - 1]);
    let moved = |position| (mouse::Event::CursorMoved { position }, position);
    let events = [
        moved(first),
        (mouse::Event::ButtonPressed(mouse::Button::Left), first),
    ]
    .into_iter()
    .chain(path[1..].iter().copied().map(moved))
    .chain([(mouse::Event::ButtonReleased(mouse::Button::Left), last)]);
    for (event, at) in events {
        let cursor = mouse::Cursor::Available(at);
        for event in [
            Event::Mouse(event),
            Event::Window(window::Event::RedrawRequested(Instant::now())),
        ] {
            let _ = ui.update(
                &[event],
                cursor,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
        }
        ui.draw(&mut renderer, &theme, &Default::default(), cursor);
    }
    // Hovering is reported too, which is not what a press does.
    messages.retain(|message| {
        matches!(
            message,
            Message::CloseCard(_) | Message::FocusCard(_) | Message::Viewport { .. }
        )
    });
    messages
}

/// A right click opens the menu of the tab it is on, also while another tab's
/// is open, and none on the header beside them.
#[test]
fn a_right_click_on_a_tab_opens_that_tabs_menu() {
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, keyboard, mouse, window};

    let mut app = super::super::tests::context_inspector_test_app(true);
    let first = app.workspace.focused().expect("focused pane");
    drop(app.open_utility_card(CardKind::Settings));
    let second = app.workspace.focused().expect("focused pane");
    assert_ne!(first, second);
    let (width, height) = (1200.0, 600.0);
    let (bounds, strip) = mounted_header(&app, width);
    let tab = |card| bounds[&card_control_id(card, "tab").to_string()].center();
    let beside = iced::Point::new(strip.x + strip.width - 4.0, strip.center_y());
    assert!(
        [first, second]
            .iter()
            .all(|card| !bounds[&card_control_id(*card, "tab").to_string()].contains(beside)),
        "{beside:?} is beside the tabs"
    );

    // Renames the tab whose menu is open after right clicks at `places`.
    let renamed = |places: &[iced::Point]| {
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.workspace_chrome(widget::Space::new().height(Length::Fill).into()),
            iced::Size::new(width, height),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let mut send = |event, at| {
            let _ = ui.update(
                &[event],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
        };
        let drawn = || Event::Window(window::Event::RedrawRequested(Instant::now()));
        for &at in places {
            for event in [
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                drawn(),
            ] {
                send(event, at);
            }
        }
        for named in [keyboard::key::Named::ArrowDown, keyboard::key::Named::Enter] {
            let key = keyboard::Key::Named(named);
            let at = places[places.len() - 1];
            send(
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                at,
            );
            send(drawn(), at);
        }
        messages
            .into_iter()
            .filter_map(|message| match message {
                Message::ChromeUi(Action::Rename(card)) => Some(card),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(renamed(&[tab(first)]), [first]);
    assert_eq!(renamed(&[tab(second)]), [second]);
    assert_eq!(renamed(&[tab(first), tab(second)]), [second]);
    assert_eq!(renamed(&[tab(second), tab(first)]), [first]);
    assert_eq!(renamed(&[tab(first), beside]), [] as [CardId; 0]);
}

#[test]
fn a_tabs_close_button_takes_the_press_from_the_title_beneath_it() {
    const WIDTH: f32 = 1_200.0;
    let app = tab_fixture(3, WIDTH);
    let order: Vec<_> = app.workspace.shown().collect();
    let (bounds, _) = mounted_header(&app, WIDTH);
    let title = |card| bounds[&app.card_header_widget_id(card).to_string()];
    let close = |card| bounds[&card_control_id(card, "close").to_string()].center();
    let start = |card| {
        let title = title(card);
        iced::Point::new(title.x + 8.0, title.center_y())
    };
    let end = |card| {
        let title = title(card);
        iced::Point::new(title.x + title.width - 1.0, title.center_y())
    };
    assert_eq!(app.workspace.focused(), Some(order[0]));

    // The tab in focus, and one that isn't.
    for (card, other) in [(order[0], order[2]), (order[1], order[2])] {
        let (close, start) = (close(card), start(card));
        assert!(
            title(card).contains(close),
            "the title, which the tab is dragged by, runs under the button"
        );
        let done = pressed_along(&app, WIDTH, &[close]);
        assert!(
            matches!(done[..], [Message::CloseCard(closed)] if closed == card),
            "a click on the button closes the tab: {done:?}"
        );
        // One that leaves the button before it ends does nothing, neither on
        // the tab's own title nor over another tab.
        for away in [start, end(other)] {
            let done = pressed_along(&app, WIDTH, &[close, away]);
            assert!(done.is_empty(), "to {away:?}: {done:?}");
        }
        let done = pressed_along(&app, WIDTH, &[start]);
        assert!(
            matches!(done[..], [Message::FocusCard(chosen)] if chosen == card),
            "a click on the title chooses the tab: {done:?}"
        );
        let done = pressed_along(&app, WIDTH, &[start, end(other)]);
        assert!(
            matches!(
                done[..],
                [Message::Viewport {
                    event: WorkspaceViewportEvent::Reordered { card: moved, before: None },
                    ..
                }] if moved == card
            ),
            "the title still drags the tab: {done:?}"
        );
    }
}

#[test]
fn narrow_header_mounts_readable_complete_tabs() {
    for (width, expected) in [(640.0, 2), (900.0, 4)] {
        let app = tab_fixture(30, width);
        let (bounds, viewport) = mounted_header(&app, width);
        let visible = app
            .workspace
            .order()
            .filter(|id| {
                let tab = bounds[&card_control_id(*id, "tab").to_string()];
                tab.width >= crate::tab_strip::SHRUNK_TAB_WIDTH - 0.1
                    && tab.x >= viewport.x
                    && tab.x + tab.width <= viewport.x + viewport.width + 0.1
            })
            .count();
        assert!(
            visible >= expected,
            "only {visible} readable tabs fit at {width}px in {viewport:?}"
        );
    }
}

#[test]
fn the_strips_width_is_taken_while_a_dialog_is_open() {
    // The sensor reports a width once, so one reported under a dialog
    // must not be dropped for the strip to come back right after it.
    let mut app = tab_fixture(7, 1_400.0);
    app.settings_ui.reset_confirm = true;
    assert!(app.modal_is_open());
    let (task, projection) = app.update_chrome_ui(Action::TabsMeasured(900.0));
    drop(task);
    assert_eq!(projection, Some(Projection::Unchanged));
    assert_eq!(
        app.tab_strip_geometry().0,
        900.0 - design::PRIMARY_CONTROL_SIZE
    );
}

#[test]
fn a_full_row_fills_the_mounted_strip_and_keeps_the_new_tab_control_in_view() {
    for width in [1_400.0, 2_500.0] {
        let mut app = tab_fixture(7, width);
        for card in app.durable.cards.iter() {
            app.chrome_ui
                .user_titles
                .insert(card.id, "A long conversation title for a tab".into());
        }
        drop(app.sync_chrome());
        let (bounds, tabs) = mounted_header(&app, width);
        let strip = bounds[&tab_strip_id().to_string()];
        let new_tab = bounds[&widget::Id::new(TOOLBAR_FOCUS_ID).to_string()];
        // The control follows the last tab, and the strip is filled up to
        // its trailing inset, not left part empty.
        assert!((new_tab.x - (tabs.x + tabs.width)).abs() < 0.1);
        let left = strip.x + strip.width - (new_tab.x + new_tab.width);
        assert!(
            (left - crate::tab_strip::EDGE_INSET).abs() < 0.5,
            "{width}: {left} px of the strip left empty"
        );
    }
}

/// Beside the sidebar, whose rows already end short of its edge, more room
/// before the tabs would set them apart from the panes they name.
#[test]
fn the_first_tab_lines_up_with_the_panes_beneath_it() {
    for maximized in [false, true] {
        let mut app = tab_fixture(2, 1_400.0);
        app.core.window.is_maximized = maximized;
        let (bounds, _) = mounted_header(&app, 1_400.0);
        let first = app.workspace.order().next().unwrap();
        let tab = bounds[&card_control_id(first, "tab").to_string()];
        assert_eq!(tab.x, 0.0, "maximized: {maximized}");
    }
}

#[test]
fn a_resized_header_draws_its_tabs_at_their_new_width_at_once() {
    let mounted = |app: &Cagents, width| {
        let (bounds, _) = mounted_header(app, width);
        let first = app.workspace.order().next().unwrap();
        let control = bounds[&widget::Id::new(TOOLBAR_FOCUS_ID).to_string()];
        let tab = bounds[&card_control_id(first, "tab").to_string()];
        (tab.width, control.x)
    };
    let mut app = tab_fixture(7, 1_400.0);
    for card in app.durable.cards.iter() {
        app.chrome_ui
            .user_titles
            .insert(card.id, "A long conversation title for a tab".into());
    }
    drop(app.sync_chrome());
    for (from, to) in [(1_400.0, 1_100.0), (1_100.0, 1_400.0)] {
        let (before, _) = mounted_header(&app, from);
        let reported = before[&tab_strip_id().to_string()].width;
        // The last frame's report is all the app knows of the strip.
        drop(app.update_chrome(Action::TabsMeasured(reported)));
        let resized = mounted(&app, to);
        let (after, _) = mounted_header(&app, to);
        let settled = after[&tab_strip_id().to_string()].width;
        assert_ne!(settled, reported);
        drop(app.update_chrome(Action::TabsMeasured(settled)));
        assert_eq!(resized, mounted(&app, to), "{from} to {to}");
        assert_ne!(resized.0, mounted(&app, from).0);
    }
}

#[test]
fn the_new_tab_control_stays_in_view_past_any_number_of_tabs() {
    for width in [900.0, 1_600.0] {
        let app = tab_fixture(30, width);
        let (bounds, tabs) = mounted_header(&app, width);
        let strip = bounds[&tab_strip_id().to_string()];
        let new_tab = bounds[&widget::Id::new(TOOLBAR_FOCUS_ID).to_string()];
        assert!(
            new_tab.x >= tabs.x + tabs.width - 0.1,
            "{width}: {new_tab:?}"
        );
        assert!(
            new_tab.x + new_tab.width <= strip.x + strip.width,
            "{width}: {new_tab:?} in {strip:?}"
        );
    }
}

#[test]
fn a_tab_keeps_its_provider_icon_and_shows_agent_state_at_its_end() {
    fn spinners(tree: &iced::advanced::widget::Tree) -> usize {
        let spinner = crate::ui_controls::activity_spinner::<Message>(16.0, design::activity_color);
        usize::from(tree.tag == spinner.as_widget().tag())
            + tree.children.iter().map(spinners).sum::<usize>()
    }
    for (count, compact) in [(30, true), (2, false)] {
        let mut app = tab_fixture(count, 1_200.0);
        let card = app.workspace.order().nth(1).unwrap();
        // One still starting shows that instead.
        app.cards.insert(card, CardRuntime::Completed);
        let title = |app: &Cagents| {
            let (bounds, _) = mounted_header(app, 1_200.0);
            bounds[&app.card_header_widget_id(card).to_string()].width
        };
        let width = app.tab_strip_geometry().1;
        assert_eq!(width < design::TAB_MIN_WIDTH, compact);
        let drawn = |app: &Cagents| {
            spinners(&iced::advanced::widget::Tree::new(
                app.column_header(card, false, width).as_widget(),
            ))
        };
        let idle = title(&app);
        assert_eq!(drawn(&app), 0);
        app.sidebar_state.set_card_activity(
            card,
            crate::agent::Activity::new(
                crate::agent::Provider::Claude,
                crate::agent::ActivityState::Working,
            ),
        );
        assert_eq!(drawn(&app), 1, "one mark, at {width} px");
        assert!(
            title(&app) < idle,
            "state appears at the trailing end while keeping the leading provider icon at {width} px"
        );
    }
}

fn tab_fixture(count: usize, width: f32) -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let cards: Vec<_> = (0..count)
        .map(|_| super::super::tests::terminal_card_state())
        .collect();
    let durable = Arc::make_mut(&mut app.durable);
    durable.focused = cards.first().map(|card| card.id);
    durable.cards = cards.into();
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(width);
    drop(app.sync_chrome());
    app
}

/// Removes the last shown tab, as closing it does.
fn close_last_tab(app: &mut Cagents) {
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.remove(durable.cards.len() - 1);
    // The window stays as wide, while the strip takes the room the gaps of
    // panes side by side had.
    let window = app.untiled_strip_width() + app.trailing_edge_inset();
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    let padding = app.strip_padding(app.pane_tiling());
    app.workspace
        .resize_viewport(window - padding.left - padding.right);
    drop(app.sync_chrome());
}

#[test]
fn tabs_keep_their_width_under_the_pointer_until_it_leaves() {
    // Long titles overflow five tabs at this width, so they shrink to
    // share it; one close later they would widen.
    let mut app = tab_fixture(5, 1100.0);
    for card in app.durable.cards.iter() {
        app.chrome_ui
            .user_titles
            .insert(card.id, "A long conversation title".into());
    }
    drop(app.sync_chrome());
    let (_, compact) = app.tab_strip_geometry();
    assert!(compact < measure_tab_title("A long conversation title") + TAB_CHROME_WIDTH);
    drop(app.update_chrome(Action::TabsHover(true)));
    let mut live = compact;
    while live == compact && app.workspace.shown().count() > 1 {
        close_last_tab(&mut app);
        live = app.live_tab_strip_geometry().1;
        assert_eq!(
            app.tab_strip_geometry().1,
            compact,
            "a close keeps the width"
        );
    }
    assert!(live > compact, "the row would have widened");
    // A retitle under the pointer is held too.
    let first = app.durable.cards[0].id;
    app.chrome_ui.user_titles.insert(first, "W".into());
    drop(app.sync_chrome());
    assert_eq!(app.tab_strip_geometry().1, compact);
    drop(app.update_chrome(Action::TabsHover(false)));
    assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
}

#[test]
fn a_new_tab_under_the_pointer_takes_a_fresh_hold() {
    let mut app = tab_fixture(2, 1600.0);
    drop(app.update_chrome(Action::TabsHover(true)));
    Arc::make_mut(&mut app.durable)
        .cards
        .push(super::super::tests::terminal_card_state());
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1600.0);
    drop(app.sync_chrome());
    // The strip makes room for the new tab, and the pointer, still on
    // it, holds it afresh at that width.
    assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
    assert!(app.tabs_held());
    let (available, width) = app.tab_strip_geometry();
    assert_eq!(
        app.chrome_ui.tabs_hold.get(),
        Some(&crate::interaction::hover_hold::HeldWidth::new(
            width,
            available,
            app.workspace.shown()
        ))
    );
}

#[test]
fn the_tab_that_slides_under_the_pointer_is_hovered_in_the_closed_ones_place() {
    for held in [true, false] {
        let mut app = tab_fixture(5, 1100.0);
        let order: Vec<_> = app.workspace.shown().collect();
        if held {
            drop(app.update_chrome(Action::TabsHover(true)));
        }
        drop(app.update_chrome(Action::HoverTab(Some(order[1]))));
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.retain(|card| card.id != order[1]);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1100.0);
        drop(app.sync_chrome());
        // Held, the next tab's close button comes to rest under the
        // pointer and shows; otherwise the tabs resized and nothing in
        // particular is under it.
        assert_eq!(app.chrome_ui.hovered_tab, held.then_some(order[2]));
        // The pointer leaving the strip hovers nothing, whichever tab
        // its last report named.
        drop(app.update_chrome(Action::TabsHover(false)));
        assert_eq!(app.chrome_ui.hovered_tab, None);
    }
}

#[test]
fn a_narrowed_strip_renews_its_hold_at_the_narrower_width() {
    let mut app = tab_fixture(5, 1600.0);
    drop(app.update_chrome(Action::TabsHover(true)));
    app.workspace.resize_viewport(900.0);
    drop(app.sync_chrome());
    let narrowed = app.live_tab_strip_geometry();
    assert_eq!(app.tab_strip_geometry(), narrowed);
    // The hold is renewed at the narrowed width: closing tabs keeps it,
    // and never brings back the width the wider strip had.
    while app.workspace.shown().count() > 1 {
        close_last_tab(&mut app);
        assert_eq!(app.tab_strip_geometry(), narrowed);
    }
    drop(app.update_chrome(Action::TabsHover(false)));
    assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
}

#[test]
fn other_tabs_under_the_pointer_are_not_held_at_the_last_ones_width() {
    // Five compact tabs give way, under a pointer that stays, to two
    // others, as when another set of tabs is shown in their place.
    let mut app = tab_fixture(5, 1100.0);
    for card in app.durable.cards.iter() {
        app.chrome_ui
            .user_titles
            .insert(card.id, "A long conversation title".into());
    }
    drop(app.sync_chrome());
    drop(app.update_chrome(Action::TabsHover(true)));
    let durable = Arc::make_mut(&mut app.durable);
    let others: Vec<_> = (0..2)
        .map(|_| super::super::tests::terminal_card_state())
        .collect();
    durable.focused = others.first().map(|card| card.id);
    durable.cards = others.into();
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1100.0);
    drop(app.sync_chrome());
    assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
}

#[test]
fn tab_density_fits_four_compact_and_real_titles_when_comfortable() {
    let app = tab_fixture(30, 900.0);
    let (available, width) = app.tab_strip_geometry();
    assert!(
        4.0 * (width + crate::tab_strip::SPACING) + crate::tab_strip::EDGE_INSET <= available + 0.1
    );
    let mut app = tab_fixture(2, 1600.0);
    let id = app.durable.cards[0].id;
    app.chrome_ui
        .user_titles
        .insert(id, "WWWWWWWWWWWWWWWWWWWW".into());
    app.workspace.resize_viewport(1600.0);
    drop(app.sync_chrome());
    let (_, width) = app.tab_strip_geometry();
    assert!(width >= measure_tab_title("WWWWWWWWWWWWWWWWWWWW") + 144.0);
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    struct TitleBounds(Option<iced::Rectangle>);
    impl Operation for TitleBounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            if text == "WWWWWWWWWWWWWWWWWWWW" {
                self.0 = Some(bounds);
            }
        }
    }
    let renderer = super::super::tests::headless_renderer();
    let mut header = app.column_header(id, true, width);
    let mut tree = Tree::new(header.as_widget());
    let size = iced::Size::new(width, design::PRIMARY_CONTROL_SIZE);
    let node =
        header
            .as_widget_mut()
            .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
    let mut title = TitleBounds(None);
    header
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut title);
    assert!(
        title.0.expect("actual mounted title text").width
            >= measure_tab_title("WWWWWWWWWWWWWWWWWWWW"),
        "the real title allocation must fit, after its icon, padding and controls"
    );
}

fn measure_column_header_bounds(
    app: &Cagents,
    id: CardId,
    focused: bool,
    width: f32,
    expected_title: &str,
) -> (HashMap<String, iced::Rectangle>, Option<iced::Rectangle>) {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation::Focusable},
    };
    struct HeaderBounds<'a> {
        widgets: HashMap<String, iced::Rectangle>,
        title: Option<iced::Rectangle>,
        expected_title: &'a str,
    }
    impl Operation for HeaderBounds<'_> {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if let Some(id) = id {
                self.widgets.insert(id.to_string(), bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if let Some(id) = id {
                self.widgets.insert(id.to_string(), bounds);
            }
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            if text == self.expected_title {
                self.title = Some(bounds);
            }
        }
    }
    let renderer = super::super::tests::headless_renderer();
    let mut header = app.column_header(id, focused, width);
    let mut tree = Tree::new(header.as_widget());
    let size = iced::Size::new(width, design::PRIMARY_CONTROL_SIZE);
    let node =
        header
            .as_widget_mut()
            .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
    let mut probe = HeaderBounds {
        widgets: HashMap::new(),
        title: None,
        expected_title,
    };
    header
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
    (probe.widgets, probe.title)
}

#[test]
fn focused_narrow_tab_keeps_compact_close_control_and_readable_title() {
    let mut app = tab_fixture(2, 1_000.0);
    let id = app.durable.cards[0].id;
    let unfocused = app.durable.cards[1].id;
    let title = "Automations";
    app.chrome_ui.user_titles.insert(id, title.into());
    app.chrome_ui.user_titles.insert(unfocused, title.into());
    drop(app.sync_chrome());

    let tab_id = card_control_id(id, "tab").to_string();
    let title_id = app.card_header_widget_id(id).to_string();
    let close_id = card_control_id(id, "close").to_string();
    let unfocused_close_id = card_control_id(unfocused, "close").to_string();

    // At rest the close control overlays on hover/focus via `row_end` and takes
    // zero resting width, so the focused tab keeps the exact same title width
    // as its unfocused neighbor while still exposing its compact close control
    // inside the tab bounds.
    for width in [96.0, 56.0] {
        let (widgets, text) = measure_column_header_bounds(&app, id, true, width, title);
        let (_, neighbor_text) = measure_column_header_bounds(&app, unfocused, false, width, title);
        let tab = widgets[&tab_id];
        let title_control = widgets[&title_id];
        let close = widgets
            .get(&close_id)
            .copied()
            .expect("focused narrow tab keeps its close control");
        assert_eq!(close.width, design::COMPACT_CONTROL_SIZE);
        assert_eq!(close.height, design::COMPACT_CONTROL_SIZE);
        assert!(
            (close.y - (design::PRIMARY_CONTROL_SIZE - design::COMPACT_CONTROL_SIZE) / 2.0).abs()
                < 0.1,
            "compact close control centers vertically in the tab: {close:?}"
        );
        assert!(close.x + close.width <= tab.x + tab.width + 0.1);
        assert!(
            (title_control.width - (tab.width - 2.0 * space::XS)).abs() < 0.5,
            "focused tab title spans the resting tab width without reserving close room at {width}"
        );
        assert_eq!(
            text.expect("focused title").width,
            neighbor_text.expect("neighbor title").width,
            "open tab's name is never truncated more than its neighbor at {width}"
        );
    }

    // Unfocused tabs mount hover actions down to COMPACT_HOVER_CLOSE_MIN_WIDTH
    // (84px) and omit them below that floor so narrow clicks select the tab.
    let (hover_at_floor, _) =
        measure_column_header_bounds(&app, unfocused, false, COMPACT_HOVER_CLOSE_MIN_WIDTH, title);
    let hover_close = hover_at_floor
        .get(&unfocused_close_id)
        .copied()
        .expect("unfocused tab mounts hover close control at 84px");
    assert_eq!(hover_close.width, design::COMPACT_CONTROL_SIZE);

    let (hover_below_floor, _) = measure_column_header_bounds(
        &app,
        unfocused,
        false,
        COMPACT_HOVER_CLOSE_MIN_WIDTH - 1.0,
        title,
    );
    assert!(
        !hover_below_floor.contains_key(&unfocused_close_id),
        "unfocused tab omits hover close control below 84px"
    );
}

#[test]
fn compact_focused_tab_reclaims_title_room_without_overlapping_close() {
    let mut app = tab_fixture(2, 1_200.0);
    let id = app.durable.cards[0].id;
    let unfocused = app.durable.cards[1].id;
    let title = "Automations";
    app.chrome_ui.user_titles.insert(id, title.into());
    app.chrome_ui.user_titles.insert(unfocused, title.into());
    drop(app.sync_chrome());

    let tab_id = card_control_id(id, "tab").to_string();
    let close_id = card_control_id(id, "close").to_string();

    let (widgets, text) =
        measure_column_header_bounds(&app, id, true, crate::tab_strip::SHRUNK_TAB_WIDTH, title);
    let (_, neighbor_text) = measure_column_header_bounds(
        &app,
        unfocused,
        false,
        crate::tab_strip::SHRUNK_TAB_WIDTH,
        title,
    );
    let tab = widgets[&tab_id];
    let close = widgets[&close_id];
    let text = text.expect("mounted compact title");

    // Hover/focus actions overlay via `row_end` instead of reserving resting
    // space, so both focused and unfocused 136px tabs give the title full room.
    assert_eq!(close.width, design::COMPACT_CONTROL_SIZE);
    assert_eq!(close.height, design::COMPACT_CONTROL_SIZE);
    assert!(close.x + close.width <= tab.x + tab.width + 0.1);
    assert_eq!(text.width, neighbor_text.expect("neighbor title").width);
    assert!(
        text.width >= 100.0,
        "compact 136px tab should leave full resting room for title, got {}",
        text.width
    );

    // Wide tabs (>= TAB_MIN_WIDTH) use dense hover actions and still keep the
    // exact same resting title width as unfocused tabs.
    let (wide_widgets, wide_text) =
        measure_column_header_bounds(&app, id, true, design::TAB_MIN_WIDTH, title);
    let (_, wide_neighbor) =
        measure_column_header_bounds(&app, unfocused, false, design::TAB_MIN_WIDTH, title);
    let wide_close = wide_widgets[&close_id];
    assert_eq!(wide_close.width, design::DENSE_ROW_HEIGHT);
    assert_eq!(wide_close.height, design::DENSE_ROW_HEIGHT);
    assert_eq!(
        wide_text.expect("mounted wide title").width,
        wide_neighbor.expect("wide neighbor title").width
    );
}

#[test]
fn tab_density_compacts_overflowing_rows_even_in_wide_workspaces() {
    for viewport in [900.0, 1500.0, 1600.0] {
        let mut app = tab_fixture(12, viewport);
        for card in app.durable.cards.iter() {
            app.chrome_ui
                .user_titles
                .insert(card.id, "A long conversation title".into());
        }
        drop(app.sync_chrome());
        let (available, width) = app.tab_strip_geometry();
        assert!(width < design::TAB_MIN_WIDTH, "{viewport}: compact tabs");
        assert!(
            width >= crate::tab_strip::SHRUNK_TAB_WIDTH,
            "{viewport}: tabs stay wide enough for ~12 letters ({width})"
        );
        let visible = ((available - crate::tab_strip::EDGE_INSET)
            / (width + crate::tab_strip::SPACING))
            .floor();
        assert!(visible >= if viewport >= 1500.0 { 8.0 } else { 4.0 });
        app.open_pane_inspector_now(app.workspace.focused().unwrap());
        assert_eq!(app.tab_strip_geometry(), (available, width));
    }
}

#[test]
fn tabs_shrink_continuously_past_the_rows_fit_boundary() {
    let mut app = tab_fixture(2, 900.0);
    let (_, comfortable) = app.tab_strip_geometry();
    assert!(
        comfortable >= design::TAB_MIN_WIDTH,
        "few tabs fit below 1100 px"
    );
    let (available, _) = app.tab_strip_geometry();
    let overhead = app.workspace.viewport_width() - available;
    let fitting =
        overhead + 2.0 * (comfortable + crate::tab_strip::SPACING) + crate::tab_strip::EDGE_INSET;
    app.workspace.resize_viewport(fitting + 0.5);
    assert_eq!(app.tab_strip_geometry().1, comfortable);
    // Just short of fitting, the tabs give up a sliver rather than
    // collapsing to a compact width.
    app.workspace.resize_viewport(fitting - 0.5);
    let (available, width) = app.tab_strip_geometry();
    assert!(width < comfortable && width > comfortable - 1.0, "{width}");
    assert!(
        (2.0 * (width + crate::tab_strip::SPACING) + crate::tab_strip::EDGE_INSET - available)
            .abs()
            < 0.01
    );
}

#[test]
fn a_wide_window_shares_its_strip_rather_than_leaving_it_empty() {
    // Seven tabs, one with a title long enough to want the widest tab,
    // in a window about 2,500 px wide: the user's report, where they
    // fell to 112 px and left most of the strip empty.
    let mut app = tab_fixture(7, 2_500.0);
    let first = app.durable.cards[0].id;
    app.chrome_ui.user_titles.insert(
        first,
        "codex-retry-the-workspace-snapshot-flake · cagents".into(),
    );
    drop(app.sync_chrome());
    let (available, width) = app.tab_strip_geometry();
    let row = 7.0 * (width + crate::tab_strip::SPACING) + crate::tab_strip::EDGE_INSET;
    assert!(width >= design::TAB_MIN_WIDTH, "{width}");
    assert!(
        (row - available).abs() < 0.01,
        "the row fills the strip ({row} of {available})"
    );
    // Every tab is wide enough for its title next to its mark and
    // controls, wherever the longest title had to give way.
    for card in &app.durable.cards {
        let chrome = &app.card_chrome[&card.id];
        if card.id != first {
            assert!(
                chrome.title_width + TAB_CHROME_WIDTH <= width,
                "{}",
                chrome.title
            );
        }
    }
}

#[test]
fn new_terminal_after_worktree_move_keeps_existing_numbers_distinct() {
    let mut app = tab_fixture(3, 1600.0);
    let moved = PathBuf::from("/moved-worktree");
    for card in &app.durable.cards {
        app.worktree_owners.insert(card.id, moved.clone());
    }
    let card = super::super::tests::terminal_card_state();
    let added = card.id;
    app.worktree_owners.insert(added, moved);
    Arc::make_mut(&mut app.durable).cards.insert(0, card);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_chrome());
    assert!(app.card_chrome[&added].title.ends_with("(4)"));
}

#[test]
fn new_terminal_after_scope_edit_uses_the_destination_counter() {
    let mut app = tab_fixture(6, 1600.0);
    let moved = app.durable.cards[2].id;
    assert_eq!(app.chrome_ui.terminal_ordinals[&moved], 3);

    let destination = PathBuf::from("/destination-worktree");
    let resident = super::super::tests::terminal_card_state();
    let resident_id = resident.id;
    let durable = Arc::make_mut(&mut app.durable);
    durable.card_scopes.insert(resident_id, destination.clone());
    durable.cards.push(resident);
    drop(app.sync_chrome());
    assert_eq!(app.chrome_ui.terminal_ordinals[&resident_id], 1);

    let cards_revision = app.durable.cards.revision();
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(moved, destination.clone());
    drop(app.sync_scoped_chrome(&[moved]));
    assert_eq!(app.durable.cards.revision(), cards_revision);

    let added = super::super::tests::terminal_card_state();
    let added_id = added.id;
    let durable = Arc::make_mut(&mut app.durable);
    durable.card_scopes.insert(added_id, destination.clone());
    durable.cards.insert(0, added);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_scoped_chrome(&[added_id]));

    assert_eq!(app.chrome_ui.terminal_ordinals[&resident_id], 1);
    assert_eq!(app.chrome_ui.terminal_ordinals[&moved], 3);
    assert_eq!(app.chrome_ui.terminal_ordinals[&added_id], 4);
    assert_eq!(app.chrome_ui.terminal_next_ordinals[&destination], 4);
}

#[test]
fn reported_terminal_titles_keep_osc_precedence_over_launch_fallbacks() {
    let mut app = tab_fixture(1, 1600.0);
    let id = app.durable.cards[0].id;
    if let CardKind::Terminal(session) = &mut Arc::make_mut(&mut app.durable).cards[0].kind {
        session.launch.working_directory = PathBuf::from("/repo/alpha");
    }
    for reported in ["alpha", "Terminal", "/repo/alpha"] {
        app.apply_reported_title(id, reported.into());
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&id].title, reported);
        assert!(app.core.window.header_title.starts_with(reported));
    }
}

#[test]
fn terminal_ordinals_survive_an_unrelated_tab_closing() {
    let mut app = tab_fixture(3, 1600.0);
    let survivor = app.durable.cards[2].id;
    let before = app.card_chrome[&survivor].title.clone();
    assert!(before.ends_with("(3)"), "{before}");
    assert_eq!(
        app.card_chrome[&survivor].number_suffix.as_deref(),
        Some(" (3)")
    );
    Arc::make_mut(&mut app.durable).cards.remove(0);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&survivor].title, before);
    assert_eq!(
        app.chrome_ui.terminal_ordinals.len(),
        2,
        "retired pane IDs must not accumulate in the ordinal cache"
    );
    let added = super::super::tests::terminal_card_state();
    let added_id = added.id;
    Arc::make_mut(&mut app.durable).cards.push(added);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_chrome());
    assert!(
        app.card_chrome[&added_id].title.ends_with("(4)"),
        "retiring an ID must preserve the worktree's next ordinal"
    );
    assert_eq!(app.card_chrome[&survivor].title, before);
}

/// A terminal's number tells apart tabs titled alike, and only those:
/// beside a title that already does, it reads as a count (#6770).
#[test]
fn only_terminals_titled_alike_show_their_numbers() {
    let mut app = tab_fixture(3, 1600.0);
    let ids: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
    for id in &ids {
        assert!(app.card_chrome[id].number_suffix.is_some());
    }
    // An agent names its tab; the shells beside it keep their numbers.
    app.apply_reported_title(ids[0], "agy · casmi".into());
    drop(app.sync_scoped_chrome(&[ids[0]]));
    assert_eq!(app.card_chrome[&ids[0]].title, "agy · casmi");
    assert_eq!(app.card_chrome[&ids[0]].number_suffix, None);
    assert!(app.card_chrome[&ids[1]].title.ends_with(" (2)"));
    // Once no other tab shares its title, a shell's number goes too.
    app.apply_reported_title(ids[1], "Offline-mode cleanup".into());
    drop(app.sync_scoped_chrome(&[ids[1]]));
    for (id, title) in ids
        .iter()
        .zip(["agy · casmi", "Offline-mode cleanup", "Terminal"])
    {
        assert_eq!(app.card_chrome[id].title, title);
        assert_eq!(app.card_chrome[id].number_suffix, None);
    }
    // Titled alike again, both show the numbers they always had, and
    // the scoped pass agrees with the full one.
    app.apply_reported_title(ids[1], "Terminal".into());
    drop(app.sync_scoped_chrome(&[ids[1]]));
    assert_eq!(app.card_chrome[&ids[1]].title, "Terminal (2)");
    assert_eq!(app.card_chrome[&ids[2]].title, "Terminal (3)");
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&ids[1]].title, "Terminal (2)");
    assert_eq!(app.card_chrome[&ids[2]].title, "Terminal (3)");
}

/// Shells in two directories of one checkout read alike where a row
/// drops the directory ("fish"), so their tabs keep their numbers.
#[test]
fn shells_alike_beside_their_checkout_show_their_numbers() {
    let mut app = tab_fixture(2, 1600.0);
    let ids: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
    let place = |app: &mut Cagents, id: CardId, directory: &str| {
        if let CardKind::Terminal(session) = &mut app.card_state_mut(id).unwrap().kind {
            session.launch.working_directory = PathBuf::from(directory);
        }
    };
    for (id, directory) in ids.iter().zip(["/repo/src", "/repo/docs"]) {
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(*id, PathBuf::from("/repo"));
        place(&mut app, *id, directory);
    }
    app.apply_reported_title(ids[0], "fish · src".into());
    app.apply_reported_title(ids[1], "fish · docs".into());
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&ids[0]].title, "fish · src (1)");
    assert_eq!(app.card_chrome[&ids[1]].title, "fish · docs (2)");
    // Elsewhere than the checkout, a row keeps the directory.
    place(&mut app, ids[1], "/elsewhere/docs");
    drop(app.sync_scoped_chrome(&[ids[1]]));
    assert_eq!(app.card_chrome[&ids[0]].title, "fish · src");
    assert_eq!(app.card_chrome[&ids[1]].title, "fish · docs");
}

#[test]
fn closed_panes_wear_no_chrome_and_keep_their_numbers() {
    let mut app = tab_fixture(3, 1600.0);
    let closed = app.durable.cards[0].id;
    let survivor = app.durable.cards[2].id;
    let before = app.card_chrome[&survivor].title.clone();
    // A long-lived workspace holds many more closed cards than open ones.
    let history = (0..40)
        .map(|_| {
            let mut card = super::super::tests::terminal_card_state();
            card.existence = super::super::project_ui::removed_existence("history");
            card
        })
        .collect::<Vec<_>>();
    Arc::make_mut(&mut app.durable).cards.extend(history);
    app.card_state_mut(closed).unwrap().existence =
        super::super::project_ui::removed_existence("closed by the test");
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views.chrome_cards_visited.set(0);
    drop(app.sync_chrome());
    assert_eq!(
        app.shared_views.chrome_cards_visited.get(),
        2,
        "only the open panes are dressed"
    );
    assert_eq!(app.card_chrome.len(), 2);
    assert!(!app.card_chrome.contains_key(&closed));
    assert_eq!(app.card_chrome[&survivor].title, before);
    assert_eq!(app.chrome_ui.terminal_ordinals[&closed], 1);
    assert_eq!(app.chrome_ui.terminal_ordinals.len(), 43);
    let added = super::super::tests::terminal_card_state();
    let added_id = added.id;
    Arc::make_mut(&mut app.durable).cards.push(added);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_chrome());
    assert!(
        app.card_chrome[&added_id].title.ends_with("(44)"),
        "closed terminals keep their numbers: {}",
        app.card_chrome[&added_id].title
    );
}

#[test]
fn a_closed_card_the_strip_still_holds_keeps_its_chrome() {
    let mut app = tab_fixture(2, 1600.0);
    let card = app.durable.cards[1].id;
    app.card_state_mut(card).unwrap().existence =
        super::super::project_ui::removed_existence("closed by the test");
    // Still dressed, and still kept current, by both projection paths.
    app.chrome_ui.user_titles.insert(card, "Renamed".into());
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].title, "Renamed");
    app.chrome_ui
        .user_titles
        .insert(card, "Renamed again".into());
    drop(app.sync_scoped_chrome(&[card]));
    assert_eq!(app.card_chrome[&card].title, "Renamed again");
    // Once the strip lets it go, neither path dresses it.
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_scoped_chrome(&[card]));
    assert!(!app.card_chrome.contains_key(&card));
    drop(app.sync_chrome());
    assert!(!app.card_chrome.contains_key(&card));
    assert_eq!(app.chrome_ui.terminal_ordinals[&card], 2);
}

/// A closed terminal has no chrome, so only the workspace changing
/// releases its number when the card leaves it; the next terminal still
/// counts on from the highest number given.
#[test]
fn a_closed_terminal_leaving_the_workspace_releases_its_number() {
    let mut app = tab_fixture(2, 1600.0);
    let mut history = super::super::tests::terminal_card_state();
    history.existence = super::super::project_ui::removed_existence("history");
    let history_id = history.id;
    Arc::make_mut(&mut app.durable).cards.push(history);
    drop(app.sync_chrome());
    assert_eq!(app.chrome_ui.terminal_ordinals[&history_id], 3);
    assert!(!app.card_chrome.contains_key(&history_id));
    let chrome = app.card_chrome.len();
    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|card| card.id != history_id);
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome.len(), chrome);
    assert!(!app.chrome_ui.terminal_ordinals.contains_key(&history_id));
    let added = super::super::tests::terminal_card_state();
    let added_id = added.id;
    Arc::make_mut(&mut app.durable).cards.push(added);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.sync_chrome());
    assert!(
        app.card_chrome[&added_id].title.ends_with("(4)"),
        "{}",
        app.card_chrome[&added_id].title
    );
}
use super::*;
use crate::app::pane_actions::{MenuFrom, PaneAction};

#[test]
fn pane_menu_hints_follow_configured_focused_target_only() {
    use widget::menu::Action as _;
    let id = CardId::new();
    let mut shortcuts = crate::settings::KeyboardShortcuts {
        close_focused_column: vec!["Ctrl+Alt+F5".into()],
        ..crate::settings::KeyboardShortcuts::default()
    };
    let chat = Some(workspace_widget::FocusedPane::Chat);
    let bindings = pane_actions::bindings(id, chat, false, &shortcuts);
    let (key, action) = bindings
        .iter()
        .find(|(_, action)| action.action == PaneAction::Close)
        .unwrap();
    assert!(key.matches(
        keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT,
        &keyboard::Key::Named(keyboard::key::Named::F5),
        None
    ));
    assert!(matches!(action.message(), Message::CloseCard(target) if target == id));
    assert!(pane_actions::bindings(id, None, false, &shortcuts).is_empty());
    shortcuts.close_focused_column.clear();
    assert!(
        !pane_actions::bindings(id, chat, false, &shortcuts)
            .values()
            .any(|action| action.action == PaneAction::Close)
    );
}

/// A terminal that keeps the keys shells use names only the shortcuts that
/// act there.
#[cfg(target_os = "linux")]
#[test]
fn a_terminals_pane_menu_names_the_shortcuts_that_work_in_it() {
    let id = CardId::new();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let key_of = |keeps_shell_keys, wanted| {
        pane_actions::bindings(
            id,
            Some(workspace_widget::FocusedPane::Terminal { keeps_shell_keys }),
            false,
            &shortcuts,
        )
        .into_iter()
        .find_map(|(key, action)| (action.action == wanted).then(|| key.to_string()))
    };
    assert!(key_of(false, PaneAction::Rename).is_some());
    assert!(key_of(true, PaneAction::Rename).is_none());
    let close = key_of(true, PaneAction::Close).expect("another chord closes it");
    assert!(close.contains("Shift"), "{close}");
}

/// Retain the actual Settings pane while rename and palette modals change.
/// Apply runtime operations to every real control in this same tree.
fn rename_fixture_view(app: &Cagents) -> Element<'_, Message> {
    widget::column::with_children(vec![
        app.card_view(app.workspace.focused().unwrap(), true, false),
        app.palette_surface()
            .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
        app.pane_rename_surface()
            .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
    ])
    .into()
}

fn rename_fixture_step(
    app: &Cagents,
    tree: &mut iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    task: Task<Message>,
    type_text: bool,
) -> Vec<Message> {
    use iced::advanced::{Layout, Shell, clipboard, layout, mouse};
    use iced::{Event, Rectangle, Size, futures::StreamExt};

    let mut element = rename_fixture_view(app);
    tree.diff(element.as_widget_mut());
    let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
    let node = element.as_widget_mut().layout(
        tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut messages = Vec::new();
    executor.block_on(async {
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            // Apply actual immediate runtime effects. Destination changes
            // also schedule maintenance timers; they are not the focus
            // contract and need not finish before typing into the widget.
            while let Ok(Some(action)) =
                tokio::time::timeout(Duration::from_millis(250), stream.next()).await
            {
                match action {
                    iced::runtime::Action::Widget(operation) => {
                        let mut next = Some(operation);
                        while let Some(mut operation) = next.take() {
                            element.as_widget_mut().operate(
                                tree,
                                Layout::new(&node),
                                renderer,
                                operation.as_mut(),
                            );
                            if let iced::advanced::widget::operation::Outcome::Chain(chained) =
                                operation.finish()
                            {
                                next = Some(chained);
                            }
                        }
                    }
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        messages.push(message);
                    }
                    iced::runtime::Action::Window(_) => {}
                    _ => panic!("unexpected runtime action in focus fixture"),
                }
            }
        }
    });
    executor.shutdown_background();
    if type_text {
        element.as_widget_mut().update(
            tree,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("x".into()),
                modified_key: keyboard::Key::Character("x".into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyX),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some("x".into()),
                repeat: false,
            }),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    messages
}

fn rename_test_app() -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(card, CardRuntime::Settings);
    app.card_state_mut(card).unwrap().kind = CardKind::Settings;
    app
}

#[test]
fn rename_dismissal_restores_retained_settings_input_and_preserves_title_policy() {
    use iced::advanced::widget::Tree;

    for dismissal in 0..3 {
        let mut app = rename_test_app();
        let card = app.workspace.focused().unwrap();
        let original = app.card_state(card).unwrap().title.clone();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
        let focus = iced::widget::operation::focus(crate::settings_widgets::search_id())
            .map(cosmic::Action::App);
        let before = rename_fixture_step(&app, &mut tree, &renderer, focus, true);
        assert!(before.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));

        let open = app.update_chrome(Action::Rename(card));
        let during = rename_fixture_step(&app, &mut tree, &renderer, open, true);
        assert!(during.iter().any(|message| matches!(
            message, Message::ChromeUi(Action::RenameChanged(value)) if value == "x"
        )));
        assert!(
            !during
                .iter()
                .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
        );
        let _ = app.update_chrome(Action::RenameChanged(" New name ".into()));
        let close = match dismissal {
            0 => {
                app.chrome_key_event(&keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                })
                .expect("rename handles Escape")
                .0
            }
            1 => app.update_chrome(Action::RenameCancel),
            _ => app.update_chrome(Action::RenameSubmit),
        };
        assert!(app.pane_rename_surface().is_none());
        assert_eq!(app.card_state(card).unwrap().title, original);
        assert_eq!(
            app.card_display_title(app.card_state(card).unwrap()),
            if dismissal == 2 {
                "New name"
            } else {
                &original
            }
        );
        let after = rename_fixture_step(&app, &mut tree, &renderer, close, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));
    }
}

#[test]
fn channel_rename_submit_restores_the_current_settings_input() {
    use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel};
    use iced::advanced::widget::Tree;

    let mut app = rename_test_app();
    let card = app.workspace.focused().unwrap();
    let channel = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: "Old channel".into(),
            title_source: ChannelTitleSource::Prompt,
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
    let open = app.update_chrome(Action::RenameChannel(channel));
    let during = rename_fixture_step(&app, &mut tree, &renderer, open, true);
    assert!(during.iter().any(|message| matches!(
        message, Message::ChromeUi(Action::RenameChanged(value)) if value == "x"
    )));
    let _ = app.update_chrome(Action::RenameChanged(" New channel ".into()));
    let submit = app.update_chrome(Action::RenameSubmit);
    assert!(app.pane_rename_surface().is_none());
    assert_eq!(app.workspace.focused(), Some(card));
    let state = app
        .durable
        .channels
        .iter()
        .find(|state| state.id == channel)
        .unwrap();
    assert_eq!(state.title, "New channel");
    assert_eq!(state.title_source, ChannelTitleSource::Manual);
    let after = rename_fixture_step(&app, &mut tree, &renderer, submit, true);
    assert!(after.iter().any(|message| matches!(
        message, Message::SettingsSearchChanged(value) if value == "x"
    )));
}

#[test]
fn blank_rename_submit_keeps_actual_input_focus() {
    use iced::advanced::widget::Tree;

    let mut app = rename_test_app();
    let card = app.workspace.focused().unwrap();
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
    let open = app.update_chrome(Action::Rename(card));
    let _ = rename_fixture_step(&app, &mut tree, &renderer, open, false);
    let _ = app.update_chrome(Action::RenameChanged(" ".into()));
    let submit = app.update_chrome(Action::RenameSubmit);
    assert!(app.pane_rename_surface().is_some());
    let after = rename_fixture_step(&app, &mut tree, &renderer, submit, true);
    assert!(after.iter().any(|message| matches!(
        message, Message::ChromeUi(Action::RenameChanged(value)) if value.ends_with('x')
    )));
    assert!(
        !after
            .iter()
            .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
    );
}

#[test]
fn a_blank_channel_rename_clears_only_a_given_name() {
    use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
    use crate::workspace_model::ModelEdit;
    let mut app = super::super::tests::context_inspector_test_app(true);
    let (tx, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = tx;
    for (title, source, given) in [
        ("Roadmap", ChannelTitleSource::Manual, true),
        ("From its conversation", ChannelTitleSource::Provider, false),
        ("", ChannelTitleSource::Manual, false),
    ] {
        let id = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
            id,
            project_id: ProjectId::new(),
            title: title.into(),
            title_source: source,
            ordinal: 0,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        }];
        if given {
            // Named in this window, and the registry has not answered.
            app.note_channel_retitle_queued(id, true);
        }
        assert_eq!(app.channel_is_named(id), given);
        drop(app.update_chrome(Action::RenameChannel(id)));
        // No conversation here names the channel, so the copy says what
        // clearing does without promising a name.
        let (placeholder, caption, submit) = app.channel_rename_copy(id, RenameDraft::Blank);
        assert_eq!(placeholder, "Channel name");
        assert_eq!(
            caption,
            "The channel takes its conversation's name once it has one."
        );
        assert_eq!(submit, given.then_some("Use automatic name"));
        assert_eq!(
            app.channel_rename_copy(id, RenameDraft::Named).1,
            if given {
                "Clear the name to use its conversation's name."
            } else {
                ""
            }
        );
        drop(app.update_chrome(Action::RenameChanged(" \t".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        if given {
            assert!(app.chrome_ui.rename.is_none());
            assert!(
                matches!(sent.as_slice(), [ModelEdit::RetitleChannel { id: channel, title }]
                    if *channel == id && title.is_empty()),
                "{sent:?}"
            );
            assert_eq!(app.durable.channels[0].title, "");
            assert!(!app.channel_is_named(id));
        } else {
            // Nothing to clear, so the draft stays open, as for a pane.
            assert!(app.chrome_ui.rename.is_some());
            assert!(sent.is_empty(), "{sent:?}");
            assert_eq!(app.durable.channels[0].title, title);
            assert_eq!(app.durable.channels[0].title_source, source);
            assert!(!app.channel_is_named(id));
            drop(app.update_chrome(Action::RenameCancel));
        }
    }
}

/// A channel only an agent named says so, offers to remove the agent's
/// name, lets the person keep it as their own by submitting it unchanged
/// (#7837), and takes the person's name over it.
#[test]
fn a_channel_an_agent_named_takes_the_persons_name_over_it() {
    use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
    use crate::workspace_model::ModelEdit;
    let mut app = super::super::tests::context_inspector_test_app(true);
    let (tx, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = tx;
    let id = ChannelId::new();
    Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
        id,
        project_id: ProjectId::new(),
        title: "Release".into(),
        title_source: ChannelTitleSource::Agent,
        ordinal: 0,
        shared: true,
        cards: Vec::new(),
        focused: None,
        checkout: None,
    }];
    app.channel_ui.agent_names.insert(id, "Release".into());
    assert_eq!(
        app.channel_rename_copy(id, RenameDraft::Blank),
        (
            "Channel name".into(),
            "The channel takes its conversation's name once it has one. An agent can name it again.",
            Some("Remove agent's name")
        )
    );
    assert_eq!(
        app.channel_rename_copy(id, RenameDraft::Named).1,
        "An agent named this channel. A name you give shows instead."
    );
    assert_eq!(
        app.channel_rename_copy(id, RenameDraft::AgentsName),
        (
            "Channel name".into(),
            "An agent named this channel. Keep the name to make it yours, or clear it to remove the agent's name.",
            Some("Keep name")
        )
    );

    // Clearing the field removes the agent's name through the daemon, not
    // the window's own model edits, which never change an agent's name.
    drop(app.update_chrome(Action::RenameChannel(id)));
    drop(app.update_chrome(Action::RenameChanged(String::new())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    assert!(requests.try_recv().is_err());
    assert_eq!(
        app.durable.channels[0].title_source,
        ChannelTitleSource::Agent,
        "the registry's edge renames it"
    );

    // Submitting the agent's name unchanged keeps it as the person's.
    drop(app.update_chrome(Action::RenameChannel(id)));
    assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Release");
    assert_eq!(
        app.rename_draft(RenameTarget::Channel(id), " Release "),
        RenameDraft::AgentsName
    );
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        matches!(sent.as_slice(), [ModelEdit::RetitleChannel { id: channel, title }]
            if *channel == id && title == "Release"),
        "{sent:?}"
    );
    assert_eq!(
        app.durable.channels[0].title_source,
        ChannelTitleSource::Manual
    );
    // Once it is the person's, the agent's matching name is an ordinary one.
    assert_eq!(
        app.rename_draft(RenameTarget::Channel(id), "Release"),
        RenameDraft::Named
    );

    drop(app.update_chrome(Action::RenameChannel(id)));
    drop(app.update_chrome(Action::RenameChanged("Shipping".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        matches!(sent.as_slice(), [ModelEdit::RetitleChannel { id: channel, title }]
            if *channel == id && title == "Shipping"),
        "{sent:?}"
    );
    assert_eq!(
        app.channel_rename_copy(id, RenameDraft::Blank),
        (
            "Release".into(),
            "The channel takes the name an agent gave it.",
            Some("Use agent's name")
        )
    );
}

#[test]
fn stale_rename_cancel_does_not_steal_focus_from_a_new_palette() {
    use iced::advanced::widget::Tree;

    let mut app = rename_test_app();
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
    let open = app.update_palette(palette_ui::Action::Open);
    let _ = rename_fixture_step(&app, &mut tree, &renderer, open, false);
    let late_cancel = app.update_chrome(Action::RenameCancel);
    let after = rename_fixture_step(&app, &mut tree, &renderer, late_cancel, true);
    assert!(after.iter().any(|message| matches!(
        message, Message::Palette(palette_ui::Action::Query(value)) if value == "x"
    )));
    assert!(
        !after
            .iter()
            .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
    );
}

#[test]
fn blank_pane_rename_keeps_the_draft_open_until_it_is_corrected() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    let original = app.card_state(id).unwrap().title.clone();
    for draft in ["", "   ", "\t\n"] {
        app.chrome_ui.rename = Some((RenameTarget::Pane(id), draft.into()));
        drop(app.update_chrome(Action::RenameSubmit));
        assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, draft);
        assert_eq!(app.card_state(id).unwrap().title, original);
    }
    app.chrome_ui.rename = Some((RenameTarget::Pane(id), original.clone()));
    drop(app.update_chrome(Action::RenameChanged(" New name ".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "New name"
    );
    // The card keeps its own title under the name.
    assert_eq!(app.card_state(id).unwrap().title, original);
}

/// Clearing a pane's name gives it back its own title (#3085), as
/// clearing a channel's gives it back its conversation's name.
#[test]
fn a_blank_pane_rename_clears_a_given_name() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    let own = app.card_state(id).unwrap().title.clone();
    drop(app.update_chrome(Action::Rename(id)));
    drop(app.update_chrome(Action::RenameChanged("Reviewer".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    app.chrome_ui.published_titles.insert(id);

    drop(app.update_chrome(Action::Rename(id)));
    assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Reviewer");
    let (placeholder, caption, submit) = app.pane_rename_copy(id, RenameDraft::Named);
    assert_eq!(placeholder, own);
    assert_eq!(caption, "Clear the name to use the pane's automatic title.");
    assert_eq!(submit, Some("Rename"));
    let (placeholder, caption, submit) = app.pane_rename_copy(id, RenameDraft::Blank);
    assert_eq!(placeholder, own);
    assert_eq!(caption, "The pane goes back to its automatic title.");
    assert_eq!(submit, Some("Use automatic name"));

    drop(app.update_chrome(Action::RenameChanged(" ".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    assert!(!app.chrome_ui.user_titles.contains_key(&id));
    assert!(!app.chrome_ui.published_titles.contains(&id));
    assert_eq!(app.card_display_title(app.card_state(id).unwrap()), own);
    assert_eq!(app.capture_window_view().user_titles.get(&id), None);

    // With no name to clear, a blank draft does nothing.
    drop(app.update_chrome(Action::Rename(id)));
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::Blank),
        (own.as_str().into(), "Name cannot be blank.", None)
    );
}

/// An agent's name shows under the person's: it titles a pane the
/// person has not named, and clearing the person's name shows it again.
/// The person may keep it as their own, or remove it (#7837).
#[test]
fn an_agents_pane_name_shows_until_the_person_names_the_pane() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let (tx, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = tx;
    let id = app.workspace.focused().unwrap();
    let own = app
        .card_automatic_title(app.card_state(id).unwrap())
        .into_owned();
    app.chrome_ui.agent_names.insert(id, "Lead".into());
    assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Lead");
    // Clearing the field removes the agent's name, revealing the pane's
    // automatic title.
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::Blank),
        (
            own.as_str().into(),
            "The pane goes back to its automatic title. An agent can name it again.",
            Some("Remove agent's name")
        )
    );
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::Named).1,
        "An agent named this pane. A name you give shows instead."
    );
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::AgentsName).1,
        "An agent named this pane. Keep the name to make it yours, or clear it to remove the agent's name."
    );
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::AgentsName).2,
        Some("Keep name")
    );
    drop(app.update_chrome(Action::Rename(id)));
    drop(app.update_chrome(Action::RenameChanged(" ".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    assert!(!app.chrome_ui.user_titles.contains_key(&id));
    assert!(
        requests.try_recv().is_err(),
        "the daemon removes it, not the window's own edits"
    );

    // Submitting the agent's name the field opened with makes it the
    // person's.
    drop(app.update_chrome(Action::Rename(id)));
    assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Lead");
    assert_eq!(
        app.rename_draft(RenameTarget::Pane(id), "Lead"),
        RenameDraft::AgentsName
    );
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(app.chrome_ui.rename.is_none());
    assert_eq!(
        app.chrome_ui.user_titles.get(&id).map(String::as_str),
        Some("Lead")
    );
    assert_eq!(
        app.rename_draft(RenameTarget::Pane(id), "Lead"),
        RenameDraft::Named
    );

    drop(app.update_chrome(Action::Rename(id)));
    drop(app.update_chrome(Action::RenameChanged("Mine".into())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Mine");
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::Named),
        (
            "Lead".into(),
            "Clear the name to use the one an agent gave it.",
            Some("Rename")
        )
    );
    assert_eq!(
        app.pane_rename_copy(id, RenameDraft::Blank),
        (
            "Lead".into(),
            "The pane takes the name an agent gave it.",
            Some("Use agent's name")
        )
    );

    drop(app.update_chrome(Action::Rename(id)));
    drop(app.update_chrome(Action::RenameChanged(String::new())));
    drop(app.update_chrome(Action::RenameSubmit));
    assert!(!app.chrome_ui.user_titles.contains_key(&id));
    assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Lead");
    // The agent's name is the registry's, which the window never saves.
    assert_eq!(app.capture_window_view().user_titles.get(&id), None);
}

/// A pane named before the card kept its own title took the name as its
/// title; clearing it shows what such a pane starts with rather than the
/// name again.
#[test]
fn a_name_the_card_also_took_is_forgotten_as_its_title_at_start() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    // The fixture's pane is a terminal.
    let id = app.workspace.focused().unwrap();
    app.card_state_mut(id).unwrap().title = "Old name".into();
    app.chrome_ui.user_titles.insert(id, "Old name".into());
    app.forget_names_taken_as_titles();
    assert_eq!(app.card_state(id).unwrap().title, "");
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "Old name"
    );
    // Its runtime's titles keep its own title current beneath the name.
    assert!(app.apply_reported_title(id, "fish · src".into()));
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "Old name"
    );
    assert_eq!(app.pane_rename_copy(id, RenameDraft::Blank).0, "fish · src");
    app.chrome_ui.rename = Some((RenameTarget::Pane(id), String::new()));
    drop(app.update_chrome(Action::RenameSubmit));
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "fish · src"
    );
    assert_eq!(untitled_card_title(&CardKind::Settings), "Settings");
}

#[test]
fn pane_rename_placeholder_uses_terminal_process_title_ordinal_and_editor_file_name() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    // An empty terminal title shows its process/directory title, not "Pane name".
    app.card_state_mut(first).unwrap().title.clear();
    let expected_process = match &app.card_state(first).unwrap().kind {
        CardKind::Terminal(session) => {
            Cagents::terminal_title_or_process(session, "", &session.launch.working_directory)
                .into_owned()
        }
        _ => panic!("expected terminal card"),
    };
    assert_eq!(
        app.pane_rename_copy(first, RenameDraft::Blank).0,
        expected_process
    );

    // When a second terminal in the same worktree scope shares the same
    // automatic title, naming the second terminal still shows its
    // disambiguated ordinal in the rename placeholder — including when the
    // worktree's place suffix is stripped for unchanneled terminals.
    let worktree = match &app.card_state(first).unwrap().kind {
        CardKind::Terminal(session) => session.launch.working_directory.clone(),
        _ => panic!("expected terminal card"),
    };
    app.known_worktree_roots.insert(worktree);
    let second = CardId::new();
    let mut second_card = app.card_state(first).unwrap().clone();
    second_card.id = second;
    second_card.title.clear();
    Arc::make_mut(&mut app.durable).cards.push(second_card);
    app.chrome_ui.terminal_ordinals.insert(first, 1);
    app.chrome_ui.terminal_ordinals.insert(second, 2);
    app.chrome_ui.user_titles.insert(second, "Deploy".into());
    drop(app.sync_chrome());
    assert_eq!(
        app.pane_rename_copy(second, RenameDraft::Blank).0,
        format!("{expected_process} (2)")
    );

    // An editor pane with an open file uses that file's basename in the
    // rename placeholder, even when renamed.
    let directory = tempfile::tempdir().unwrap();
    let file_path = directory.path().join("src/main.rs");
    std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    std::fs::write(&file_path, "fn main() {}\n").unwrap();
    let repo_id = CardId::new();
    let repo_view = crate::model::RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: directory.path().to_path_buf(),
        worktree: directory.path().to_path_buf(),
        selected_file: Some(PathBuf::from("src/main.rs")),
        reveal: None,
    };
    Arc::make_mut(&mut app.durable)
        .cards
        .push(crate::model::CardState {
            id: repo_id,
            kind: CardKind::Repository(repo_view.clone()),
            title: "Repository".into(),
            width_fraction: 0.5,
            existence: crate::model::Existence::Open,
            generation: 0,
        });
    let mut runtime = crate::repository_widget::RepositoryRuntime::new_directory(repo_view.clone());
    runtime.set_auto_save(false);
    let open = runtime.update(crate::repository_widget::RepositoryAction::OpenFile {
        card: repo_id,
        path: PathBuf::from("src/main.rs"),
    });
    assert!(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(runtime.settle_document_read(open))
    );
    app.cards
        .insert(repo_id, CardRuntime::Repository(Box::new(runtime)));
    app.chrome_ui.user_titles.insert(repo_id, "Entry".into());
    assert_eq!(
        app.pane_rename_copy(repo_id, RenameDraft::Blank).0,
        "main.rs"
    );
}

#[test]
fn pane_display_name_is_used_in_notices_unsaved_editors_and_legacy_window_view_migration() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    app.card_state_mut(id).unwrap().title = "Own terminal title".into();
    app.chrome_ui
        .user_titles
        .insert(id, "Release terminal".into());
    assert_eq!(app.unsaved_editor_name(id), "Release terminal");

    // A WindowView saved before `titles_separated` existed deserializes as
    // `false` (triggering one-time legacy cleanup), whereas a saved modern view
    // keeps `true` once `forgotten_titles` has drained.
    let saved = app.capture_window_view();
    assert!(saved.titles_separated);
    let mut value = serde_json::to_value(&saved).unwrap();
    value.as_object_mut().unwrap().remove("titles_separated");
    let legacy: WindowView = serde_json::from_value(value).unwrap();
    assert!(!legacy.titles_separated);

    app.chrome_ui.forgotten_titles.insert(id);
    assert!(!app.capture_window_view().titles_separated);
    app.chrome_ui.forgotten_titles.clear();

    let modern: WindowView = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
    assert!(modern.titles_separated);
}

#[test]
fn sidebar_toggle_keeps_the_users_choice_across_window_resizes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    for width in [900.0, 1199.0, 1200.0, 1600.0] {
        let _ = app.resize_main_window(width, 900.0);
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
        let _ = app.update_chrome(Action::ToggleProjects);
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
        let _ = app.resize_main_window(1600.0, 900.0);
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
        let _ = app.resize_main_window(width, 900.0);
        let _ = app.update_chrome(Action::ToggleProjects);
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
    }
}

#[test]
fn revealing_a_card_expands_the_sidebar() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let _ = app.resize_main_window(1000.0, 900.0);
    let _ = app.update_chrome(Action::ToggleProjects);
    assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
    let _ = app.update_chrome(Action::Reveal(card));
    assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
    assert!(!app.workspace_inputs_blocked());
}

fn focus_main_window(app: &mut Cagents, focused: bool) {
    app.core
        .set_main_window_id(Some(cosmic::iced::window::Id::RESERVED));
    let _ = app.update(Message::RefreshUi(
        super::super::refresh_ui::Action::Focused(cosmic::iced::window::Id::RESERVED, focused),
    ));
    assert_eq!(app.refresh_ui.focused, focused);
}

/// The expiry timer runs only while a confirmation is waiting to retire
/// and someone could be reading it: the window in the foreground and the
/// notices closed. Time spent otherwise is added back to the deadline. It
/// fires as a message that retires what is due.
#[test]
fn confirmations_retire_only_while_someone_could_read_them() {
    // A measurable pause, so a resume that shifted nothing cannot pass.
    let pause = || std::thread::sleep(Duration::from_millis(5));
    let mut app = super::super::tests::context_inspector_test_app(true);
    focus_main_window(&mut app, true);
    app.notices
        .record(TransientNotice::error(Raised::Background, "Still failing."));
    assert_eq!(
        app.notices.next_expiry(),
        None,
        "an idle window arms no timer"
    );
    let recorded = Instant::now();
    app.notices.record_at(
        TransientNotice::success(Raised::Background, "Account added."),
        recorded,
    );
    let due = recorded + NOTICE_SUCCESS_LIFETIME;
    assert_eq!(app.notices.next_expiry(), Some(due));

    let _ = app.update(Message::ChromeUi(Action::ToggleNotices));
    assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
    assert_eq!(
        app.notices.next_expiry(),
        None,
        "nothing retires while read"
    );
    let paused = app.notices.paused_at.expect("reading pauses the countdown");
    // A timer that fired just before the popup opened changes nothing.
    let _ = app.update(Message::ExpireNotices);
    assert_eq!(app.notices.len(), 2);
    assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
    pause();
    let before = Instant::now();
    let _ = app.update(Message::ChromeUi(Action::Close));
    let after = Instant::now();
    let resumed = app.notices.next_expiry().expect("the countdown resumes");
    // Moved on by exactly the pause, which ended inside the update.
    assert!(
        due + (before - paused) <= resumed && resumed <= due + (after - paused),
        "the time spent reading is not counted"
    );

    focus_main_window(&mut app, false);
    assert_eq!(app.notices.next_expiry(), None, "nothing retires unseen");
    let paused = app.notices.paused_at.expect("the background pauses it");
    let _ = app.update(Message::ExpireNotices);
    assert_eq!(app.notices.len(), 2);
    pause();
    let before = Instant::now();
    focus_main_window(&mut app, true);
    let after = Instant::now();
    let refocused = app.notices.next_expiry().expect("focus resumes it");
    assert!(
        resumed + (before - paused) <= refocused && refocused <= resumed + (after - paused),
        "time in the background is not counted"
    );

    // Backdated, so the repeat is already due when the timer fires.
    app.notices.record_at(
        TransientNotice::success(Raised::Background, "Account added."),
        recorded - NOTICE_SUCCESS_LIFETIME,
    );
    let _ = app.update(Message::ExpireNotices);
    assert_eq!(app.notices.len(), 1);
    assert_eq!(app.notices.severity(), Some(NoticeSeverity::Error));
    assert_eq!(app.notices.next_expiry(), None);
}

/// The header's notices control, and the focused pane's inspector
/// toggle below it, where the keyboard goes when the control does.
/// The header's notices control. The focused pane's inspector toggle,
/// where the keyboard goes when the control does, is mounted with the
/// pane in [`notice_focus_fixture`].
fn notice_header(app: &Cagents) -> Element<'_, Message> {
    widget::row::with_children(app.notice_control()).into()
}

fn notice_focus_fixture(app: &Cagents) -> Element<'_, Message> {
    widget::column::with_children(vec![
        notice_header(app),
        rename_fixture_view(app),
        app.dialog()
            .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
    ])
    .into()
}

/// Mounts the header as `app` now draws it, then applies `task`'s widget
/// operations to it, as the runtime does once an update has been drawn.
/// Returns the messages the task produced and the ids holding focus after.
fn apply_to_header(
    app: &Cagents,
    tree: &mut iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    task: Task<Message>,
) -> (Vec<Message>, Vec<String>) {
    use iced::advanced::widget::operation::{Focusable, Outcome};
    use iced::advanced::{Layout, layout, widget::Operation};
    use iced::{Rectangle, Size, futures::StreamExt};

    struct Focused(Vec<String>);
    impl Operation for Focused {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(&mut self, id: Option<&widget::Id>, _: Rectangle, state: &mut dyn Focusable) {
            if let Some(id) = id
                && state.is_focused()
            {
                self.0.push(id.to_string());
            }
        }
    }

    let mut element = notice_focus_fixture(app);
    tree.diff(element.as_widget_mut());
    let node = element.as_widget_mut().layout(
        tree,
        renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut messages = Vec::new();
    runtime.block_on(async {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        while let Ok(Some(action)) =
            tokio::time::timeout(Duration::from_millis(250), stream.next()).await
        {
            match action {
                iced::runtime::Action::Widget(operation) => {
                    let mut next = Some(operation);
                    while let Some(mut operation) = next.take() {
                        element.as_widget_mut().operate(
                            tree,
                            Layout::new(&node),
                            renderer,
                            operation.as_mut(),
                        );
                        if let Outcome::Chain(chained) = operation.finish() {
                            next = Some(chained);
                        }
                    }
                }
                iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                    messages.push(message);
                }
                _ => {}
            }
        }
    });
    runtime.shutdown_background();
    let mut focused = Focused(Vec::new());
    element
        .as_widget_mut()
        .operate(tree, Layout::new(&node), renderer, &mut focused);
    (messages, focused.0)
}

/// The notices control goes with the last notice, whatever removes it.
/// When it held the keyboard, the keyboard moves to the inspector toggle
/// beside it rather than to nowhere; otherwise it stays where it is.
#[test]
fn the_last_notice_going_moves_the_keyboard_off_its_control() {
    let toggle = |app: &Cagents| {
        card_control_id(app.workspace.focused().unwrap(), "inspector.toggle").to_string()
    };
    let control = widget::Id::new(NOTICES_CONTROL_ID).to_string();
    // A confirmation retiring on its timer, and a failure withdrawn by
    // the reader giving up on what failed.
    let removals: [(&str, fn(&mut Cagents) -> Task<Message>); 2] = [
        ("timer", |app| {
            app.notices.record_at(
                TransientNotice::success(Raised::Background, "Copied."),
                Instant::now() - NOTICE_SUCCESS_LIFETIME,
            );
            app.update(Message::ExpireNotices)
        }),
        ("link cancel", |app| {
            let _ = app.update(Message::AccountUi(
                super::super::account_ui::Action::LinkStart,
            ));
            let _ = app.update(Message::AccountUi(
                super::super::account_ui::Action::LinkReady {
                    key: uuid::Uuid::new_v4(),
                    result: Err(crate::control::RequestError::Failed(
                        "no credentials there".into(),
                    )),
                },
            ));
            // Pressed with the mouse, as the keyboard is on the control. A
            // cancel by key goes back to where the form was opened from.
            let beside = iced::Point::new(-10.0, -10.0);
            super::super::tests::click_at(app, beside);
            assert!(crate::interaction::pointer_pressed_last());
            app.update(Message::AccountUi(
                super::super::account_ui::Action::LinkCancel,
            ))
        }),
    ];
    for (path, remove) in removals {
        for holds_keyboard in [true, false] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            focus_main_window(&mut app, true);
            app.notices
                .record(TransientNotice::warning(Raised::Background, "Placeholder."));
            let renderer = super::super::tests::headless_renderer();
            let mut tree = iced::advanced::widget::Tree::new(notice_header(&app).as_widget());
            let target = if holds_keyboard {
                widget::Id::new(NOTICES_CONTROL_ID)
            } else {
                widget::Id::new("elsewhere")
            };
            let (_, focused) = apply_to_header(
                &app,
                &mut tree,
                &renderer,
                iced::widget::operation::focus(target),
            );
            assert_eq!(focused == [control.clone()], holds_keyboard, "{path}");
            app.notices.clear();

            let query = remove(&mut app);
            assert!(!app.has_chrome_notices(), "{path}");
            let (mut messages, _) = apply_to_header(&app, &mut tree, &renderer, query);
            assert!(
                matches!(messages.as_slice(), [Message::NoticeControlRetired]),
                "{path}: {messages:?}"
            );
            let moved = app.update(messages.pop().unwrap());
            assert!(app.notice_control().is_none(), "{path}");
            let (_, focused) = apply_to_header(&app, &mut tree, &renderer, moved);
            if holds_keyboard {
                assert_eq!(focused, [toggle(&app)], "{path}");
            } else {
                assert!(focused.is_empty(), "{path}: {focused:?}");
            }
        }
    }

    // A tree without the control answers nothing; the control still goes.
    let mut app = super::super::tests::context_inspector_test_app(true);
    focus_main_window(&mut app, true);
    app.notices.record_at(
        TransientNotice::success(Raised::Background, "Copied."),
        Instant::now() - NOTICE_SUCCESS_LIFETIME,
    );
    let query = app.update(Message::ExpireNotices);
    assert!(app.notice_control().is_some(), "kept for the query");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut messages = runtime.block_on(async {
        use cosmic::iced::futures::StreamExt;
        let mut messages = Vec::new();
        let mut stream = cosmic::iced::runtime::task::into_stream(query).unwrap();
        while let Some(action) = stream.next().await {
            match action {
                cosmic::iced::runtime::Action::Widget(operation) => drop(operation),
                cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                    messages.push(message);
                }
                _ => {}
            }
        }
        messages
    });
    assert!(
        matches!(messages.as_slice(), [Message::NoticeControlRetired]),
        "{messages:?}"
    );
    let _ = app.update(messages.pop().unwrap());
    assert!(app.notice_control().is_none());
}

#[test]
fn retiring_notices_never_take_focus_from_a_newer_keyboard_owner() {
    use iced::advanced::widget::Tree;

    // Interleave both before the widget operation and after its reply:
    // neither a stale focus query nor its cleanup may override new UI.
    for before_operation in [false, true] {
        for owner in ["palette", "rename", "dialog", "editor"] {
            let mut app = rename_test_app();
            focus_main_window(&mut app, true);
            app.notices.record_at(
                TransientNotice::success(Raised::Background, "Copied."),
                Instant::now() - NOTICE_SUCCESS_LIFETIME,
            );
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(notice_focus_fixture(&app).as_widget());
            let (_, focused) = apply_to_header(
                &app,
                &mut tree,
                &renderer,
                iced::widget::operation::focus(widget::Id::new(NOTICES_CONTROL_ID)),
            );
            assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
            let mut retirement = Some(app.update(Message::ExpireNotices));
            let mut replies = if before_operation {
                Vec::new()
            } else {
                apply_to_header(&app, &mut tree, &renderer, retirement.take().unwrap()).0
            };
            let (open, destination) = match owner {
                "palette" => (
                    app.update_palette(palette_ui::Action::Open),
                    widget::Id::new("palette.query"),
                ),
                "rename" => (
                    app.update_chrome(Action::Rename(app.workspace.focused().unwrap())),
                    widget::Id::new(RENAME_INPUT),
                ),
                "dialog" => {
                    // Mount the real confirmation without requesting any
                    // daemon operation; Cancel is an actual dialog widget.
                    app.daemon_health_ui.confirmation = true;
                    let destination = widget::Id::new("daemon-health.cancel");
                    (
                        iced::widget::operation::focus(destination.clone()),
                        destination,
                    )
                }
                _ => {
                    let destination = crate::settings_widgets::search_id();
                    (
                        iced::widget::operation::focus(destination.clone()),
                        destination,
                    )
                }
            };
            let (_, focused) = apply_to_header(&app, &mut tree, &renderer, open);
            assert_eq!(focused, [destination.to_string()], "{owner}");
            if let Some(retirement) = retirement {
                replies = apply_to_header(&app, &mut tree, &renderer, retirement).0;
            }
            assert!(matches!(
                replies.as_slice(),
                [Message::NoticeControlRetired]
            ));
            let cleanup = app.update(replies.pop().unwrap());
            let (_, focused) = apply_to_header(&app, &mut tree, &renderer, cleanup);
            assert_eq!(
                focused,
                [destination.to_string()],
                "{owner}, before operation: {before_operation}"
            );
        }
    }
}

#[test]
fn a_new_notice_cancels_the_pending_focus_handoff() {
    use iced::advanced::widget::Tree;

    let mut app = rename_test_app();
    focus_main_window(&mut app, true);
    app.notices.record_at(
        TransientNotice::success(Raised::Background, "Copied."),
        Instant::now() - NOTICE_SUCCESS_LIFETIME,
    );
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(notice_focus_fixture(&app).as_widget());
    let _ = apply_to_header(
        &app,
        &mut tree,
        &renderer,
        iced::widget::operation::focus(widget::Id::new(NOTICES_CONTROL_ID)),
    );
    let retirement = app.update(Message::ExpireNotices);
    app.notices.record(TransientNotice::warning(
        Raised::Background,
        "A newer report.",
    ));
    let (mut replies, focused) = apply_to_header(&app, &mut tree, &renderer, retirement);
    assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
    assert!(matches!(
        replies.as_slice(),
        [Message::NoticeControlRetired]
    ));
    let cleanup = app.update(replies.pop().unwrap());
    let (_, focused) = apply_to_header(&app, &mut tree, &renderer, cleanup);
    assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
    assert_eq!(app.notices.len(), 1);
}

/// The pointer still rests on the Switch control, whose tooltip is open,
/// when the notices popup opens from the header's other end.
#[test]
fn a_header_tooltip_does_not_hide_the_notices_popup() {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use iced::advanced::widget::{Id, Operation};
    #[derive(Default)]
    struct Shown(Vec<Id>);
    impl Operation for Shown {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&Id>, _: iced::Rectangle) {
            self.0.extend(id.cloned());
        }
    }
    let section = |id: &'static str| -> Element<'static, Message> {
        widget::popover(widget::text("anchor"))
            .popup(widget::container(widget::text(id)).id(Id::new(id)))
            .into()
    };
    let header: Element<'static, Message> = widget::header_bar()
        .start(section("tooltip"))
        .end(section("notices"))
        .into();
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        header,
        iced::Size::new(800.0, 600.0),
        Cache::new(),
        &mut renderer,
    );
    let mut shown = Shown::default();
    ui.operate(&renderer, &mut shown);
    for id in ["tooltip", "notices"] {
        assert!(shown.0.contains(&Id::new(id)), "{id} is drawn");
    }
}

/// #2203: the window controls show only icons, so each says what it does.
#[test]
fn the_window_controls_say_what_they_do() {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::Role;

    let renderer = crate::app::tests::headless_renderer();
    let names = |maximized: bool| -> Vec<Option<String>> {
        let mut header: Element<'static, Message> = widget::header_bar()
            .maximized(maximized)
            .on_minimize(Message::NativeWindowAction(cosmic::app::Action::Minimize))
            .on_maximize(Message::NativeWindowAction(cosmic::app::Action::Maximize))
            .on_close(Message::NativeWindowAction(cosmic::app::Action::Close))
            .into();
        let mut tree = Tree::new(header.as_widget());
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(800.0, 600.0)),
        );
        let nodes =
            header
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|node| node.node().role() == Role::Button)
            .map(|node| node.node().label().map(str::to_owned))
            .collect()
    };
    let named = |labels: [&str; 3]| labels.map(|label| Some(label.to_owned()));
    assert_eq!(names(false), named(["Minimize", "Maximize", "Close"]));
    assert_eq!(names(true), named(["Minimize", "Restore", "Close"]));
}

/// An icon found nowhere left an empty space where it stood.
#[test]
fn an_icon_found_nowhere_still_draws() {
    use cosmic::widget::icon::{Data, from_name};

    let named = || from_name("cagentsneverinstalled");
    assert!(named().found().is_none());
    let icon = named().handle();
    assert!(icon.symbolic, "it takes the color of the text beside it");
    assert!(matches!(
        icon.data,
        Data::Svg(svg) if matches!(
            svg.data(),
            iced::advanced::svg::Data::Bytes(bytes) if !bytes.is_empty()
        )
    ));
}

/// A computer without the COSMIC icons drew the window's close button empty.
#[test]
fn the_widgets_icons_need_no_icon_theme() {
    use cosmic::widget::icon::{Data, from_name};
    use iced::advanced::svg;

    fn names(directory: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                names(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                // The list of what is embedded, which draws nothing.
                && !path.ends_with("icon/bundle.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                found.extend(
                    source
                        .split('"')
                        .filter(|text| {
                            text.ends_with("-symbolic")
                                && text
                                    .bytes()
                                    .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                                && !text.starts_with('-')
                        })
                        .map(str::to_owned),
                );
            }
        }
    }

    let widgets =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/libcosmic/src/widget");
    let mut found = std::collections::BTreeSet::new();
    names(&widgets, &mut found);
    // Only the About page draws it, which cagents doesn't show, and COSMIC has
    // no such icon.
    found.remove("link-symbolic");
    assert!(found.contains("window-close-symbolic"), "{found:?}");

    // `found`, because what stands in for a missing one would hide it here.
    let missing: Vec<_> = found
        .into_iter()
        .filter(
            |name| match from_name(name.as_str()).found().map(|icon| icon.data) {
                Some(Data::Svg(handle)) => {
                    !matches!(handle.data(), svg::Data::Bytes(bytes) if !bytes.is_empty())
                }
                Some(Data::Image(_)) | None => true,
            },
        )
        .collect();
    assert!(missing.is_empty(), "not embedded: {missing:?}");
}

#[test]
fn showing_a_switch_failure_keeps_its_explanation_open() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.notices.record(TransientNotice::error(
        Raised::Background,
        "Native attachment failed.",
    ));
    let _ = app.update_chrome(Action::ShowNoticesFor(card));
    assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
    let focus = app.chrome_ui.focus_index;
    let _ = app.update_chrome(Action::ShowNoticesFor(card));
    assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
    assert_eq!(app.chrome_ui.focus_index, focus);
    let _ = app.update_chrome(Action::Close);
    assert_eq!(app.chrome_ui.popup, None);
}

#[test]
fn a_late_switch_failure_does_not_take_over_another_pane_or_dialog() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let source = app.workspace.focused().unwrap();
    app.notices.record(TransientNotice::error(
        Raised::Background,
        "Native attachment failed.",
    ));
    let next = super::super::tests::terminal_card_state();
    let destination = next.id;
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(next);
    durable.focused = Some(destination);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    let _ = app.update_chrome(Action::ShowNoticesFor(source));
    assert_eq!(app.chrome_ui.popup, None);
    assert_eq!(app.workspace.focused(), Some(destination));

    app.settings_ui.reset_confirm = true;
    let _ = app.update_chrome(Action::ShowNoticesFor(destination));
    assert_eq!(app.chrome_ui.popup, None);
    assert!(app.settings_ui.reset_confirm);
    app.settings_ui.reset_confirm = false;
    let _ = app.update_chrome(Action::ToggleNewTab);
    let _ = app.update_chrome(Action::ShowNoticesFor(destination));
    assert_eq!(app.chrome_ui.popup, Some(Popup::NewTab));
}

#[test]
fn restored_codex_status_is_an_icon_not_a_tab_or_window_name() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    for (title, expected) in [
        ("[ . ] Action Required | Fix parser", "Fix parser"),
        ("[ ! ] Action Required | Fix parser", "Fix parser"),
        ("[ ! ] Action Required", "Codex"),
    ] {
        let card = app.card_state_mut(id).unwrap();
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!();
        };
        session.launch.program = "codex".into();
        card.title = title.into();
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&id].title, expected);
        assert!(app.core.window.header_title.starts_with(expected));
    }
    let custom = "[ ! ] Action Required documentation";
    app.chrome_ui.user_titles.insert(id, custom.into());
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&id].title, custom);
    assert_eq!(app.core.window.header_title, custom);
}

#[test]
fn tab_reaches_every_control_in_the_notices_popup() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.notices
        .record(TransientNotice::warning(Raised::Background, "first"));
    app.notices
        .record(TransientNotice::error(Raised::Background, "second"));
    let _ = app.update_chrome(Action::ToggleNotices);
    let ring = app.popup_focus_ring(Popup::Notices);
    let ids: Vec<String> = app
        .notices
        .recent()
        .map(|entry| notice_dismiss_id(entry.id))
        .collect();
    assert_eq!(
        ring,
        [
            NOTICES_DISMISS_ALL_ID,
            NOTICES_CLOSE_ID,
            ids[0].as_str(),
            ids[1].as_str()
        ]
    );
    // Opening lands on close, and Tab walks on to each notice's Dismiss.
    assert_eq!(ring[app.chrome_ui.focus_index], NOTICES_CLOSE_ID);
    let tab = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Tab),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    let mut visited = Vec::new();
    for _ in 0..ring.len() {
        assert!(app.chrome_key_event(&tab).is_some());
        visited.push(ring[app.chrome_ui.focus_index].clone());
    }
    assert_eq!(
        visited,
        [
            ids[0].as_str(),
            ids[1].as_str(),
            NOTICES_DISMISS_ALL_ID,
            NOTICES_CLOSE_ID
        ]
    );

    // Dismissing the last notice from the keyboard keeps focus in the
    // popup, on what took its place.
    app.chrome_ui.focus_index = 3;
    let last = app.notices.recent().last().unwrap().id;
    let _ = app.update(Message::DismissNotice(last));
    assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
    assert_eq!(app.chrome_ui.focus_index, 2);
}

/// The copy control of a command a notice ends with is in Tab's ring,
/// after that notice's Dismiss (#4505).
#[test]
fn tab_reaches_the_copy_control_of_a_notice_command() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.notices.record(TransientNotice::warning(
        Raised::Background,
        "box was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh box cagents daemon status`.",
    ));
    app.notices.record(TransientNotice::warning(
        Raised::Background,
        "`/srv/repo` is not a directory",
    ));
    let _ = app.update_chrome(Action::ToggleNotices);
    // Newest first: the path, then the command.
    let ids: Vec<u64> = app.notices.recent().map(|entry| entry.id).collect();
    assert_eq!(
        app.popup_focus_ring(Popup::Notices),
        [
            NOTICES_DISMISS_ALL_ID.to_owned(),
            NOTICES_CLOSE_ID.to_owned(),
            notice_dismiss_id(ids[0]),
            notice_dismiss_id(ids[1]),
            notice_copy_id(ids[1]),
        ]
    );
}

#[test]
fn an_open_popup_owns_tab_until_it_closes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.notices
        .record(TransientNotice::warning(Raised::Background, "first"));
    app.core.set_keyboard_nav(true);
    let _ = app.update(Message::ChromeUi(Action::ToggleNotices));
    // The shell's traversal would move focus a second time per Tab.
    assert!(!app.core.keyboard_nav());
    let _ = app.update(Message::ChromeUi(Action::Close));
    assert!(app.core.keyboard_nav());

    // A shell that had its traversal off keeps it off.
    app.core.set_keyboard_nav(false);
    let _ = app.update(Message::ChromeUi(Action::ToggleNewTab));
    let _ = app.update(Message::ChromeUi(Action::Close));
    assert!(!app.core.keyboard_nav());
}

#[test]
fn terminal_find_native_enter_stays_with_the_focused_field_or_open_menu() {
    use cosmic::iced::{
        Event, Point, Size,
        advanced::{clipboard, widget::operation},
        event::Status,
        futures::StreamExt,
        mouse,
        runtime::{UserInterface, user_interface::Cache},
    };

    const WINDOW: Size = Size::new(600.0, 500.0);
    const ANCHOR: Point = Point::new(20.0, 16.0);

    #[derive(Default)]
    struct Clipboard(Vec<String>);

    impl iced::advanced::Clipboard for Clipboard {
        fn read_text(&self, _: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
            reply(None);
        }

        fn write(&mut self, kind: clipboard::Kind, contents: String) {
            if matches!(kind, clipboard::Kind::Standard) {
                self.0.push(contents);
            }
        }
    }

    struct Frames {
        cache: Cache,
        cursor: Point,
        find_bounds: Option<iced::Rectangle>,
        focused: Option<widget::Id>,
        clipboard: Clipboard,
    }

    impl Default for Frames {
        fn default() -> Self {
            Self {
                cache: Cache::new(),
                cursor: ANCHOR,
                find_bounds: None,
                focused: None,
                clipboard: Clipboard::default(),
            }
        }
    }

    fn frame(
        app: &Cagents,
        card: CardId,
        renderer: &mut cosmic::Renderer,
        frames: &mut Frames,
        events: &[Event],
        task: Task<Message>,
    ) -> (Vec<Status>, Vec<Message>) {
        // Use the actual pane tab and terminal find strip. The native
        // runtime dispatches the menu overlay before its focused field.
        let content = widget::column::with_children(vec![
            app.with_tab_menus(app.column_header(card, true, WINDOW.width)),
            app.terminal_find_view(card).unwrap(),
        ])
        .width(Length::Fill)
        .height(Length::Fill);
        let palette = app.palette_surface().map_or_else(
            || widget::Space::new().into(),
            |palette| {
                crate::interaction::click_away(
                    widget::container(crate::interaction::opaque(palette))
                        .align_x(Alignment::Center)
                        .padding(2.0 * design::HEADER_HEIGHT)
                        .width(Length::Fill),
                    Some(Message::Palette(palette_ui::Action::Dismiss)),
                )
            },
        );
        // As the window composes them: the keyboard stays with the
        // palette while it is open.
        let content =
            crate::interaction::focus_holding_layer(content.into(), palette, app.palette.is_open());
        let mut ui = UserInterface::build(
            content,
            WINDOW,
            std::mem::replace(&mut frames.cache, Cache::new()),
            renderer,
        );
        struct FindBounds {
            id: widget::Id,
            bounds: Option<iced::Rectangle>,
            focused: Option<widget::Id>,
        }
        impl iced::advanced::widget::Operation for FindBounds {
            fn traverse(
                &mut self,
                visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if id == Some(&self.id) {
                    self.bounds = Some(bounds);
                }
                if state.is_focused() {
                    self.focused = id.cloned();
                }
            }
        }
        let mut find = FindBounds {
            id: widget::Id::from(format!("terminal-find-{card}")),
            bounds: None,
            focused: None,
        };
        let mut messages = Vec::new();
        iced::futures::executor::block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    match action {
                        iced::runtime::Action::Widget(mut operation) => loop {
                            ui.operate(renderer, operation.as_mut());
                            match operation.finish() {
                                operation::Outcome::Chain(next) => operation = next,
                                _ => break,
                            }
                        },
                        iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                            messages.push(message);
                        }
                        _ => panic!("unexpected runtime effect in native key fixture"),
                    }
                }
            }
        });
        let cursor = mouse::Cursor::Available(frames.cursor);
        let (_, statuses) = ui.update(
            events,
            cursor,
            renderer,
            &mut frames.clipboard,
            &mut messages,
        );
        ui.operate(renderer, &mut find);
        frames.find_bounds = find.bounds;
        frames.focused = find.focused;
        frames.cache = ui.into_cache();
        (statuses, messages)
    }

    let key = |named, modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(named),
        modified_key: keyboard::Key::Named(named),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    enum Foreground {
        None,
        PaneMenu(usize),
        FindMenu,
        Palette,
    }
    let mut renderer = super::super::tests::headless_renderer();
    for (native_focus, remembered_focus, backwards, foreground) in [
        (false, false, false, Foreground::FindMenu),
        (false, false, false, Foreground::Palette),
        (true, true, false, Foreground::PaneMenu(3)),
        (true, true, false, Foreground::PaneMenu(1)),
        (true, false, false, Foreground::None),
        (true, false, true, Foreground::None),
        (true, true, false, Foreground::None),
        (true, true, true, Foreground::None),
        (false, true, false, Foreground::None),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.pane_inspectors = pane_inspector::PaneInspectors::default();
        let card = app.workspace.focused().unwrap();
        let directory = tempfile::tempdir().unwrap();
        app.cards.insert(
            card,
            CardRuntime::Terminal(super::super::tests::unconnected_surface(
                directory.path(),
                TerminalId::new(),
            )),
        );
        drop(app.handle_terminal_find(terminal_ui::Action::Query(card, "needle".into())));
        let find = app.terminal_ui.find.entry(card).or_default();
        find.open = true;
        find.focused = remembered_focus;
        find.matches = (0..3)
            .map(|row| crate::terminal::SearchMatch {
                start_row: row,
                start_column: 0,
                end_row: row,
                end_column: 6,
            })
            .collect::<Vec<_>>()
            .into();
        let mut frames = Frames::default();
        let focus = if native_focus {
            iced::widget::operation::focus(widget::Id::from(format!("terminal-find-{card}")))
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        let _ = frame(&app, card, &mut renderer, &mut frames, &[], focus);
        assert_eq!(
            app.terminal_ui.find[&card].focused, remembered_focus,
            "programmatic native focus does not update the remembered flag"
        );
        let find_menu = matches!(foreground, Foreground::FindMenu);
        let palette = matches!(foreground, Foreground::Palette);
        let recents = app.settings.palette_recents.clone();
        let menu_steps = match foreground {
            Foreground::None | Foreground::Palette => 0,
            Foreground::PaneMenu(steps) => steps,
            Foreground::FindMenu => 2,
        };
        if palette {
            let open = app.update(Message::Palette(palette_ui::Action::Open));
            let query = app.update(Message::Palette(palette_ui::Action::Query(
                "move pane left".into(),
            )));
            let (_, messages) = frame(
                &app,
                card,
                &mut renderer,
                &mut frames,
                &[],
                open.chain(query),
            );
            for message in messages {
                drop(app.update(message));
            }
            assert!(app.palette.is_open());
            assert!(app.workspace_inputs_blocked());
            assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));
            // The real palette floats below the exposed find field;
            // a click on that field only closes the palette, and the
            // field takes no keyboard from it.
            frames.cursor = frames.find_bounds.expect("native find field").center();
            for event in [
                Event::Mouse(mouse::Event::CursorMoved {
                    position: frames.cursor,
                }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ] {
                let (_, messages) = frame(
                    &app,
                    card,
                    &mut renderer,
                    &mut frames,
                    &[event],
                    Task::none(),
                );
                for message in messages {
                    drop(app.update(message));
                }
            }
            assert!(!app.palette.is_open(), "the click closes the palette");
            assert_ne!(
                frames.focused,
                Some(widget::Id::from(format!("terminal-find-{card}"))),
                "the find field beneath took no focus"
            );
            assert!(
                !app.terminal_ui.find[&card].focused,
                "the blocked find field keeps no focus"
            );
        }
        if find_menu {
            // Exercise the real text field's in-window context-menu
            // fallback. Native Wayland popup dispatch needs app evidence.
            frames.cursor = frames.find_bounds.expect("native find field").center();
            for event in [
                Event::Mouse(mouse::Event::CursorMoved {
                    position: frames.cursor,
                }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    keyboard::Modifiers::COMMAND,
                )),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character("a".into()),
                    modified_key: keyboard::Key::Character("a".into()),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyA),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::COMMAND,
                    text: None,
                    repeat: false,
                }),
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    keyboard::Modifiers::empty(),
                )),
            ] {
                let (statuses, messages) = frame(
                    &app,
                    card,
                    &mut renderer,
                    &mut frames,
                    std::slice::from_ref(&event),
                    Task::none(),
                );
                for message in messages {
                    drop(app.update(message));
                }
                if let Event::Keyboard(event) = event {
                    drop(app.update(Message::KeyEvent {
                        event,
                        captured: statuses == [Status::Captured],
                    }));
                }
            }
            assert!(
                app.terminal_ui.find[&card].focused,
                "ordinary click focused find"
            );
        }
        if menu_steps > 0 {
            for event in [
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
            ] {
                let (_, messages) = frame(
                    &app,
                    card,
                    &mut renderer,
                    &mut frames,
                    &[event],
                    Task::none(),
                );
                for message in messages {
                    drop(app.update(message));
                }
            }
            for _ in 0..menu_steps {
                let event = key(
                    keyboard::key::Named::ArrowDown,
                    keyboard::Modifiers::empty(),
                );
                let (statuses, messages) = frame(
                    &app,
                    card,
                    &mut renderer,
                    &mut frames,
                    &[Event::Keyboard(event.clone())],
                    Task::none(),
                );
                assert_eq!(statuses, [Status::Captured]);
                assert!(messages.is_empty(), "menu navigation emits no find command");
                drop(app.update(Message::KeyEvent {
                    event,
                    captured: true,
                }));
            }
        }
        let event = key(
            keyboard::key::Named::Enter,
            if backwards {
                keyboard::Modifiers::SHIFT
            } else {
                keyboard::Modifiers::empty()
            },
        );
        let (statuses, messages) = frame(
            &app,
            card,
            &mut renderer,
            &mut frames,
            &[Event::Keyboard(event.clone())],
            Task::none(),
        );
        for message in messages.iter().cloned() {
            drop(app.update(message));
        }
        // Include the real subscription after widget messages. Copy path
        // checks menu isolation without Rename's modal shielding it.
        drop(app.update(Message::KeyEvent {
            event,
            captured: statuses == [Status::Captured],
        }));
        assert_eq!(
            app.terminal_ui.find[&card].selected,
            if menu_steps > 0 || !native_focus {
                0
            } else if backwards {
                2
            } else {
                1
            },
            "only the field with native focus may step, exactly once; \
                 widget messages: {messages:?}, clipboard writes: {:?}, statuses: {statuses:?}",
            frames.clipboard.0,
        );
        if find_menu {
            assert_eq!(statuses, [Status::Captured]);
            assert!(messages.is_empty(), "the text menu owns Enter");
            assert_eq!(frames.clipboard.0, ["needle"], "Copy runs exactly once");
            assert!(app.terminal_ui.find[&card].focused);
        } else if palette {
            assert!(
                !messages
                    .iter()
                    .any(|message| matches!(message, Message::TerminalFind(_))),
                "the find field the press reached has no Enter to answer: {messages:?}"
            );
            // The click only closed the palette: it ran nothing, and
            // Enter after it runs nothing of the palette's either.
            assert!(!app.palette.is_open());
            assert_eq!(app.settings.palette_recents, recents);
            assert_eq!(app.workspace.focused(), Some(card));
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), [card]);
        } else if menu_steps > 0 {
            assert_eq!(statuses, [Status::Captured]);
            assert_eq!(messages.len(), 1, "Enter activates only one menu action");
            assert!(matches!(
                (&messages[0], menu_steps),
                (Message::ChromeUi(Action::Rename(target)), 1)
                    | (Message::ChromeUi(Action::CopyPath(target)), 3) if *target == card
            ));
        } else if native_focus {
            assert_eq!(statuses, [Status::Captured]);
            assert_eq!(messages.len(), 1, "Enter emits one find command");
            assert!(matches!(
                &messages[0],
                Message::TerminalFind(terminal_ui::Action::Next(target, previous))
                    if *target == card && *previous == backwards
            ));
        } else {
            assert!(messages.is_empty(), "remembered focus cannot claim Enter");
        }
    }
}

#[test]
fn terminal_activation_leaves_enter_for_the_input_surface() {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
    use cosmic::iced::{Event, Rectangle, Size};

    let app = super::super::tests::context_inspector_test_app(true);
    let renderer = super::super::tests::headless_renderer();
    let card = app.workspace.focused().unwrap();
    assert!(matches!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(_)
    ));
    for (target, title_activated) in [
        (workspace_widget::card_focus_id(card), false),
        (card_control_id(card, "title"), true),
    ] {
        let mut header = app.column_header(card, true, 320.0);
        let mut tree = Tree::new(header.as_widget());
        let viewport = Rectangle::with_size(Size::new(320.0, 40.0));
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        header.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut iced::advanced::widget::operation::focusable::focus::<()>(target),
        );
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        header.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert_eq!(shell.is_event_captured(), title_activated);
        drop(shell);
        assert_eq!(
            messages
                .iter()
                .any(|message| matches!(message, Message::FocusCard(id) if *id == card)),
            title_activated,
        );
    }
}

#[test]
fn chat_column_title_does_not_adopt_the_terminal_focus_id() {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
    use cosmic::iced::{Event, Rectangle, Size};

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let state = Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|state| state.id == card)
        .unwrap();
    let CardKind::Terminal(terminal) = &mut state.kind else {
        unreachable!();
    };
    terminal.launch.program = "codex".into();
    let session = chat_ui::conversion(terminal).expect("codex terminal converts");
    state.kind = CardKind::Chat(session);

    let renderer = super::super::tests::headless_renderer();
    for (target, title_activated) in [
        (workspace_widget::card_focus_id(card), false),
        (card_control_id(card, "title"), true),
    ] {
        let mut header = app.column_header(card, true, 320.0);
        let mut tree = Tree::new(header.as_widget());
        let viewport = Rectangle::with_size(Size::new(320.0, 40.0));
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        header.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut iced::advanced::widget::operation::focusable::focus::<()>(target.clone()),
        );
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        header.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert_eq!(
            shell.is_event_captured(),
            title_activated,
            "focus target {target:?} should activate the title: {title_activated}"
        );
    }
}

/// Escape, a popup's Close control, or its own control again return
/// the keyboard to the control that opened it; a press outside leaves
/// the keyboard where the press put it.
#[test]
fn dismissing_a_header_popup_returns_to_its_control() {
    use crate::app::tests::task_focuses;
    let mut app = super::super::tests::context_inspector_test_app(false);
    for (open, popup, control) in [
        (Action::ToggleNewTab, Popup::NewTab, TOOLBAR_FOCUS_ID),
        (Action::ToggleNotices, Popup::Notices, NOTICES_CONTROL_ID),
    ] {
        let control = widget::Id::new(control);
        drop(app.update_chrome(open.clone()));
        assert_eq!(app.chrome_ui.popup, Some(popup));
        let Message::ChromeUi(dismiss) = popup.close().dismiss() else {
            unreachable!()
        };
        assert!(matches!(&dismiss, Action::Dismiss(to) if *to == control));
        let task = app.update_chrome(dismiss);
        assert_eq!(app.chrome_ui.popup, None);
        assert_eq!(task_focuses(task, &control), (true, false), "{popup:?}");

        drop(app.update_chrome(open.clone()));
        let task = app.update_chrome(open.clone());
        assert_eq!(app.chrome_ui.popup, None);
        assert_eq!(
            task_focuses(task, &control),
            (true, false),
            "{popup:?} toggled"
        );

        drop(app.update_chrome(open));
        let task = app.update_chrome(Action::Close);
        assert_eq!(app.chrome_ui.popup, None);
        assert_eq!(
            task_focuses(task, &control),
            (false, true),
            "{popup:?} outside"
        );
    }
}

/// The tab's chat switch keeps its name when it can't be used and gives
/// the reason as its description, which is what its tooltip shows: a
/// disabled control's plain tooltip never opens.
#[test]
fn the_tabs_chat_switch_says_why_it_is_unavailable() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::Role;

    fn switch(app: &Cagents, card: CardId) -> (bool, Option<String>) {
        let renderer = super::super::tests::headless_renderer();
        let mut header = app.column_header(card, true, 320.0);
        let mut tree = Tree::new(header.as_widget());
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 40.0)),
        );
        let nodes =
            header
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let switches: Vec<_> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|entry| entry.node())
            .filter(|node| node.role() == Role::Button && node.label() == Some("Switch to chat"))
            .map(|node| (!node.is_disabled(), node.description().map(str::to_owned)))
            .collect();
        assert_eq!(switches.len(), 1, "one chat switch in the focused tab");
        switches.into_iter().next().unwrap()
    }

    let (app, card, _directory) = super::super::tests::live_agent_app("codex");
    assert_eq!(switch(&app, card), (true, None));

    let (app, card, _directory) = super::super::tests::live_codex_view_app();
    assert_eq!(switch(&app, card), (true, None));
}

/// A tab's name says its title, caption and marks, so its description holds
/// only what its tooltip adds: its status, and the news waiting in it.
#[test]
fn a_tabs_description_repeats_nothing_its_name_says() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

    fn tab(app: &Cagents, card: CardId) -> (String, String) {
        let renderer = super::super::tests::headless_renderer();
        let mut header = app.column_header(card, true, 320.0);
        let mut tree = Tree::new(header.as_widget());
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 40.0)),
        );
        let nodes =
            header
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let named = &app.card_chrome[&card].focused_name;
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|entry| entry.node())
            .find_map(|node| {
                let name = node
                    .label()
                    .filter(|name| name.starts_with(named.as_str()))?;
                Some((
                    name.to_owned(),
                    node.description().unwrap_or_default().to_owned(),
                ))
            })
            .expect("the tab's title control")
    }

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.chrome_ui.user_titles.insert(card, "Fix login".into());
    drop(app.sync_chrome());
    app.cards.insert(card, CardRuntime::Completed);
    let (name, description) = tab(&app, card);
    assert!(name.contains(" pane Fix login, "), "{name}");
    assert_eq!(description, "");

    app.cards.insert(card, CardRuntime::Loading);
    let status = app
        .tab_status(card, "Starting terminal\u{2026}")
        .expect("a loading pane has a status");
    assert_eq!(tab(&app, card).1, status.label);

    app.cards.insert(card, CardRuntime::Completed);
    app.sidebar_state.set_card_activity(
        card,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Question,
        ),
    );
    let marked = app.tab_attention(card).pane_description();
    let (name, description) = tab(&app, card);
    assert!(name.ends_with(&marked), "{name}");
    assert_eq!(description, "");

    app.sidebar_state.clear_agent_activity(card);
    app.sidebar_state
        .restore_unread_updates(std::collections::BTreeMap::from([(card, None)]));
    let (name, description) = tab(&app, card);
    assert!(name.ends_with(", Unread"), "{name}");
    assert!(!name.contains("1 unread chat"), "{name}");
    assert_eq!(description, "");
}

/// An `alert` while the page loads leaves it loading until it is answered.
#[cfg(target_os = "linux")]
#[test]
fn a_shrunk_tab_marks_what_a_loading_page_asks_rather_than_its_loading() {
    let (mut app, card) = super::super::tests::app_showing_a_page();
    let Some(CardRuntime::Browser(browser)) = app.cards.get_mut(&card) else {
        panic!("the pane has a browser");
    };
    browser.load_state = Some("interactive".into());
    let mark = |app: &Cagents, compact| {
        let status = app.tab_status(card, "Starting");
        super::status_mark(status.as_ref(), app.tab_attention(card), compact)
    };
    assert_eq!(mark(&app, true), Some(super::TabMark::Spinner));
    app.sidebar_state
        .set_page_dialogs(std::collections::BTreeSet::from([card]));
    assert_eq!(mark(&app, true), None);
    // A wider one shows both.
    assert_eq!(mark(&app, false), Some(super::TabMark::Spinner));
}

/// A chat's tab says that it is out of usage only where neither its
/// channel's row in the sidebar nor the line above its composer does.
#[test]
fn a_tab_marks_a_usage_limit_only_where_nothing_else_in_sight_does() {
    use super::super::chat_ui::{
        limit_wait::SaidOut,
        tests::{draft_chat, live_chat_for_provider},
    };
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, None);
    let beside = draft_chat(&mut app);
    let _ = app.workspace.resize_viewport(1_200.0);
    let _ = app.workspace.focus(card);
    app.sidebar_state
        .set_card_activity(card, Activity::new(Provider::Claude, ActivityState::Idle));
    app.sidebar_state.set_card_limited(card, true);
    let marked = |app: &Cagents| app.tab_attention(card).limited != 0;
    Arc::make_mut(&mut app.durable).channels.clear();
    app.set_projects_collapsed(false);
    assert!(marked(&app), "a chat in no channel has no row");

    let project = ProjectId::new();
    app.sidebar_model
        .projects
        .push(crate::sidebar::SidebarProject::new(
            project,
            crate::repository::RepositoryId::new(),
            "project".into(),
            "/w".into(),
            Vec::new(),
            Vec::new(),
        ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            id: ChannelId::new(),
            project_id: project,
            title: "Webhook retries".into(),
            title_source: ChannelTitleSource::Manual,
            ordinal: 0,
            shared: false,
            focused: Some(card),
            cards: vec![card, beside],
            checkout: None,
        });
    app.refresh_sidebar_channels();
    assert!(!marked(&app), "its row says it");

    let report = |app: &mut Cagents, state| {
        app.sidebar_state
            .set_card_activity(beside, Activity::new(Provider::Codex, state));
        app.refresh_sidebar_channels();
    };
    report(&mut app, ActivityState::Question);
    assert!(marked(&app), "its row marks the other chat's question");
    report(&mut app, ActivityState::Idle);
    assert!(!marked(&app));

    let fold = SidebarAction::ToggleProject(project);
    app.sidebar_state.apply(&fold);
    assert!(marked(&app), "a folded project draws no row for it");
    app.sidebar_state.apply(&fold);
    assert!(!marked(&app));

    for (query, listed) in [("webhook", true), ("invoices", false), ("", true)] {
        app.sidebar_state
            .apply(&SidebarAction::SearchChanged(query.into()));
        assert_eq!(marked(&app), !listed, "searching for {query:?}");
    }

    app.set_projects_collapsed(true);
    assert!(marked(&app), "the folded sidebar doesn't say which chat");

    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a chat");
    };
    runtime.wait_for_usage_for_test(SaidOut::Own);
    assert!(!marked(&app), "the line above its composer says it");
    assert_ne!(
        app.sidebar_state.card_attention(card).limited,
        0,
        "the sidebar keeps its mark"
    );
}

/// Each row in the new-tab menu keeps its own label as its accessible name,
/// and Editor is disabled with its reason whenever no project checkout is
/// available to browse.
#[test]
fn new_tab_menu_names_rows_and_disables_unavailable_editor() {
    use crate::model::{ProjectId, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::Role;

    fn rows(app: &Cagents) -> Vec<(Option<String>, bool, Option<String>)> {
        let renderer = super::super::tests::headless_renderer();
        let mut menu = app.new_tab_menu();
        let mut tree = Tree::new(menu.as_widget());
        let node = menu.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(design::COMMAND_POPOVER_WIDTH, 400.0)),
        );
        let nodes =
            menu.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|entry| entry.node())
            .filter(|node| node.role() == Role::Button)
            .map(|node| {
                (
                    node.label().map(str::to_owned),
                    node.is_disabled(),
                    node.description().map(str::to_owned),
                )
            })
            .collect()
    }

    let mut app = super::super::tests::context_inspector_test_app(false);
    let initial = rows(&app);
    let names: Vec<Option<&str>> = initial
        .iter()
        .map(|(label, _, _)| label.as_deref())
        .collect();
    assert_eq!(
        names,
        [
            Some("New chat"),
            Some("Resume chat"),
            Some("Terminal"),
            Some("Editor"),
            Some("Browser"),
        ]
    );
    assert!(
        initial
            .iter()
            .filter(|(label, _, _)| label.as_deref() != Some("Editor"))
            .all(|(_, disabled, _)| !disabled),
        "only Editor is disabled without a project: {initial:?}"
    );
    assert_eq!(
        initial[3],
        (
            Some("Editor".to_owned()),
            true,
            Some("Open a project to browse its files".to_owned()),
        )
    );

    let main = PathBuf::from("/repo");
    let feature = PathBuf::from("/repo/.worktrees/feature");
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "repo".into(),
        main.clone(),
        vec![
            SidebarWorktree::from_durable(WorktreeId::new(), main, Some("main".into())),
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                feature.clone(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    app.active_workspace = Some(feature);
    let with_project = rows(&app);
    assert_eq!(with_project[3].0.as_deref(), Some("Editor"));
    assert!(
        !with_project[3].1,
        "Editor is enabled once a project is open: {with_project:?}"
    );

    // With two projects and no active checkout, Editor waits again and says why.
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "other".into(),
        PathBuf::from("/other"),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            PathBuf::from("/other"),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.active_workspace = None;
    let ambiguous = rows(&app);
    assert_eq!(
        ambiguous[3],
        (
            Some("Editor".to_owned()),
            true,
            Some("Open a channel in the project you want to browse".to_owned()),
        )
    );
}

/// Hovering the Editor row in the new-tab menu opens its tooltip with its
/// shortcut even while disabled, naming why it waits underneath until a
/// project checkout is available.
#[test]
fn new_tab_menu_editor_tooltip_keeps_shortcut_and_unavailable_reason() {
    use crate::interaction::{RichTip, TipBody, tip_host};
    use crate::model::{ProjectId, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};
    use cosmic::iced::advanced::{
        Layout, Shell, clipboard, layout,
        widget::{Operation, Tree, operation::Focusable},
    };
    use cosmic::iced::{Event, Rectangle, Size, mouse, window};

    fn editor_tooltip(app: &Cagents) -> Option<TipBody<'static>> {
        struct EditorBounds(Option<Rectangle>);
        impl Operation for EditorBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn Focusable,
            ) {
                if id == Some(&widget::Id::new("chrome.new-tab.editor")) {
                    self.0 = Some(bounds);
                }
            }
        }

        let renderer = super::super::tests::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(design::COMMAND_POPOVER_WIDTH, 400.0));
        let mut element = tip_host(app.new_tab_menu().map(|_| None), true, Some);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut bounds = EditorBounds(None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
        let pointer = bounds.0.expect("Editor row in new-tab menu").center();
        let mut shown = None;
        let mut step = |event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(pointer),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            for tip in messages.into_iter().flatten() {
                shown = tip.map(|surface| surface.body);
            }
        };
        step(Event::Mouse(mouse::Event::CursorMoved {
            position: pointer,
        }));
        step(Event::Window(window::Event::RedrawRequested(
            Instant::now() + Duration::from_secs(2),
        )));
        shown
    }

    let mut app = super::super::tests::context_inspector_test_app(false);
    assert_eq!(
        editor_tooltip(&app),
        Some(TipBody::from(
            RichTip::new("New editor").note("Open a project to browse its files")
        ))
    );

    app.settings.keyboard_shortcuts.new_editor = vec!["Ctrl+Shift+E".into()];
    assert_eq!(
        editor_tooltip(&app),
        Some(TipBody::from(
            RichTip::new("New editor")
                .shortcut("Ctrl+Shift+E")
                .note("Open a project to browse its files")
        ))
    );

    let main = PathBuf::from("/repo");
    let feature = PathBuf::from("/repo/.worktrees/feature");
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "repo".into(),
        main.clone(),
        vec![
            SidebarWorktree::from_durable(WorktreeId::new(), main, Some("main".into())),
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                feature.clone(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    app.active_workspace = Some(feature);
    assert_eq!(
        editor_tooltip(&app),
        Some(TipBody::from(
            RichTip::new("New editor").shortcut("Ctrl+Shift+E")
        ))
    );

    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "other".into(),
        PathBuf::from("/other"),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            PathBuf::from("/other"),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.active_workspace = None;
    assert_eq!(
        editor_tooltip(&app),
        Some(TipBody::from(
            RichTip::new("New editor")
                .shortcut("Ctrl+Shift+E")
                .note("Open a channel in the project you want to browse")
        ))
    );
}

/// The Terminal row's description reflects where a new shell will open:
/// the Git worktree or checkout, the non-Git project folder, or the home or
/// starting folder when no project is open.
#[test]
fn new_tab_terminal_description_matches_where_the_shell_opens() {
    use crate::model::{ProjectId, ProjectKind, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let without_project = app.new_tab_terminal_description();
    assert!(
        !without_project.contains("worktree"),
        "without a project, Terminal must not mention a worktree: {without_project}"
    );
    if let Some(home) = crate::ui_controls::home_folder() {
        if STARTING_DIRECTORY.as_path() == home {
            assert_eq!(without_project, "Shell in your home folder");
        } else {
            assert_eq!(
                without_project,
                format!("Shell in {}", directory_label(&STARTING_DIRECTORY))
            );
        }
        app.active_workspace = Some(home.to_path_buf());
        assert_eq!(
            app.new_tab_terminal_description(),
            "Shell in your home folder"
        );
    }

    // Non-Git project folder.
    let notes = PathBuf::from("/tmp/notes");
    app.sidebar_model.projects.push(
        SidebarProject::new(
            ProjectId::new(),
            crate::repository::RepositoryId::new(),
            "notes".into(),
            notes.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    app.active_workspace = Some(notes);
    assert_eq!(app.new_tab_terminal_description(), "Shell in notes");

    // Git project worktree and main checkout.
    let main = PathBuf::from("/repo");
    let feature = PathBuf::from("/repo/.worktrees/feature");
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "repo".into(),
        main.clone(),
        vec![
            SidebarWorktree::from_durable(WorktreeId::new(), main.clone(), Some("main".into())),
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                feature.clone(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    app.active_workspace = Some(feature);
    assert_eq!(app.new_tab_terminal_description(), "Shell in feature");
    app.active_workspace = Some(main);
    assert_eq!(app.new_tab_terminal_description(), "Shell in repo");
}

/// The title bar separates app toolbar controls from OS window controls with a
/// hairline divider only when trailing window controls and end actions are both
/// rendered, and accounts for that divider in its width reservation.
#[test]
fn window_controls_divider_mounts_and_accounts_width_only_when_window_controls_show() {
    fn container_bounds(
        element: &mut Element<'_, Message>,
        width: f32,
    ) -> HashMap<String, iced::Rectangle> {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        use iced::{Rectangle, Size};
        struct Containers(HashMap<String, Rectangle>);
        impl Operation for Containers {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
                if let Some(id) = id {
                    self.0.insert(id.to_string(), bounds);
                }
            }
        }
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::new(width, 600.0), Size::new(width, 600.0)),
        );
        let mut containers = Containers(HashMap::new());
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut containers);
        containers.0
    }

    let mut app = tab_fixture(4, 1_200.0);
    app.core
        .set_main_window_id(Some(cosmic::iced::window::Id::RESERVED));
    let header_gap = f32::from(cosmic::theme::spacing().space_xxs);
    let divider_width = Cagents::workflow_header_divider_width();

    // Without an update control, `workflow_header` appends no empty spacer row.
    assert!(!app.has_update_control());
    assert_eq!(app.workflow_header().len(), 1);

    // 1. All window controls shown: divider mounts after the app controls.
    app.core.window.show_close = true;
    app.core.window.show_maximize = true;
    app.core.window.show_minimize = true;
    let all_controls_width = app.workspace_base_header_width();
    let (bounds, _) = mounted_header(&app, 1_200.0);
    let divider = bounds
        .get("chrome.window-controls-divider")
        .expect("trailing divider mounts when window controls are shown");
    let candidates = bounds["candidates.control"];
    assert!((divider.width - divider_width).abs() < 0.1, "{divider:?}");
    assert!(
        divider.x >= candidates.x + candidates.width,
        "divider {divider:?} should sit right of toolbar {candidates:?}"
    );

    // 2. Window controls disabled on the header or empty `end`: no divider.
    let mut undecorated = app.native_header(
        widget::Space::new().into(),
        Some(widget::Space::new().into()),
        false,
    );
    assert!(
        !container_bounds(&mut undecorated, 1_200.0).contains_key("chrome.window-controls-divider"),
        "undecorated header must not mount a trailing divider"
    );
    let mut empty_end = app.native_header(widget::Space::new().into(), None, true);
    assert!(
        !container_bounds(&mut empty_end, 1_200.0).contains_key("chrome.window-controls-divider"),
        "header with no end controls must not mount a trailing divider"
    );
    // They borrow the app, whose controls change next.
    drop((undecorated, empty_end));

    // 3. All `show_*` flags off (e.g., macOS traffic lights): no divider and
    //    exact width delta accounting.
    app.core.window.show_close = false;
    app.core.window.show_maximize = false;
    app.core.window.show_minimize = false;
    let hidden_width = app.workspace_base_header_width();
    let (bounds, _) = mounted_header(&app, 1_200.0);
    assert!(
        !bounds.contains_key("chrome.window-controls-divider"),
        "hidden window controls must not leave a dangling divider"
    );
    let active_count = 1
        + usize::from(cosmic::config::show_maximize())
        + usize::from(cosmic::config::show_minimize());
    let expected_all_delta = active_count as f32 * design::WINDOW_CONTROL_SIZE
        + active_count.saturating_sub(1) as f32 * header_gap
        + divider_width
        + header_gap;
    assert!(
        ((all_controls_width - hidden_width) - expected_all_delta).abs() < 0.01,
        "expected delta {expected_all_delta}, got {}",
        all_controls_width - hidden_width
    );

    // 4. Single close control: mounts divider only when `on_close` attaches
    //    (main window ID present), and reserves one button plus divider width.
    app.core.window.show_close = true;
    let one_control_width = app.workspace_base_header_width();
    let expected_one_delta = design::WINDOW_CONTROL_SIZE + divider_width + header_gap;
    assert!(
        ((one_control_width - hidden_width) - expected_one_delta).abs() < 0.01,
        "expected delta {expected_one_delta}, got {}",
        one_control_width - hidden_width
    );
    let (bounds, _) = mounted_header(&app, 1_200.0);
    assert!(bounds.contains_key("chrome.window-controls-divider"));

    app.core.set_main_window_id(None);
    let (bounds, _) = mounted_header(&app, 1_200.0);
    assert!(
        !bounds.contains_key("chrome.window-controls-divider"),
        "no dangling divider when close has no main window ID to bind"
    );
}

#[test]
fn rename_overlay_cycles_tab_through_its_controls_while_shell_nav_is_off() {
    use dialog_ui::tests::{enter_control, focus_after_key, key_press, shift_tab};

    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_keyboard_nav(true);
    let card = app.workspace.focused().unwrap();
    let _ = app.update(Message::ChromeUi(Action::Rename(card)));
    let _ = app.update(Message::ChromeUi(Action::RenameChanged("Build".into())));
    assert!(
        !app.core.keyboard_nav(),
        "shell Tab traversal stays off while the rename overlay owns the keyboard"
    );

    let input = widget::Id::new(RENAME_INPUT);
    let cancel = widget::Id::new(RENAME_CANCEL);
    let submit = widget::Id::new(RENAME_SUBMIT);
    let tab = key_press(keyboard::key::Named::Tab);
    let back = shift_tab();

    for (from, event, to) in [
        (&input, &tab, &cancel),
        (&cancel, &tab, &submit),
        (&submit, &tab, &input),
        (&input, &back, &submit),
        (&submit, &back, &cancel),
        (&cancel, &back, &input),
    ] {
        let (focused, captured) = focus_after_key(
            app.pane_rename_surface().expect("rename overlay"),
            from.clone(),
            event.clone(),
        );
        assert_eq!(focused.as_ref(), Some(to), "{from:?} with {event:?}");
        assert!(captured, "{from:?} with {event:?}");
    }

    // Arrows stay with the text field rather than stepping buttons.
    let (focused, _) = focus_after_key(
        app.pane_rename_surface().expect("rename overlay"),
        input.clone(),
        key_press(keyboard::key::Named::ArrowLeft),
    );
    assert_eq!(focused.as_ref(), Some(&input));

    // Both buttons can be activated from the keyboard once focused.
    assert!(matches!(
        enter_control(
            app.pane_rename_surface().expect("rename overlay"),
            cancel.clone(),
        ),
        Message::ChromeUi(Action::RenameCancel)
    ));
    assert!(matches!(
        enter_control(app.pane_rename_surface().expect("rename overlay"), submit),
        Message::ChromeUi(Action::RenameSubmit)
    ));

    // A blank draft on an unnamed pane disables Rename, so Tab skips it.
    let _ = app.update(Message::ChromeUi(Action::RenameChanged(String::new())));
    for (from, event, to) in [
        (&input, &tab, &cancel),
        (&cancel, &tab, &input),
        (&input, &back, &cancel),
        (&cancel, &back, &input),
    ] {
        let (focused, captured) = focus_after_key(
            app.pane_rename_surface().expect("rename overlay"),
            from.clone(),
            event.clone(),
        );
        assert_eq!(focused.as_ref(), Some(to), "blank {from:?} with {event:?}");
        assert!(captured, "blank {from:?} with {event:?}");
    }

    // The subscription's key handler does not fight the scope or close it.
    let _ = app.update(Message::KeyEvent {
        event: tab,
        captured: true,
    });
    assert!(app.pane_rename_surface().is_some());
    assert!(!app.core.keyboard_nav());

    let _ = app.update(Message::ChromeUi(Action::RenameCancel));
    assert!(app.pane_rename_surface().is_none());
    assert!(app.core.keyboard_nav());
}

#[test]
fn settings_reset_opened_over_palette_or_popup_restores_keyboard_nav() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.core.set_keyboard_nav(true);

    // Opened from the command palette, which closes as the confirmation opens.
    let _ = app.update(Message::Palette(palette_ui::Action::Open));
    assert!(!app.core.keyboard_nav());
    let _ = app.update(Message::Palette(palette_ui::Action::Run(
        palette_ui::MessageBox(Box::new(Message::ResetSettings)),
    )));
    assert!(app.settings_ui.reset_confirm);
    assert!(
        !app.core.keyboard_nav(),
        "the reset confirmation keeps shell Tab traversal off while open"
    );
    assert_eq!(app.settings_ui.reset_keyboard_nav, Some(true));
    let _ = app.update(Message::CancelResetSettings);
    assert!(!app.settings_ui.reset_confirm);
    assert!(
        app.core.keyboard_nav(),
        "cancelling the reset restores the reader's shell Tab traversal"
    );

    // Opened while the palette stays open underneath.
    let _ = app.update(Message::Palette(palette_ui::Action::Open));
    assert!(!app.core.keyboard_nav());
    let _ = app.update(Message::ResetSettings);
    assert!(app.settings_ui.reset_confirm);
    assert!(!app.core.keyboard_nav());
    assert_eq!(app.settings_ui.reset_keyboard_nav, Some(true));
    let _ = app.update(Message::CancelResetSettings);
    assert!(!app.settings_ui.reset_confirm);
    assert!(
        !app.core.keyboard_nav(),
        "the still-open palette keeps owning Tab until dismissed"
    );
    assert_eq!(app.chrome_ui.restore_keyboard_nav, Some(true));
    let _ = app.update(Message::Palette(palette_ui::Action::Dismiss));
    assert!(app.core.keyboard_nav());

    // An open menu takes the press aimed past it, so nothing is asked under it.
    let _ = app.update(Message::ChromeUi(Action::ToggleNewTab));
    assert_eq!(app.chrome_ui.popup, Some(Popup::NewTab));
    assert!(!app.core.keyboard_nav());
    let _ = app.update(Message::ResetSettings);
    assert!(!app.settings_ui.reset_confirm);
    assert_eq!(app.settings_ui.reset_keyboard_nav, None);
    let _ = app.update(Message::ChromeUi(Action::Close));
    assert!(app.core.keyboard_nav());

    // A shell that had keyboard navigation off keeps it off.
    app.core.set_keyboard_nav(false);
    let _ = app.update(Message::Palette(palette_ui::Action::Open));
    let _ = app.update(Message::Palette(palette_ui::Action::Run(
        palette_ui::MessageBox(Box::new(Message::ResetSettings)),
    )));
    assert!(!app.core.keyboard_nav());
    assert_eq!(app.settings_ui.reset_keyboard_nav, Some(false));
    let _ = app.update(Message::CancelResetSettings);
    assert!(!app.core.keyboard_nav());
}

#[test]
fn arrow_keys_step_focus_in_list_popups() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation},
    };
    use cosmic::iced::futures::StreamExt;

    #[derive(Default)]
    struct FocusProbe {
        total: usize,
        focused: Option<usize>,
    }

    impl Operation for FocusProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if !state.is_focus_stop() && !state.is_focused() {
                return;
            }
            if state.is_focused() {
                self.focused = Some(self.total);
            }
            self.total += 1;
        }
    }

    fn apply_task(
        element: &mut Element<'_, Message>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &cosmic::Renderer,
        task: Task<Message>,
    ) {
        iced::futures::executor::block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Widget(mut operation) = action {
                        loop {
                            element.as_widget_mut().operate(
                                tree,
                                Layout::new(node),
                                renderer,
                                operation.as_mut(),
                            );
                            match operation.finish() {
                                operation::Outcome::Chain(next) => operation = next,
                                _ => break,
                            }
                        }
                    }
                }
            }
        });
    }

    fn probe_focus(
        element: &mut Element<'_, Message>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &cosmic::Renderer,
    ) -> FocusProbe {
        let mut probe = FocusProbe::default();
        element
            .as_widget_mut()
            .operate(tree, Layout::new(node), renderer, &mut probe);
        probe
    }

    fn phone_scope_fixture(_: &Cagents, popup: Popup) -> Element<'_, Message> {
        widget::container(widget::column::with_children(vec![
            crate::ui_controls::button::primary("Pair a phone")
                .on_press(Message::ChromeUi(Action::Close))
                .into(),
            crate::ui_controls::button::secondary("Connection details")
                .on_press(Message::ChromeUi(Action::Close))
                .into(),
        ]))
        .id(popup.focus_scope().expect("phone popup has a scope"))
        .into()
    }

    fn assert_scope_popup(
        app: &mut Cagents,
        popup: Popup,
        element_for: for<'a> fn(&'a Cagents, Popup) -> Element<'a, Message>,
        down: &keyboard::Event,
        up: &keyboard::Event,
        shift_down: &keyboard::Event,
    ) {
        let open = app.open_chrome_popup(popup);
        let (captured_task, captured_projection) = app
            .chrome_key_event_captured(down, true)
            .expect("popup owns keys");
        assert_eq!(
            captured_task.units(),
            0,
            "{popup:?} respects captured arrow"
        );
        assert_eq!(captured_projection, Projection::Unchanged);
        let (shifted_task, shifted_projection) = app
            .chrome_key_event_captured(shift_down, false)
            .expect("popup owns keys");
        assert_eq!(shifted_task.units(), 0, "{popup:?} ignores modified arrow");
        assert_eq!(shifted_projection, Projection::Unchanged);

        let steps: Vec<(bool, Task<Message>)> = [false, false, true, true, true, false]
            .into_iter()
            .map(|backwards| {
                let event = if backwards { up } else { down };
                let (task, projection) = app
                    .chrome_key_event_captured(event, false)
                    .expect("popup handles arrow key");
                assert_eq!(projection, Projection::Unchanged, "{popup:?}");
                assert!(task.units() > 0, "{popup:?} steps focus on arrow key");
                (backwards, task)
            })
            .collect();

        let renderer = super::super::tests::headless_renderer();
        let mut element = element_for(app, popup);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(500.0, 900.0)),
        );
        apply_task(&mut element, &mut tree, &node, &renderer, open);
        let initial = probe_focus(&mut element, &mut tree, &node, &renderer);
        let total = initial.total;
        assert!(total >= 2, "{popup:?} has controls to step through");
        assert_eq!(initial.focused, Some(0), "{popup:?} opens on first control");

        let mut current = 0usize;
        for (backwards, task) in steps {
            let expected = if backwards {
                (current + total - 1) % total
            } else {
                (current + 1) % total
            };
            apply_task(&mut element, &mut tree, &node, &renderer, task);
            let after = probe_focus(&mut element, &mut tree, &node, &renderer);
            assert_eq!(
                after.focused,
                Some(expected),
                "{popup:?} backwards={backwards} from {current}"
            );
            current = expected;
        }
    }

    let down = dialog_ui::tests::key_press(keyboard::key::Named::ArrowDown);
    let up = dialog_ui::tests::key_press(keyboard::key::Named::ArrowUp);
    let shift_down = super::super::tests::KeyPress::named(keyboard::key::Named::ArrowDown)
        .shift(true)
        .event();

    // Device chooser popup.
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.devices = vec!["local".into(), "workstation".into()];
    assert_scope_popup(
        &mut app,
        Popup::Device,
        Cagents::chrome_popup_content,
        &down,
        &up,
        &shift_down,
    );

    // Accounts list popup.
    app.account_ui
        .set_cli_for_test(crate::agent::Provider::Claude, true);
    app.account_ui.set_answer_for_test(
        crate::agent::Provider::Claude,
        crate::account::UsageStatus::Ok,
        Some("one@example.test"),
    );
    app.account_ui
        .set_cli_for_test(crate::agent::Provider::Antigravity, true);
    app.account_ui.set_answer_for_test(
        crate::agent::Provider::Antigravity,
        crate::account::UsageStatus::Ok,
        Some("two@example.test"),
    );
    assert_scope_popup(
        &mut app,
        Popup::Accounts(crate::app::account_ui::PopupScope::All),
        Cagents::chrome_popup_content,
        &down,
        &up,
        &shift_down,
    );

    // Phone popup focus scope.
    assert_scope_popup(
        &mut app,
        Popup::Phone,
        phone_scope_fixture,
        &down,
        &up,
        &shift_down,
    );

    // Notices popup (focus-ring based).
    app.notices
        .record(TransientNotice::warning(Raised::Background, "first"));
    app.notices
        .record(TransientNotice::error(Raised::Background, "second"));
    let _ = app.update_chrome(Action::ToggleNotices);
    let ring = app.popup_focus_ring(Popup::Notices);
    assert_eq!(ring[app.chrome_ui.focus_index], NOTICES_CLOSE_ID);
    let ids: Vec<String> = app
        .notices
        .recent()
        .map(|entry| notice_dismiss_id(entry.id))
        .collect();
    for (event, expected) in [
        (&down, ids[0].as_str()),
        (&down, ids[1].as_str()),
        (&down, NOTICES_DISMISS_ALL_ID),
        (&up, ids[1].as_str()),
        (&up, ids[0].as_str()),
    ] {
        let (task, projection) = app
            .chrome_key_event_captured(event, false)
            .expect("notices handles arrow key");
        assert_eq!(projection, Projection::Unchanged);
        assert!(task.units() > 0);
        assert_eq!(ring[app.chrome_ui.focus_index], expected);
    }
    // Captured arrows and modified arrows leave Notices focus where it is.
    let index = app.chrome_ui.focus_index;
    let (captured_task, _) = app
        .chrome_key_event_captured(&down, true)
        .expect("notices owns keys");
    assert_eq!(captured_task.units(), 0);
    assert_eq!(app.chrome_ui.focus_index, index);
    let (shifted_task, _) = app
        .chrome_key_event_captured(&shift_down, false)
        .expect("notices owns keys");
    assert_eq!(shifted_task.units(), 0);
    assert_eq!(app.chrome_ui.focus_index, index);
}

#[test]
fn overflow_popup_reconciles_when_widening_and_rejects_toggle_when_wide() {
    let mut app = tab_fixture(4, 400.0);
    assert!(app.titlebar_overflow_folded());
    let _ = app.update_chrome(Action::ToggleOverflow);
    assert_eq!(app.chrome_ui.popup, Some(Popup::TitleBarOverflow));

    // Widening until the tools fit closes the overflow popover so focus is
    // never stranded in an unanchored menu.
    let generation = app.workspace_view_generation;
    drop(app.update(Message::Viewport {
        generation,
        event: WorkspaceViewportEvent::Resized(1_100.0),
    }));
    assert!(!app.titlebar_overflow_folded());
    assert_eq!(app.chrome_ui.popup, None);

    // Toggling overflow when the header is wide is a no-op.
    let _ = app.update_chrome(Action::ToggleOverflow);
    assert_eq!(app.chrome_ui.popup, None);

    // Narrowing again allows opening the overflow menu and running an action.
    drop(app.update(Message::Viewport {
        generation,
        event: WorkspaceViewportEvent::Resized(400.0),
    }));
    assert!(app.titlebar_overflow_folded());
    let _ = app.update_chrome(Action::ToggleOverflow);
    assert_eq!(app.chrome_ui.popup, Some(Popup::TitleBarOverflow));
    let _ = app.update_chrome(Action::RunOverflow(OverflowCommand::ToggleInspectors));
    assert_eq!(app.chrome_ui.popup, None);
}

#[test]
fn title_bar_tools_show_wherever_two_tabs_can_be_read_beside_them() {
    let shown = |app: &Cagents| !app.titlebar_overflow_folded();
    // Half a 1920 px screen with the projects beside it, and a laptop's
    // whole one: the tools are there, however many tabs there are.
    for width in [700.0, 940.0] {
        for count in [0, 1, 4, 20] {
            assert!(
                shown(&tab_fixture(count, width)),
                "{count} tabs in {width} px"
            );
        }
    }
    assert!(!shown(&tab_fixture(1, 400.0)));

    // At every width, tools that show leave two whole tabs beside them and a
    // notice, which neither folds them nor brings them back.
    let mut folded = 0;
    for width in (400..1_000).step_by(20) {
        let width = width as f32;
        let mut app = tab_fixture(4, width);
        // The header draws the window controls only for a window it knows.
        app.core
            .set_main_window_id(Some(cosmic::iced::window::Id::RESERVED));
        let before = shown(&app);
        app.notices
            .record(TransientNotice::warning(Raised::Background, "Something"));
        assert_eq!(shown(&app), before, "{width} px");
        if !before {
            folded += 1;
            continue;
        }
        let (bounds, strip) = mounted_header(&app, width);
        let second = app.workspace.order().nth(1).expect("a second tab");
        let tab = bounds[&card_control_id(second, "tab").to_string()];
        assert!(
            tab.x + tab.width <= strip.x + strip.width + 0.1,
            "{width} px cuts the second tab: {tab:?} in {strip:?}"
        );
    }
    assert!(folded > 0, "the narrowest windows fold the tools");
}

#[test]
fn a_project_is_renamed_or_takes_its_folders_name_back() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "fieldnotes".into(),
        "/code/fieldnotes/.git".into(),
        Vec::new(),
        Vec::new(),
    ));
    let target = RenameTarget::Project(project);
    drop(app.update_chrome(Action::RenameProject(project)));
    assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "fieldnotes");
    let (_, _, submit) = app.project_rename_copy(project, app.rename_draft(target, " "));
    assert_eq!(submit, None, "it has its folder's name");

    app.sidebar_model
        .projects
        .iter_mut()
        .find(|shown| shown.id == project)
        .unwrap()
        .set_name("Field notes".into());
    let (placeholder, _, submit) = app.project_rename_copy(project, app.rename_draft(target, " "));
    assert_eq!(
        (placeholder.as_ref(), submit),
        ("fieldnotes", Some("Use folder's name"))
    );
    drop(app.update_chrome(Action::RenameChanged("Notes".into())));
    let asked = app.update_chrome(Action::RenameSubmit);
    assert!(asked.units() > 0);
    assert!(!app.chrome_ui.is_renaming());
    assert_eq!(
        app.sidebar_model.project(project).unwrap().name,
        "Field notes",
        "the registry's edge renames it"
    );
}

#[test]
fn retained_workspace_chrome_header_skips_unchanged_frames_and_invalidates_on_change() {
    use iced::advanced::layout;
    use iced::advanced::widget::Tree;

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().expect("focused pane");
    let renderer = super::super::tests::headless_renderer();
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 600.0));

    let before = WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get);
    let mut element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
    let mut tree = Tree::new(element.as_widget());
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get) - before,
        1
    );

    // Unchanged frames reuse the retained header subtree without rebuilding.
    for _ in 0..5 {
        element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
        tree.diff(element.as_widget_mut());
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    assert_eq!(
        WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get) - before,
        1,
        "unchanged workspace_chrome frames must reuse retained header"
    );

    drop(element);

    // Hovering a tab invalidates and rebuilds the header once.
    drop(app.update_chrome(Action::HoverTab(Some(card))));
    element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
    tree.diff(element.as_widget_mut());
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get) - before,
        2,
        "tab hover change must invalidate retained header"
    );

    drop(element);

    // Opening and closing NewTab popup transitions cleanly to live and back to retained.
    drop(app.update_chrome(Action::ToggleNewTab));
    element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
    tree.diff(element.as_widget_mut());
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get) - before,
        2
    );

    drop(element);
    drop(app.update_chrome(Action::Close));
    element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
    tree.diff(element.as_widget_mut());
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        WORKSPACE_CHROME_HEADER_BUILDS.with(std::cell::Cell::get) - before,
        3
    );
}
