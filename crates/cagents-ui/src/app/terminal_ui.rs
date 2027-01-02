use cagents_terminal_client::{PendingInput, TerminalCommandRefusal};

use super::*;
use cagents_ui_transcript::chat_ui::text_copy::Intent;

/// The multiline paste question's answers.
const PASTE_CANCEL: &str = "terminal-paste-cancel";
const PASTE_CONFIRM: &str = "terminal-paste-confirm";

#[derive(Clone, Debug)]
pub enum Action {
    Open(CardId),
    Close(CardId),
    Query(CardId, String),
    Case(CardId),
    Next(CardId, bool),
    Focus(CardId, bool),
    Context(
        CardId,
        iced::Point,
        Option<crate::terminal::SearchMatch>,
        Option<Url>,
    ),
    /// Closes the card's menu, leaving the keyboard where it is.
    CloseContext(CardId),
    /// Escape closed the menu: the keyboard goes back to `opener`.
    DismissContext(CardId, widget::Id),
    Copy(CardId, String),
    CopySelection {
        card: CardId,
        selection: crate::terminal::SearchMatch,
        intent: Intent,
    },
    /// A selection was finished: its text goes to the primary selection.
    Selected(CardId, Option<crate::terminal::SearchMatch>),
    PasteClipboard(CardId),
    Paste(CardId, String),
    ConfirmPaste(CardId, bool),
    SelectAll(CardId),
    Clear(CardId),
    NewTerminal(CardId),
    OpenFolder(CardId),
    Refresh(CardId, u64),
}

/// Where the keyboard starts in the question about a paste of several lines.
pub(super) fn paste_focus() -> widget::Id {
    dialog_ui::Question::PasteMultipleLines.initial_focus(
        widget::Id::from(PASTE_CANCEL),
        widget::Id::from(PASTE_CONFIRM),
    )
}

