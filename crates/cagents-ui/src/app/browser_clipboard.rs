//! A page asking to read the clipboard.
//!
//! A page's `navigator.clipboard.read` or `readText` reaches the window
//! only from the focused frame of a browser pane the person has just
//! clicked or typed in; the browser host refuses the rest. The window then
//! asks the person under the pane's toolbar, which the page can't draw over,
//! naming the origin that asks. The page gets the system clipboard's text
//! only if they allow it, once: the next read asks again. The clipboard
//! often holds what the person copied from elsewhere, such as a password,
//! and a paste with the keyboard or the context menu needs no asking.
//!
//! The row appears between the toolbar and the page, so a click meant for
//! the top of the page could land on it as it appears. Allow takes no press
//! until [`ARMS_AFTER`] has passed.

use super::*;
use crate::browser::DelegateRequestId;

/// How long after the question appears Allow begins to take presses.
const ARMS_AFTER: Duration = Duration::from_millis(500);

/// The question shown for a browser pane.
#[derive(Debug)]
struct Question {
    request: DelegateRequestId,
    /// The browser whose page asked, which a pane's later browser isn't.
    source: u64,
    origin: String,
    embedder: Option<String>,
    /// Allow takes presses.
    armed: bool,
    /// Its number, which a stale [`Action::Arm`] doesn't match.
    number: u64,
}

#[derive(Debug, Default)]
pub(super) struct State {
    questions: HashMap<CardId, Question>,
    last: u64,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Allow may now be pressed on question `number` of pane `card`.
    Arm {
        card: CardId,
        number: u64,
    },
    Allow(CardId),
    Deny(CardId),
    /// The clipboard's text, for the read the person allowed.
    Read {
        card: CardId,
        source: u64,
        request: DelegateRequestId,
        value: iced::runtime::clipboard::ReadResult<String>,
    },
}

/// What the person reads of `origin`: the host and port of an `https`
/// origin, and the whole of any other, which says that the page isn't
/// encrypted.
pub(super) fn shown(origin: &str) -> &str {
    origin.strip_prefix("https://").unwrap_or(origin)
}

/// The question as the person reads it.
fn question_text(origin: &str, embedder: Option<&str>) -> String {
    match embedder {
        Some(embedder) => format!(
            "{}, embedded in {}, wants to read your clipboard",
            shown(origin),
            shown(embedder)
        ),
        None => format!("{} wants to read your clipboard", shown(origin)),
    }
}

