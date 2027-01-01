//! The dialogs a page's scripts open, `alert`, `confirm` and `prompt`, the
//! question before leaving a page that would lose what it holds, whether to
//! open a server on this computer whose certificate can't be verified, and who
//! the person is to a server that asks by HTTP's own means.
//!
//! The page waits on its dialog, so it is asked under the pane's toolbar,
//! as the clipboard question is: the page can't draw over it, and the rest
//! of the window goes on. It names the origin that asks, which the page's
//! own words can't be taken for.
//!
//! A page chooses when its dialog appears, and one of the application's own
//! can close over it at any time, so what the person was doing then must not
//! answer it. No press accepts it until it has been in view for
//! [`ARMS_AFTER`], and no key answers it until it has also had the keyboard
//! for as long, with nothing typed meanwhile. From a page's second dialog on,
//! the person can have the rest dismissed unseen.

use super::{browser_clipboard::shown, *};
use cagents_browser::protocol::{CertificateProblem, Dialog, DialogKind, MAX_SECRET, Secret};
use std::borrow::Cow;

/// How long a dialog waits, with nothing typed at it, before it can be
/// answered. What is typed in a prompt later than that is its answer, and
/// holds nothing up.
const ARMS_AFTER: Duration = Duration::from_millis(500);

/// The tallest a page's words get before they scroll.
const MESSAGE_HEIGHT: f32 = 160.0;

/// The dialog a browser pane's page waits on.
#[derive(Debug)]
pub(super) struct Asked {
    dialog: Dialog,
    /// The device, and its port, that an address on this computer leads to.
    device: Option<(String, u16)>,
    /// What the person typed for a prompt, once they changed what it offers.
    text: Option<String>,
    /// What they sign in with.
    name: Secret,
    password: Secret,
    /// One of its controls has the keyboard.
    focused: bool,
    /// In view, with nothing over it.
    seen: Since,
    /// In view, and with the keyboard.
    heard: Since,
}

/// Whether something holds, and has for [`ARMS_AFTER`].
#[derive(Debug, Default)]
struct Since {
    settles_at: Option<Instant>,
}

impl Since {
    fn follow(&mut self, holds: bool) {
        if holds {
            self.settles_at
                .get_or_insert_with(|| Instant::now() + ARMS_AFTER);
        } else {
            self.settles_at = None;
        }
    }

    /// Has it settle anew, if it holds.
    fn restart(&mut self) {
        if self.settles_at.take().is_some() {
            self.follow(true);
        }
    }

    fn holds(&self) -> bool {
        self.settles_at.is_some()
    }

    fn settled(&self) -> bool {
        self.settles_at.is_some_and(|at| at <= Instant::now())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Accept,
    Cancel,
    /// Cancels it, and the page's later ones unseen.
    Silence,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// A prompt's answer.
    Text(String),
    /// Who they sign in as.
    Name(Secret),
    Password(Secret),
    /// Its button was clicked or tapped.
    Press(Answer),
    /// A key gave the answer.
    Key(Answer),
    /// The person is still typing what they were before it appeared, or
    /// holds Enter down from then.
    Busy,
    /// Whether one of its controls has the keyboard now.
    Focused(bool),
}

impl Action {
    /// Whether the person did it, rather than the window telling of itself.
    pub(super) fn is_user_action(&self) -> bool {
        !matches!(self, Self::Focused(_))
    }
}

/// What a dialog says and offers, besides the page's own words.
struct Wording {
    title: String,
    /// Its text where the page gives none.
    body: Option<Cow<'static, str>>,
    accept: &'static str,
    cancel: Option<&'static str>,
}

const REFUSED: &str = "That user name or password wasn't accepted.";
const UNENCRYPTED: &str = "This page uses http, so your password is sent unencrypted.";

/// What there is to know before signing in.
fn sign_in_text(encrypted: bool, refused: bool) -> Option<Cow<'static, str>> {
    let said: Vec<_> = [(refused, REFUSED), (!encrypted, UNENCRYPTED)]
        .into_iter()
        .filter_map(|(holds, text)| holds.then_some(text))
        .collect();
    (!said.is_empty()).then(|| said.join(" ").into())
}

/// Why the certificate of the server asked about can't be verified.
fn certificate_text(
    problem: CertificateProblem,
    changed: bool,
    device: Option<&(String, u16)>,
) -> String {
    let problem = match problem {
        CertificateProblem::Issuer => {
            "Its certificate isn't from an authority this computer trusts, as is usual for a development server."
        }
        CertificateProblem::Name => "Its certificate is for another name.",
        CertificateProblem::Date => "Its certificate has expired, or isn't valid yet.",
    };
    let mut text = String::new();
    if let Some((device, port)) = device {
        text = format!("This address leads to port {port} on {device}. ");
    }
    if changed {
        text.push_str("The certificate isn't the one you accepted before. ");
    }
    text + problem + " Open it only if you know this server."
}