pub(super) fn copy_selection(card: CardId, selection: crate::terminal::SearchMatch) -> Message {
    // Order the copy at the gesture. A native field can write its contents
    // within the same event batch, while app messages are still queued.
    Message::TerminalFind(Action::CopySelection {
        card,
        selection,
        intent: Intent::begin(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_find_rejects_delayed_results_for_its_current_request() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        app.terminal_ui.find.insert(
            card,
            Find {
                query: "needle".into(),
                request: 7,
                ..Find::default()
            },
        );
        app.terminal_search_results(
            card,
            7,
            "needle".into(),
            vec![crate::terminal::SearchMatch {
                start_row: 12,
                start_column: 0,
                end_row: 12,
                end_column: 6,
            }],
            true,
        );
        let find = &app.terminal_ui.find[&card];
        assert!(find.matches.is_empty());
        assert!(!find.truncated);
    }

    #[test]
    fn closing_find_stops_a_search_still_running() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let (handle, next_search) =
            cagents_terminal_client::HostedTerminalHandle::queued_searches_for_test(
                TerminalId::new(),
            );
        app.cards.insert(card, CardRuntime::Terminal(handle.into()));
        drop(app.handle_terminal_find(Action::Open(card)));
        drop(app.handle_terminal_find(Action::Query(card, "needle".into())));
        let running = std::iter::from_fn(&next_search).last().unwrap();
        assert_eq!(running.1, "needle");
        drop(app.handle_terminal_find(Action::Close(card)));
        let (request, query) = next_search().expect("closing supersedes the search");
        assert_ne!(request, running.0);
        assert!(query.is_empty());
    }

    /// The terminal's menu is the native menu's rows, not accent text
    /// buttons that hug their labels (#3442): each row is as wide as the
    /// menu, Copy waits for a selection, and a link adds its own actions.
    #[test]
    fn the_terminal_menu_draws_native_rows_with_copy_waiting_for_a_selection() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        use cosmic::iced::{Size, mouse};

        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let rows = |app: &Cagents| {
            let items = app.terminal_menu(card).expect("an open menu");
            let mut menu = crate::ui_controls::menu_rows(items);
            let mut tree = Tree::new(&menu);
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let node = menu.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1000.0)),
            );
            let nodes = menu.as_widget().a11y_nodes(
                layout::Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
                .map(|node| {
                    let node = node.node();
                    let bounds = node.bounds().expect("a placed row");
                    (
                        node.label().unwrap_or_default().to_owned(),
                        !node.is_disabled(),
                        bounds.x1 - bounds.x0,
                    )
                })
                .collect::<Vec<_>>()
        };
        app.terminal_ui.context = Some(Context {
            card,
            selection: None,
            link: Some(Url::parse("https://example.com/").unwrap()),
            point: iced::Point::ORIGIN,
            focus: None,
        });
        let menu = rows(&app);
        assert_eq!(
            menu.iter()
                .map(|(label, enabled, _)| (label.as_str(), *enabled))
                .collect::<Vec<_>>(),
            [
                ("Copy", false),
                ("Paste", true),
                ("Select all", true),
                ("Clear scrollback", true),
                ("Find", true),
                ("New terminal", true),
                ("Show in file manager", false),
                ("Open link", true),
                ("Copy link", true),
            ]
        );
        // Every row takes the width of the widest, "Show in file manager".
        assert!(
            menu.iter().all(|(_, _, width)| *width == 250.0),
            "every row is the menu's width: {menu:?}"
        );
        app.terminal_ui
            .working_directories
            .insert(card, PathBuf::from("/tmp/terminal-menu-folder"));
        app.terminal_ui.context = Some(Context {
            card,
            selection: Some(crate::terminal::SearchMatch {
                start_row: 0,
                start_column: 0,
                end_row: 0,
                end_column: 4,
            }),
            link: None,
            point: iced::Point::ORIGIN,
            focus: None,
        });
        let menu = rows(&app);
        assert_eq!(menu[0].0, "Copy");
        assert!(menu[0].1, "a selection can be copied");
        assert_eq!(menu.len(), 7, "no link, no link actions");
        assert_eq!(
            menu[5..7]
                .iter()
                .map(|(label, enabled, _)| (label.as_str(), *enabled))
                .collect::<Vec<_>>(),
            [("New terminal", true), ("Show in file manager", true)]
        );
        assert!(
            menu.iter().all(|(_, _, width)| *width == 250.0),
            "every row is the menu's width: {menu:?}"
        );
    }

    #[test]
    fn terminal_menu_new_terminal_and_open_folder_close_menu_and_use_working_directory() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = CardId::new();
        app.terminal_ui
            .working_directories
            .insert(card, directory.path().to_path_buf());
        app.terminal_ui.context = Some(Context {
            card,
            selection: None,
            link: None,
            point: iced::Point::ORIGIN,
            focus: None,
        });
        let props = app
            .terminal_context_menu_props(card)
            .expect("terminal context menu props");
        assert!(props.can_open_folder);
        let before = app.durable.cards.len();
        drop(app.handle_terminal_find(Action::NewTerminal(card)));
        assert!(app.terminal_ui.context.is_none());
        assert_eq!(app.durable.cards.len(), before + 1);
        let created = app.durable.cards.last().expect("new terminal card");
        assert!(matches!(
            &created.kind,
            CardKind::Terminal(session) if session.launch.working_directory == directory.path()
        ));

        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::default());
        app.terminal_ui.context = Some(Context {
            card,
            selection: None,
            link: None,
            point: iced::Point::ORIGIN,
            focus: None,
        });
        let task = app.handle_terminal_find(Action::OpenFolder(card));
        assert!(app.terminal_ui.context.is_none());
        assert!(
            iced::runtime::task::into_stream(task).is_some(),
            "it should schedule opening the terminal's working directory"
        );
    }

    /// Escape closes the menu before the terminal's program can take it,
    /// and opening the link from it closes it like its other rows.
    #[test]
    fn escape_and_the_link_row_close_the_terminal_menu() {
        use cosmic::iced::advanced::{Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Size, keyboard, mouse};

        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let link = Url::parse("https://example.com/").unwrap();
        app.terminal_ui.context = Some(Context {
            card,
            selection: None,
            link: Some(link.clone()),
            point: iced::Point::ORIGIN,
            focus: None,
        });
        let opener = app.card_keyboard_focus(card);
        {
            let items = app.terminal_menu(card).expect("an open menu");
            let mut menu = crate::ui_controls::escape_dismisses(
                crate::ui_controls::menu_rows(items),
                Message::TerminalFind(Action::DismissContext(card, opener.clone())),
            );
            let mut tree = Tree::new(&menu);
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let node = menu.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1000.0)),
            );
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            let escape = keyboard::Key::Named(keyboard::key::Named::Escape);
            menu.as_widget_mut().update(
                &mut tree,
                &iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: escape.clone(),
                    modified_key: escape,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                layout::Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &iced::Rectangle::with_size(Size::new(1000.0, 1000.0)),
            );
            assert!(shell.is_event_captured(), "the terminal never sees it");
            drop(shell);
            assert!(
                matches!(
                    messages.as_slice(),
                    [Message::TerminalFind(Action::DismissContext(dismissed, to))]
                        if *dismissed == card && *to == opener
                ),
                "Escape dismisses the menu, back to the terminal"
            );
        }
        let task = app.update(Message::TerminalFind(Action::DismissContext(
            card,
            opener.clone(),
        )));
        assert!(app.terminal_ui.context.is_none());
        assert_eq!(
            crate::app::tests::task_focuses(task, &opener),
            (false, true),
            "with its terminal gone, the keyboard stays where it is"
        );
        app.terminal_ui.context = Some(Context {
            card,
            selection: None,
            link: Some(link.clone()),
            point: iced::Point::ORIGIN,
            focus: None,
        });
        drop(app.update(Message::OpenLink(
            card,
            link,
            settings::LinkOpenGesture::ControlClick,
        )));
        assert!(
            app.terminal_ui.context.is_none(),
            "the link row closes the menu"
        );
    }

    /// The menu belongs to the pane that was focused when it opened: once
    /// another takes focus, by keyboard or otherwise, it closes, and until
    /// then a viewport update leaves it open.
    #[test]
    fn the_terminal_menu_closes_once_another_pane_takes_focus() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let focused = app.workspace.focused().expect("a focused pane");
        let open = |focus| Context {
            card: focused,
            selection: None,
            link: None,
            point: iced::Point::ORIGIN,
            focus,
        };
        app.terminal_ui.context = Some(open(Some(focused)));
        app.reconcile_terminal_context();
        assert!(
            app.terminal_ui.context.is_some(),
            "focus left alone leaves the menu open"
        );
        app.terminal_ui.context = Some(open(Some(CardId::new())));
        app.reconcile_terminal_context();
        assert!(
            app.terminal_ui.context.is_none(),
            "focus moved off the pane it opened with"
        );
    }

    /// A right click on a terminal while another's menu is open opens the
    /// new menu before that press closes the old one: the close is the old
    /// terminal's, and must not take the new menu with it.
    #[test]
    fn closing_one_terminals_menu_leaves_anothers_open() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (old, new) = (CardId::new(), CardId::new());
        let opener = app.card_keyboard_focus(old);
        app.terminal_ui.context = Some(Context {
            card: new,
            selection: None,
            link: None,
            point: iced::Point::ORIGIN,
            focus: None,
        });
        drop(app.handle_terminal_find(Action::CloseContext(old)));
        drop(app.handle_terminal_find(Action::DismissContext(old, opener)));
        assert!(app.terminal_ui.context.is_some(), "the new menu stays open");
        drop(app.handle_terminal_find(Action::CloseContext(new)));
        assert!(app.terminal_ui.context.is_none());
    }

    fn output_snapshot(sequence: u64) -> crate::terminal::RenderSnapshot {
        crate::terminal::RenderSnapshot {
            activity: Some(crate::model::TerminalOutputActivity {
                sequence,
                last_output_at_unix_ms: 0,
            }),
            columns: 80,
            rows: 24,
            ..crate::terminal::RenderSnapshot::empty()
        }
    }

    #[test]
    fn live_find_coalesces_output_and_refreshes_the_latest_content() {
        let first = SearchContent::of(&output_snapshot(1));
        let mut find = Find {
            open: true,
            query: "needle".into(),
            searched_content: Some(first),
            ..Find::default()
        };
        assert_eq!(find.schedule_refresh(first), None);
        let second = SearchContent::of(&output_snapshot(2));
        let pending = find.schedule_refresh(second).unwrap();
        let latest = SearchContent::of(&output_snapshot(3));
        assert_eq!(find.schedule_refresh(latest), None);
        assert!(find.begin_refresh(pending, latest));
        assert_eq!(find.searched_content, Some(latest));
        assert!(!find.unanswered);
        assert_eq!(find.schedule_refresh(latest), None);
        assert!(!find.begin_refresh(pending, latest));
        assert!(
            find.schedule_refresh(SearchContent::of(&output_snapshot(4)))
                .is_some()
        );
    }

    #[test]
    fn live_find_observes_reflow_but_ignores_viewport_and_frame_changes() {
        let mut snapshot = output_snapshot(7);
        let original = SearchContent::of(&snapshot);
        let mut find = Find {
            open: true,
            query: "needle".into(),
            searched_content: Some(original),
            ..Find::default()
        };
        snapshot.generation += 1;
        snapshot.scroll.offset = 20;
        assert_eq!(find.schedule_refresh(SearchContent::of(&snapshot)), None);
        snapshot.columns = 40;
        let pending = find.schedule_refresh(SearchContent::of(&snapshot)).unwrap();
        assert!(find.begin_refresh(pending, SearchContent::of(&snapshot)));
        snapshot.rows = 12;
        let pending = find.schedule_refresh(SearchContent::of(&snapshot)).unwrap();
        assert!(find.begin_refresh(pending, SearchContent::of(&snapshot)));
        snapshot.scroll.total += 1;
        assert!(
            find.schedule_refresh(SearchContent::of(&snapshot))
                .is_some()
        );
    }

    #[test]
    fn live_find_rejects_stale_timers_and_does_not_search_empty_or_closed_queries() {
        let changed = SearchContent::of(&output_snapshot(2));
        let mut find = Find {
            open: true,
            query: "needle".into(),
            ..Find::default()
        };
        let stale = find.schedule_refresh(changed).unwrap();
        find.invalidate_refresh();
        assert!(!find.begin_refresh(stale, changed));
        find.query.clear();
        assert_eq!(find.schedule_refresh(changed), None);
        find.query = "needle".into();
        let stale = find.schedule_refresh(changed).unwrap();
        find.open = false;
        assert!(!find.begin_refresh(stale, changed));
        assert_eq!(find.schedule_refresh(changed), None);
    }

    #[test]
    fn background_find_results_preserve_the_selected_match_and_do_not_steal_focus() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let matched = |row| crate::terminal::SearchMatch {
            start_row: row,
            start_column: 0,
            end_row: row,
            end_column: 6,
        };
        app.terminal_ui.find.insert(
            card,
            Find {
                open: true,
                query: "needle".into(),
                request: 7,
                matches: vec![matched(10), matched(20)].into(),
                selected: 1,
                ..Find::default()
            },
        );
        app.terminal_search_results(
            card,
            7,
            "needle".into(),
            vec![matched(5), matched(10), matched(20), matched(30)],
            false,
        );
        let find = &app.terminal_ui.find[&card];
        assert_eq!(find.selected, 2);
        assert_eq!(find.matches[find.selected], matched(20));
        assert!(!find.focused);

        let find = app.terminal_ui.find.get_mut(&card).unwrap();
        find.request = 8;
        app.terminal_search_results(card, 8, "needle".into(), vec![matched(30)], false);
        assert_eq!(app.terminal_ui.find[&card].selected, 0);
        assert_eq!(app.terminal_ui.find[&card].matches.len(), 1);
    }

    fn at(row: u64) -> crate::terminal::SearchMatch {
        crate::terminal::SearchMatch {
            start_row: row,
            start_column: 0,
            end_row: row,
            end_column: 6,
        }
    }

    /// A view of 20 rows from `top` in a terminal of 10,000 rows, the first
    /// 100 of which are gone.
    fn view(top: u64) -> crate::terminal::ScrollSnapshot {
        crate::terminal::ScrollSnapshot {
            total: 9_900,
            offset: top - 100,
            len: 20,
            pruned: 100,
            ..Default::default()
        }
    }

    #[test]
    fn a_search_starts_at_the_newest_match_in_view_or_above_it() {
        let matches = [at(110), at(150), at(150), at(190)];
        assert_eq!(nearest_match(&matches, 200), 3);
        assert_eq!(nearest_match(&matches, 190), 2);
        assert_eq!(nearest_match(&matches, 150), 0);
        assert_eq!(nearest_match(&matches[3..], 120), 0);
        assert_eq!(nearest_match(&[], 120), 0);
    }

    /// Asks `find` for something new with `top` the first row in view, and
    /// answers with matches in `rows`: the row then shown.
    fn ask(find: &mut Find, top: u64, rows: &[u64]) -> Option<u64> {
        find.invalidate_refresh();
        find.start_from(view(top));
        find.matches = Arc::default();
        find.selected = 0;
        let matches = rows.iter().map(|row| at(*row)).collect();
        find.take_matches(matches, 0).map(|found| found.start_row)
    }

    #[test]
    fn each_search_starts_where_the_person_was_reading() {
        let mut find = Find::default();
        // The last search's word, then a slip, are only found far above.
        assert_eq!(ask(&mut find, 9_980, &[400]), Some(400));
        assert_eq!(ask(&mut find, 400, &[112]), Some(112));
        assert_eq!(ask(&mut find, 112, &[112, 300, 8_900]), Some(8_900));

        // Further letters move no further down than the view they began in.
        let mut find = Find::default();
        assert_eq!(ask(&mut find, 160, &[178, 179, 195]), Some(179));
        assert_eq!(ask(&mut find, 179, &[178, 195]), Some(178));

        // Where the person scrolls to is where they read now.
        find.left_by(view(178));
        assert_eq!(ask(&mut find, 5_000, &[178, 4_000, 8_900]), Some(4_000));
    }

    /// On another device the view arrives at a match a round trip later.
    #[test]
    fn a_view_yet_to_arrive_at_a_match_was_not_scrolled_by_the_person() {
        let mut find = Find::default();
        assert_eq!(ask(&mut find, 9_980, &[400]), Some(400));
        find.left_by(view(400));
        assert_eq!(ask(&mut find, 400, &[410, 8_900]), Some(8_900));
        // The view still shows row 400 as the next letter comes.
        assert_eq!(ask(&mut find, 400, &[410, 8_800]), Some(8_800));
    }

    #[test]
    fn rewrapping_the_terminal_keeps_the_match_and_forgets_the_place() {
        let content = |columns| SearchContent {
            columns,
            ..SearchContent::of(&output_snapshot(1))
        };
        let mut find = Find {
            open: true,
            query: "needle".into(),
            ..Find::default()
        };
        find.start_from(view(9_980));
        find.searched_content = Some(content(80));
        find.take_matches(vec![at(110), at(500), at(9_000)], 0);
        assert_eq!(find.selected, 2);
        let pending = find.schedule_refresh(content(60)).unwrap();
        assert!(find.begin_refresh(pending, content(60)));
        let rows = vec![at(10_110), at(10_600), at(21_000)];
        assert_eq!(find.take_matches(rows, 0), None);
        assert_eq!(find.selected, 2);
        assert_eq!((find.origin, find.shown), (None, None));
    }

    #[test]
    fn a_refresh_shows_a_match_only_to_someone_still_waiting_for_one() {
        let mut find = Find::default();
        find.start_from(view(9_980));
        // The refresh answers in place of the search it overtook.
        assert_eq!(
            find.take_matches(vec![at(110), at(9_000)], 0),
            Some(at(9_000))
        );
        assert_eq!(find.selected, 1);
        assert_eq!(find.take_matches(vec![at(9_000), at(9_990)], 0), None);
        assert_eq!(find.selected, 0);
        // The match is gone from the results: the next one stands for it.
        assert_eq!(find.take_matches(vec![at(9_990), at(9_999)], 0), None);
        assert_eq!(find.selected, 0);
    }

    #[test]
    fn live_find_refresh_consumes_its_timer_while_the_terminal_is_reconnecting() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let content = SearchContent::of(&output_snapshot(2));
        let mut find = Find {
            open: true,
            query: "needle".into(),
            searched_content: Some(SearchContent::of(&output_snapshot(1))),
            ..Find::default()
        };
        let pending = find.schedule_refresh(content).unwrap();
        app.terminal_ui.find.insert(card, find);
        app.cards.insert(card, CardRuntime::Loading);
        drop(app.handle_terminal_find(Action::Refresh(card, pending)));
        let find = app.terminal_ui.find.get_mut(&card).unwrap();
        assert_eq!(find.refresh_pending, None);
        assert_eq!(find.searched_content, None);
        let replacement = find.schedule_refresh(content).unwrap();
        assert_ne!(replacement, pending);
        assert!(find.begin_refresh(replacement, content));
    }

    #[test]
    fn live_find_refresh_is_a_completion_during_modals_and_update_preparation() {
        let card = CardId::new();
        let refresh = Message::TerminalFind(Action::Refresh(card, 7));
        assert!(!user_workspace_message_blocked_while_modal(&refresh));
        assert!(!user_message_blocked_during_update(&refresh));
        let query = Message::TerminalFind(Action::Query(card, "needle".into()));
        assert!(user_workspace_message_blocked_while_modal(&query));
        assert!(user_message_blocked_during_update(&query));
    }

    fn escape_event() -> keyboard::Event {
        crate::app::tests::KeyPress::named(keyboard::key::Named::Escape)
            .code(keyboard::key::Code::Escape)
            .event()
    }

    #[test]
    fn captured_escape_preserves_underlying_terminal_find() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let directory = tempfile::tempdir().unwrap();
        app.cards.insert(
            card,
            CardRuntime::Terminal(super::super::tests::unconnected_surface(
                directory.path(),
                TerminalId::new(),
            )),
        );
        app.terminal_ui.find.insert(
            card,
            Find {
                open: true,
                ..Find::default()
            },
        );
        drop(app.update(Message::KeyEvent {
            event: escape_event(),
            captured: true,
        }));
        assert!(app.terminal_ui.find[&card].open);
        // With no focused field answering the key, Escape on the terminal
        // surface still closes its open find bar.
        drop(app.update(Message::KeyEvent {
            event: escape_event(),
            captured: false,
        }));
        assert!(!app.terminal_ui.find[&card].open);
    }

    #[test]
    fn focused_terminal_find_closes_on_its_first_escape_before_native_blur() {
        use cosmic::iced::{
            Event, Rectangle,
            advanced::{
                Layout, Shell, clipboard, layout,
                widget::{Tree, operation},
            },
            mouse,
        };
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.pane_inspectors = pane_inspector::PaneInspectors::default();
        let card = CardId::new();
        app.terminal_ui.find.insert(
            card,
            Find {
                open: true,
                ..Find::default()
            },
        );
        let renderer = super::super::tests::headless_renderer();
        let mut element = app.terminal_find_view(card).unwrap();
        let mut tree = Tree::new(&element);
        let bounds = Rectangle::with_size(iced::Size::new(600.0, 48.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, bounds.size()),
        );
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(input_id(card)),
        );
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(escape_event()),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &bounds,
        );
        assert!(shell.is_event_captured());
        assert!(published.iter().any(|message| matches!(
            message,
            Message::TerminalFind(Action::Close(target)) if *target == card
        )));
        assert!(
            !published
                .iter()
                .any(|message| matches!(message, Message::TerminalFind(Action::Focus(_, false))))
        );
        drop(element);
        let directory = tempfile::tempdir().unwrap();
        let handle = super::super::tests::unconnected_surface(directory.path(), TerminalId::new());
        app.cards
            .insert(card, CardRuntime::Terminal(handle.clone()));
        let task = app.update(published.pop().unwrap());
        assert!(!app.terminal_ui.find[&card].open);
        assert!(!app.terminal_ui.find[&card].focused);
        let focused = super::super::tests::focused_element(
            TerminalWidget::new(handle)
                .id(workspace_widget::card_focus_id(card))
                .model_focused(true)
                .into(),
            task,
        );
        assert_eq!(
            focused,
            Some(workspace_widget::card_focus_id(card)),
            "closing find returns native focus to its terminal"
        );
    }

    /// Whether the terminal in `window` keeps `key` from its program because
    /// it rests.
    fn ignored(
        window: &mut super::super::tests::Keyboard<'_>,
        key: super::super::tests::KeyPress,
    ) -> bool {
        let (messages, _) = window.deliver_event(key.event());
        messages.iter().any(|message| {
            matches!(
                message,
                Message::ChatUi(crate::app::chat_ui::Action::RequestKeyIgnored)
            )
        })
    }

    /// A dialog can close by itself, after typing or long after another key.
    /// An Enter or Escape on its way to it isn't for the program behind it,
    /// which may be asking for a permission. Typing is, and ends that.
    #[test]
    fn a_dialog_that_closed_by_itself_leaves_no_enter_or_escape_to_the_program() {
        use super::super::tests::{KeyPress, Keyboard, live_codex_view_app};
        use keyboard::key::Named;
        for before in [Named::Tab, Named::Escape] {
            let (mut app, card, _directory) = live_codex_view_app();
            drop(app.workspace.resize_viewport(1600.0));
            // A terminal has the keyboard only in a window that does.
            app.refresh_ui.focused = true;
            let terminal = app.card_keyboard_focus(card);
            let mut window = Keyboard::new(&mut app);
            // Pressed in the dialog, it doesn't reach the terminal.
            drop(window.deliver(before));
            crate::interaction::age_answer_key_for_test(crate::app::chat_ui::SECOND_PRESS);
            window.focus(&terminal);
            let returned = window.app.focus_after_dialog();
            window.run(returned);
            assert_eq!(window.focused(), Some(terminal), "{before:?}");
            for key in [Named::Escape, Named::Enter] {
                assert!(ignored(&mut window, KeyPress::named(key)), "{before:?}");
            }

            for key in [KeyPress::character("x"), KeyPress::named(Named::Enter)] {
                assert!(!ignored(&mut window, key), "{before:?}");
            }
        }
    }

    /// The Escape that closed Find, held down or pressed twice, isn't for the
    /// program in the terminal. Any other key is, and the next Escape.
    #[test]
    fn an_escape_that_closed_find_reaches_no_program_pressed_again() {
        use super::super::tests::{KeyPress, Keyboard, live_codex_view_app};
        use keyboard::key::Named;
        let (mut app, card, _directory) = live_codex_view_app();
        drop(app.workspace.resize_viewport(1600.0));
        // A terminal has the keyboard only in a window that does.
        app.refresh_ui.focused = true;
        let terminal = app.card_keyboard_focus(card);
        let mut window = Keyboard::new(&mut app);
        window.update(Message::TerminalFind(Action::Open(card)));
        window.focus(&input_id(card));
        window.press(Named::Escape);
        assert!(!window.app.terminal_ui.find[&card].open);
        assert_eq!(window.focused(), Some(terminal));
        for repeat in [true, false] {
            let escape = KeyPress::named(Named::Escape).repeat(repeat);
            assert!(ignored(&mut window, escape), "held {repeat}");
        }

        for key in [KeyPress::character("x"), KeyPress::named(Named::Escape)] {
            assert!(!ignored(&mut window, key));
        }
    }

    #[test]
    fn clear_scrollback_local_refusal_preserves_selection_and_find() {
        for (refusal, notice) in [
            (
                TerminalCommandRefusal::Busy,
                "because it's busy. Try again in a moment.",
            ),
            (
                TerminalCommandRefusal::Stopped,
                "because its terminal has stopped.",
            ),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            let terminal = TerminalId::new();
            let (handle, keep_receiver) =
                cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(terminal);
            let mut keep_receiver = Some(keep_receiver);
            if refusal == TerminalCommandRefusal::Stopped {
                drop(keep_receiver.take());
            }
            app.cards.insert(card, CardRuntime::Terminal(handle.into()));
            let matches: Arc<[_]> = vec![crate::terminal::SearchMatch {
                start_row: 1,
                start_column: 0,
                end_row: 1,
                end_column: 6,
            }]
            .into();
            app.terminal_ui.find.insert(
                card,
                Find {
                    open: true,
                    query: "needle".into(),
                    request: 7,
                    selection_reset: 3,
                    matches: matches.clone(),
                    refresh_pending: Some(4),
                    ..Find::default()
                },
            );
            drop(app.update(Message::TerminalFind(Action::Context(
                card,
                iced::Point::ORIGIN,
                Some(matches[0]),
                None,
            ))));
            assert!(app.terminal_ui.context.is_some());
            drop(app.update(Message::TerminalFind(Action::Clear(card))));

            assert!(app.terminal_ui.context.is_none());
            assert!(
                matches!(app.cards.get(&card), Some(CardRuntime::Terminal(surface)) if surface.terminal_id() == terminal)
            );
            let find = &app.terminal_ui.find[&card];
            assert_eq!(find.selection_reset, 3);
            assert_eq!(find.request, 7);
            assert_eq!(find.refresh_pending, Some(4));
            assert_eq!(find.matches, matches);
            assert!(app.notices.entries.iter().any(|entry| {
                entry
                    .notice
                    .message
                    .starts_with("Couldn't clear the scrollback of ")
                    && entry.notice.message.ends_with(notice)
            }));
            drop(keep_receiver);
        }
    }

    #[test]
    fn local_clipboard_refusals_report_direct_and_confirmed_pastes_without_losing_focus_or_runtime()
    {
        use iced::futures::StreamExt;

        struct Held(bool);
        impl iced::advanced::widget::operation::Focusable for Held {
            fn is_focused(&self) -> bool {
                self.0
            }
            fn focus(&mut self) {
                self.0 = true;
            }
            fn unfocus(&mut self) {
                self.0 = false;
            }
        }

        for full in [false, true] {
            for confirmed in [false, true] {
                let mut app = super::super::tests::context_inspector_test_app(true);
                let card = app.workspace.focused().unwrap();
                let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
                    panic!("terminal fixture");
                };
                let terminal = session.id;
                let directory = tempfile::tempdir().unwrap();
                let surface = super::super::tests::unconnected_surface(directory.path(), terminal);
                if full {
                    // While its daemon is away a terminal keeps 4096 commands,
                    // and 256 more fit in the channel to it. Stopping at the
                    // first Full would race the taking of one into the other.
                    let deadline = Instant::now() + Duration::from_secs(3);
                    let mut accepted = 0;
                    while accepted < 4096 + 256 {
                        assert!(Instant::now() < deadline, "the terminal must take them");
                        match surface.input(b"queued".to_vec()) {
                            Ok(()) => accepted += 1,
                            Err(crate::terminal::TerminalSendError::Full) => {
                                std::thread::yield_now()
                            }
                            Err(error) => panic!("unexpected local admission: {error}"),
                        }
                    }
                    assert_eq!(
                        surface.input(b"still full".to_vec()),
                        Err(crate::terminal::TerminalSendError::Full)
                    );
                }
                app.cards
                    .insert(card, CardRuntime::Terminal(surface.clone()));
                app.settings.confirm_multiline_paste = confirmed;
                let text = if full {
                    "queued\npaste".to_owned()
                } else {
                    "x".repeat(crate::terminal_ipc::MAX_INPUT_BYTES) + "\n"
                };
                let expected = if full {
                    crate::terminal::TerminalSendError::Full
                } else {
                    crate::terminal::TerminalSendError::PasteTooLarge(text.len())
                };
                let task = app.handle_terminal_find(Action::Paste(card, text));
                let task = if confirmed {
                    assert!(app.terminal_ui.paste.is_some());
                    drop(task); // initial modal-focus task; confirmation follows
                    app.handle_terminal_find(Action::ConfirmPaste(card, true))
                } else {
                    task
                };
                let mut notices = 0;
                // Exactly one operation gives the pane the keyboard. The only
                // other brings the panes into view, after it, and leaves
                // the keyboard there.
                let mut focus_operations = 0;
                let mut scrolls = 0;
                iced::futures::executor::block_on(async {
                    let mut stream = iced::runtime::task::into_stream(task)
                        .expect("refused paste keeps its notice task");
                    while let Some(action) = stream.next().await {
                        match action {
                            iced::runtime::Action::Output(cosmic::Action::App(
                                Message::TerminalError {
                                    card: target,
                                    request,
                                    error,
                                },
                            )) => {
                                assert_eq!(target, card);
                                assert_eq!(request, TerminalRequest::Paste);
                                assert_eq!(error, expected);
                                notices += 1;
                                drop(app.update(Message::TerminalError {
                                    card: target,
                                    request,
                                    error,
                                }));
                            }
                            iced::runtime::Action::Widget(mut operation) => {
                                if let Some(offset) = super::super::tests::scrolls_across(
                                    operation.as_mut(),
                                    &app.workspace_scroll_id,
                                ) {
                                    assert_eq!(offset, app.workspace.camera().offset());
                                    assert_eq!(focus_operations, 1, "the keyboard comes first");
                                    let mut keyboard = Held(true);
                                    operation.focusable(
                                        Some(&workspace_widget::card_focus_id(card)),
                                        iced::Rectangle::default(),
                                        &mut keyboard,
                                    );
                                    assert!(keyboard.0, "the scroll leaves the keyboard");
                                    scrolls += 1;
                                    continue;
                                }
                                focus_operations += 1;
                                let target =
                                    crate::ui_controls::field::text("Paste focus target", "")
                                        .id(workspace_widget::card_focus_id(card))
                                        .on_input(|_| Message::LifecycleSweep)
                                        .into();
                                let focused = super::super::tests::focused_element(
                                    target,
                                    iced::runtime::task::widget(operation)
                                        .map(|()| cosmic::Action::App(Message::LifecycleSweep)),
                                );
                                assert_eq!(
                                    focused.map(|id| id.to_string()),
                                    Some(workspace_widget::card_focus_id(card).to_string()),
                                    "actual confirmation task must restore its original card target"
                                );
                            }
                            _ => panic!("unexpected paste refusal task action"),
                        }
                    }
                });
                assert_eq!(notices, 1, "no silent Full/PasteTooLarge");
                assert_eq!(focus_operations, usize::from(confirmed));
                assert_eq!(scrolls, usize::from(confirmed));
                assert!(app.terminal_ui.paste.is_none());
                assert!(
                    matches!(app.cards.get(&card), Some(CardRuntime::Terminal(current))
                    if current.terminal_id() == terminal)
                );
                // Named for its pane, with the refusal itself as details.
                assert!(app.notices.entries.iter().any(|entry| {
                    entry.notice.key == Some(NoticeKey::Terminal(card, TerminalTopic::Input))
                        && entry.notice.message.starts_with("Couldn't paste into ")
                        && entry.notice.details == Some(expected.to_string())
                }));
                assert!(app.ended_terminal(card).is_none());
                surface.stop_for_test();
            }
        }
    }

    #[test]
    fn paste_confirmation_dismisses_after_its_runtime_has_retired() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        app.terminal_ui.paste = Some((card, "command\ncommand".into()));
        app.cards.insert(card, CardRuntime::Loading);
        drop(app.handle_terminal_find(Action::ConfirmPaste(card, false)));
        assert!(app.terminal_ui.paste.is_none());
    }

    #[test]
    fn terminal_ui_state_retire_card_clears_review_context_and_paste_atomically() {
        let card = CardId::new();
        let other = CardId::new();
        let mut state = State::default();
        state
            .working_directories
            .insert(card, PathBuf::from("/tmp/a"));
        state
            .working_directories
            .insert(other, PathBuf::from("/tmp/b"));
        state.find.insert(card, Find::default());
        state.find.insert(other, Find::default());
        state.set_review_owner(Some(card), Some(crate::model::TerminalId::new()));
        let rev_after_set = state.review_revision;
        state.context = Some(Context {
            card,
            selection: None,
            link: None,
            point: iced::Point::ORIGIN,
            focus: Some(card),
        });
        state.paste = Some((card, "line1\nline2".into()));

        state.retire_card(card);

        assert!(!state.working_directories.contains_key(&card));
        assert!(state.working_directories.contains_key(&other));
        assert!(!state.find.contains_key(&card));
        assert!(state.find.contains_key(&other));
        assert_eq!(state.review_card, None);
        assert_eq!(state.review_identity, None);
        assert_eq!(state.review_revision, rev_after_set + 1);
        assert!(state.context.is_none());
        assert!(state.paste.is_none());
    }

    #[test]
    fn paste_summary_uses_singular_nouns_and_counts_bare_cr() {
        assert_eq!(paste_summary("echo hi\n"), "1 line · 8 characters");
        assert_eq!(paste_summary("\n"), "1 line · 1 character");
        assert_eq!(paste_summary("\r\n"), "1 line · 2 characters");
        assert_eq!(paste_summary("echo a\recho b"), "2 lines · 13 characters");
        assert_eq!(paste_summary("a\nb\n"), "2 lines · 4 characters");
        assert_eq!(paste_summary("a\r\nb\r\n"), "2 lines · 6 characters");
    }

    #[test]
    fn paste_dialog_renders_singular_line_and_character_summary() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.terminal_ui.paste = Some((CardId::new(), "npm run build\n".to_owned()));
        let mut dialog = app
            .terminal_paste_dialog()
            .expect("paste confirmation dialog");
        let texts =
            crate::app::chat_ui::test_support::texts(&mut dialog, iced::Size::new(600.0, 400.0));
        assert!(
            texts.iter().any(|text| text == "1 line · 14 characters"),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("1 lines")),
            "{texts:?}"
        );
    }
}

