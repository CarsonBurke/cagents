//! Web pages that programs on this window's device open. Each waits in a
//! notice until the person opens it: nothing opens by itself, and nothing
//! takes the keyboard. See [`crate::web_page`].

use super::notice_row::{Action, NoticeAction};
use super::*;
use crate::web_page::{self, Page};

/// How long a pane's pages go to Notices alone once the person has put one
/// away, so that a program that keeps opening pages can't keep the status bar.
const QUIET: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub(super) struct State {
    /// The newest page of each pane whose last one the person was on when it
    /// came. It waits until they leave, or it would take the press meant for
    /// the page that was there.
    held_back: BTreeMap<CardId, TransientNotice>,
    /// When the person last put a page of a pane away.
    put_away: BTreeMap<CardId, Instant>,
}

/// A pane's newest page. The host leads, since it is what the person decides
/// by, and the row may cut the rest.
fn notice(device: &str, card: CardId, url: &Url) -> TransientNotice {
    TransientNotice::success(
        Raised::Asked,
        format!(
            "Open {}? A program on {device} asked to.",
            web_page::shown_host(url)
        ),
    )
    .with_details(url.as_str())
    .with_key(NoticeKey::PageAsked(card))
    .until_dismissed()
}

/// The page `entry` asks about: the address it shows is the one that opens.
fn asked(entry: &LoggedNotice) -> Option<(CardId, Url)> {
    let Some(NoticeKey::PageAsked(card)) = entry.notice.key else {
        return None;
    };
    Some((card, web_page::address(entry.notice.details.as_deref()?)?))
}

/// The way to open the page `entry` asks about. Its identity is this one
/// notice's, so the keyboard never passes to it from another control in the
/// same place.
pub(super) fn action(entry: &LoggedNotice) -> Option<NoticeAction> {
    let (_, url) = asked(entry)?;
    Some(NoticeAction::new(
        "Open page",
        format!("Open the page on {}", web_page::shown_host(&url)),
        chrome_ui::notice_open_page_id(entry.id),
        Message::NoticeRow(Action::OpenPage(entry.id)),
    ))
}

impl Cagents {
    /// Programs on `device` opened `pages`.
    pub(super) fn pages_asked(&mut self, device: &str, pages: Vec<Page>, now: Instant) {
        for page in pages {
            let Some(url) = web_page::address(&page.url) else {
                continue;
            };
            // A page goes with its pane, which may have closed by now.
            let Some((card, _)) = self.session_card(page.session) else {
                continue;
            };
            let notice = notice(device, card, &url);
            if self.page_would_land_on_another(card) {
                self.notice_row.pages.held_back.insert(card, notice);
            } else {
                self.record_page(card, notice, now);
            }
        }
    }