/// The words around `dialog`, which name who asks: see [`shown`].
fn wording(dialog: &Dialog, device: Option<&(String, u16)>) -> Wording {
    let leave = |title: &str, accept| Wording {
        title: title.into(),
        body: Some("Changes you made may not be saved.".into()),
        accept,
        cancel: Some("Stay"),
    };
    match dialog.kind {
        DialogKind::Leave { reload: false } => leave("Leave this page?", "Leave"),
        DialogKind::Leave { reload: true } => leave("Reload this page?", "Reload"),
        DialogKind::Certificate { problem, changed } => Wording {
            title: format!(
                "Can't verify {}",
                dialog.origin.as_deref().map_or("this server", shown)
            ),
            body: Some(certificate_text(problem, changed, device).into()),
            accept: "Open anyway",
            cancel: Some("Cancel"),
        },
        DialogKind::SignIn { encrypted, refused } => Wording {
            title: format!(
                "Sign in to {}",
                dialog.origin.as_deref().map_or("this server", shown)
            ),
            body: sign_in_text(encrypted, refused),
            accept: "Sign in",
            cancel: Some("Cancel"),
        },
        DialogKind::Alert | DialogKind::Confirm | DialogKind::Prompt { .. } => Wording {
            title: match (&dialog.origin, &dialog.embedder) {
                (Some(origin), Some(embedder)) => {
                    format!("{}, embedded in {}, says", shown(origin), shown(embedder))
                }
                (Some(origin), None) => format!("{} says", shown(origin)),
                (None, Some(embedder)) => {
                    format!("A page embedded in {} says", shown(embedder))
                }
                (None, None) => "This page says".into(),
            },
            body: None,
            accept: "OK",
            cancel: (dialog.kind != DialogKind::Alert).then_some("Cancel"),
        },
    }
}

/// The device, and its port, that the address asked about leads to from this
/// computer: see [`crate::device::loopback`].
fn carried_from(dialog: &Dialog) -> Option<(String, u16)> {
    if !matches!(dialog.kind, DialogKind::Certificate { .. }) {
        return None;
    }
    let device = crate::device::selected()?;
    let url = Url::parse(dialog.origin.as_deref()?).ok()?;
    let port = crate::device::loopback::carried(device, &url)?;
    Some((device.name.clone(), port))
}

fn input_id(card: CardId) -> widget::Id {
    card_control_id(card, "browser.dialog-text")
}

const ACCEPT: &str = "browser.dialog-accept";

fn accept_id(card: CardId) -> widget::Id {
    card_control_id(card, ACCEPT)
}

/// What of the dialog takes the keyboard.
pub(super) fn focus_id(card: CardId, asked: &Asked) -> widget::Id {
    match asked.dialog.kind {
        DialogKind::Prompt { .. } | DialogKind::SignIn { .. } => input_id(card),
        _ => accept_id(card),
    }
}

/// What a key does to a dialog none of whose controls took it.
fn unclaimed(event: &keyboard::Event) -> Option<Action> {
    answer(event).or_else(|| crate::interaction::typed_text(event).map(|_| Action::Busy))
}

/// What a key does to the dialog's button for `answer`: any Enter presses
/// it, whatever is held with that.
fn pressed(event: &keyboard::Event, answer: Answer) -> Option<Action> {
    match event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            repeat,
            ..
        } => Some(if *repeat {
            Action::Busy
        } else {
            Action::Key(answer)
        }),
        _ => None,
    }
}

/// The keys that answer a dialog.
fn answer(event: &keyboard::Event) -> Option<Action> {
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    match key {
        keyboard::key::Named::Enter if *repeat => Some(Action::Busy),
        _ if !modifiers.is_empty() => None,
        keyboard::key::Named::Enter => Some(Action::Key(Answer::Accept)),
        keyboard::key::Named::Escape if !repeat => Some(Action::Key(Answer::Cancel)),
        _ => None,
    }
}

impl Cagents {
    /// The page in browser pane `card` waits on `dialog`, or on none.
    pub(super) fn browser_dialog_changed(
        &mut self,
        card: CardId,
        dialog: Option<Dialog>,
    ) -> Task<Message> {
        let Some(dialog) = dialog else {
            self.close_browser_dialog(card);
            return Task::none();
        };
        let holds_keyboard = self.card_holds_keyboard(card);
        let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let device = carried_from(&dialog);
        let asked = browser.dialog.insert(Asked {
            dialog,
            device,
            text: None,
            name: Secret::default(),
            password: Secret::default(),
            focused: false,
            seen: Since::default(),
            heard: Since::default(),
        });
        // What the person types in the address or find bar stays there, as
        // does what they type in the sidebar.
        if !holds_keyboard || browser.typing.is_some() {
            return Task::none();
        }
        let prompts = matches!(asked.dialog.kind, DialogKind::Prompt { .. });
        let answer = focus_id(card, asked);
        let focus = self.focus_unless_held_outside(answer, None, None);
        if prompts {
            focus.chain(iced::widget::operation::select_all(input_id(card)))
        } else {
            focus
        }
    }