impl Cagents {
    /// The page in browser pane `card` asks, as `request`, whether `origin`
    /// may read the clipboard. A question already shown for the pane is
    /// refused: the host asks one at a time, so it is stale.
    pub(super) fn ask_browser_clipboard_read(
        &mut self,
        card: CardId,
        request: DelegateRequestId,
        origin: String,
        embedder: Option<String>,
    ) -> Task<Message> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get(&card) else {
            return Task::none();
        };
        let source = browser.handle.event_source_id();
        self.refuse_browser_clipboard_read(card);
        self.browser_clipboard.last += 1;
        let number = self.browser_clipboard.last;
        self.browser_clipboard.questions.insert(
            card,
            Question {
                request,
                source,
                origin,
                embedder,
                armed: false,
                number,
            },
        );
        cosmic::task::future(async move {
            tokio::time::sleep(ARMS_AFTER).await;
            Message::BrowserClipboard(Action::Arm { card, number })
        })
    }

    /// Refuses the question shown for browser pane `card`, if there is one:
    /// its page is gone, or another question replaces it.
    pub(super) fn refuse_browser_clipboard_read(&mut self, card: CardId) {
        if let Some(question) = self.browser_clipboard.questions.remove(&card) {
            self.answer_browser_clipboard_read(
                card,
                question.source,
                question.request,
                Err("the person did not allow reading the clipboard".to_owned()),
            );
        }
    }

    fn answer_browser_clipboard_read(
        &self,
        card: CardId,
        source: u64,
        request: DelegateRequestId,
        answer: Result<String, String>,
    ) {
        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card)
            && browser.handle.event_source_id() == source
        {
            let _ = browser.handle.respond_clipboard(request, answer);
        }
    }

    pub(super) fn update_browser_clipboard(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Arm { card, number } => {
                if let Some(question) = self.browser_clipboard.questions.get_mut(&card)
                    && question.number == number
                {
                    question.armed = true;
                }
                Task::none()
            }
            Action::Allow(card) => {
                let armed = self
                    .browser_clipboard
                    .questions
                    .get(&card)
                    .is_some_and(|question| question.armed);
                let Some(question) = armed
                    .then(|| self.browser_clipboard.questions.remove(&card))
                    .flatten()
                else {
                    return Task::none();
                };
                let Question {
                    request, source, ..
                } = question;
                iced::runtime::clipboard::read_result()
                    .map(move |value| {
                        Message::BrowserClipboard(Action::Read {
                            card,
                            source,
                            request,
                            value,
                        })
                    })
                    .map(cosmic::Action::App)
            }
            Action::Deny(card) => {
                self.refuse_browser_clipboard_read(card);
                Task::none()
            }
            Action::Read {
                card,
                source,
                request,
                value,
            } => {
                // An empty clipboard reads as empty text, as in any browser.
                let answer = value
                    .map(Option::unwrap_or_default)
                    .map_err(|error| error.to_string());
                self.answer_browser_clipboard_read(card, source, request, answer);
                Task::none()
            }
        }
    }

    /// The question the page now in browser pane `card` waits on, if any.
    fn current_question(&self, card: CardId) -> Option<&Question> {
        let question = self.browser_clipboard.questions.get(&card)?;
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Browser(browser))
                if browser.handle.event_source_id() == question.source
        )
        .then_some(question)
    }

    /// Whether browser pane `card` shows the question.
    pub(super) fn asks_for_clipboard(&self, card: CardId) -> bool {
        self.current_question(card).is_some()
    }

    /// The question under browser pane `card`'s toolbar, if its page asked
    /// one.
    pub(super) fn browser_clipboard_question<'a>(
        &'a self,
        card: CardId,
    ) -> Option<Element<'a, Message>> {
        let question = self.current_question(card)?;
        let icon = widget::icon(Icon::Copy.handle()).size(design::ROW_ICON_SIZE);
        let allow = crate::ui_controls::button::primary("Allow")
            .id(card_control_id(card, "browser.clipboard-allow"))
            .name("Allow this page to read the clipboard once")
            .on_press_maybe(
                question
                    .armed
                    .then_some(Message::BrowserClipboard(Action::Allow(card))),
            );
        let deny = crate::ui_controls::button::secondary("Don't allow")
            .id(card_control_id(card, "browser.clipboard-deny"))
            .on_press(Message::BrowserClipboard(Action::Deny(card)));
        Some(
            widget::container(
                widget::row::with_children(vec![
                    icon.into(),
                    design::body(question_text(
                        &question.origin,
                        question.embedder.as_deref(),
                    ))
                    .width(Length::Fill)
                    .into(),
                    deny.into(),
                    allow.into(),
                ])
                .align_y(Alignment::Center)
                .spacing(space::S),
            )
            .padding([space::XS, space::S])
            .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window with one person's browser pane, and the pane.
    fn app_with_page() -> (Cagents, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let page = Url::parse("https://docs.example.com/").unwrap();
        app.cards.insert(
            card,
            CardRuntime::Browser(Box::new(BrowserRuntime {
                handle: crate::browser::BrowserHandle::fixture(),
                ime: None,
                lifecycle: crate::browser::BrowserLifecycle::Visible,
                address: BrowserAddress::location(&page),
                typing: None,
                address_error: false,
                unverified: false,
                cut_off: false,
                waiting: false,
                elsewhere: false,
                cursor: None,
                load_state: None,
                title: None,
                document: None,
                find: None,
                zoom: cagents_browser::zoom::FULL,
                dialog: None,
                profile: None,
                driven: false,
                agent_connected: false,
                opener: None,
                kept: None,
            })),
        );
        (app, card)
    }

    fn answers(app: &Cagents, card: CardId) -> Vec<(DelegateRequestId, Result<String, String>)> {
        match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.sent_clipboard_answers(),
            _ => Vec::new(),
        }
    }

    fn ask(app: &mut Cagents, card: CardId) -> DelegateRequestId {
        let request = DelegateRequestId::clipboard();
        drop(app.handle_browser_event(
            card,
            BrowserEvent::Delegate(DelegateRequest::ClipboardPermission {
                id: request,
                origin: "https://docs.example.com".into(),
                embedder: None,
            }),
        ));
        request
    }

    fn number(app: &Cagents, card: CardId) -> u64 {
        app.browser_clipboard.questions[&card].number
    }

    #[test]
    fn allow_takes_no_press_until_the_question_has_been_seen() {
        let (mut app, card) = app_with_page();
        ask(&mut app, card);
        assert!(app.browser_clipboard_question(card).is_some());
        // A click meant for the page, landing as the row appears, does
        // nothing: the question stays and the page has no answer.
        drop(app.update(Message::BrowserClipboard(Action::Allow(card))));
        assert!(app.browser_clipboard.questions.contains_key(&card));
        assert!(answers(&app, card).is_empty());
        let number = number(&app, card);
        drop(app.update(Message::BrowserClipboard(Action::Arm { card, number })));
        drop(app.update(Message::BrowserClipboard(Action::Allow(card))));
        assert!(!app.browser_clipboard.questions.contains_key(&card));
        assert!(app.browser_clipboard_question(card).is_none());
    }

    #[test]
    fn the_allowed_read_gets_the_clipboards_text_and_empty_reads_as_empty() {
        let (mut app, card) = app_with_page();
        let source = match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.event_source_id(),
            _ => unreachable!(),
        };
        for (value, answer) in [(Some("copied".to_owned()), "copied"), (None, "")] {
            let request = DelegateRequestId::clipboard();
            drop(app.update(Message::BrowserClipboard(Action::Read {
                card,
                source,
                request,
                value: Ok(value),
            })));
            assert_eq!(answers(&app, card), vec![(request, Ok(answer.to_owned()))]);
        }
        // An answer for a browser the pane no longer shows goes nowhere.
        drop(app.update(Message::BrowserClipboard(Action::Read {
            card,
            source: source + 1,
            request: DelegateRequestId::clipboard(),
            value: Ok(Some("copied".to_owned())),
        })));
        assert!(answers(&app, card).is_empty());
    }

    #[test]
    fn a_refusal_a_page_that_is_gone_or_a_newer_question_refuses_the_read() {
        let (mut app, card) = app_with_page();
        let request = ask(&mut app, card);
        drop(app.update(Message::BrowserClipboard(Action::Deny(card))));
        assert!(matches!(&answers(&app, card)[..], [(id, Err(_))] if *id == request));
        assert!(app.browser_clipboard_question(card).is_none());

        let request = ask(&mut app, card);
        drop(app.handle_browser_event(
            card,
            BrowserEvent::DocumentStarted {
                arrival: crate::browser::DocumentArrival::Other,
                unverified: false,
            },
        ));
        assert!(matches!(&answers(&app, card)[..], [(id, Err(_))] if *id == request));
        assert!(app.browser_clipboard_question(card).is_none());

        // Its browser closes while the pane is out of view.
        let request = ask(&mut app, card);
        assert!(app.asks_for_clipboard(card));
        drop(app.handle_browser_event(
            card,
            BrowserEvent::LifecycleChanged(crate::browser::BrowserLifecycle::Hibernated),
        ));
        assert!(matches!(&answers(&app, card)[..], [(id, Err(_))] if *id == request));
        assert!(!app.asks_for_clipboard(card));

        let first = ask(&mut app, card);
        let old = number(&app, card);
        let second = ask(&mut app, card);
        assert!(matches!(&answers(&app, card)[..], [(id, Err(_))] if *id == first));
        // The first question's arming doesn't arm the second.
        drop(app.update(Message::BrowserClipboard(Action::Arm { card, number: old })));
        drop(app.update(Message::BrowserClipboard(Action::Allow(card))));
        assert_eq!(app.browser_clipboard.questions[&card].request, second);
    }

    #[test]
    fn the_question_names_who_asks() {
        assert_eq!(
            question_text("https://docs.example.com", None),
            "docs.example.com wants to read your clipboard"
        );
        // An unencrypted origin keeps its scheme, which says so.
        assert_eq!(
            question_text("http://localhost:8000", None),
            "http://localhost:8000 wants to read your clipboard"
        );
        assert_eq!(
            question_text("https://editor.example:8443", Some("https://news.example")),
            "editor.example:8443, embedded in news.example, wants to read your clipboard"
        );
    }
}
