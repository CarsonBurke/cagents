//! The panes of windows pages open. Such a window belongs with the page that
//! opened it: a sign-in answers that page and closes itself, wherever the
//! person has gone meanwhile.

use super::*;

impl Cagents {
    /// The pane whose page opened `card`'s as a window, which takes the
    /// keyboard back once `card` closes.
    pub(super) fn page_opener(&self, card: CardId) -> Option<CardId> {
        match self.cards.get(&card)? {
            #[cfg(target_os = "linux")]
            CardRuntime::Browser(browser) => browser.opener,
            _ => None,
        }
    }

    /// Makes `card` the pane its channel or view returns to if that was
    /// `opener`, for a strip the window doesn't show.
    #[cfg(target_os = "linux")]
    pub(super) fn hand_filed_focus(&mut self, opener: CardId, card: CardId) {
        for channel in &mut Arc::make_mut(&mut self.durable).channels {
            if channel.focused == Some(opener) && channel.cards.contains(&card) {
                channel.focused = Some(card);
            }
        }
        for focused in self.worktree_focus.values_mut() {
            if *focused == opener {
                *focused = card;
            }
        }
    }

    /// The page in `card` closed itself, so its pane goes too, whether or not
    /// the window shows it now.
    #[cfg(target_os = "linux")]
    pub(super) fn page_closed(&mut self, card: CardId) -> Task<Message> {
        if self.workspace.card(card).is_some() {
            return self.begin_card_close(card);
        }
        if let Some(opener) = self.page_opener(card) {
            self.hand_filed_focus(card, opener);
        }
        self.retire_offstrip_card(card)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{
        browser::{BrowserHandle, BrowserLifecycle, PageWindow},
        model::{ChannelId, ProjectChannel},
    };

    fn page_runtime(opener: Option<CardId>) -> CardRuntime {
        CardRuntime::Browser(Box::new(BrowserRuntime {
            handle: BrowserHandle::fixture(),
            ime: None,
            lifecycle: BrowserLifecycle::Visible,
            address: BrowserAddress::location(&blank()),
            typing: None,
            address_error: false,
            cursor: None,
            load_state: None,
            title: None,
            stepping: None,
            document: None,
            find: None,
            zoom: cagents_browser::zoom::FULL,
            dialog: None,
            profile: None,
            driven: false,
            agent_connected: false,
            opener,
        }))
    }

    /// An address no system browser is asked to show, as nothing shows pages
    /// here.
    fn blank() -> Url {
        Url::parse("about:blank").unwrap()
    }

    /// Opens a window for `page`'s page, and returns its pane.
    fn open(app: &mut Cagents, page: CardId) -> CardId {
        open_with(app, page, false, Some(PageWindow::fixture()))
    }

    fn open_with(
        app: &mut Cagents,
        page: CardId,
        background: bool,
        window: Option<PageWindow>,
    ) -> CardId {
        let before: HashSet<_> = app.durable.cards.iter().map(|card| card.id).collect();
        drop(app.update(Message::OpenPageWindow {
            opener: page,
            url: blank(),
            background,
            gesture: true,
            asked: Instant::now(),
            window,
        }));
        let opened = app
            .durable
            .cards
            .iter()
            .map(|card| card.id)
            .find(|card| !before.contains(card))
            .expect("the window has a pane");
        app.cards.insert(opened, page_runtime(Some(page)));
        opened
    }

    fn order(app: &Cagents) -> Vec<CardId> {
        app.workspace.order().collect()
    }

    fn channel(id: ChannelId, cards: &[CardId]) -> ProjectChannel {
        ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: ProjectId::new(),
            title: "channel".into(),
            ordinal: 0,
            shared: false,
            cards: cards.to_vec(),
            focused: cards.first().copied(),
            checkout: None,
        }
    }

    #[test]
    fn a_window_opens_beside_its_page_and_takes_the_keyboard_only_from_it() {
        let (mut app, ids) = super::super::tests::four_terminals();
        let page = ids[0];
        // The person has moved on by the time the page opens one.
        drop(app.update(Message::FocusCard(ids[2])));
        let late = open(&mut app, page);
        assert_eq!(order(&app)[..3], [page, late, ids[1]]);
        assert_eq!(app.workspace.focused(), Some(ids[2]));

        drop(app.update(Message::FocusCard(page)));
        let window = open(&mut app, page);
        assert_eq!(order(&app)[..3], [page, window, late]);
        assert_eq!(app.workspace.focused(), Some(window));
    }

    #[test]
    fn a_window_beside_a_page_out_of_view_moves_nothing_on_screen() {
        let (mut app, ids) = super::super::tests::four_terminals();
        drop(app.update(Message::FocusCard(ids[1])));
        let seen = open(&mut app, ids[0]);
        assert_eq!(app.exposure(seen), Exposure::Visible);
        drop(app.update(Message::FocusCard(ids[3])));
        // The page stays on screen until the strip has slid there.
        while app.workspace.is_animating() {
            let update = app.workspace.tick(Duration::from_millis(16));
            drop(app.apply_viewport(update, true, DurableChange::None));
        }
        let on_screen = |app: &Cagents| {
            let pane = app.workspace.card_geometry(ids[3]).unwrap();
            pane.start - app.workspace.camera().offset()
        };
        let place = on_screen(&app);
        let unseen = open(&mut app, ids[0]);
        assert_eq!(app.exposure(unseen), Exposure::Offscreen);
        assert_eq!(app.exposure(ids[3]), Exposure::Visible);
        assert!((on_screen(&app) - place).abs() < 1.0);
        assert!(!app.workspace.is_animating());
        assert_eq!(app.workspace.focused(), Some(ids[3]));
    }