    /// Has each dialog know since when it is in view and has the keyboard. It
    /// looks after every update, as whatever covered it closes, or it comes
    /// into view, in many ways.
    pub(super) fn reconcile_browser_dialogs(&mut self) {
        let asked: Vec<_> = self
            .cards
            .iter()
            .filter(|(_, runtime)| {
                matches!(runtime, CardRuntime::Browser(browser) if browser.dialog.is_some())
            })
            .map(|(card, _)| *card)
            .collect();
        for card in asked {
            let seen = self.workspace.is_in_viewport(card)
                && !self.pane_content_inputs_blocked(card)
                && !self.workspace_switcher_shown();
            // A held switcher has the keys before its panel shows.
            let held = self.workspace_switcher_held();
            let window_focused = self.refresh_ui.focused;
            if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card)
                && let Some(asked) = &mut browser.dialog
            {
                asked.seen.follow(seen);
                asked
                    .heard
                    .follow(seen && !held && window_focused && asked.focused);
            }
        }
        // A pane passes in and out of the strip while an update runs others.
        if self.dispatching == 0 {
            self.mark_waiting_pages();
        }
    }

    /// Marks the panes out of view whose page waits on its dialog, or on
    /// whether it may read the clipboard, as a pane whose agent waits for an
    /// answer is marked: nothing else tells of it there. A pane in view shows
    /// the question itself, even under a menu or the palette, which soon
    /// close.
    fn mark_waiting_pages(&mut self) {
        let waiting = self
            .cards
            .iter()
            .filter(|(card, runtime)| {
                let asks = match runtime {
                    CardRuntime::Browser(browser) => {
                        browser.dialog.is_some() || self.asks_for_clipboard(**card)
                    }
                    _ => false,
                };
                asks && !self.workspace.is_in_viewport(**card) && !self.closes_out_of_sight(**card)
            })
            .map(|(card, _)| *card)
            .collect();
        if self.sidebar_state.set_page_dialogs(waiting) {
            self.refresh_sidebar_channels();
        }
    }

    /// Lets go of the dialog browser pane `card` shows. Its controls' focus
    /// goes with them, so the page takes the keyboard back if they had it.
    fn close_browser_dialog(&mut self, card: CardId) {
        if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
            browser.dialog = None;
        }
    }

    pub(super) fn update_browser_dialog(&mut self, card: CardId, action: Action) -> Task<Message> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let Some(asked) = &mut browser.dialog else {
            return Task::none();
        };
        let answer = match action {
            Action::Focused(focused) => {
                asked.focused = focused;
                return Task::none();
            }
            Action::Text(_) | Action::Name(_) | Action::Password(_) => {
                let fits = |secret: &Secret| secret.as_str().len() <= MAX_SECRET;
                match action {
                    Action::Text(text) => asked.text = Some(text),
                    Action::Name(name) if fits(&name) => asked.name = name,
                    Action::Password(password) if fits(&password) => asked.password = password,
                    _ => {}
                }
                // The end of what they were typing in the page, not yet an
                // answer. Of one that has been there, it is.
                if !asked.seen.settled() {
                    asked.restart();
                }
                return Task::none();
            }
            Action::Busy => {
                asked.restart();
                return Task::none();
            }
            // Nor is a key pressed again and again an answer, or one amid
            // what they were typing.
            Action::Key(_) if !asked.heard.settled() => {
                if asked.seen.settled() {
                    asked.heard.restart();
                } else {
                    asked.restart();
                }
                return Task::none();
            }
            Action::Press(Answer::Accept) if !asked.seen.settled() => return Task::none(),
            Action::Press(_) if !asked.seen.holds() => return Task::none(),
            Action::Key(answer) | Action::Press(answer) => answer,
        };
        let accept = answer == Answer::Accept;
        let silence = answer == Answer::Silence;
        let id = asked.dialog.id;
        // Left as it was offered, the host gives back the whole of it.
        let text = asked.text.take().filter(|_| accept);
        let name = std::mem::take(&mut asked.name);
        let password = std::mem::take(&mut asked.password);
        let signs_in = accept && matches!(asked.dialog.kind, DialogKind::SignIn { .. });
        self.close_browser_dialog(card);
        browser_command(
            &self.cards,
            card,
            |handle| {
                if signs_in {
                    handle.sign_in(id, name, password)
                } else {
                    handle.answer_dialog(id, accept, text, silence)
                }
            },
            &mut self.status,
        )
    }

    /// The dialog under browser pane `card`'s toolbar, if its page waits on
    /// one.
    pub(super) fn browser_dialog(&self, card: CardId) -> Option<Element<'_, Message>> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get(&card) else {
            return None;
        };
        let asked = browser.dialog.as_ref()?;
        let message = move |action| Message::BrowserDialog(card, action);
        let believed = asked.focused;
        let reports = crate::interaction::focus_reported(view(card, asked), move |focused| {
            let focused = focused.is_some();
            (focused != believed).then(|| message(Action::Focused(focused)))
        });
        // The keys of another pane, the address bar or the sidebar aren't
        // the dialog's.
        Some(crate::interaction::focused_unclaimed_key(
            reports,
            move |event| unclaimed(event).map(message),
        ))
    }
}

impl Asked {
    fn restart(&mut self) {
        self.seen.restart();
        self.heard.restart();
    }
}