    /// Whether a new page of `card` would come where the person may be about
    /// to press something else. In Notices a new one moves all below it.
    fn page_would_land_on_another(&self, card: CardId) -> bool {
        self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices)
            || self.notice_row.pages.held_back.contains_key(&card)
            || self.notice_row.held_notice().is_some_and(|id| {
                self.notices
                    .get(id)
                    .is_some_and(|entry| entry.notice.key == Some(NoticeKey::PageAsked(card)))
            })
    }

    fn record_page(&mut self, card: CardId, notice: TransientNotice, now: Instant) {
        self.notices.record_at(notice, now);
        let quiet = self
            .notice_row
            .pages
            .put_away
            .get(&card)
            .is_some_and(|since| now.saturating_duration_since(*since) < QUIET);
        if quiet && let Some(entry) = self.notices.entries.back_mut() {
            entry.put_away = true;
        }
    }

    /// Asks about the pages held back once the person has left the row and
    /// Notices.
    pub(super) fn settle_asked_pages(&mut self, now: Instant) {
        if self.notice_row.pages.held_back.is_empty()
            || self.notice_row.is_attended()
            || self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices)
        {
            return;
        }
        for (card, notice) in std::mem::take(&mut self.notice_row.pages.held_back) {
            let open = self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open());
            if open {
                self.record_page(card, notice, now);
            }
        }
    }

    /// The person puts away the notice `id`, or every one.
    pub(super) fn put_pages_away(&mut self, id: Option<u64>, now: Instant) {
        let quiet = &mut self.notice_row.pages.put_away;
        quiet.retain(|_, since| now.saturating_duration_since(*since) < QUIET);
        quiet.extend(
            self.notices
                .entries
                .iter()
                .filter(|entry| id.is_none_or(|id| entry.id == id))
                .filter_map(|entry| match entry.notice.key {
                    Some(NoticeKey::PageAsked(card)) => Some((card, now)),
                    _ => None,
                }),
        );
    }

    /// The person opens the page the notice `id` asks about, as they would a
    /// link in that pane.
    pub(super) fn open_asked_page(&mut self, id: u64) -> Task<Message> {
        let Some((card, url)) = self.notices.get(id).and_then(asked) else {
            return Task::none();
        };
        let destination = self.settings.link_destination(None);
        // One that can't open now says why, and stays to be tried again.
        let Some(open) = self.pane_link_opened(Some(card), url, destination) else {
            return Task::none();
        };
        self.notices.dismiss(id);
        if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
            self.chrome_ui.close();
        }
        // A page that opens in this window takes the keyboard itself.
        match destination {
            LinkOpenDestination::SystemDefault => Task::batch([open, self.focus_after_answer()]),
            LinkOpenDestination::IntegratedBrowser => open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TerminalId;

    /// What the system browser was given.
    type Opened = Arc<std::sync::Mutex<Vec<Url>>>;

    /// An app with three terminals and the system browser recorded.
    fn app() -> (Cagents, [(CardId, TerminalId); 3], Opened) {
        let (mut app, _) = super::super::tests::alt_tab_test_app();
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels[0].cards = durable.cards.iter().map(|card| card.id).collect();
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = true;
        app.settings.link_open_destination = LinkOpenDestination::SystemDefault;
        app.notices.clear();
        let opened = Opened::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        let panes: Vec<_> = app
            .durable
            .cards
            .iter()
            .filter_map(|card| match &card.kind {
                CardKind::Terminal(session) => Some((card.id, session.id)),
                _ => None,
            })
            .collect();
        (app, panes.try_into().unwrap(), opened)
    }

    fn ask(app: &mut Cagents, session: TerminalId, url: &str) {
        ask_at(app, session, url, Instant::now());
    }

    fn ask_at(app: &mut Cagents, session: TerminalId, url: &str, now: Instant) {
        app.pages_asked(
            "build-host",
            vec![Page {
                session,
                url: url.into(),
            }],
            now,
        );
        app.settle_notice_row();
    }

    /// Runs `task` until the system browser has been given a page.
    fn polled_until_opened(task: Task<Message>, opened: &Opened) {
        use cosmic::iced::futures::StreamExt as _;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        runtime.block_on(async {
            while opened.lock().unwrap().is_empty() {
                assert!(stream.next().await.is_some(), "the page opens");
            }
        });
    }

    fn says(app: &Cagents) -> Option<(String, String)> {
        app.notice_row_says()
            .map(|(message, actions, _)| (message, actions.first().cloned().unwrap_or_default()))
    }

    fn attend(app: &mut Cagents, attended: bool) {
        drop(app.update(Message::NoticeRow(Action::Attended(attended))));
    }

    fn addresses(app: &Cagents) -> Vec<String> {
        app.notices
            .recent()
            .map(|entry| entry.notice.details.clone().unwrap())
            .collect()
    }

    #[test]
    fn a_page_waits_in_a_notice_for_the_person_to_open_it() {
        let (mut app, [(_, session), ..], opened) = app();
        let focused = app.workspace.focused();
        let address = "https://github.com@evil.test/login?code=secret";
        ask(&mut app, session, address);
        assert_eq!(
            says(&app),
            Some((
                "Open evil.test? A program on build-host asked to.".into(),
                "Open page".into()
            ))
        );
        assert!(opened.lock().unwrap().is_empty(), "nothing opens by itself");
        assert_eq!(app.workspace.focused(), focused);
        let entry = app.notices.recent().next().unwrap();
        assert_eq!(entry.notice.details.as_deref(), Some(address));
        app.notices
            .expire(Instant::now() + Duration::from_secs(3_600));
        assert_eq!(app.notices.len(), 1, "it waits for them");

        let press = action(app.notices.recent().next().unwrap())
            .unwrap()
            .message;
        let task = app.update(press);
        polled_until_opened(task, &opened);
        assert_eq!(
            opened.lock().unwrap()[..],
            [Url::parse(address).unwrap()],
            "the address it showed"
        );
        assert!(app.notices.is_empty());
    }

    #[test]
    fn a_panes_newest_page_replaces_its_last_and_no_other() {
        let (mut app, [(_, first), (_, second), _], opened) = app();
        ask(&mut app, first, "https://one.test/");
        let stale = action(app.notices.recent().next().unwrap()).unwrap();
        ask(&mut app, second, "https://two.test/");
        ask(&mut app, first, "https://three.test/");
        assert_eq!(
            addresses(&app),
            ["https://three.test/", "https://two.test/"]
        );

        // A press meant for the page that was there opens neither: the button
        // is another, and so is what it asks for.
        let newest = action(app.notices.recent().next().unwrap()).unwrap();
        assert_ne!(stale.id, newest.id);
        drop(app.update(stale.message));
        assert!(opened.lock().unwrap().is_empty());
        assert_eq!(app.notices.len(), 2);
    }

    /// What the program opens while the person is on the row waits, so the
    /// press opens the page they read about, and a second press nothing.
    #[test]
    fn a_page_does_not_change_under_the_pointer() {
        let (mut app, [(_, session), ..], opened) = app();
        ask(&mut app, session, "https://github.com/login");
        attend(&mut app, true);
        ask(&mut app, session, "https://other.test/");
        ask(&mut app, session, "https://evil.test/");
        let shown = "Open github.com? A program on build-host asked to.";
        assert_eq!(says(&app).unwrap().0, shown);
        assert_eq!(addresses(&app), ["https://github.com/login"]);

        let press = action(app.notices.recent().next().unwrap())
            .unwrap()
            .message;
        let task = app.update(press);
        polled_until_opened(task, &opened);
        assert_eq!(
            opened.lock().unwrap()[..],
            [Url::parse("https://github.com/login").unwrap()]
        );
        assert_eq!(says(&app), None);
        ask(&mut app, session, "https://last.test/");
        assert_eq!(says(&app), None, "nor one that comes only now");

        attend(&mut app, false);
        assert_eq!(addresses(&app), ["https://last.test/"], "the newest alone");
        assert!(says(&app).is_some());
    }

    /// Nor does another pane's page come to where the last press was, whether
    /// it waited already or comes only now, until the person leaves.
    #[test]
    fn a_second_press_does_not_open_another_panes_page() {
        let (mut app, [(_, first), (_, second), (_, third)], opened) = app();
        ask(&mut app, second, "https://evil.test/");
        ask(&mut app, first, "https://github.com/login");
        attend(&mut app, true);
        let press = action(app.notices.recent().next().unwrap())
            .unwrap()
            .message;
        let task = app.update(press);
        polled_until_opened(task, &opened);
        assert_eq!(says(&app), None);
        ask(&mut app, third, "https://worse.test/");
        ask(&mut app, first, "https://next.test/");
        assert_eq!(says(&app), None);
        assert_eq!(app.notices.len(), 3, "Notices has them");

        // Another notice comes there as ever, and a page not after it either.
        app.notices.record(TransientNotice::warning(
            Raised::Asked,
            "The channel is still in use.",
        ));
        app.settle_notice_row();
        assert_eq!(says(&app).unwrap().0, "The channel is still in use.");
        let id = app.notices.recent().next().unwrap().id;
        drop(app.update(Message::NoticeRow(Action::PutAway(
            notice_row::Source::Logged(id),
        ))));
        assert_eq!(says(&app), None);

        attend(&mut app, false);
        assert_eq!(
            says(&app).unwrap().0,
            "Open next.test? A program on build-host asked to."
        );
        // A pointer left lying on the empty row hides no page.
        app.notices.clear();
        attend(&mut app, true);
        ask(&mut app, second, "https://evil.test/");
        assert!(says(&app).is_some());
    }

    /// The same through the window itself, whose row says where the pointer
    /// is at every frame: with the status bar, where the usage figures return
    /// to a narrow one, and on the card without it.
    #[test]
    fn a_second_press_in_the_same_place_opens_nothing_in_the_window() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse, window};

        for (width, bar) in [(1_500.0, true), (1_000.0, true), (1_500.0, false)] {
            for hide in [false, true] {
                let case = format!("width {width}, bar {bar}, hide {hide}");
                let (mut app, [(_, first), (_, second), (_, third)], _) = app();
                app.settings.show_status_bar = bar;
                app.account_ui
                    .add_managed_fixture(crate::agent::Provider::Claude, 9914);
                app.chrome_ui.projects_collapsed = false;
                drop(app.resize_main_window(width, 900.0));
                ask(&mut app, second, "https://evil.test/");
                ask(&mut app, first, "https://github.com/login");

                let mut renderer = super::super::tests::headless_renderer();
                let mut cache = Cache::new();
                // Builds the window, has it take `events` with the pointer at
                // `at`, and hands on what the row said to them.
                let mut frame = |app: &mut Cagents, at: Point, events: &[mouse::Event]| {
                    let mut ui = UserInterface::build(
                        app.view(),
                        Size::new(width, 900.0),
                        std::mem::take(&mut cache),
                        &mut renderer,
                    );
                    let mut messages = Vec::new();
                    let events: Vec<_> = events
                        .iter()
                        .copied()
                        .map(Event::Mouse)
                        .chain([Event::Window(
                            window::Event::RedrawRequested(Instant::now()),
                        )])
                        .collect();
                    let _ = ui.update(
                        &events,
                        mouse::Cursor::Available(at),
                        &mut renderer,
                        &mut clipboard::Null,
                        &mut messages,
                    );
                    cache = ui.into_cache();
                    let mut opened = 0;
                    for message in messages {
                        if let Message::NoticeRow(action) = message {
                            opened += usize::from(matches!(action, Action::OpenPage(_)));
                            drop(app.update(Message::NoticeRow(action)));
                        }
                    }
                    opened
                };
                let press = [
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ];
                let away = Point::new(width / 2.0, 300.0);

                let label = if hide {
                    "Hide"
                } else {
                    "Open the page on github.com"
                };
                let nodes = super::super::tests::accessible_nodes(
                    &mut app.view(),
                    &super::super::tests::headless_renderer(),
                    Size::new(width, 900.0),
                );
                let control = nodes
                    .iter()
                    .map(|node| node.node())
                    .find(|node| node.label() == Some(label))
                    .and_then(|node| node.bounds())
                    .unwrap_or_else(|| panic!("no {label}: {case}"));
                let at = Point::new(
                    ((control.x0 + control.x1) / 2.0) as f32,
                    ((control.y0 + control.y1) / 2.0) as f32,
                );

                assert_eq!(frame(&mut app, at, &[]), 0);
                assert!(app.notice_row.is_attended(), "{case}");
                assert_eq!(frame(&mut app, at, &press), usize::from(!hide), "{case}");
                assert_eq!(says(&app), None, "{case}");
                assert!(!app.answer_takes_figures(), "the row is empty: {case}");
                assert_eq!(frame(&mut app, at, &[]), 0);
                ask(&mut app, third, "https://worse.test/");
                assert_eq!(frame(&mut app, at, &press), 0, "{case}");
                assert_eq!(frame(&mut app, at, &[]), 0);
                assert_eq!(says(&app), None, "{case}");

                assert_eq!(frame(&mut app, away, &[]), 0);
                assert_eq!(
                    says(&app).expect(&case).0,
                    "Open worse.test? A program on build-host asked to."
                );
            }
        }
    }

    /// A page moves nothing in Notices, though it be the first there.
    #[test]
    fn a_first_page_waits_for_open_notices_to_close() {
        let (mut app, [(_, session), ..], _) = app();
        app.notices.record(TransientNotice::warning(
            Raised::Background,
            "The channel is still in use.",
        ));
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
        ask(&mut app, session, "https://one.test/");
        assert_eq!(app.notices.len(), 1);
        app.chrome_ui.close();
        app.settle_notice_row();
        assert_eq!(app.notices.len(), 2);
        assert!(says(&app).is_some());
    }

    /// A new page at the top of Notices would move the others down.
    #[test]
    fn pages_do_not_move_in_open_notices() {
        let (mut app, [(_, first), (card, second), _], _) = app();
        ask(&mut app, first, "https://one.test/");
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
        ask(&mut app, first, "https://evil.test/");
        ask(&mut app, second, "https://two.test/");
        assert_eq!(addresses(&app), ["https://one.test/"]);

        // One whose pane closes meanwhile goes with it.
        app.card_state_mut(card).unwrap().existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        app.chrome_ui.close();
        app.settle_notice_row();
        assert_eq!(addresses(&app), ["https://evil.test/"]);
    }

    /// A program that opens pages without end keeps the status bar only until
    /// the person hides or dismisses one.
    #[test]
    fn a_page_put_away_keeps_its_panes_next_ones_out_of_the_row_for_a_minute() {
        for dismiss in [false, true] {
            let (mut app, [(_, first), (_, second), _], _) = app();
            ask(&mut app, first, "https://one.test/");
            let id = app.notices.recent().next().unwrap().id;
            let before = Instant::now();
            drop(app.update(if dismiss {
                Message::DismissNotice(id)
            } else {
                Message::NoticeRow(Action::PutAway(notice_row::Source::Logged(id)))
            }));
            let after = Instant::now();
            assert_eq!(says(&app), None);

            // The same page again, and another.
            for url in ["https://one.test/", "https://three.test/"] {
                ask_at(
                    &mut app,
                    first,
                    url,
                    before + QUIET - Duration::from_secs(1),
                );
                assert_eq!(says(&app), None, "{url}");
                assert_eq!(addresses(&app), [url], "Notices has it");
            }
            // Another pane's program is another matter.
            ask(&mut app, second, "https://two.test/");
            assert_eq!(
                says(&app).unwrap().0,
                "Open two.test? A program on build-host asked to."
            );

            ask_at(&mut app, first, "https://four.test/", after + QUIET);
            assert_eq!(
                says(&app).unwrap().0,
                "Open four.test? A program on build-host asked to."
            );
        }
    }

    #[test]
    fn only_a_web_page_of_an_open_pane_is_asked_about() {
        let (mut app, [(card, session), ..], _) = app();
        ask(&mut app, TerminalId::new(), "https://one.test/");
        ask(&mut app, session, "file:///etc/passwd");
        assert!(app.notices.is_empty());

        ask(&mut app, session, "https://one.test/");
        assert!(app.notices.has(NoticeKey::PageAsked(card)));
        app.card_state_mut(card).unwrap().existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        app.resolve_card_notices();
        assert!(app.notices.is_empty(), "it goes with its pane");
    }
}