/// The match a search starts at: the newest one above the row `below`, as a
/// terminal is read from its end, or else the first one after it.
fn nearest_match(matches: &[crate::terminal::SearchMatch], below: u64) -> usize {
    matches
        .partition_point(|found| found.start_row < below)
        .saturating_sub(1)
}

/// Shows the row a match starts on, which may have moved since it was found.
fn scroll_to_match(handle: &TerminalSurface, found: crate::terminal::SearchMatch) {
    let pruned = handle.snapshot().scroll.pruned;
    let _ = handle.scroll_to_row(found.start_row.saturating_sub(pruned));
}

/// The daemon refuses terminal search queries longer than this many bytes.
pub(super) const MAX_CARRIED_QUERY_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestoredSelection {
    same_host: bool,
    selected: Option<crate::terminal::SearchMatch>,
    selected_from_end: Option<usize>,
}

#[derive(Default)]
pub(super) struct Find {
    pub open: bool,
    query: String,
    request: u64,
    case_sensitive: bool,
    pub matches: Arc<[crate::terminal::SearchMatch]>,
    pub selected: usize,
    truncated: bool,
    pub focused: bool,
    pub select_all_request: u64,
    pub selection_reset: u64,
    pub pending_copy: Option<PendingCopy>,
    searched_content: Option<SearchContent>,
    refresh_generation: u64,
    refresh_pending: Option<u64>,
    /// A search the person asked for has yet to answer, so its matches, unlike
    /// a refresh's, are to be shown.
    unanswered: bool,
    /// The row under the view the person was reading when they began to look,
    /// and the match last shown to them. Each search starts from the first
    /// though the one before it scrolled away, until they scroll themselves.
    origin: Option<u64>,
    shown: Option<Shown>,
    /// The terminal's width changed since the last search, which names every
    /// row anew.
    rewrapped: bool,
    /// The carried match to re-select when the first search results arrive
    /// after reopening, before `matches` has been populated.
    restored_selected: Option<RestoredSelection>,
    /// Bumped whenever carried-state-relevant fields change so `carry_changes`
    /// avoids re-hashing the query on unrelated updates.
    carry_revision: u64,
}