fn view(card: CardId, asked: &Asked) -> Element<'_, Message> {
    let message = move |action| Message::BrowserDialog(card, action);
    let Wording {
        title,
        body,
        accept,
        cancel,
    } = wording(&asked.dialog, asked.device.as_ref());
    // A page can put its words, and the name of its host, in one long run.
    let wrapped = iced::widget::text::Wrapping::WordOrGlyph;
    let mut rows: Vec<Element<'_, Message>> = vec![design::heading(title).wrapping(wrapped).into()];
    let words = body.unwrap_or(Cow::Borrowed(asked.dialog.message.as_str()));
    if !words.is_empty() {
        rows.push(
            widget::container(widget::scrollable(
                design::body(words).wrapping(wrapped).width(Length::Fill),
            ))
            .max_height(MESSAGE_HEIGHT)
            .into(),
        );
    }
    if let DialogKind::Prompt { text: offered } = &asked.dialog.kind {
        rows.push(crate::interaction::focused_key(
            crate::ui_controls::field::text("", asked.text.as_ref().unwrap_or(offered))
                .id(input_id(card))
                .name("Answer")
                .on_input(move |text| message(Action::Text(text)))
                .width(Length::Fill),
            move |event| answer(event).map(message),
        ));
    }
    if matches!(asked.dialog.kind, DialogKind::SignIn { .. }) {
        let fields = [
            crate::ui_controls::field::text("User name", asked.name.as_str())
                .private()
                .id(input_id(card))
                .on_input(move |name| message(Action::Name(name.into()))),
            crate::ui_controls::field::text("Password", asked.password.as_str())
                .secure(true)
                .id(card_control_id(card, "browser.dialog-password"))
                .on_input(move |password| message(Action::Password(password.into()))),
        ];
        rows.extend(fields.map(|field| {
            crate::interaction::focused_key(field.width(Length::Fill), move |event| {
                answer(event).map(message)
            })
        }));
    }
    let button = move |button: crate::ui_controls::button::Button<'static, Message>, id, answer| {
        crate::interaction::focused_key(
            button
                .id(card_control_id(card, id))
                .on_press(message(Action::Press(answer))),
            move |event| pressed(event, answer).map(message),
        )
    };
    let mut buttons: Vec<Element<'_, Message>> = Vec::new();
    if asked.dialog.again && !matches!(asked.dialog.kind, DialogKind::Leave { .. }) {
        buttons.push(button(
            crate::ui_controls::button::quiet("Block more dialogs"),
            "browser.dialog-silence",
            Answer::Silence,
        ));
    }
    buttons.push(iced::widget::Space::new().width(Length::Fill).into());
    if let Some(cancel) = cancel {
        buttons.push(button(
            crate::ui_controls::button::secondary(cancel),
            "browser.dialog-cancel",
            Answer::Cancel,
        ));
    }
    buttons.push(button(
        crate::ui_controls::button::primary(accept),
        ACCEPT,
        Answer::Accept,
    ));
    rows.push(crate::interaction::space_presses(
        widget::row::with_children(buttons)
            .align_y(Alignment::Center)
            .spacing(space::S),
    ));
    widget::column::with_children(vec![
        widget::container(widget::column::with_children(rows).spacing(space::S))
            .padding([space::S, space::M])
            .width(Length::Fill)
            .into(),
        crate::design::horizontal_rule(),
    ])
    .into()
}

#[cfg(test)]
mod tests {
    use super::super::{
        dialog_ui::tests::key_control,
        tests::{KeyPress, task_focuses},
    };
    use super::*;
    use keyboard::key::Named;

    fn dialog(id: u64, kind: DialogKind) -> Dialog {
        Dialog {
            id,
            kind,
            origin: Some("https://todo.example".into()),
            embedder: None,
            message: "Delete 3 lists?".into(),
            again: false,
        }
    }

    fn prompt(id: u64) -> Dialog {
        let text = "Untitled".into();
        dialog(id, DialogKind::Prompt { text })
    }