    /// Links opened behind their page line up there, and the person reads on.
    #[test]
    fn a_link_opened_behind_its_page_leaves_the_keyboard_there() {
        let (mut app, ids) = super::super::tests::four_terminals();
        let page = ids[0];
        drop(app.update(Message::FocusCard(page)));
        let first = open_with(&mut app, page, true, None);
        let second = open_with(&mut app, page, true, None);
        assert_eq!(order(&app)[..4], [page, first, second, ids[1]]);
        let saved: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
        assert_eq!(saved, order(&app));
        assert_eq!(app.workspace.focused(), Some(page));
    }

    #[test]
    fn a_window_whose_page_closed_opens_nothing() {
        let (mut app, ids) = super::super::tests::four_terminals();
        drop(app.update(Message::OpenPageWindow {
            opener: CardId::new(),
            url: blank(),
            background: false,
            gesture: true,
            asked: Instant::now(),
            window: Some(PageWindow::fixture()),
        }));
        assert_eq!(order(&app), ids);
        assert_eq!(app.durable.cards.len(), ids.len());
    }

    #[test]
    fn a_window_that_closes_itself_gives_the_keyboard_back_to_its_page() {
        let (mut app, ids) = super::super::tests::four_terminals();
        let page = ids[0];
        let window = open(&mut app, page);
        assert_eq!(app.workspace.focused(), Some(window));
        drop(app.update(Message::PageClosed(window)));
        assert_eq!(
            app.workspace.pending_close().unwrap().target,
            crate::workspace::FocusTarget::Card(page),
            "not to the pane on its right"
        );
        drop(app.update(Message::CommitClose(window)));
        assert_eq!(order(&app), ids);
        assert_eq!(app.workspace.focused(), Some(page));
    }

    #[test]
    fn a_window_stays_with_its_page_in_a_channel_off_screen() {
        let (mut app, ids) = super::super::tests::four_terminals();
        let (page, right) = (CardId::new(), CardId::new());
        let shown = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        for id in [page, right] {
            let mut card = durable.cards[0].clone();
            card.id = id;
            card.kind = CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: blank(),
                history: vec![blank()],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::HistoryAndScroll,
            });
            durable.cards.push(card);
        }
        durable.channels = vec![
            channel(shown, &ids),
            channel(ChannelId::new(), &[page, right]),
        ];
        durable.active_channel = Some(shown);
        app.cards.insert(page, page_runtime(None));

        let window = open(&mut app, page);
        assert_eq!(order(&app), ids, "the channel on screen is left alone");
        assert_eq!(app.workspace.focused(), Some(ids[0]));
        let home = &app.durable.channels[1];
        assert!(home.cards.contains(&window));
        assert_eq!(home.focused, Some(window));
        let saved: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
        assert_eq!(saved[4..], [page, window, right]);
        assert_eq!(app.exposure(window), Exposure::Offscreen);

        // It answers its page and closes itself, still off screen.
        drop(app.update(Message::PageClosed(window)));
        assert!(!app.card_state(window).unwrap().existence.is_open());
        assert!(!app.cards.contains_key(&window));
        assert_eq!(app.durable.channels[1].focused, Some(page));
        assert_eq!(app.workspace.focused(), Some(ids[0]));
    }

    #[test]
    fn a_window_leaves_the_keyboard_with_the_rename_in_progress() {
        let (mut app, ids) = super::super::tests::four_terminals();
        drop(app.update_chrome(chrome_ui::Action::Rename(ids[0])));
        open(&mut app, ids[0]);
        assert_eq!(app.workspace.focused(), Some(ids[0]));
        assert!(app.chrome_ui.is_renaming());
    }

    #[test]
    fn a_window_opened_under_a_dialog_shows_once_that_closes() {
        let (mut app, ids) = super::super::tests::four_terminals();
        app.resume_ui.open = true;
        drop(app.update(Message::OpenPageWindow {
            opener: ids[0],
            url: blank(),
            background: false,
            gesture: true,
            asked: Instant::now(),
            window: Some(PageWindow::fixture()),
        }));
        assert_eq!(order(&app), ids);
        let released = super::super::tests::ready_app_messages(app.update(Message::CancelDialog));
        let opened = released
            .into_iter()
            .find(|message| matches!(message, Message::OpenPageWindow { .. }))
            .expect("the window is released");
        drop(app.update(opened));
        assert_eq!(order(&app).len(), ids.len() + 1);
        assert_eq!(order(&app)[0], ids[0]);
        assert_eq!(app.workspace.focused(), Some(order(&app)[1]));
    }

    #[test]
    fn a_window_that_closes_itself_under_a_dialog_goes_once_that_closes() {
        let (mut app, ids) = super::super::tests::four_terminals();
        let window = open(&mut app, ids[0]);
        app.resume_ui.open = true;
        drop(app.update(Message::PageClosed(window)));
        assert!(app.workspace.pending_close().is_none());
        let released = super::super::tests::ready_app_messages(app.update(Message::CancelDialog));
        let closed = released
            .into_iter()
            .find(|message| matches!(message, Message::PageClosed(_)))
            .expect("the close is released");
        drop(app.update(closed));
        assert_eq!(app.workspace.pending_close().unwrap().unmounting, window);
    }
}