/// The row of a match the view was sent to. The view gets there a round trip
/// later, so only one that arrived and then left was scrolled by the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown {
    row: u64,
    arrived: bool,
}

impl Shown {
    fn sent_to(found: crate::terminal::SearchMatch) -> Self {
        Self {
            row: found.start_row,
            arrived: false,
        }
    }
}

pub(super) struct PendingCopy {
    pub request: uuid::Uuid,
    pub intent: Intent,
}

/// Content changes independently of viewport movement and published frame
/// generations. A search scrolling to a match must not schedule another scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SearchContent {
    output: Option<u64>,
    columns: u16,
    rows: u16,
    end: u64,
    alternate_screen: bool,
}

impl SearchContent {
    fn of(snapshot: &crate::terminal::RenderSnapshot) -> Self {
        Self {
            output: snapshot.activity.map(|activity| activity.sequence),
            columns: snapshot.columns,
            rows: snapshot.rows,
            end: snapshot.scroll.end(),
            alternate_screen: snapshot.scroll.alternate_screen,
        }
    }
}

impl Find {
    fn invalidate_refresh(&mut self) {
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refresh_pending = None;
        self.unanswered = false;
        self.rewrapped = false;
    }

    /// Notes where a search the person is to be shown starts.
    fn start_from(&mut self, scroll: crate::terminal::ScrollSnapshot) {
        self.unanswered = true;
        if self.shown.is_none() || self.left_by(scroll) {
            self.origin = Some(scroll.top().saturating_add(scroll.len));
            self.shown = None;
        }
    }