    fn page(app: &mut Cagents, card: CardId) -> &mut BrowserRuntime {
        match app.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser)) => browser,
            _ => panic!("the pane has a browser"),
        }
    }

    fn act(app: &mut Cagents, card: CardId, action: Action) {
        drop(app.update_browser_dialog(card, action));
    }

    fn asked(app: &mut Cagents, card: CardId) -> &mut Asked {
        page(app, card).dialog.as_mut().unwrap()
    }

    /// Has the page ask `dialog` in view and with the keyboard.
    fn ask(app: &mut Cagents, card: CardId, dialog: Dialog) {
        app.refresh_ui.focused = true;
        drop(app.browser_dialog_changed(card, Some(dialog)));
        drop(app.update(Message::BrowserDialog(card, Action::Focused(true))));
        assert!(asked(app, card).heard.holds());
    }

    /// Lets [`ARMS_AFTER`] pass for whatever holds of the dialog shown.
    fn wait(app: &mut Cagents, card: CardId) {
        let asked = asked(app, card);
        for since in [&mut asked.seen, &mut asked.heard] {
            if since.holds() {
                since.settles_at = Some(Instant::now());
            }
        }
    }

    #[test]
    fn signing_in_sends_what_was_typed_and_says_when_it_isnt_encrypted() {
        let asks = |encrypted, refused| Dialog {
            origin: Some("http://intranet.example".into()),
            message: String::new(),
            ..dialog(7, DialogKind::SignIn { encrypted, refused })
        };
        assert!(wording(&asks(true, false), None).body.is_none());
        let first = wording(&asks(false, false), None);
        assert_eq!(first.title, "Sign in to http://intranet.example");
        assert_eq!(first.body.unwrap(), UNENCRYPTED);
        let again = wording(&asks(false, true), None).body.unwrap();
        assert!(again.starts_with(REFUSED) && again.ends_with(UNENCRYPTED));

        let (mut app, card) = super::super::tests::app_showing_a_page();
        ask(&mut app, card, asks(false, false));
        wait(&mut app, card);
        let password = Secret::from(String::from("engine"));
        assert!(!format!("{:?}", Action::Password(password.clone())).contains("engine"));
        act(&mut app, card, Action::Name(String::from("ada").into()));
        act(&mut app, card, Action::Password(password));
        // A longer one than can be sent whole isn't taken.
        let long = "x".repeat(MAX_SECRET + 1);
        act(&mut app, card, Action::Password(long.into()));
        assert!(!format!("{:?}", asked(&mut app, card).password).contains("engine"));
        act(&mut app, card, Action::Key(Answer::Accept));
        assert_eq!(
            page(&mut app, card).handle.sent_sign_ins(),
            [(7, "ada".into(), "engine".into())]
        );
        // Refused, it sends neither.
        ask(&mut app, card, asks(false, true));
        act(&mut app, card, Action::Name(String::from("ada").into()));
        act(&mut app, card, Action::Press(Answer::Cancel));
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [(7, false, None, false)]
        );
    }

    /// What was typed goes with the dialog, however that goes.
    #[test]
    fn a_page_that_goes_takes_what_was_typed_with_it() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        let asks = dialog(
            7,
            DialogKind::SignIn {
                encrypted: true,
                refused: false,
            },
        );
        ask(&mut app, card, asks.clone());
        act(
            &mut app,
            card,
            Action::Password(String::from("engine").into()),
        );
        drop(app.browser_dialog_changed(card, None));
        assert!(page(&mut app, card).dialog.is_none());
        ask(&mut app, card, asks);
        assert_eq!(asked(&mut app, card).password, Secret::default());
        act(
            &mut app,
            card,
            Action::Password(String::from("engine").into()),
        );
        drop(app.handle_browser_event(
            card,
            crate::browser::BrowserEvent::Crashed {
                reason: "the browser ended".into(),
                backtrace: None,
            },
        ));
        assert!(!matches!(
            app.cards.get(&card),
            Some(CardRuntime::Browser(_))
        ));
    }

    #[test]
    fn a_certificate_question_names_the_server_and_where_it_is() {
        let asks = |changed| Dialog {
            origin: Some("https://localhost:5173".into()),
            message: String::new(),
            ..dialog(
                1,
                DialogKind::Certificate {
                    problem: CertificateProblem::Issuer,
                    changed,
                },
            )
        };
        let here = wording(&asks(false), None);
        assert_eq!(here.title, "Can't verify localhost:5173");
        assert!(here.cancel.is_some());
        let here = here.body.unwrap();
        assert!(!here.contains("leads to"), "{here}");
        let device = ("build host".to_owned(), 5174);
        let there = wording(&asks(true), Some(&device)).body.unwrap();
        assert!(there.contains("port 5174 on build host"), "{there}");
        assert!(there.contains("accepted before"), "{there}");
    }

    #[test]
    fn a_dialog_is_accepted_only_once_it_has_been_there_a_moment() {
        for accept in [Action::Key(Answer::Accept), Action::Press(Answer::Accept)] {
            let (mut app, card) = super::super::tests::app_showing_a_page();
            ask(&mut app, card, dialog(1, DialogKind::Confirm));
            // What the person was already doing accepts nothing.
            act(&mut app, card, accept.clone());
            assert!(page(&mut app, card).handle.sent_dialog_answers().is_empty());
            // Nor does what ends what they went on typing.
            wait(&mut app, card);
            act(&mut app, card, Action::Busy);
            act(&mut app, card, accept.clone());
            assert!(page(&mut app, card).dialog.is_some());
            wait(&mut app, card);
            act(&mut app, card, accept);
            assert_eq!(
                page(&mut app, card).handle.sent_dialog_answers(),
                [(1, true, None, false)]
            );
            assert!(page(&mut app, card).dialog.is_none());
        }

        // Refusing it with a press needs no moment.
        let (mut app, card) = super::super::tests::app_showing_a_page();
        ask(&mut app, card, dialog(2, DialogKind::Confirm));
        act(&mut app, card, Action::Press(Answer::Silence));
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [(2, false, None, true)]
        );

        // The page went on without an answer.
        ask(&mut app, card, dialog(3, DialogKind::Alert));
        drop(app.browser_dialog_changed(card, None));
        assert!(page(&mut app, card).dialog.is_none());
    }

    /// The pane's tab and its channel's row say so while the pane that shows
    /// the dialog is out of view, and it isn't counted as an agent.
    #[test]
    fn a_page_waiting_out_of_view_is_marked_until_it_is_seen_or_answered() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        ask(&mut app, card, dialog(1, DialogKind::Confirm));
        super::super::tests::with_a_project(&mut app);
        let project = app.sidebar_model.projects[0].id;
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: Default::default(),
                id: crate::model::ChannelId::new(),
                project_id: project,
                title: "Lists".into(),
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        app.refresh_sidebar_channels();
        for index in 1..4 {
            let beside =
                WorkspaceCard::new(CardId::new(), "Beside", CardWidth::Fraction(1.0)).unwrap();
            app.workspace.add_card(beside, index, false).unwrap();
        }
        let leave = |app: &mut Cagents| {
            let _ = app.workspace.native_scroll(4000.0, 1600.0);
            assert!(!app.workspace.is_in_viewport(card));
            app.reconcile_browser_dialogs();
        };
        let back = |app: &mut Cagents| {
            let _ = app.workspace.native_scroll(0.0, 1600.0);
            assert!(app.workspace.is_in_viewport(card));
            app.reconcile_browser_dialogs();
        };
        let marks = |app: &Cagents| {
            let row = &app.sidebar_model.projects[0].channels[0];
            (
                app.sidebar_state.card_attention(card).state(),
                row.attention.state(),
            )
        };
        let waits = Some(sidebar::AttentionState::Question);

        back(&mut app);
        assert_eq!(marks(&app), (None, None), "the dialog itself is in view");
        leave(&mut app);
        assert_eq!(marks(&app), (waits, waits));
        let queue = app.decision_queue();
        assert!(queue.entries.is_empty() && queue.asking.is_empty());
        back(&mut app);
        assert_eq!(marks(&app), (None, None));

        // The page went on without an answer.
        leave(&mut app);
        drop(app.browser_dialog_changed(card, None));
        app.reconcile_browser_dialogs();
        assert_eq!(marks(&app), (None, None));

        // It asks while it is out of view already.
        let asks = dialog(2, DialogKind::Alert);
        drop(app.browser_dialog_changed(card, Some(asks)));
        app.reconcile_browser_dialogs();
        assert_eq!(marks(&app), (waits, waits));
        back(&mut app);
        act(&mut app, card, Action::Press(Answer::Silence));
        leave(&mut app);
        assert_eq!(marks(&app), (None, None));

        // Whether it may read the clipboard is a question too.
        drop(app.ask_browser_clipboard_read(
            card,
            crate::browser::DelegateRequestId::clipboard(),
            "https://todo.example".into(),
            None,
        ));
        app.reconcile_browser_dialogs();
        assert_eq!(marks(&app), (waits, waits));
        app.refuse_browser_clipboard_read(card);
        app.reconcile_browser_dialogs();
        assert_eq!(marks(&app), (None, None));
    }

    #[test]
    fn only_a_key_pressed_while_it_is_in_view_with_the_keyboard_answers_it() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        let update = |app: &mut Cagents, action| {
            drop(app.update(Message::BrowserDialog(card, action)));
        };
        let enter = Action::Key(Answer::Accept);
        let escape = Action::Key(Answer::Cancel);
        ask(&mut app, card, dialog(1, DialogKind::Confirm));
        wait(&mut app, card);

        // It lay there long enough, but one of the application's own dialogs
        // came over it. The second of two quick keys finds that one closed,
        // even if the keyboard had come to this one beneath it.
        act(&mut app, card, Action::Focused(false));
        app.dialogs.transient_work_close = Some(window::Id::unique());
        app.reconcile_browser_dialogs();
        update(&mut app, Action::Focused(true));
        assert!(asked(&mut app, card).focused);
        assert!(!asked(&mut app, card).heard.holds());
        wait(&mut app, card);
        app.dialogs.transient_work_close = None;
        for key in [&enter, &escape] {
            update(&mut app, key.clone());
            assert!(asked(&mut app, card).heard.holds());
            // However often it is pressed.
            assert!(!asked(&mut app, card).heard.settled());
        }
        // A click that closed the other doesn't accept this one either.
        update(&mut app, Action::Press(Answer::Accept));
        assert!(page(&mut app, card).dialog.is_some());

        // As with the palette, the workspace switcher, the strip scrolled
        // elsewhere, the window left for another, and the keyboard in
        // another control.
        for index in 1..4 {
            let beside =
                WorkspaceCard::new(CardId::new(), "Beside", CardWidth::Fraction(1.0)).unwrap();
            app.workspace.add_card(beside, index, false).unwrap();
        }
        let away: [(&dyn Fn(&mut Cagents), &dyn Fn(&mut Cagents)); 5] = [
            (
                &|app| {
                    app.chrome_ui.workspace_preview = Some(SidebarAction::OpenChannel {
                        channel_id: crate::model::ChannelId::new(),
                    });
                    app.chrome_ui.workspace_preview_since = Some(Instant::now());
                    app.chrome_ui.workspace_switcher_shown = Some(Instant::now());
                    assert!(app.workspace_switcher_shown());
                },
                &|app| app.cancel_workspace_preview(),
            ),
            (
                &|app| {
                    let _ = app.workspace.native_scroll(4000.0, 1600.0);
                    assert!(!app.workspace.is_in_viewport(card));
                },
                &|app| {
                    let _ = app.workspace.native_scroll(0.0, 1600.0);
                    assert!(app.workspace.is_in_viewport(card));
                },
            ),
            (
                &|app| drop(app.update_palette(palette_ui::Action::Open)),
                &|app| drop(app.update_palette(palette_ui::Action::Close)),
            ),
            (&|app| app.refresh_ui.focused = false, &|app| {
                app.refresh_ui.focused = true;
            }),
            (&|app| act(app, card, Action::Focused(false)), &|app| {
                act(app, card, Action::Focused(true))
            }),
        ];
        for (leave, back) in away {
            wait(&mut app, card);
            leave(&mut app);
            app.reconcile_browser_dialogs();
            assert!(!asked(&mut app, card).heard.holds());
            update(&mut app, enter.clone());
            back(&mut app);
            update(&mut app, enter.clone());
            assert!(page(&mut app, card).dialog.is_some());
        }
        assert!(page(&mut app, card).handle.sent_dialog_answers().is_empty());

        wait(&mut app, card);
        update(&mut app, enter);
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [(1, true, None, false)]
        );
    }

    #[test]
    fn a_dialog_leaves_the_keys_of_every_other_control_alone() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        app.refresh_ui.focused = true;
        let address = card_control_id(card, "browser.address");
        super::super::tests::with_a_project(&mut app);
        drop(app.update(Message::FocusProjectSearch));
        drop(app.browser_dialog_changed(card, Some(dialog(1, DialogKind::Confirm))));
        let answers = |app: &Cagents, control: &widget::Id, key| {
            let view = cosmic::Application::view(app);
            let (messages, _) = key_control(view, control.clone(), KeyPress::named(key).event());
            messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::BrowserDialog(_, action) if action.is_user_action() => {
                        Some(format!("{action:?}"))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for control in [&sidebar::search_focus_id(), &address] {
            for key in [Named::Enter, Named::Escape] {
                assert!(answers(&app, control, key).is_empty(), "{control:?}");
            }
        }
        let accept = accept_id(card);
        assert_eq!(answers(&app, &accept, Named::Enter), ["Key(Accept)"]);
        assert_eq!(answers(&app, &accept, Named::Escape), ["Key(Cancel)"]);
    }

    #[test]
    fn a_dialog_hears_which_control_has_the_keyboard() {
        use super::super::tests::{app_showing_a_page, draw_focused};
        let (mut app, card) = app_showing_a_page();
        app.refresh_ui.focused = true;
        drop(app.browser_dialog_changed(card, Some(prompt(1))));
        let cancel = card_control_id(card, "browser.dialog-cancel");
        let address = card_control_id(card, "browser.address");
        for (control, heard) in [
            (Some(&input_id(card)), true),
            (Some(&address), false),
            (Some(&cancel), true),
            (None, false),
        ] {
            draw_focused(&mut app, control);
            assert_eq!(asked(&mut app, card).heard.holds(), heard, "{control:?}");
            assert!(asked(&mut app, card).seen.holds());
        }
    }

    #[test]
    fn a_prompt_answers_with_what_was_typed_only_when_accepted() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        // Left as it was offered, the page gets back the whole of that.
        ask(&mut app, card, prompt(1));
        wait(&mut app, card);
        act(&mut app, card, Action::Key(Answer::Accept));
        ask(&mut app, card, prompt(2));
        // The end of what they were typing in the page holds it up.
        let settles = asked(&mut app, card).heard.settles_at;
        act(&mut app, card, Action::Text("Groceries".into()));
        assert!(asked(&mut app, card).heard.settles_at > settles);
        // As does an Enter amid that, which has what follows hold it up too.
        let settles = asked(&mut app, card).seen.settles_at;
        act(&mut app, card, Action::Key(Answer::Accept));
        assert!(asked(&mut app, card).seen.settles_at > settles);
        wait(&mut app, card);
        act(&mut app, card, Action::Key(Answer::Accept));
        // Typed later, it is the answer, and holds nothing up, though the
        // keyboard has only just come to it.
        ask(&mut app, card, prompt(3));
        wait(&mut app, card);
        for focused in [false, true] {
            act(&mut app, card, Action::Focused(focused));
            app.reconcile_browser_dialogs();
        }
        let settles = asked(&mut app, card).heard.settles_at;
        act(&mut app, card, Action::Text("Groceries".into()));
        assert_eq!(asked(&mut app, card).heard.settles_at, settles);
        act(&mut app, card, Action::Key(Answer::Accept));
        assert!(page(&mut app, card).dialog.is_some());
        wait(&mut app, card);
        act(&mut app, card, Action::Key(Answer::Accept));
        ask(&mut app, card, prompt(4));
        act(&mut app, card, Action::Text("Groceries".into()));
        act(&mut app, card, Action::Press(Answer::Cancel));
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [
                (1, true, None, false),
                (2, true, Some("Groceries".into()), false),
                (3, true, Some("Groceries".into()), false),
                (4, false, None, false),
            ]
        );
    }

    #[test]
    fn a_dialog_takes_the_keyboard_only_from_its_page() {
        use super::super::tests::{app_showing_a_page, focused};
        let (mut app, card) = app_showing_a_page();
        app.refresh_ui.focused = true;
        // Who has the keyboard after the page asks `dialog`, while `holder`
        // had it.
        let asked = |app: &mut Cagents, dialog, holder: &widget::Id| {
            let shown = app.browser_dialog_changed(card, Some(dialog));
            let hold = iced::widget::operation::focus(holder.clone()).map(cosmic::Action::App);
            focused(app, hold.chain(shown))
        };
        let page_header = app.card_keyboard_focus(card);
        let confirm = dialog(1, DialogKind::Confirm);
        assert_eq!(
            asked(&mut app, confirm, &page_header),
            Some(accept_id(card))
        );
        assert_eq!(
            asked(&mut app, prompt(2), &page_header),
            Some(input_id(card))
        );
        assert_eq!(app.card_keyboard_focus(card), input_id(card));
        // A press on the page, which takes none, gives it back.
        let pressed = app.focus_pane_keyboard_after_press(card);
        assert_eq!(focused(&app, pressed), Some(input_id(card)));

        // The sidebar keeps it, though this is still the pane in use.
        super::super::tests::with_a_project(&mut app);
        drop(app.update(Message::FocusProjectSearch));
        assert!(app.card_holds_keyboard(card));
        let search = sidebar::search_focus_id();
        assert_eq!(asked(&mut app, prompt(3), &search), Some(search));

        // So does the address bar.
        drop(app.update(Message::FocusBrowserAddress(card)));
        let address = card_control_id(card, "browser.address");
        assert_eq!(asked(&mut app, prompt(4), &address), Some(address));

        // And the palette, whatever the page does under it.
        drop(app.focus_pane_keyboard(card));
        drop(app.update_palette(palette_ui::Action::Open));
        let shown = app.browser_dialog_changed(card, Some(prompt(5)));
        assert_eq!(task_focuses(shown, &input_id(card)), (false, true));
    }

    #[test]
    fn keys_answer_the_dialog_while_it_has_the_keyboard() {
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.browser_dialog_changed(card, Some(dialog(1, DialogKind::Confirm))));
        let press = |app: &Cagents, control: &widget::Id, key: keyboard::Event| {
            let shown = app.browser_dialog(card).unwrap();
            let (messages, _) = key_control(shown, control.clone(), key);
            messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::BrowserDialog(of, action) if of == card => {
                        action.is_user_action().then(|| format!("{action:?}"))
                    }
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let nothing = widget::Id::new("nothing");
        let cancel = card_control_id(card, "browser.dialog-cancel");
        let accept = accept_id(card);
        let enter = || KeyPress::named(Named::Enter).event();
        let escape = || KeyPress::named(Named::Escape).event();
        assert_eq!(press(&app, &accept, enter()), ["Key(Accept)"]);
        assert!(press(&app, &nothing, enter()).is_empty());
        assert!(press(&app, &nothing, escape()).is_empty());
        // Tab went to the other button.
        assert_eq!(press(&app, &cancel, enter()), ["Key(Cancel)"]);
        // Space presses a button too.
        let space = || KeyPress::character(" ").event();
        assert_eq!(press(&app, &accept, space()), ["Key(Accept)"]);
        assert_eq!(press(&app, &cancel, space()), ["Key(Cancel)"]);
        assert_eq!(press(&app, &accept, escape()), ["Key(Cancel)"]);
        // What the person goes on typing, or holds down, answers nothing,
        // whatever else they hold with it.
        for shift in [false, true] {
            let held = KeyPress::named(Named::Enter).repeat(true).shift(shift);
            assert_eq!(press(&app, &accept, held.event()), ["Busy"]);
        }
        let mut letter = KeyPress::character("a").event();
        if let keyboard::Event::KeyPressed { text, .. } = &mut letter {
            *text = Some("a".into());
        }
        assert_eq!(press(&app, &accept, letter), ["Busy"]);
    }

    #[test]
    fn a_dialog_names_who_asks() {
        let title = |kind, origin: Option<&str>, embedder: Option<&str>| {
            let asks = Dialog {
                origin: origin.map(str::to_owned),
                embedder: embedder.map(str::to_owned),
                ..dialog(1, kind)
            };
            wording(&asks, None).title
        };
        let todo = Some("https://todo.example");
        let local = Some("http://localhost:3000");
        assert_eq!(title(DialogKind::Alert, todo, None), "todo.example says");
        assert_eq!(
            title(DialogKind::Alert, local, None),
            "http://localhost:3000 says"
        );
        assert_eq!(title(DialogKind::Alert, None, None), "This page says");
        assert_eq!(
            title(DialogKind::Alert, local, todo),
            "http://localhost:3000, embedded in todo.example, says"
        );
        assert_eq!(
            title(DialogKind::Alert, None, todo),
            "A page embedded in todo.example says"
        );
        assert_eq!(
            title(DialogKind::Leave { reload: true }, None, None),
            "Reload this page?"
        );
        assert_eq!(wording(&dialog(1, DialogKind::Alert), None).cancel, None);
    }
}
