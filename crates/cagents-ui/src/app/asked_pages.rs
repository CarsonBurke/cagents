//! Web pages that programs on this window's device open. Each waits in a
//! notice until the person opens it: nothing opens by itself, and nothing
//! takes the keyboard. See [`crate::web_page`].

use super::notice_row::{Action, NoticeAction};
use super::*;
use crate::web_page::{self, Page};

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
    pub(super) fn pages_asked(&mut self, device: &str, pages: Vec<Page>) {
        for page in pages {
            let Some(url) = web_page::address(&page.url) else {
                continue;
            };
            // Its pane may have closed since.
            if let Some((card, _)) = self.session_card(page.session) {
                self.notices.record(notice(device, card, &url));
            }
        }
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
        app.pages_asked(
            "build-host",
            vec![Page {
                session,
                url: url.into(),
            }],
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
        let asked: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.details.clone().unwrap())
            .collect();
        assert_eq!(asked, ["https://three.test/", "https://two.test/"]);

        // A press meant for the page that was there opens neither: the button
        // is another, and so is what it asks for.
        let newest = action(app.notices.recent().next().unwrap()).unwrap();
        assert_ne!(stale.id, newest.id);
        drop(app.update(stale.message));
        assert!(opened.lock().unwrap().is_empty());
        assert_eq!(app.notices.len(), 2);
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