    /// Whether the person has scrolled the match last shown out of view.
    fn left_by(&mut self, scroll: crate::terminal::ScrollSnapshot) -> bool {
        let view = scroll.top()..scroll.top().saturating_add(scroll.len);
        self.shown.as_mut().is_some_and(|shown| {
            let in_view = view.contains(&shown.row);
            shown.arrived |= in_view;
            shown.arrived && !in_view
        })
    }

    /// Takes the matches of a search or of a refresh, and says which one to
    /// show, if the person is waiting for it.
    fn take_matches(
        &mut self,
        matches: Vec<crate::terminal::SearchMatch>,
        view_end: u64,
    ) -> Option<crate::terminal::SearchMatch> {
        let last = matches.len().saturating_sub(1);
        self.selected = match self.matches.get(self.selected) {
            // Rewrapped text has other rows but the same matches in it.
            Some(_) if std::mem::take(&mut self.rewrapped) => self.selected.min(last),
            Some(previous) => matches
                .iter()
                .position(|found| found == previous)
                .unwrap_or_else(|| {
                    matches
                        .partition_point(|found| found.start_row < previous.start_row)
                        .min(last)
                }),
            None => match self.restored_selected.take() {
                Some(RestoredSelection {
                    same_host: true,
                    selected: Some(previous),
                    ..
                }) => matches
                    .iter()
                    .position(|found| *found == previous)
                    .unwrap_or_else(|| {
                        matches
                            .partition_point(|found| found.start_row < previous.start_row)
                            .min(last)
                    }),
                Some(RestoredSelection {
                    selected_from_end: Some(from_end),
                    ..
                }) => last.saturating_sub(from_end),
                _ => nearest_match(&matches, *self.origin.get_or_insert(view_end)),
            },
        };
        self.matches = matches.into();
        self.note_changed();
        std::mem::take(&mut self.unanswered)
            .then(|| self.matches.get(self.selected).copied())
            .flatten()
            .inspect(|found| self.shown = Some(Shown::sent_to(*found)))
    }

    fn note_changed(&mut self) {
        self.carry_revision = self.carry_revision.wrapping_add(1);
    }

    /// Monotonic counter bumped whenever [`Self::carried`] may have changed.
    pub(super) fn carry_revision(&self) -> u64 {
        self.carry_revision
    }

    /// What to carry for this terminal's Find bar, or `None` when closed.
    pub(super) fn carried(&self) -> Option<carried_state::KeptTerminalFind> {
        if !self.open {
            return None;
        }
        let query = if self.query.len() <= MAX_CARRIED_QUERY_BYTES {
            self.query.clone()
        } else {
            String::new()
        };
        let (selected, selected_from_end, origin) = if query.is_empty() {
            (None, None, None)
        } else {
            let (selected, selected_from_end) = match self.matches.get(self.selected).copied() {
                Some(found) => (
                    Some(found),
                    Some(
                        self.matches
                            .len()
                            .saturating_sub(1)
                            .saturating_sub(self.selected),
                    ),
                ),
                None => match self.restored_selected {
                    Some(restored) => (restored.selected, restored.selected_from_end),
                    None => (None, None),
                },
            };
            (selected, selected_from_end, self.origin)
        };
        Some(carried_state::KeptTerminalFind {
            query,
            case_sensitive: self.case_sensitive,
            selected,
            selected_from_end,
            origin,
        })
    }

    /// Forgets where the person was reading, with the rows it named.
    fn forget_place(&mut self) {
        self.origin = None;
        self.shown = None;
    }

    fn schedule_refresh(&mut self, content: SearchContent) -> Option<u64> {
        if !self.open
            || self.query.is_empty()
            || self.searched_content == Some(content)
            || self.refresh_pending.is_some()
        {
            return None;
        }
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refresh_pending = Some(self.refresh_generation);
        self.refresh_pending
    }

    fn begin_refresh(&mut self, generation: u64, content: SearchContent) -> bool {
        if self.refresh_pending != Some(generation) {
            return false;
        }
        self.refresh_pending = None;
        if !self.open || self.query.is_empty() || self.searched_content == Some(content) {
            return false;
        }
        if self
            .searched_content
            .replace(content)
            .is_some_and(|searched| searched.columns != content.columns)
        {
            self.rewrapped = true;
            self.forget_place();
            self.note_changed();
        }
        self.request = self.request.wrapping_add(1);
        true
    }
}

/// The end of a program whose terminal has yet to end.
pub(super) struct ProgramExit {
    pub(super) worker: Option<uuid::Uuid>,
    /// Something the program started has kept the terminal past its end, and
    /// may still read what is typed.
    pub(super) left: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) working_directories: HashMap<CardId, PathBuf>,
    /// Terminals whose program ended while something it started still runs,
    /// by the worker that said so: a relaunch is another worker.
    pub(super) left_running: HashMap<CardId, Option<uuid::Uuid>>,
    /// Terminals whose program ended and that have yet to end themselves.
    pub(super) program_exits: HashMap<CardId, ProgramExit>,
    pub(super) find: HashMap<CardId, Find>,
    pub(super) review_card: Option<CardId>,
    pub(super) review_revision: u64,
    pub(super) review_identity: Option<crate::model::TerminalId>,
    pub(super) review_input: cagents_ui_terminal::ReviewInputBarrier,
    pub(super) context: Option<Context>,
    pub(super) paste: Option<(CardId, String)>,
    pub(super) paste_input: Option<PendingInput>,
    pub(super) transfers: HashMap<uuid::Uuid, terminal_transfer::Transfer>,
    /// The finished selections whose text terminals were asked for, and the one
    /// of them that no later selection in any terminal replaced.
    primary_requests: std::collections::HashSet<uuid::Uuid>,
    primary: Option<uuid::Uuid>,
}

