//! The dialogs a page's scripts open, `alert`, `confirm` and `prompt`, and
//! the question before leaving a page that would lose what it holds.
//!
//! The page waits on its dialog, so it is asked under the pane's toolbar,
//! as the clipboard question is: the page can't draw over it, and the rest
//! of the window goes on. It names the origin that asks, which the page's
//! own words can't be taken for.
//!
//! A page chooses when its dialog appears, so accepting takes no press or
//! key until [`ARMS_AFTER`] has passed since, and since the person went on
//! typing; what they were doing then can't answer it. From a page's second
//! dialog on, the person can have the rest dismissed unseen.

use super::{browser_clipboard::shown, *};
use cagents_browser::protocol::{Dialog, DialogKind};

/// How long a dialog is up, with nothing typed at it, before it can be
/// accepted. What is typed in a prompt later than that is its answer, and
/// holds nothing up.
const ARMS_AFTER: Duration = Duration::from_millis(500);

/// The tallest a page's words get before they scroll.
const MESSAGE_HEIGHT: f32 = 160.0;

/// The dialog a browser pane's page waits on.
#[derive(Debug)]
pub(super) struct Asked {
    dialog: Dialog,
    /// What the person typed for a prompt, once they changed what it offers.
    text: Option<String>,
    /// It can be accepted from then on.
    arms_at: Instant,
}

#[derive(Clone, Debug)]
pub enum Action {
    Text(String),
    Accept,
    Cancel,
    /// Cancels it, and the page's later ones unseen.
    Silence,
    /// The person is still typing what they were before it appeared, or
    /// holds Enter down from then.
    Busy,
}

/// What a dialog says and offers, besides the page's own words.
struct Wording {
    title: String,
    /// Its text where the page gives none.
    body: Option<&'static str>,
    accept: &'static str,
    cancel: Option<&'static str>,
}

/// The words around `dialog`, which name who asks: see [`shown`].
fn wording(dialog: &Dialog) -> Wording {
    let leave = |title: &str, accept| Wording {
        title: title.into(),
        body: Some("Changes you made may not be saved."),
        accept,
        cancel: Some("Stay"),
    };
    match dialog.kind {
        DialogKind::Leave { reload: false } => leave("Leave this page?", "Leave"),
        DialogKind::Leave { reload: true } => leave("Reload this page?", "Reload"),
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

fn input_id(card: CardId) -> widget::Id {
    card_control_id(card, "browser.dialog-text")
}

fn accept_id(card: CardId) -> widget::Id {
    card_control_id(card, "browser.dialog-accept")
}

/// What of the dialog takes the keyboard.
pub(super) fn focus_id(card: CardId, asked: &Asked) -> widget::Id {
    match asked.dialog.kind {
        DialogKind::Prompt { .. } => input_id(card),
        _ => accept_id(card),
    }
}

/// What a key does to a dialog that no field took it for.
fn unclaimed(event: &keyboard::Event) -> Option<Action> {
    answer(event).or_else(|| crate::interaction::typed_text(event).map(|_| Action::Busy))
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
        // Whatever is held with it: a button takes any Enter for a press.
        keyboard::key::Named::Enter if *repeat => Some(Action::Busy),
        _ if !modifiers.is_empty() => None,
        keyboard::key::Named::Enter => Some(Action::Accept),
        keyboard::key::Named::Escape if !repeat => Some(Action::Cancel),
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
        let asked = browser.dialog.insert(Asked {
            dialog,
            text: None,
            arms_at: Instant::now() + ARMS_AFTER,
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
        let (accept, silence) = match action {
            Action::Text(text) => {
                asked.text = Some(text);
                // The end of what they were typing in the page, not yet an
                // answer.
                if Instant::now() < asked.arms_at {
                    asked.arms_at = Instant::now() + ARMS_AFTER;
                }
                return Task::none();
            }
            Action::Busy => {
                asked.arms_at = Instant::now() + ARMS_AFTER;
                return Task::none();
            }
            Action::Accept if Instant::now() < asked.arms_at => return Task::none(),
            Action::Accept => (true, false),
            Action::Cancel => (false, false),
            Action::Silence => (false, true),
        };
        let id = asked.dialog.id;
        // Left as it was offered, the host gives back the whole of it.
        let text = asked.text.take().filter(|_| accept);
        self.close_browser_dialog(card);
        browser_command(
            &self.cards,
            card,
            |handle| handle.answer_dialog(id, accept, text, silence),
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
        // Another pane's keys, or those of the address or find bar, aren't
        // the dialog's.
        let hears = browser.typing.is_none() && self.card_holds_keyboard(card);
        Some(crate::interaction::unclaimed_key(
            view(card, asked),
            move |event| {
                unclaimed(event)
                    .filter(|_| hears)
                    .map(|action| Message::BrowserDialog(card, action))
            },
        ))
    }
}

fn view(card: CardId, asked: &Asked) -> Element<'_, Message> {
    let message = move |action| Message::BrowserDialog(card, action);
    let Wording {
        title,
        body,
        accept,
        cancel,
    } = wording(&asked.dialog);
    // A page can put its words, and the name of its host, in one long run.
    let wrapped = iced::widget::text::Wrapping::WordOrGlyph;
    let mut rows: Vec<Element<'_, Message>> = vec![design::heading(title).wrapping(wrapped).into()];
    let words = body.unwrap_or(asked.dialog.message.as_str());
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
    let mut buttons: Vec<Element<'_, Message>> = Vec::new();
    if asked.dialog.again && !matches!(asked.dialog.kind, DialogKind::Leave { .. }) {
        buttons.push(
            crate::ui_controls::button::quiet("Block more dialogs")
                .id(card_control_id(card, "browser.dialog-silence"))
                .on_press(message(Action::Silence))
                .into(),
        );
    }
    buttons.push(iced::widget::Space::new().width(Length::Fill).into());
    if let Some(cancel) = cancel {
        buttons.push(
            crate::ui_controls::button::secondary(cancel)
                .id(card_control_id(card, "browser.dialog-cancel"))
                .on_press(message(Action::Cancel))
                .into(),
        );
    }
    buttons.push(
        crate::ui_controls::button::primary(accept)
            .id(accept_id(card))
            .on_press(message(Action::Accept))
            .into(),
    );
    rows.push(crate::interaction::focused_key(
        widget::row::with_children(buttons)
            .align_y(Alignment::Center)
            .spacing(space::S),
        // A button takes each repeat of a held Enter for another press.
        move |event| {
            answer(event)
                .filter(|action| matches!(action, Action::Busy))
                .map(message)
        },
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

    /// Lets [`ARMS_AFTER`] pass for the dialog shown.
    fn wait(app: &mut Cagents, card: CardId) {
        page(app, card).dialog.as_mut().unwrap().arms_at = Instant::now();
    }

    #[test]
    fn a_dialog_is_accepted_only_once_it_has_been_there_a_moment() {
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.browser_dialog_changed(card, Some(dialog(1, DialogKind::Confirm))));
        // The key the person was already pressing accepts nothing.
        act(&mut app, card, Action::Accept);
        assert!(page(&mut app, card).handle.sent_dialog_answers().is_empty());
        // Nor does one that ends what they went on typing.
        wait(&mut app, card);
        act(&mut app, card, Action::Busy);
        act(&mut app, card, Action::Accept);
        assert!(page(&mut app, card).dialog.is_some());
        wait(&mut app, card);
        act(&mut app, card, Action::Accept);
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [(1, true, None, false)]
        );
        assert!(page(&mut app, card).dialog.is_none());

        // Refusing needs no moment.
        drop(app.browser_dialog_changed(card, Some(dialog(2, DialogKind::Confirm))));
        act(&mut app, card, Action::Silence);
        assert_eq!(
            page(&mut app, card).handle.sent_dialog_answers(),
            [(2, false, None, true)]
        );

        // The page went on without an answer.
        drop(app.browser_dialog_changed(card, Some(dialog(3, DialogKind::Alert))));
        drop(app.browser_dialog_changed(card, None));
        assert!(page(&mut app, card).dialog.is_none());
    }

    #[test]
    fn a_prompt_answers_with_what_was_typed_only_when_accepted() {
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        // Left as it was offered, the page gets back the whole of that.
        drop(app.browser_dialog_changed(card, Some(prompt(1))));
        wait(&mut app, card);
        act(&mut app, card, Action::Accept);
        drop(app.browser_dialog_changed(card, Some(prompt(2))));
        // The end of what they were typing in the page holds it up.
        let armed = page(&mut app, card).dialog.as_ref().unwrap().arms_at;
        act(&mut app, card, Action::Text("Groceries".into()));
        assert!(page(&mut app, card).dialog.as_ref().unwrap().arms_at > armed);
        wait(&mut app, card);
        act(&mut app, card, Action::Accept);
        // Typed later, it is the answer, and holds nothing up.
        drop(app.browser_dialog_changed(card, Some(prompt(3))));
        wait(&mut app, card);
        act(&mut app, card, Action::Text("Groceries".into()));
        act(&mut app, card, Action::Accept);
        drop(app.browser_dialog_changed(card, Some(prompt(4))));
        act(&mut app, card, Action::Text("Groceries".into()));
        act(&mut app, card, Action::Cancel);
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

        // The sidebar keeps it, though this is still the pane in use.
        app.sidebar_model
            .projects
            .push(sidebar::SidebarProject::new(
                crate::model::ProjectId::new(),
                crate::repository::RepositoryId(uuid::Uuid::new_v4()),
                "Project".into(),
                "/repo".into(),
                Vec::new(),
                Vec::new(),
            ));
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
    fn keys_answer_the_dialog_unless_a_control_took_them() {
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.browser_dialog_changed(card, Some(dialog(1, DialogKind::Confirm))));
        let press = |app: &Cagents, control: &widget::Id, key: keyboard::Event| {
            let shown = app.browser_dialog(card).unwrap();
            let (messages, _) = key_control(shown, control.clone(), key);
            messages
                .into_iter()
                .map(|message| match message {
                    Message::BrowserDialog(of, action) if of == card => format!("{action:?}"),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let nothing = widget::Id::new("nothing");
        let cancel = card_control_id(card, "browser.dialog-cancel");
        let accept = accept_id(card);
        let enter = || KeyPress::named(Named::Enter).event();
        let escape = || KeyPress::named(Named::Escape).event();
        for control in [&nothing, &accept] {
            assert_eq!(press(&app, control, enter()), ["Accept"]);
        }
        // Tab went to the other button.
        assert_eq!(press(&app, &cancel, enter()), ["Cancel"]);
        assert_eq!(press(&app, &accept, escape()), ["Cancel"]);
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

        // The address bar has the keys.
        drop(app.update(Message::FocusBrowserAddress(card)));
        assert!(press(&app, &nothing, enter()).is_empty());
        assert!(press(&app, &nothing, escape()).is_empty());
        drop(app.focus_pane_keyboard(card));
        assert_eq!(press(&app, &nothing, enter()), ["Accept"]);
        drop(app.update_palette(palette_ui::Action::Open));
        assert!(press(&app, &nothing, enter()).is_empty());
    }

    #[test]
    fn a_dialog_names_who_asks() {
        let title = |kind, origin: Option<&str>, embedder: Option<&str>| {
            wording(&Dialog {
                origin: origin.map(str::to_owned),
                embedder: embedder.map(str::to_owned),
                ..dialog(1, kind)
            })
            .title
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
        assert_eq!(wording(&dialog(1, DialogKind::Alert)).cancel, None);
    }
}