impl State {
    /// Takes `request` if it asked for a selection's text, and says whether
    /// that is still the latest selection.
    pub(super) fn take_primary(&mut self, request: uuid::Uuid) -> Option<bool> {
        self.primary_requests
            .remove(&request)
            .then(|| self.primary.take_if(|latest| *latest == request).is_some())
    }

    pub(super) fn set_review_owner(
        &mut self,
        owner: Option<CardId>,
        identity: Option<crate::model::TerminalId>,
    ) {
        self.review_card = owner;
        self.review_identity = identity;
        self.review_revision = self.review_revision.wrapping_add(1);
    }

    pub(super) fn reconcile_context(&mut self, focused: Option<CardId>) {
        if self
            .context
            .as_ref()
            .is_some_and(|context| context.focus != focused)
        {
            self.context = None;
        }
    }

    pub(super) fn retain_cards(&mut self, keep: impl Fn(&CardId) -> bool) {
        self.working_directories.retain(|card, _| keep(card));
        self.left_running.retain(|card, _| keep(card));
        self.program_exits.retain(|card, _| keep(card));
        self.find.retain(|card, _| keep(card));
    }

    pub(super) fn discard_paste_for(&mut self, card: CardId) {
        if self
            .paste
            .as_ref()
            .is_some_and(|(target, _)| *target == card)
        {
            self.paste = None;
            if let Some(input) = self.paste_input.take() {
                input.discard();
            }
        }
    }

    pub(super) fn retire_card(&mut self, card: CardId) {
        self.working_directories.remove(&card);
        self.left_running.remove(&card);
        self.program_exits.remove(&card);
        self.find.remove(&card);
        if self.context.as_ref().is_some_and(|ctx| ctx.card == card) {
            self.context = None;
        }
        if self.review_card == Some(card) {
            self.set_review_owner(None, None);
        }
        self.discard_paste_for(card);
    }
}

pub(super) struct Context {
    pub card: CardId,
    pub selection: Option<crate::terminal::SearchMatch>,
    pub link: Option<Url>,
    pub point: iced::Point,
    /// The workspace's focused pane when the menu opened. Once another pane
    /// takes focus the menu closes, as it does when the window loses focus.
    pub focus: Option<CardId>,
}

fn input_id(card: CardId) -> iced::widget::Id {
    iced::widget::Id::from(format!("terminal-find-{card}"))
}

/// Owned `Arc<[SearchMatch]>` prop comparing by allocation identity (`Arc::ptr_eq`)
/// rather than scanning match vectors on every unchanged frame.
#[derive(Clone, Debug)]
pub(super) struct FindMatchesProp(pub(super) Arc<[crate::terminal::SearchMatch]>);

impl PartialEq for FindMatchesProp {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FindMatchesProp {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TerminalFindProps {
    pub(super) query: String,
    pub(super) case_sensitive: bool,
    pub(super) focused: bool,
    pub(super) selected: usize,
    pub(super) truncated: bool,
    pub(super) request: u64,
    pub(super) matches: FindMatchesProp,
    /// A foreground surface owns Enter even if a click refocuses find.
    pub(super) can_step: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TerminalContextMenuProps {
    pub(super) point_x_bits: u32,
    pub(super) point_y_bits: u32,
    pub(super) selection: Option<crate::terminal::SearchMatch>,
    pub(super) link: Option<Url>,
    pub(super) can_open_folder: bool,
    /// What opening it is called, which says the computer it is on.
    pub(super) folder_label: std::borrow::Cow<'static, str>,
}

impl TerminalContextMenuProps {
    pub(super) fn point(&self) -> iced::Point {
        iced::Point::new(
            f32::from_bits(self.point_x_bits),
            f32::from_bits(self.point_y_bits),
        )
    }
}

pub(super) fn terminal_find_strip_view(
    card: CardId,
    find: &TerminalFindProps,
) -> Element<'static, Message> {
    let message = |action| Message::TerminalFind(action);
    let can_step = find.can_step;
    let input = crate::interaction::focused_key(
        crate::ui_controls::field::search("Find in terminal scrollback", find.query.clone())
            .id(input_id(card))
            .on_input(move |query| Message::TerminalFind(Action::Query(card, query)))
            .on_focus(message(Action::Focus(card, true)))
            .on_unfocus(message(Action::Focus(card, false)))
            .width(Length::Fill),
        move |event| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            } => Some(Message::TerminalFind(Action::Close(card))),
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modifiers,
                ..
            } if can_step => Some(Message::TerminalFind(Action::Next(card, modifiers.shift()))),
            _ => None,
        },
    );
    let count = if find.query.is_empty() {
        String::new()
    } else if find.matches.0.is_empty() {
        "No matches".into()
    } else {
        format!(
            "{} of {}{}",
            find.selected + 1,
            find.matches.0.len(),
            if find.truncated { "+" } else { "" }
        )
    };
    widget::row::with_children(vec![
        input,
        widget::text(count).into(),
        // The match-case option the editor's find bar and worktree
        // search draw.
        crate::ui_controls::field::checkbox(find.case_sensitive)
            .label("Aa")
            .name("Match case")
            .on_toggle(move |_| message(Action::Case(card)))
            .tip("Match case"),
        crate::ui_controls::icon_button(Icon::ChevronUp, crate::interaction::find_tips::previous())
            .on_press(message(Action::Next(card, true)))
            .into(),
        crate::ui_controls::icon_button(Icon::ChevronDown, crate::interaction::find_tips::next())
            .on_press(message(Action::Next(card, false)))
            .into(),
        crate::ui_controls::icon_button(Icon::Close, crate::interaction::find_tips::close())
            .on_press(message(Action::Close(card)))
            .into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .padding(space::XS)
    .into()
}

pub(super) fn terminal_menu_view(
    card: CardId,
    context: &TerminalContextMenuProps,
) -> Vec<crate::ui_controls::MenuItem<'static, Message>> {
    use crate::ui_controls::{menu_divider, menu_item};
    let command = |label, action| menu_item(label, None, Some(Message::TerminalFind(action)));
    let mut items = vec![
        menu_item("Copy", None, context.selection)
            .map(move |selection| copy_selection(card, selection)),
        command("Paste", Action::PasteClipboard(card)),
        command("Select all", Action::SelectAll(card)),
        command("Clear scrollback", Action::Clear(card)),
        command("Find", Action::Open(card)),
        menu_divider(),
        command("New terminal", Action::NewTerminal(card)),
        menu_item(
            context.folder_label.clone(),
            None,
            context
                .can_open_folder
                .then_some(Message::TerminalFind(Action::OpenFolder(card))),
        ),
    ];
    if let Some(link) = &context.link {
        items.push(menu_divider());
        items.push(menu_item(
            if link.scheme() == "file" {
                "Open file"
            } else {
                "Open link"
            },
            Some(if cfg!(target_os = "macos") {
                "Cmd+click"
            } else {
                "Ctrl+click"
            }),
            Some(Message::OpenLink(
                card,
                link.clone(),
                settings::LinkOpenGesture::ControlClick,
            )),
        ));
        items.push(command(
            "Copy link",
            Action::Copy(card, link.as_str().to_owned()),
        ));
    }
    items
}

impl Cagents {
    pub(super) fn paste_terminal_text(
        &mut self,
        card: CardId,
        text: String,
        input: Option<&PendingInput>,
    ) -> Task<Message> {
        if !self.terminal_takes_input(card) {
            return Task::none();
        }
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return Task::none();
        };
        if text.is_empty() {
            if let Some(input) = input {
                self.report_terminal_input(card, TerminalRequest::Paste, input.release());
            }
            return Task::none();
        }
        if self.settings.confirm_multiline_paste
            && !handle.snapshot().scroll.bracketed_paste
            && text.contains(['\n', '\r'])
        {
            if self.terminal_ui.paste.is_some() {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "Finish the open paste confirmation, then paste the text again.",
                ));
                return Task::none();
            }
            self.terminal_ui.paste = Some((card, text));
            self.terminal_ui.paste_input = input.cloned();
            return iced::widget::operation::focus(paste_focus()).map(cosmic::Action::App);
        }
        let result = match input {
            Some(input) => input.paste(text, crate::terminal::PasteOrigin::Clipboard),
            None => handle.paste(text, crate::terminal::PasteOrigin::Clipboard),
        };
        match result {
            Ok(()) => Task::none(),
            Err(error) => cosmic::task::message(Message::TerminalError {
                card,
                request: TerminalRequest::Paste,
                error,
            }),
        }
    }

    pub(super) fn handle_terminal_find(&mut self, action: Action) -> Task<Message> {
        if let Action::ConfirmPaste(card, confirmed) = &action {
            let pending = self.terminal_ui.paste.take();
            let input = self.terminal_ui.paste_input.take();
            let mut error_notice = Task::none();
            if let Some((target, text)) = pending {
                let current = self.cards.get(card).and_then(|runtime| match runtime {
                    CardRuntime::Terminal(handle)
                        if target == *card && self.terminal_takes_input(*card) =>
                    {
                        Some(handle)
                    }
                    _ => None,
                });
                let result = match (input, current) {
                    (Some(input), Some(handle)) if input.belongs_to(handle) && *confirmed => {
                        input.paste(text, crate::terminal::PasteOrigin::Clipboard)
                    }
                    (Some(input), Some(handle)) if input.belongs_to(handle) => {
                        input.discard_following();
                        input.release()
                    }
                    (Some(input), _) => {
                        input.discard();
                        Ok(())
                    }
                    (None, Some(handle)) if *confirmed => {
                        handle.paste(text, crate::terminal::PasteOrigin::Clipboard)
                    }
                    _ => Ok(()),
                };
                if let Err(error) = result {
                    error_notice = cosmic::task::message(Message::TerminalError {
                        card: *card,
                        request: TerminalRequest::Paste,
                        error,
                    });
                }
            }
            return Task::batch([self.focus_after_dialog(), error_notice]);
        }
        // The menu closes even when its terminal has gone meanwhile.
        let action = match action {
            // A right click on another terminal opens its menu before the
            // press closes this one, so each closes only its own.
            Action::CloseContext(card) => {
                self.take_terminal_context(card);
                return Task::none();
            }
            Action::DismissContext(card, opener) => {
                // The terminal that opened it may have gone meanwhile, and
                // focusing a control that is gone blurs every other.
                if self.take_terminal_context(card).is_none()
                    || !matches!(self.cards.get(&card), Some(CardRuntime::Terminal(_)))
                {
                    return Task::none();
                }
                return crate::ui_controls::return_focus(opener).map(cosmic::Action::App);
            }
            Action::NewTerminal(card) => {
                self.terminal_ui.context = None;
                if self.refuse_card_elsewhere(card) {
                    return Task::none();
                }
                let directory = self
                    .terminal_context_directory(card)
                    .or_else(|| self.terminal_directory())
                    .unwrap_or_else(|| STARTING_DIRECTORY.clone());
                return self.add_terminal(directory);
            }
            Action::OpenFolder(card) => {
                self.terminal_ui.context = None;
                if self.refuse_card_elsewhere(card) {
                    return Task::none();
                }
                let Some(directory) = self.terminal_context_directory(card) else {
                    return Task::none();
                };
                return self.handle_pull_request_ui(pull_request_ui::Action::OpenFolder(directory));
            }
            action => action,
        };
        let card = match &action {
            Action::Open(card)
            | Action::Close(card)
            | Action::Query(card, _)
            | Action::Case(card)
            | Action::Next(card, _)
            | Action::Focus(card, _)
            | Action::Context(card, ..)
            | Action::Copy(card, _)
            | Action::CopySelection { card, .. }
            | Action::Selected(card, _)
            | Action::PasteClipboard(card)
            | Action::Paste(card, _)
            | Action::ConfirmPaste(card, _)
            | Action::SelectAll(card)
            | Action::Clear(card)
            | Action::Refresh(card, _) => *card,
            Action::CloseContext(_)
            | Action::DismissContext(..)
            | Action::NewTerminal(_)
            | Action::OpenFolder(_) => unreachable!("handled above"),
        };
        match &action {
            Action::Open(_) | Action::Close(_) => {
                self.yield_carried_terminal_find(card);
            }
            Action::Query(..) | Action::Case(_) | Action::Next(..) => {
                self.yield_carried_terminal_find(card);
                self.yield_carried_terminal_place(card);
            }
            _ => {}
        }
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            // Recovery may have parked the card while this timer was asleep.
            // Consume it even then so the replacement handle can refresh find.
            if let Action::Refresh(_, generation) = action
                && let Some(find) = self.terminal_ui.find.get_mut(&card)
                && find.refresh_pending == Some(generation)
            {
                find.refresh_pending = None;
                find.searched_content = None;
            }
            return Task::none();
        };
        let opening = matches!(&action, Action::Open(_));
        let restore_query_focus = opening || matches!(&action, Action::Case(_));
        let find = self.terminal_ui.find.entry(card).or_default();
        match action {
            Action::Refresh(_, generation) => {
                if find.begin_refresh(generation, SearchContent::of(&handle.snapshot()))
                    && let Err(error) =
                        handle.search(find.request, find.query.clone(), find.case_sensitive)
                {
                    self.report_terminal_request_failure(card, TerminalRequest::Search, error);
                }
                return Task::none();
            }
            Action::CloseContext(_)
            | Action::DismissContext(..)
            | Action::NewTerminal(_)
            | Action::OpenFolder(_) => {
                unreachable!("handled above")
            }
            Action::Context(_, point, selection, link) => {
                self.terminal_ui.context = Some(Context {
                    card,
                    selection,
                    link,
                    point,
                    focus: self.workspace.focused(),
                });
                return Task::none();
            }
            Action::Copy(_, text) => {
                self.terminal_ui.context = None;
                chat_ui::invalidate_copy_intent();
                return iced::clipboard::write(text).map(cosmic::Action::App);
            }
            Action::CopySelection {
                selection, intent, ..
            } => {
                self.terminal_ui.context = None;
                let request = uuid::Uuid::new_v4();
                if let Err(error) = handle.copy_selection(request, selection) {
                    find.pending_copy = None;
                    return cosmic::task::message(Message::TerminalError {
                        card,
                        request: TerminalRequest::CopySelection,
                        error,
                    });
                }
                find.pending_copy = Some(PendingCopy { request, intent });
                return Task::none();
            }
            Action::Selected(_, selection) => {
                self.terminal_ui.primary = None;
                let request = uuid::Uuid::new_v4();
                // Nobody asked for a copy, so one that can't be had is not
                // reported.
                if let Some(selection) = selection
                    && handle.copy_selection(request, selection).is_ok()
                {
                    self.terminal_ui.primary = Some(request);
                    self.terminal_ui.primary_requests.insert(request);
                }
                return Task::none();
            }
            Action::PasteClipboard(_) => {
                self.terminal_ui.context = None;
                return self.reserve_terminal_paste(card);
            }
            Action::Paste(_, text) => {
                self.terminal_ui.context = None;
                return self.paste_terminal_text(card, text, None);
            }
            Action::ConfirmPaste(..) => {
                unreachable!("paste confirmation handled before runtime lookup")
            }
            Action::SelectAll(_) => {
                self.terminal_ui.context = None;
                find.select_all_request = find.select_all_request.wrapping_add(1);
                return Task::none();
            }
            Action::Clear(_) => {
                self.terminal_ui.context = None;
                match handle.clear_scrollback() {
                    Ok(()) => self.yield_carried_terminal_place(card),
                    Err(error) => self.report_scrollback_clear_refusal(card, error),
                }
                return Task::none();
            }
            Action::Open(_) => {
                self.terminal_ui.context = None;
                find.open = true;
                // Reopening must search the current live or retained history, rather
                // than reuse matches from before output changed or completion.
            }
            Action::Close(_) => {
                find.invalidate_refresh();
                find.open = false;
                find.focused = false;
                find.forget_place();
                find.restored_selected = None;
                find.note_changed();
                // A newer search stops one still reading a long history, which
                // holds up the terminal's output and input until it ends.
                find.request = find.request.wrapping_add(1);
                let _ = handle.search(find.request, String::new(), false);
                self.rest_after_answer_key(card);
                return iced::widget::operation::focus(workspace_widget::card_focus_id(card))
                    .map(cosmic::Action::App);
            }
            Action::Focus(_, focused) => {
                find.focused = focused;
                return Task::none();
            }
            Action::Next(_, backwards) => {
                find.focused = true;
                let cleared_restored = find.restored_selected.take().is_some();
                if !find.matches.is_empty() {
                    find.selected = if backwards {
                        (find.selected + find.matches.len() - 1) % find.matches.len()
                    } else {
                        (find.selected + 1) % find.matches.len()
                    };
                    let found = find.matches[find.selected];
                    find.origin = Some(found.start_row + 1);
                    find.shown = Some(Shown::sent_to(found));
                    find.note_changed();
                    scroll_to_match(handle, found);
                } else if cleared_restored {
                    find.note_changed();
                }
                return iced::widget::operation::focus(input_id(card)).map(cosmic::Action::App);
            }
            Action::Query(_, query) => find.query = query,
            Action::Case(_) => find.case_sensitive = !find.case_sensitive,
        }
        find.invalidate_refresh();
        find.restored_selected = None;
        let snapshot = handle.snapshot();
        find.start_from(snapshot.scroll);
        find.searched_content = Some(SearchContent::of(&snapshot));
        find.request = find.request.wrapping_add(1);
        find.matches = Arc::default();
        find.selected = 0;
        find.truncated = false;
        find.note_changed();
        let focus = if restore_query_focus {
            find.focused = true;
            let focus = iced::widget::operation::focus(input_id(card));
            if opening {
                focus.chain(iced::widget::operation::select_all(input_id(card)))
            } else {
                focus
            }
            .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        if let Err(error) = handle.search(find.request, find.query.clone(), find.case_sensitive) {
            return Task::batch([
                focus,
                cosmic::task::message(Message::TerminalError {
                    card,
                    request: TerminalRequest::Search,
                    error,
                }),
            ]);
        }
        focus
    }

    pub(super) fn report_scrollback_clear_refusal(
        &mut self,
        card: CardId,
        refusal: TerminalCommandRefusal,
    ) {
        let pane = self.terminal_notice_pane(card);
        let notice = terminal_notices::scrollback_clear_notice(card, &pane, refusal);
        self.report_notice(notice);
    }

    /// Reopens a terminal's carried Find bar once its grid is present,
    /// without stealing keyboard focus or scrolling away from the reader's
    /// carried scrollback place.
    pub(super) fn reopen_terminal_find(
        &mut self,
        card: CardId,
        kept: carried_state::KeptTerminalFind,
        same_host: bool,
    ) {
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return;
        };
        let query = if kept.query.len() <= MAX_CARRIED_QUERY_BYTES {
            kept.query
        } else {
            String::new()
        };
        let find = self.terminal_ui.find.entry(card).or_default();
        find.invalidate_refresh();
        find.open = true;
        find.focused = false;
        find.query = query;
        find.case_sensitive = kept.case_sensitive;
        find.matches = Arc::default();
        find.selected = 0;
        find.truncated = false;
        find.unanswered = false;
        find.shown = None;
        find.origin = if same_host && !find.query.is_empty() {
            kept.origin
        } else {
            None
        };
        let selected = same_host.then_some(kept.selected).flatten();
        find.restored_selected = (!find.query.is_empty()
            && (selected.is_some() || kept.selected_from_end.is_some()))
        .then_some(RestoredSelection {
            same_host,
            selected,
            selected_from_end: kept.selected_from_end,
        });
        let snapshot = handle.snapshot();
        find.searched_content = Some(SearchContent::of(&snapshot));
        find.request = find.request.wrapping_add(1);
        find.note_changed();
        if !find.query.is_empty()
            && handle
                .search(find.request, find.query.clone(), find.case_sensitive)
                .is_err()
        {
            find.searched_content = None;
        }
    }

    pub(super) fn terminal_scrollback_clear_accepted(&mut self, card: CardId) {
        self.yield_carried_terminal_place(card);
        let Some(find) = self.terminal_ui.find.get_mut(&card) else {
            return;
        };
        // The cleared snapshot can arrive before or after this admission reply.
        // Snapshots carry no clear identity, so Find and the explicit selection
        // reset can land on a different frame. Search behind the admitted clear
        // and let the regular refresh cover its new snapshot.
        find.selection_reset = find.selection_reset.wrapping_add(1);
        find.invalidate_refresh();
        find.forget_place();
        find.restored_selected = None;
        find.unanswered = true;
        find.searched_content = None;
        find.request = find.request.wrapping_add(1);
        find.matches = Arc::default();
        find.selected = 0;
        find.truncated = false;
        find.note_changed();
        if find.open
            && !find.query.is_empty()
            && let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card)
        {
            let _ = handle.search(find.request, find.query.clone(), find.case_sensitive);
        }
    }

    pub(super) fn refresh_completed_terminal_find(&mut self, card: CardId) {
        let find = self.terminal_ui.find.entry(card).or_default();
        find.invalidate_refresh();
        find.selection_reset = find.selection_reset.wrapping_add(1);
        find.request = find.request.wrapping_add(1);
        find.matches = Arc::default();
        find.selected = 0;
        find.pending_copy = None;
        find.note_changed();
        if find.open
            && let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card)
        {
            let snapshot = handle.snapshot();
            let columns = find.searched_content.map(|searched| searched.columns);
            if columns.is_some_and(|columns| columns != snapshot.columns) {
                find.forget_place();
            }
            find.start_from(snapshot.scroll);
            find.searched_content = Some(SearchContent::of(&snapshot));
            let _ = handle.search(find.request, find.query.clone(), find.case_sensitive);
        }
    }

    /// Puts on the clipboard what a terminal's program copied. Only the
    /// terminal being used may: what one in the background writes would replace
    /// what the person copied since, with nothing on screen to say so.
    pub(super) fn write_program_clipboard(
        &self,
        card: CardId,
        clipboard: crate::terminal::ProgramClipboard,
        text: String,
    ) -> Task<Message> {
        if !self.settings.terminal_clipboard_write
            || !self.refresh_ui.focused
            || self.workspace.focused() != Some(card)
            || self.exposure(card) != Exposure::Visible
            || text.is_empty()
        {
            return Task::none();
        }
        match clipboard {
            crate::terminal::ProgramClipboard::Standard => Intent::begin().write_literal(text),
            crate::terminal::ProgramClipboard::Primary => {
                iced::runtime::clipboard::write_primary(text).map(cosmic::Action::App)
            }
        }
    }

    pub(super) fn terminal_search_results(
        &mut self,
        card: CardId,
        request: u64,
        query: String,
        matches: Vec<crate::terminal::SearchMatch>,
        truncated: bool,
    ) {
        let Some(find) = self.terminal_ui.find.get_mut(&card) else {
            return;
        };
        if !find.open || find.request != request || find.query != query {
            return;
        }
        let handle = match self.cards.get(&card) {
            Some(CardRuntime::Terminal(handle)) => Some(handle),
            _ => None,
        };
        let view_end = handle.map_or(0, |handle| {
            let scroll = handle.snapshot().scroll;
            scroll.top().saturating_add(scroll.len)
        });
        find.truncated = truncated;
        if let Some(found) = find.take_matches(matches, view_end)
            && let Some(handle) = handle
        {
            scroll_to_match(handle, found);
        }
    }

    pub(super) fn refresh_live_terminal_find(&mut self, card: CardId) -> Task<Message> {
        let Some(find) = self.terminal_ui.find.get_mut(&card) else {
            return Task::none();
        };
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return Task::none();
        };
        let snapshot = handle.snapshot();
        // Sees the view arrive at a match, to tell when it is scrolled away.
        find.left_by(snapshot.scroll);
        let Some(generation) = find.schedule_refresh(SearchContent::of(&snapshot)) else {
            return Task::none();
        };
        // Coalesce continuous output without postponing search indefinitely.
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Message::TerminalFind(Action::Refresh(card, generation))
        })
    }

    pub(super) fn terminal_find_props(&self, card: CardId) -> Option<TerminalFindProps> {
        let find = self.terminal_ui.find.get(&card).filter(|find| find.open)?;
        Some(TerminalFindProps {
            query: find.query.clone(),
            case_sensitive: find.case_sensitive,
            focused: find.focused,
            selected: find.selected,
            truncated: find.truncated,
            request: find.request,
            matches: FindMatchesProp(find.matches.clone()),
            can_step: !self.workspace_inputs_blocked(),
        })
    }

    fn terminal_context_directory(&self, card: CardId) -> Option<PathBuf> {
        self.terminal_ui
            .working_directories
            .get(&card)
            .cloned()
            .or_else(|| self.quick_action_directory(card).map(Path::to_path_buf))
    }

    pub(super) fn terminal_context_menu_props(
        &self,
        card: CardId,
    ) -> Option<TerminalContextMenuProps> {
        let context = self
            .terminal_ui
            .context
            .as_ref()
            .filter(|context| context.card == card)?;
        Some(TerminalContextMenuProps {
            point_x_bits: context.point.x.to_bits(),
            point_y_bits: context.point.y.to_bits(),
            selection: context.selection,
            link: context.link.clone(),
            can_open_folder: self.terminal_context_directory(card).is_some(),
            folder_label: crate::ui_controls::CommonAction::folder_label(
                crate::device::selected().map(|device| device.name.as_str()),
            ),
        })
    }

    #[cfg(test)]
    pub(super) fn terminal_find_view(&self, card: CardId) -> Option<Element<'static, Message>> {
        let props = self.terminal_find_props(card)?;
        Some(terminal_find_strip_view(card, &props))
    }

    /// Closes `card`'s context menu, when the open one is its own.
    fn take_terminal_context(&mut self, card: CardId) -> Option<Context> {
        self.terminal_ui
            .context
            .take_if(|context| context.card == card)
    }

    /// The terminal's context menu, open where the terminal took a right
    /// click as its own: the clipboard and find, then the link under the
    /// pointer. Copy waits for a selection.
    #[cfg(test)]
    pub(super) fn terminal_menu(
        &self,
        card: CardId,
    ) -> Option<Vec<crate::ui_controls::MenuItem<'static, Message>>> {
        let props = self.terminal_context_menu_props(card)?;
        Some(terminal_menu_view(card, &props))
    }

    pub(super) fn terminal_paste_dialog(&self) -> Option<Element<'_, Message>> {
        let (card, text) = self.terminal_ui.paste.as_ref()?;
        let card = *card;
        Some(dialog_ui::overlay(dialog_ui::confirmation_surface(dialog_ui::Question::PasteMultipleLines, widget::column::with_children(vec![
            crate::design::title("Paste multiple lines?").into(),
            notice_body("This program does not use bracketed paste. Each newline may run a command immediately."),
            widget::text(paste_summary(text)).into(),
        ]).spacing(space::M), dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel").id(widget::Id::from(PASTE_CANCEL))
                .on_press(Message::TerminalFind(Action::ConfirmPaste(card, false))),
            crate::ui_controls::button::primary("Paste").id(widget::Id::from(PASTE_CONFIRM)).on_press(Message::TerminalFind(Action::ConfirmPaste(card, true))),
        ), 480.0), Some(Message::TerminalFind(Action::ConfirmPaste(card, false))), 1.0))
    }
}

/// Counts lines in pasted terminal text across `\r\n`, `\n`, and bare `\r`
/// (which submits commands just like `\n`), ignoring one trailing line ending
/// the way [`str::lines`] does.
fn paste_line_count(text: &str) -> usize {
    let trimmed = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\n', '\r']))
        .unwrap_or(text);
    let mut lines = 1;
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines += 1;
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
            }
            b'\n' => {
                lines += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    lines
}

fn paste_summary(text: &str) -> String {
    let lines = paste_line_count(text);
    let chars = text.chars().count();
    let line_word = if lines == 1 { "line" } else { "lines" };
    let char_word = if chars == 1 {
        "character"
    } else {
        "characters"
    };
    format!("{lines} {line_word} · {chars} {char_word}")
}
