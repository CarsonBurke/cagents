//! Answering a request from the keyboard.
//!
//! No key reaches a request from the composer: an Enter meant for a message
//! must never allow anything. The reader moves the keyboard to the card
//! first, onto a real button: the highlighted answer, or the one that refuses
//! while none is highlighted. From there Enter presses the button they see
//! focused, and Escape refuses.
//!
//! A key pressed twice does nothing the second time. Its first press may have
//! moved the keyboard, so the second lands somewhere it wasn't meant for. Any
//! other key, and the pointer, counts at once. Where a dialog closed long
//! after the last key, no Enter, Escape or Space counts at first.

use super::request_card::{Card, OpenChoices, refusal, set_out};
use super::*;
use crate::chat::subject::Answered;
use crate::interaction::AnswerKey;

/// How long after a key did something on a card a second press of it is taken
/// for the same one. As long as a card stands before its answers take a
/// press, which is the same mistake the other way round.
#[cfg(not(test))]
pub(in crate::app) const SECOND_PRESS: Duration = crate::interaction::SECOND_PRESS;
#[cfg(test)]
pub(in crate::app) const SECOND_PRESS: Duration = Duration::from_secs(60);

/// The keys that do nothing in a chat for now, because of what they did last.
#[derive(Debug, Clone, Copy)]
pub(super) struct KeyRest {
    /// The key that closed or answered something. Pressed again, it does
    /// nothing in the composer, on a card or on the controls beside them.
    key: Option<AnswerKey>,
    /// Where Enter, Escape and Space all do nothing, whichever was pressed:
    /// something else brought the keyboard there, and any of them may have
    /// been on its way to where that was.
    every: Option<Reach>,
    until: Instant,
    /// The count of the pointer's presses then, as the next press ends it
    /// sooner.
    presses: u64,
}

/// How much of a chat a [`KeyRest`] is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// The composer alone: the keyboard is on its way to a card, where the
    /// next key is meant.
    Composer,
    /// The cards and the controls beside them too.
    Chat,
}

/// What on a card has the keyboard. Text selected outside a diff is none of
/// these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardFocus {
    /// The answer with this ID.
    Answer(String),
    /// A link in what the card shows, such as one in a plan.
    Link,
    /// The box a refusal's note is written in.
    Note,
    /// Any other control, such as the one that opens a note.
    Control,
    /// Something Enter does nothing on, such as a diff pressed to select in it.
    Unpressable,
    /// Such a diff with some of it selected, which Escape clears first.
    Selection,
}

impl Runtime {
    /// The answer on `card` the keyboard moves to, if keys can answer it.
    fn answer_for_keys<'a>(&'a self, card: &'a Card) -> Option<&'a chat::Choice> {
        let request = &*card.request;
        view::highlighted_answer(
            request,
            Some(card),
            &self.answers,
            self.denial_notes.contains(&request.id),
            self.revises(card),
        )
        .or_else(|| refusal(request))
    }

    /// The first waiting request the keyboard can go to from the composer,
    /// and the control it goes to: an answer, or where a question's form
    /// begins. What waits for a permission goes before a question, which
    /// takes longer to answer.
    pub(super) fn waiting_for_keys(&self) -> Option<(&Card, widget::Id)> {
        self.request_cards
            .in_order()
            .filter(|card| card.read().is_some() && !self.commands.answering(&card.request.id))
            .filter_map(|card| {
                let control = if card.request.kind == chat::RequestKind::Question {
                    view::question_start_id(self.target, &card.request, &self.answers)
                } else {
                    let answer = self.answer_for_keys(card)?;
                    Some(view::card_answer_id(self.target, card.serial, &answer.id))
                }?;
                Some((card, control))
            })
            .min_by_key(|(card, _)| card.request.kind == chat::RequestKind::Question)
    }

    /// Where Shift+Tab takes the keyboard from the composer: to the request
    /// [`Self::waiting_for_keys`], or to the question whether to trust the
    /// project, which a draft waits on.
    pub(super) fn control_for_keys(&self) -> Option<widget::Id> {
        self.waiting_for_keys()
            .map(|(_, control)| control)
            .or_else(|| self.trust_refusal())
    }

    /// Forgets the card that had the keyboard once it is gone. If it left by
    /// itself, a key already on its way to it must not send what the composer
    /// holds, which has the keyboard next.
    pub(super) fn leave_gone_request(&mut self) {
        let gone = self
            .keyboard_card
            .as_ref()
            .is_some_and(|(serial, _)| self.request_cards.made(*serial).is_none());
        if gone {
            self.keyboard_card = None;
            if key_moved_keyboard() {
                self.rest_keys(None, Reach::Composer);
            }
        }
    }

    /// What on the card `serial` has the keyboard.
    pub(super) fn request_keyboard(&self, serial: u64) -> Option<&CardFocus> {
        self.keyboard_card
            .as_ref()
            .filter(|(card, _)| *card == serial)
            .map(|(_, focus)| focus)
    }

    pub(super) fn note_request_keyboard(&mut self, serial: u64, focus: Option<CardFocus>) {
        if let Some(focus) = focus {
            self.keyboard_card = Some((serial, focus));
        } else if self.request_keyboard(serial).is_some() {
            self.keyboard_card = None;
        }
    }

    /// Has a second press of the key that brought the keyboard here do
    /// nothing, for as long as one may take. Where that was no Enter, Escape
    /// or Space, the composer ignores Enter and Escape both. After a press of
    /// the mouse the next key is one of its own. What is typed in the composer
    /// still arrives.
    pub(in crate::app) fn rest_composer_keys(&self) {
        let reach = match crate::interaction::answer_key_pressed_last() {
            // It may be what was pressed, and the window slow to answer.
            Some(_) => Reach::Chat,
            None => Reach::Composer,
        };
        self.rest_after_key(reach);
    }

    /// [`Self::rest_composer_keys`] where a dialog or something else over the
    /// chat gave the keyboard back. That can close by itself, long after any
    /// key: then no Enter, Escape or Space answers a card either, or presses
    /// Stop, Send or a control of the queue.
    pub(in crate::app) fn rest_returned_keys(&self) {
        self.rest_after_key(Reach::Chat);
    }

    /// Rests the key pressed just now, or else every key within `reach`.
    fn rest_after_key(&self, reach: Reach) {
        if key_moved_keyboard() {
            let key = crate::interaction::answer_key_pressed_within(SECOND_PRESS);
            self.rest_keys(key, reach);
        }
    }

    /// As [`Self::rest_composer_keys`], once a control has left the keyboard
    /// to the composer. If it left by itself, the next key may be meant for it
    /// though a click put the keyboard there.
    pub(super) fn rest_composer_after(&self, left_by_itself: bool) {
        if left_by_itself && !key_moved_keyboard() {
            self.rest_keys(None, Reach::Composer);
        } else {
            self.rest_composer_keys();
        }
    }

    /// Rests `key`, or else every key within `reach`. What rests already goes
    /// on resting.
    fn rest_keys(&self, key: Option<AnswerKey>, reach: Reach) {
        let resting = self.resting();
        let every = key.is_none().then_some(reach);
        self.composer_rests.set(Some(KeyRest {
            key: key.or(resting.and_then(|rest| rest.key)),
            every: every.max(resting.and_then(|rest| rest.every)),
            until: Instant::now() + SECOND_PRESS,
            presses: crate::interaction::pointer_presses(),
        }));
        crate::interaction::spend_answer_key();
    }

    /// What rests still. That ends with a press of the mouse, such as one in
    /// the composer, or with a message rather than at a time: keys pressed
    /// while the window hangs are heard before it.
    fn resting(&self) -> Option<KeyRest> {
        self.composer_rests
            .get()
            .filter(|rest| rest.presses == crate::interaction::pointer_presses())
    }

    /// Whether the composer ignores the Enter or Escape being pressed.
    pub(super) fn composer_keys_rest(&self) -> bool {
        self.pressed_again() || self.resting().is_some_and(|rest| rest.every.is_some())
    }

    /// Whether what is being done was asked for by a key that rests here: the
    /// one that just closed or answered something, pressed again or held down
    /// since. The pointer is never that key.
    pub(super) fn pressed_again(&self) -> bool {
        crate::interaction::answer_key_spent()
            || crate::interaction::answer_key_pressed_again()
            || self.resting().is_some_and(|rest| {
                crate::interaction::answer_key_pressed_last()
                    .is_some_and(|key| rest.every == Some(Reach::Chat) || rest.key == Some(key))
            })
    }

    /// `content`, whose controls take no key that rests. It is asked as the
    /// key is pressed: by the time a control's press is answered, the window
    /// may have heard others. A Space reaches a control as an Enter, and is
    /// typing in a field.
    pub(super) fn with_keys_resting<'a>(
        &'a self,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        crate::interaction::focused_key(content, move |event| {
            let presses = matches!(
                event,
                keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(
                        keyboard::key::Named::Enter | keyboard::key::Named::Escape
                    ),
                    ..
                }
            );
            (presses && self.pressed_again()).then(|| action(Action::RequestKeyIgnored))
        })
    }

    /// Has the send key leave the queue alone for as long as a second press
    /// may take, after a message was sent or the queue was. Escape and a
    /// message typed meanwhile are taken as ever, and it holds however the
    /// message was sent.
    pub(in crate::app) fn rest_queue_key(&self) {
        self.queue_key_rests
            .set(Some(Instant::now() + SECOND_PRESS));
    }

    /// Whether the send key, pressed with nothing typed, does what the
    /// queue's Send now does. Only where that is offered and nothing is on
    /// its way into the composer, stands open over the conversation or waits
    /// for an answer, which are what an Enter could have been for instead.
    pub(super) fn send_key_sends_queue(&self) -> bool {
        self.queue_key_rests.get().is_none()
            && self.can_send_now()
            && self.composer.is_empty()
            && self.composer_is_untouched()
            && !self.recalling.iter().any(|recall| recall.returns)
            && !self.history.is_browsing()
            && self.history.set_aside().is_empty()
            && !self.checks_restored_prompts()
            && !self.has_open_menu()
            && self.image_viewer.is_none()
            && self.side_question.is_none()
            && self.find.is_none()
            && self.selected_subagent.is_none()
            && !self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session)
            && self.snapshot.requests.is_empty()
            && self.waiting_for_keys().is_none()
    }

    /// Notes that the composer takes every key again, once it is time.
    pub(super) fn composer_rested(&self) {
        let now = Instant::now();
        if self
            .composer_rests
            .get()
            .is_some_and(|rest| rest.until <= now)
        {
            self.composer_rests.set(None);
        }
        if self.queue_key_rests.get().is_some_and(|until| until <= now) {
            self.queue_key_rests.set(None);
        }
    }

    /// Says when the composer takes every key again.
    pub(super) fn composer_rest_subscriptions(
        &self,
    ) -> impl Iterator<Item = Subscription<Message>> + use<> {
        let target = self.target;
        let composer = self.composer_rests.get().map(|rest| rest.until);
        [composer, self.queue_key_rests.get()]
            .into_iter()
            .flatten()
            .map(move |until| request_card::settles(target, until))
    }
}

/// Whether a key, rather than the pointer, brought the keyboard to where it is.
/// The window may not have seen the one that answered a dialog.
fn key_moved_keyboard() -> bool {
    !crate::interaction::pointer_pressed_last()
        || crate::interaction::answer_key_pressed_last().is_some()
}

impl Cagents {
    /// [`Runtime::pressed_again`] in the chat of `target`.
    pub(super) fn pressed_again(&self, target: Target) -> bool {
        self.chat_runtime(target)
            .is_some_and(Runtime::pressed_again)
    }

    /// Moves the keyboard from the composer to the first request that waits.
    pub(super) fn focus_request(&self, target: Target) -> Task<Message> {
        let Some(control) = self
            .chat_runtime(target)
            .and_then(Runtime::control_for_keys)
        else {
            return Task::none();
        };
        workspace_widget::focus_or(control, card_control_id(target.card, "chat-composer"))
            .map(cosmic::Action::App)
            .chain(self.show_keyboard())
    }

    /// Shows the answer with the keyboard, for a key that would have given it
    /// unseen. It takes a key again once it has stood still.
    pub(super) fn reveal_request_answer(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.request_cards.moved();
        self.show_keyboard()
    }

    /// Moves the keyboard to the composer of `card` after a key pressed a
    /// control in the conversation that goes with the press: its rows keep
    /// the keyboard to themselves, so nothing would have it. The key pressed
    /// twice sends nothing there. The pointer leaves the keyboard alone.
    pub(super) fn key_goes_to_composer(&mut self, card: CardId) -> Task<Message> {
        if crate::interaction::pointer_pressed_last() || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        self.rest_pane_keys(card);
        iced::widget::operation::focus(self.card_keyboard_focus(card)).map(cosmic::Action::App)
    }

    /// Shows the other answers `open`, or puts them away.
    ///
    /// A key that opens them goes to the first, where the same key pressed
    /// again does nothing, and one that closes them goes back to what opened
    /// them. The pointer leaves the keyboard alone, so that no answer has it
    /// that nobody chose.
    pub(super) fn show_request_choices(
        &mut self,
        target: Target,
        open: Option<OpenChoices>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.pressed_again() {
            return Task::none();
        }
        let was = runtime.request_cards.open_choices();
        runtime.request_cards.show_choices(open);
        let now = runtime.request_cards.open_choices();
        let Some(OpenChoices { serial, answered }) = now.or(was) else {
            return Task::none();
        };
        let has_keyboard = runtime.request_keyboard(serial).is_some();
        if !key_moved_keyboard() {
            return Task::none();
        }
        runtime.rest_composer_keys();
        if !has_keyboard {
            // Escape from the message box, which keeps it.
            return Task::none();
        }
        let first = now
            .and_then(|_| runtime.request_cards.made(serial))
            .and_then(|card| {
                set_out(&card.request, Some(card))
                    .into_iter()
                    .filter_map(|face| face.others)
                    .find(|(way, _)| *way == answered)
                    .and_then(|(_, others)| others.first().copied())
                    .map(|choice| view::card_answer_id(target, serial, &choice.id))
            });
        let control = first.unwrap_or_else(|| view::others_id(target, serial, answered));
        workspace_widget::focus_or(control, card_control_id(target.card, "chat-composer"))
            .map(cosmic::Action::App)
            .chain(self.show_keyboard())
    }

    /// Closes the box of a refusal's note. What was written stays for when it
    /// is opened again, and isn't sent until then.
    pub(super) fn close_denial_note(&mut self, target: Target, request: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.denial_notes.remove(request);
        runtime.rest_composer_keys();
        let composer = card_control_id(target.card, "chat-composer");
        let opener = runtime.request_cards.get(request).map_or_else(
            || composer.clone(),
            |card| view::note_opener_id(target, card.serial),
        );
        workspace_widget::focus_or(opener, composer).map(cosmic::Action::App)
    }

    /// What Escape does on the card `serial`, if that card is still there:
    /// closes what is open over it, or else its note, or else refuses. A
    /// question stays, and the keyboard goes back to the message box.
    pub(super) fn refuse_request(&mut self, target: Target, serial: u64) -> Task<Message> {
        let blocked = self.pane_content_inputs_blocked(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Pressed twice, the key that closed something refuses nothing. A
        // dialog and a picker close themselves with it.
        if runtime.pressed_again() || blocked || runtime.open_picker_opener().is_some() {
            return Task::none();
        }
        if runtime.has_open_menu() {
            runtime.rest_composer_keys();
            return self.handle_chat_ui(Action::ComposerActions(target, false));
        }
        if runtime.shows_other_answers() {
            return self.show_request_choices(target, None);
        }
        if runtime.image_viewer.is_some() {
            runtime.rest_composer_keys();
            return self.handle_chat_ui(Action::CloseImage(images::ViewerHost::Pane(target)));
        }
        let Some(card) = runtime.request_cards.made(serial) else {
            return Task::none();
        };
        if card.request.kind == chat::RequestKind::Question {
            runtime.rest_composer_keys();
            return iced::widget::operation::focus(self.card_keyboard_focus(target.card))
                .map(cosmic::Action::App);
        }
        if card.read().is_none() || runtime.commands.answering(&card.request.id) {
            return Task::none();
        }
        if runtime.denial_notes.contains(&card.request.id) {
            let request = card.request.id.clone();
            return self.close_denial_note(target, &request);
        }
        // Refusing now would leave out the note the reader wrote for it.
        if view::denial_noted(&card.request, &runtime.answers) {
            return Task::none();
        }
        let Some(refusal) = refusal(&card.request) else {
            return Task::none();
        };
        let context = runtime.answer_context();
        let submission = AnswerSubmission {
            target,
            host: context.host,
            session: context.session,
            action: refusal.id.clone(),
            request: card.request.clone(),
        };
        let Some(sent) = self.answer_request(submission) else {
            return Task::none();
        };
        if !self.card_holds_keyboard(target.card) {
            return sent;
        }
        let composer = iced::widget::operation::focus(self.card_keyboard_focus(target.card))
            .map(cosmic::Action::App);
        Task::batch([sent, composer])
    }

    /// Sends an answer given on a card, and returns the keyboard to the
    /// composer if it was given from there. `None` when it can't be given: the
    /// card then keeps the keyboard.
    pub(super) fn answer_request(&mut self, submission: AnswerSubmission) -> Option<Task<Message>> {
        self.validate_answer_submission(&submission).ok()?;
        let AnswerSubmission {
            target,
            request,
            action,
            ..
        } = submission;
        let runtime = self.chat_runtime(target)?;
        let answers = runtime.answers_with(&request, &action);
        let mut answered_from = vec![view::denial_note_id(target, &request.id)];
        if let Some(card) = runtime.request_cards.get(&request.id) {
            answered_from.push(view::card_answer_id(target, card.serial, &action));
            answered_from.extend(
                [Answered::Allowed, Answered::Refused]
                    .map(|answered| view::others_id(target, card.serial, answered)),
            );
        }
        let command = Command::Answer {
            request_id: request.id.clone(),
            action,
            answers,
        };
        let refusal = self.command_refusal(target, &command);
        let Some(sent) = self.enqueue_chat_command(
            target,
            command,
            Carrying::Nothing,
            None,
            LatestReader::Follow,
        ) else {
            if let Some(refusal) = refusal {
                self.say_in_chat(target.card, refusal);
            }
            return None;
        };
        if let Some(runtime) = self.chat_runtime(target) {
            runtime.rest_composer_keys();
        }
        let mut tasks = vec![sent];
        tasks.extend(
            answered_from
                .into_iter()
                .map(|control| self.handoff_pane_keyboard(target.card, control)),
        );
        Some(Task::batch(tasks))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::coded_key;
    use super::super::tests::{chat_runtime, chat_runtime_mut, live_app_for};
    use super::*;
    use crate::app::tests::{KeyPress, Keyboard};
    use iced::advanced::widget::{Operation, operation};
    use iced::futures::{FutureExt, StreamExt, executor::block_on};
    use iced::runtime::{UserInterface, user_interface::Cache};
    use keyboard::key::{Code, Named};

    fn approval(id: &str) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Approval,
            id: id.into(),
            title: "Claude wants to run a command".into(),
            description: String::new(),
            fields: vec![chat::Field {
                id: chat::DENIAL_NOTE.into(),
                label: "Note to Claude".into(),
                description: String::new(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            }],
            actions: [("allow", "Allow once"), (chat::DENY, "Deny")]
                .map(|(id, label)| chat::Choice {
                    id: id.into(),
                    label: label.into(),
                    description: String::new(),
                })
                .to_vec(),
            subject: Some(Box::new(chat::Subject {
                heading: "Claude wants to run a command".into(),
                literal: format!("make {id}"),
                allows: Some("allow".into()),
                refuses: Some(chat::DENY.into()),
                ..chat::Subject::default()
            })),
        }
    }

    fn key(named: Named, code: Code, held: bool) -> keyboard::Event {
        let mut event = coded_key(named, code);
        if let keyboard::Event::KeyPressed { repeat, .. } = &mut event {
            *repeat = held;
        }
        event
    }

    fn enter(held: bool) -> keyboard::Event {
        key(Named::Enter, Code::Enter, held)
    }

    fn escape(held: bool) -> keyboard::Event {
        key(Named::Escape, Code::Escape, held)
    }

    fn letter(letter: &str) -> keyboard::Event {
        let key = keyboard::Key::Character(letter.into());
        keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Code(Code::KeyA),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(letter.into()),
            repeat: false,
        }
    }

    fn focus(control: widget::Id) -> Task<Message> {
        iced::widget::operation::focus(control).map(cosmic::Action::App)
    }

    /// A frame drawn, which is when a card says what on it has the keyboard.
    fn drawn() -> Vec<iced::Event> {
        vec![iced::Event::Window(iced::window::Event::RedrawRequested(
            Instant::now(),
        ))]
    }

    fn keys(events: impl IntoIterator<Item = keyboard::Event>) -> Vec<iced::Event> {
        events.into_iter().map(iced::Event::Keyboard).collect()
    }

    /// What has the keyboard: a control by its ID, or selected text without
    /// one.
    #[derive(Default)]
    struct Focused(Option<Option<widget::Id>>);

    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = Some(id.cloned());
            }
        }
        // The conversation's text keeps its own state while some of it is
        // selected. Tab reaches the links in it, as controls, and not this.
        fn custom(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if state
                .downcast_ref::<selectable_prose::State>()
                .is_some_and(|text| text.focused)
            {
                self.0 = Some(None);
            }
        }
    }

    /// Where text may be above a control, from the top.
    struct TextAbove {
        control: widget::Id,
        text: Vec<iced::Rectangle>,
        found: bool,
    }

    impl Operation for TextAbove {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.control) {
                self.found = true;
            } else if !self.found && (id.is_none() || !state.is_control()) {
                // A plan's text is one selection, and a fact another.
                self.text.push(bounds);
            }
        }
        fn custom(
            &mut self,
            _id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            // A command's is a selection of its own.
            if !self.found && state.is::<selectable_prose::State>() {
                self.text.push(bounds);
            }
        }
    }

    /// Gives the keyboard to one of the links in a plan's text, by its place
    /// among them. A link's identity lasts only as long as the frames that
    /// follow each other.
    struct FocusPlanLink {
        link: usize,
        text: Option<iced::Rectangle>,
        seen: usize,
    }

    impl<T> Operation<T> for FocusPlanLink {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            let link = id.is_some() && self.text.is_some_and(|text| text.contains(bounds.center()));
            if link && self.seen == self.link {
                state.focus();
            } else {
                state.unfocus();
            }
            self.seen += usize::from(link);
        }
        fn custom(
            &mut self,
            _id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if state.is::<crate::text_selection::Selectable>() {
                self.text = Some(bounds);
            }
        }
    }

    fn focus_plan_link(link: usize) -> Task<Message> {
        iced::runtime::task::widget(FocusPlanLink {
            link,
            text: None,
            seen: 0,
        })
    }

    /// A plan with two links in it.
    fn linked_plan() -> chat::Request {
        let mut plan = approval("plan");
        plan.kind = chat::RequestKind::Plan;
        plan.description =
            "Follow [the notes](https://notes.example), then [the board](https://board.example)."
                .into();
        plan.fields.clear();
        plan
    }

    const WINDOW: iced::Size = iced::Size::new(720.0, 800.0);

    fn shift_tab() -> keyboard::Event {
        let mut event = coded_key(Named::Tab, Code::Tab);
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut event {
            *modifiers = keyboard::Modifiers::SHIFT;
        }
        event
    }

    /// A chat at work whose agent waits on requests.
    struct Chat {
        app: Cagents,
        card: CardId,
        target: Target,
        /// What the widgets kept from the last frame [`Chat::plays`] drew.
        cache: Cache,
    }

    impl Chat {
        /// No key opened it, whatever was pressed in a chat before it.
        fn asked(requests: &[chat::Request]) -> Self {
            crate::interaction::forget_presses_for_test();
            let (app, card, target) = live_app_for(Provider::Claude, Some("request-keys"));
            let mut chat = Self {
                app,
                card,
                target,
                cache: Cache::new(),
            };
            // Its first message was sent long ago.
            chat.runtime().queue_key_rests.set(None);
            chat.asks(requests);
            chat
        }

        fn asks(&mut self, requests: &[chat::Request]) {
            let mut snapshot = (*self.runtime().snapshot).clone();
            snapshot.generation += 1;
            snapshot.busy = true;
            snapshot.requests = requests.to_vec();
            show_chat_snapshot_for_test(&mut self.app, self.card, snapshot);
        }

        fn runtime(&self) -> &Runtime {
            chat_runtime(&self.app, self.card)
        }

        fn runtime_mut(&mut self) -> &mut Runtime {
            self.app.chat_runtime_mut(self.target).unwrap()
        }

        fn does(&mut self, action: Action) {
            drop(self.app.update(Message::ChatUi(action)));
        }

        fn serial(&self, request: &str) -> u64 {
            self.runtime().request_cards.get(request).unwrap().serial
        }

        fn answer(&self, request: &str, choice: &str) -> widget::Id {
            view::card_answer_id(self.target, self.serial(request), choice)
        }

        fn composer(&self) -> widget::Id {
            card_control_id(self.card, "chat-composer")
        }

        /// The chat's pane, noting each press before it is answered, as the
        /// window does.
        fn pane(&self) -> cosmic::Element<'_, Message> {
            crate::interaction::notes_input(self.app.card_view(self.card, true, false))
        }

        /// Ends the rest that a second press falls in, as time does.
        fn rests_no_more(&mut self) {
            let runtime = self.runtime_mut();
            runtime.composer_rests.set(None);
            runtime.request_cards.settle(Duration::ZERO);
        }

        /// What `event` asks for once `focus` has moved the keyboard.
        fn presses(&self, focus: Task<Message>, event: keyboard::Event) -> Vec<Action> {
            let mut renderer = crate::app::tests::headless_renderer();
            let mut ui = UserInterface::build(self.pane(), WINDOW, Cache::new(), &mut renderer);
            let mut moves = iced::runtime::task::into_stream(focus).expect("a focus");
            while let Some(step) = block_on(moves.next()) {
                let iced::runtime::Action::Widget(mut walk) = step else {
                    continue;
                };
                loop {
                    ui.operate(&renderer, walk.as_mut());
                    match walk.finish() {
                        operation::Outcome::Chain(next) => walk = next,
                        _ => break,
                    }
                }
            }
            let mut messages = Vec::new();
            ui.update(
                &[iced::Event::Keyboard(event)],
                iced::mouse::Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::ChatUi(action) if says_where(&action) => None,
                    Message::ChatUi(action) => Some(action),
                    _ => None,
                })
                .collect()
        }

        /// Runs `first` and then each of `batches`, as the app does: the
        /// events of a batch come before what they ask for is done, and the
        /// focus that moves is there for the next. What was asked for, and
        /// what has the keyboard in the end.
        fn plays(
            &mut self,
            first: Task<Message>,
            batches: impl IntoIterator<Item = Vec<iced::Event>>,
        ) -> (Vec<&'static str>, Option<Option<widget::Id>>) {
            let executor = crate::app::tests::current_thread_runtime();
            let entered = executor.enter();
            let mut renderer = crate::app::tests::headless_renderer();
            let mut tasks = vec![first];
            let mut asked = Vec::new();
            let mut focused = Focused::default();
            for events in batches.into_iter().chain([Vec::new()]) {
                let cache = std::mem::take(&mut self.cache);
                let mut ui = UserInterface::build(self.pane(), WINDOW, cache, &mut renderer);
                for task in tasks.drain(..) {
                    let Some(mut steps) = iced::runtime::task::into_stream(task) else {
                        continue;
                    };
                    // What isn't ready is the provider's answer.
                    while let Some(Some(step)) = steps.next().now_or_never() {
                        let iced::runtime::Action::Widget(mut walk) = step else {
                            continue;
                        };
                        loop {
                            ui.operate(&renderer, walk.as_mut());
                            match walk.finish() {
                                operation::Outcome::Chain(next) => walk = next,
                                _ => break,
                            }
                        }
                    }
                }
                let cursor = events
                    .iter()
                    .find_map(|event| match event {
                        iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                            Some(iced::mouse::Cursor::Available(*position))
                        }
                        _ => None,
                    })
                    .unwrap_or(iced::mouse::Cursor::Unavailable);
                let mut messages = Vec::new();
                let _ = ui.update(
                    &events,
                    cursor,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                focused = Focused::default();
                ui.operate(&renderer, &mut focused);
                self.cache = ui.into_cache();
                for message in messages {
                    if let Message::ChatUi(action) = &message
                        && !says_where(action)
                    {
                        asked.push(action.name());
                    }
                    tasks.push(self.app.update(message));
                }
            }
            drop(tasks);
            drop(entered);
            executor.shutdown_background();
            (asked, focused.0)
        }

        /// The points at which text above `answer` may begin, nearest first.
        fn text_above(&self, answer: widget::Id) -> Vec<iced::Point> {
            let mut renderer = crate::app::tests::headless_renderer();
            let mut ui = UserInterface::build(
                self.app.card_view(self.card, true, false),
                WINDOW,
                Cache::new(),
                &mut renderer,
            );
            let mut above = TextAbove {
                control: answer,
                text: Vec::new(),
                found: false,
            };
            ui.operate(&renderer, &mut above);
            assert!(above.found, "the answer is on the card");
            let start = |bounds: &iced::Rectangle| iced::Point::new(bounds.x + 4.0, bounds.y + 8.0);
            above.text.iter().rev().map(start).collect()
        }

        fn types(&mut self, text: &str) {
            let paste = text_editor::Edit::Paste(Arc::new(text.into()));
            self.does(Action::Composer(
                self.target,
                text_editor::Action::Edit(paste),
            ));
        }

        fn written(&self) -> String {
            self.runtime().composer.text().trim_end().to_owned()
        }

        fn presses_on(&self, control: widget::Id, event: keyboard::Event) -> Vec<Action> {
            self.presses(focus(control), event)
        }

        /// The answer `event` gives once the reader has moved to the card.
        fn answers(&self, event: keyboard::Event) -> Option<(String, String)> {
            let focus = self.app.focus_request(self.target);
            given(&self.presses(focus, event))
        }

        fn sent(&self) -> Option<Command> {
            self.runtime()
                .commands
                .in_flight()
                .and_then(|pending| pending.answer().cloned())
        }
    }

    /// Whether `action` only says where the keyboard is, which comes beside any
    /// key: the message box drops its selection when it loses the keyboard.
    fn says_where(action: &Action) -> bool {
        matches!(
            action,
            Action::RequestKeyboard(..)
                | Action::RequestEndSeen(..)
                | Action::ComposerRests
                | Action::ComposerCursor(..)
                | Action::Composer(_, text_editor::Action::ClearSelection)
        )
    }

    /// The request and the action of the answer among `actions`.
    fn given(actions: &[Action]) -> Option<(String, String)> {
        actions.iter().find_map(|action| match action {
            Action::Answer(answer) => Some((answer.request.id.clone(), answer.action.clone())),
            _ => None,
        })
    }

    fn answer(request: &str, action: &str) -> Option<(String, String)> {
        Some((request.into(), action.into()))
    }

    #[test]
    fn enter_never_allows_while_nothing_is_highlighted() {
        let mut chat = Chat::asked(&[approval("one")]);
        assert_eq!(chat.answers(enter(false)), answer("one", chat::DENY));

        // Once all of it was on screen, allowing it is the highlighted answer.
        chat.runtime_mut().request_cards.read_to_end_for_test();
        assert_eq!(chat.answers(enter(false)), answer("one", "allow"));

        // An answer that only allows is never where the keyboard lands.
        let mut only_allows = approval("two");
        only_allows.actions.truncate(1);
        chat.asks(&[only_allows]);
        assert!(chat.runtime().waiting_for_keys().is_none());
    }

    /// With nothing to close, answer or stop, Escape would only take the
    /// keyboard from the message box and give it to nothing.
    #[test]
    fn an_escape_with_nothing_to_do_leaves_the_keyboard_in_the_message_box() {
        let mut chat = Chat::asked(&[]);
        Arc::make_mut(&mut chat.runtime_mut().snapshot).busy = false;
        let composer = chat.composer();
        let (pressed, focused) = chat.plays(focus(composer.clone()), [keys([escape(false)])]);
        assert!(!pressed.contains(&"Interrupt"), "{pressed:?}");
        assert_eq!(focused, Some(Some(composer)));
    }

    #[test]
    fn no_key_answers_from_the_composer() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let composer = chat.composer();
        assert_eq!(
            given(&chat.presses_on(composer.clone(), enter(false))),
            None
        );
        let pressed = chat.presses_on(composer.clone(), escape(false));
        assert!(
            matches!(pressed.as_slice(), [Action::Interrupt(_)]),
            "Escape there still stops the turn: {:?}",
            names(&pressed)
        );
        let pressed = chat.presses_on(composer, shift_tab());
        assert!(
            matches!(pressed.as_slice(), [Action::FocusRequest(_)]),
            "{:?}",
            names(&pressed)
        );
        // Shift+Tab is the message box's alone.
        let pressed = chat.presses_on(chat.answer("one", chat::DENY), shift_tab());
        assert!(
            !names(&pressed).contains(&"FocusRequest"),
            "{:?}",
            names(&pressed)
        );
    }

    fn names(actions: &[Action]) -> Vec<&'static str> {
        actions.iter().map(Action::name).collect()
    }

    #[test]
    fn a_key_held_down_answers_nothing() {
        let mut chat = Chat::asked(&[approval("one")]);
        for highlighted in [false, true] {
            if highlighted {
                chat.runtime_mut().request_cards.read_to_end_for_test();
            }
            for held in [enter(true), escape(true)] {
                let focus = chat.app.focus_request(chat.target);
                let pressed = chat.presses(focus, held);
                assert!(
                    matches!(pressed.as_slice(), [Action::RequestKeyIgnored]),
                    "{:?}",
                    names(&pressed)
                );
            }
        }
    }

    #[test]
    fn escape_on_the_card_refuses_it_and_leaves_the_turn_running() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let serial = chat.serial("one");
        // From the answer that allows it too.
        let pressed = chat.presses_on(chat.answer("one", "allow"), escape(false));
        assert!(
            matches!(pressed.as_slice(), [Action::RefuseRequest(_, card)] if *card == serial),
            "{:?}",
            names(&pressed)
        );
        chat.does(Action::RefuseRequest(chat.target, serial));
        assert!(
            matches!(
                chat.sent(),
                Some(Command::Answer { request_id, action, .. })
                    if request_id == "one" && action == chat::DENY
            ),
            "{:?}",
            chat.sent()
        );
    }

    /// ACP option IDs are the agent's. A yes called "deny" is never an
    /// Escape target, nor may a lasting no disappear behind that yes.
    #[test]
    fn escape_never_sends_an_allowance_named_deny() {
        let mut request = approval("one");
        request.fields.clear();
        request.actions = vec![
            chat::Choice {
                id: "deny".into(),
                label: "Allow once".into(),
                description: chat::ACP_ALLOW_ONCE_DESCRIPTION.into(),
            },
            chat::Choice {
                id: "never".into(),
                label: chat::DENY_AND_REMEMBER.into(),
                description: format!(
                    "{}. Agent keeps this choice.",
                    chat::ACP_LASTING_DESCRIPTION
                ),
            },
        ];
        let subject = request.subject.as_mut().unwrap();
        subject.allows = Some("deny".into());
        subject.refuses = None;
        let mut chat = Chat::asked(&[request]);
        assert!(chat.runtime().waiting_for_keys().is_none());
        let card = chat.runtime().request_cards.get("one").unwrap();
        assert_eq!(set_out(&card.request, Some(card)).len(), 2);
        chat.does(Action::RefuseRequest(chat.target, card.serial));
        assert!(chat.sent().is_none());
    }

    #[test]
    fn a_change_takes_no_answer_keys_until_it_is_read() {
        let mut chat = Chat::asked(&[change("one")]);
        assert!(chat.runtime().waiting_for_keys().is_none());
        chat.does(Action::RefuseRequest(chat.target, chat.serial("one")));
        assert!(chat.sent().is_none());
        chat.runtime_mut().request_cards.read_for_test();
        assert_eq!(chat.answers(enter(false)), answer("one", chat::DENY));
    }

    #[test]
    fn a_plan_takes_the_same_keys_and_a_question_takes_none() {
        let mut plan = approval("plan");
        plan.kind = chat::RequestKind::Plan;
        plan.fields.clear();
        let mut chat = Chat::asked(&[plan]);
        assert_eq!(chat.answers(enter(false)), answer("plan", chat::DENY));

        let mut question = approval("question");
        question.kind = chat::RequestKind::Question;
        question.fields.clear();
        chat.asks(&[question]);
        assert!(chat.runtime().waiting_for_keys().is_none());
    }

    /// The links of a plan open from the keyboard before it is approved:
    /// neither key that opens one answers it or sends the draft, and Escape
    /// refuses from there as from the card's other controls.
    #[test]
    fn a_link_in_a_plan_opens_by_key_and_answers_nothing() {
        let mut chat = Chat::asked(&[linked_plan()]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        chat.types("A draft");
        for (link, url) in ["https://notes.example", "https://board.example"]
            .into_iter()
            .enumerate()
        {
            let pressed = chat.presses(focus_plan_link(link), enter(false));
            assert!(
                matches!(
                    pressed.as_slice(),
                    [Action::OpenSharedUrl(target, opened)]
                        if *target == chat.target && &**opened == url
                ),
                "{:?}",
                names(&pressed)
            );
            assert!(chat.presses(focus_plan_link(link), enter(true)).is_empty());
            let pressed = chat.presses(focus_plan_link(link), escape(false));
            assert_eq!(names(&pressed), ["RefuseRequest"]);
        }
        assert_eq!(chat.written(), "A draft");
        assert!(chat.runtime().commands.is_idle());
    }

    /// A card names the keys for the control that has the keyboard, wherever on
    /// it that is, and names none for the message box.
    #[test]
    fn a_card_knows_which_of_its_controls_has_the_keyboard() {
        let mut chat = Chat::asked(&[linked_plan()]);
        let (serial, deny) = (chat.serial("plan"), chat.answer("plan", chat::DENY));
        for (moves, has) in [
            (focus_plan_link(0), Some(CardFocus::Link)),
            (focus(deny), Some(CardFocus::Answer(chat::DENY.into()))),
            (focus_plan_link(1), Some(CardFocus::Link)),
            (focus(chat.composer()), None),
        ] {
            chat.plays(moves, [drawn()]);
            assert_eq!(chat.runtime().request_keyboard(serial), has.as_ref());
        }

        let mut chat = Chat::asked(&[approval("one")]);
        chat.does(Action::DenialNote(chat.target, "one".into(), true));
        let note = view::denial_note_id(chat.target, "one");
        chat.plays(focus(note), [drawn()]);
        assert_eq!(
            chat.runtime().request_keyboard(chat.serial("one")),
            Some(&CardFocus::Note)
        );
    }

    /// The links come before the answers, and are not where the keyboard goes.
    #[test]
    fn shift_tab_passes_a_plans_links_on_its_way_to_the_answers() {
        let mut chat = Chat::asked(&[linked_plan()]);
        let first = focus(chat.composer());
        let (asked, focused) = chat.plays(first, [keys([shift_tab()]), drawn()]);
        assert_eq!(asked, ["FocusRequest"]);
        assert_eq!(focused, Some(Some(chat.answer("plan", chat::DENY))));
    }

    /// As from its answers: an Enter meant for the link sends no draft.
    #[test]
    fn a_plan_that_leaves_with_the_keyboard_on_its_link_sends_no_draft() {
        let mut chat = Chat::asked(&[linked_plan()]);
        chat.types("My next message");
        chat.plays(focus_plan_link(0), [drawn()]);
        chat.asks(&[]);
        assert!(chat.runtime().composer_keys_rest());
        let first = focus(chat.composer());
        let (asked, _) = chat.plays(first, [keys([enter(false)])]);
        assert_eq!(asked, ["RequestKeyIgnored"]);
        assert_eq!(chat.written(), "My next message");
    }

    /// A card that took another's place under its ID has answers of its own:
    /// the keyboard isn't on them, and the old card's keys are worth nothing.
    #[test]
    fn a_card_that_was_replaced_takes_no_key() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let (serial, allow) = (chat.serial("one"), chat.answer("one", "allow"));
        let mut other = approval("one");
        other.subject.as_mut().unwrap().literal = "rm -r build".into();
        chat.asks(&[other]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        assert_ne!(chat.serial("one"), serial);
        for event in [enter(false), escape(false)] {
            let pressed = chat.presses_on(allow.clone(), event);
            assert_eq!(given(&pressed), None);
            assert!(
                !names(&pressed).contains(&"RefuseRequest"),
                "{:?}",
                names(&pressed)
            );
        }
        chat.does(Action::RefuseRequest(chat.target, serial));
        assert!(chat.runtime().commands.is_idle());
    }

    #[test]
    fn a_card_that_just_moved_takes_no_key() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut()
            .request_cards
            .settle(Duration::from_secs(60));
        assert_eq!(chat.answers(enter(false)), None);
        chat.does(Action::RefuseRequest(chat.target, chat.serial("one")));
        assert!(chat.runtime().commands.is_idle());
    }

    #[test]
    fn escape_puts_a_note_away_unsent_and_keeps_it() {
        let mut chat = Chat::asked(&[approval("one")]);
        let note = |value: &str, target| {
            Action::Field(target, "one".into(), chat::DENIAL_NOTE.into(), value.into())
        };
        chat.does(Action::DenialNote(chat.target, "one".into(), true));
        chat.does(note("Use the staging copy", chat.target));
        let field = view::denial_note_id(chat.target, "one");
        let pressed = chat.presses_on(field, escape(false));
        assert!(
            matches!(pressed.as_slice(), [Action::CloseDenialNote(_, request)] if request == "one"),
            "{:?}",
            names(&pressed)
        );
        chat.does(Action::CloseDenialNote(chat.target, "one".into()));
        assert!(chat.runtime().commands.is_idle());

        let sent = |chat: &Chat| {
            let runtime = chat.runtime();
            let card = runtime.request_cards.get("one").unwrap();
            runtime.answers_with(&card.request, chat::DENY)[0]
                .values
                .clone()
        };
        assert!(sent(&chat).is_empty(), "the reader no longer sees it");
        chat.does(Action::DenialNote(chat.target, "one".into(), true));
        assert_eq!(sent(&chat), ["Use the staging copy"]);
    }

    #[test]
    fn keys_go_to_the_first_card_that_waits() {
        let mut chat = Chat::asked(&[approval("one"), approval("two")]);
        assert_eq!(chat.answers(enter(false)), answer("one", chat::DENY));
        let refused = chat.presses_on(chat.answer("one", chat::DENY), escape(false));
        assert_eq!(names(&refused), ["RefuseRequest"]);
        chat.does(Action::RefuseRequest(chat.target, chat.serial("one")));
        assert_eq!(chat.answers(enter(false)), answer("two", chat::DENY));
    }

    fn question(id: &str) -> chat::Request {
        let mut request = approval(id);
        request.kind = chat::RequestKind::Question;
        request.subject = None;
        request.fields = vec![chat::Field {
            id: "shape".into(),
            label: "Shape".into(),
            description: "Which shape?".into(),
            choices: ["round", "square"]
                .map(|id| chat::Choice {
                    id: id.into(),
                    label: id.into(),
                    description: String::new(),
                })
                .to_vec(),
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }];
        request
    }

    #[test]
    fn a_question_takes_the_keyboard_and_gives_it_back_with_escape() {
        let mut chat = Chat::asked(&[question("one")]);
        chat.types("Half a message");
        let start = |chat: &Chat| {
            let runtime = chat.runtime();
            view::question_start_id(chat.target, &question("one"), &runtime.answers).unwrap()
        };
        let first = start(&chat);
        let composer = chat.composer();
        let (asked, focused) = chat.plays(focus(composer.clone()), [keys([shift_tab()])]);
        assert_eq!(asked, ["FocusRequest"]);
        assert_eq!(focused, Some(Some(first.clone())));

        let (asked, focused) = chat.plays(Task::none(), [keys([enter(false)])]);
        assert_eq!(asked, ["Choice"]);
        assert_eq!(focused, Some(Some(first.clone())), "it stays on the form");
        assert_eq!(start(&chat), first, "what was chosen");

        let twice = [keys([escape(false)]), keys([escape(false)])];
        let (asked, focused) = chat.plays(Task::none(), twice);
        assert_eq!(asked, ["RefuseRequest", "RequestKeyIgnored"]);
        assert_eq!(focused, Some(Some(composer)));
        assert_eq!(chat.written(), "Half a message");
        assert_eq!(chat.runtime().snapshot.requests.len(), 1);
    }

    /// A question's words are for the pointer to select: no stop on the way
    /// back from its first answer, and once clicked they are what a screen
    /// reader is told has the keyboard.
    #[test]
    fn a_questions_words_are_no_stop_and_are_named_once_clicked() {
        use iced_accessibility::{A11yId, IdEq};

        /// Where the question is drawn.
        struct Words(Option<iced::Rectangle>);
        impl Operation for Words {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, _id: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
                if text == "Which shape?" {
                    self.0.get_or_insert(bounds);
                }
            }
        }

        let mut chat = Chat::asked(&[question("one")]);
        let first = {
            let runtime = chat.runtime();
            view::question_start_id(chat.target, &question("one"), &runtime.answers).unwrap()
        };
        let back = iced::widget::operation::focus_previous().map(cosmic::Action::App);
        let (_, focused) = chat.plays(focus(first.clone()).chain(back), [drawn()]);
        assert_ne!(focused, Some(Some(first)), "Shift+Tab moves on");
        assert_ne!(focused, Some(None), "to a control");

        let mut renderer = crate::app::tests::headless_renderer();
        let mut words = Words(None);
        let mut ui = UserInterface::build(
            crate::interaction::notes_input(chat.app.card_view(chat.card, true, false)),
            WINDOW,
            std::mem::take(&mut chat.cache),
            &mut renderer,
        );
        ui.operate(&renderer, &mut words);
        chat.cache = ui.into_cache();
        let position =
            words.0.expect("the question is drawn").position() + iced::Vector::new(4.0, 4.0);
        let press = iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left);
        let (_, focused) = chat.plays(
            Task::none(),
            [vec![
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }),
                iced::Event::Mouse(press),
            ]],
        );
        let words = focused
            .flatten()
            .expect("the words clicked have the keyboard, by their ID");
        let ui = UserInterface::build(
            crate::interaction::notes_input(chat.app.card_view(chat.card, true, false)),
            WINDOW,
            std::mem::take(&mut chat.cache),
            &mut renderer,
        );
        let tree = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
        let named = super::super::test_support::a11y_nodes(&tree)
            .find(|node| IdEq::eq(node.id(), &A11yId::from(words.clone())))
            .and_then(|node| node.node().label());
        assert_eq!(named, Some("Which shape?"));
        chat.cache = ui.into_cache();

        // The palette opens by key and closes again. Words can't be typed
        // into, so it gives the keyboard to the message box and not to them.
        // After a press of the pointer's it would do so anyway.
        let mut select_all = letter("a");
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut select_all {
            *modifiers = keyboard::Modifiers::COMMAND;
        }
        let (_, focused) = chat.plays(Task::none(), [keys([select_all])]);
        assert_eq!(focused, Some(Some(words.clone())), "they keep it");
        assert!(!crate::interaction::pointer_pressed_last());
        let opened = chat.app.enter_window_overlay(widget::Id::new("palette"));
        let (_, focused) = chat.plays(opened, [drawn()]);
        assert_ne!(focused, Some(Some(words)), "the palette has it");
        let closed = chat.app.leave_window_overlay();
        let (_, focused) = chat.plays(closed, [drawn()]);
        assert_eq!(focused, Some(Some(chat.composer())));
    }

    /// A screen reader hears the question on the way to its answers: the
    /// question itself is no stop for Tab, and "round" says nothing alone.
    #[test]
    fn a_questions_answers_are_grouped_under_its_words() {
        use iced_accessibility::accesskit::{NodeId, Role};

        for (multiple, group) in [(false, Role::RadioGroup), (true, Role::Group)] {
            let mut asked = question("one");
            asked.fields[0].multiple = multiple;
            let chat = Chat::asked(&[asked]);
            let mut renderer = crate::app::tests::headless_renderer();
            let ui = UserInterface::build(
                chat.app.card_view(chat.card, true, false),
                WINDOW,
                Cache::new(),
                &mut renderer,
            );
            let tree = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
            let nodes: Vec<_> = super::super::test_support::a11y_nodes(&tree).collect();
            let groups: Vec<_> = nodes
                .iter()
                .filter(|node| node.node().role() == group)
                .filter(|node| node.node().label() == Some("Which shape?"))
                .collect();
            let [found] = groups.as_slice() else {
                panic!("one group for the question: {groups:?}");
            };
            let answers: Vec<_> = found
                .node()
                .children()
                .iter()
                .filter_map(|child| {
                    nodes
                        .iter()
                        .find(|node| NodeId::from(node.id().clone()) == *child)
                })
                .filter_map(|node| node.node().label())
                .collect();
            assert_eq!(answers, ["round", "square"]);
        }
    }

    /// The box is drawn again after each key, from what the answer became.
    #[test]
    fn an_answer_typed_past_an_option_keeps_every_letter() {
        for multiple in [false, true] {
            let mut asked = question("one");
            asked.fields[0].choices[0].id = "No".into();
            asked.fields[0].choices[1].id = "Not".into();
            asked.fields[0].multiple = multiple;
            let mut second = asked.fields[0].clone();
            second.id = "second".into();
            asked.fields.push(second);
            let mut chat = Chat::asked(std::slice::from_ref(&asked));
            let sent = |chat: &Chat| -> Vec<Vec<String>> {
                chat.runtime()
                    .answers_with(&asked, "allow")
                    .into_iter()
                    .map(|answer| answer.values)
                    .collect()
            };

            let first = view::question_text_id(chat.target, &asked, 0);
            let typed = ["N", "o", "t", " ", "y", "e", "t"].map(|key| keys([letter(key)]));
            chat.plays(focus(first), typed);
            assert_eq!(
                sent(&chat),
                [vec!["Not yet"], vec![]],
                "several: {multiple}"
            );
            let erase = keys([key(Named::Backspace, Code::Backspace, false)]);
            chat.plays(Task::none(), vec![erase; 5]);
            assert_eq!(sent(&chat), [vec!["No"], vec![]], "several: {multiple}");
            chat.plays(Task::none(), [keys([letter("w")])]);

            let second = view::question_text_id(chat.target, &asked, 1);
            chat.plays(focus(second), ["N", "o"].map(|key| keys([letter(key)])));
            assert_eq!(sent(&chat), [["Now"], ["No"]], "several: {multiple}");
            let runtime = chat.runtime();
            assert!(
                runtime
                    .answers
                    .values()
                    .all(|value| value.chosen.is_empty())
            );
        }
    }

    /// An agent writes a question's answers, and may write one twice or leave
    /// it empty. Each is still a control of its own.
    #[test]
    fn answers_that_read_alike_are_reached_one_by_one() {
        let mut alike = question("one");
        let choice = alike.fields[0].choices[0].clone();
        let mut empty = choice.clone();
        empty.id = String::new();
        empty.label = String::new();
        alike.fields[0].choices = vec![choice.clone(), choice, empty.clone(), empty];
        let mut second = alike.fields[0].clone();
        second.choices.truncate(2);
        alike.fields.push(second);

        let mut chat = Chat::asked(&[alike]);
        let first = chat.app.focus_request(chat.target);
        let (_, focused) = chat.plays(first, [drawn(), drawn()]);
        let first = focused.flatten().expect("the first answer");
        let (_, focused) = chat.plays(Task::none(), [drawn()]);
        assert_eq!(focused, Some(Some(first)));
    }

    /// The row pressed goes, and the composer has the keyboard next.
    #[test]
    fn a_key_that_empties_the_queue_sends_no_draft() {
        let presses: [fn(Target) -> Action; 3] = [
            Action::SendQueuedNow,
            |target| Action::RemoveQueued(target, QueueEntry::Provider("gone".into())),
            |target| Action::RemoveWaitingWork(target, uuid::Uuid::nil()),
        ];
        for pressed in presses {
            let mut chat = Chat::asked(&[]);
            assert!(!chat.runtime().composer_keys_rest());
            chat.does(pressed(chat.target));
            assert!(chat.runtime().composer_keys_rest());
        }
    }

    /// A chat at work with one message waiting, which its turn can take now.
    fn queued() -> Chat {
        let mut chat = Chat::asked(&[]);
        let mut snapshot = (*chat.runtime().snapshot).clone();
        snapshot.generation += 1;
        snapshot.capabilities.send_queued_now = true;
        snapshot.queued_messages = vec![chat::QueuedMessage::new("a".into(), "Next".into())];
        show_chat_snapshot_for_test(&mut chat.app, chat.card, snapshot);
        assert!(chat.runtime().can_send_now());
        chat
    }

    /// What Enter in the message box asks for.
    fn enter_asks(chat: &Chat) -> Vec<&'static str> {
        names(&chat.presses_on(chat.composer(), enter(false)))
    }

    #[test]
    fn enter_with_nothing_typed_sends_the_queue_once() {
        let mut chat = queued();
        let composer = focus(chat.composer());
        let twice = [keys([enter(false)]), keys([enter(false)])];
        let (asked, _) = chat.plays(composer, twice);
        assert_eq!(asked, ["SendQueueByKey", "Submit"]);
        let commands = &chat.runtime().commands;
        assert!(commands.repeats(&Command::SendQueuedNow));
        assert_eq!(commands.iter().count(), 1);
        // Escape is still the turn's.
        let pressed = chat.presses_on(chat.composer(), escape(false));
        assert_eq!(names(&pressed), ["Interrupt"]);
    }

    /// Neither the key that sent the message, held or pressed twice, nor one
    /// that ends a composition or breaks a line.
    #[test]
    fn an_enter_meant_for_something_else_leaves_the_queue_alone() {
        let mut chat = queued();
        let composer = chat.composer();
        let held = chat.presses_on(composer.clone(), enter(true));
        assert!(names(&held).is_empty(), "{:?}", names(&held));
        let mut shifted = enter(false);
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut shifted {
            *modifiers = keyboard::Modifiers::SHIFT;
        }
        let shifted = names(&chat.presses_on(composer.clone(), shifted));
        assert!(!shifted.contains(&"SendQueueByKey"), "{shifted:?}");

        let preedit = iced::advanced::input_method::Event::Preedit("か".into(), None);
        let composing = [
            vec![iced::Event::InputMethod(preedit)],
            keys([enter(false)]),
        ];
        let (asked, _) = chat.plays(focus(composer), composing);
        assert!(!asked.contains(&"SendQueueByKey"), "{asked:?}");
        assert!(chat.runtime().commands.is_idle());

        // Held down in the box itself until the key may send again.
        let mut chat = queued();
        let composer = focus(chat.composer());
        let rests = Some(Instant::now() + SECOND_PRESS);
        chat.runtime().queue_key_rests.set(rests);
        let (asked, _) = chat.plays(composer, [keys([enter(false)])]);
        assert_eq!(asked, ["Submit"]);
        chat.runtime().queue_key_rests.set(None);
        let (asked, _) = chat.plays(Task::none(), [keys([enter(true)])]);
        assert_eq!(asked, ["RequestKeyIgnored"]);
        assert!(chat.runtime().commands.is_idle());

        // The message just sent emptied the box.
        let mut chat = queued();
        chat.types("One more thing");
        chat.runtime_mut().finish_history_walk_after_send(&[]);
        assert!(chat.runtime().composer.is_empty());
        assert_eq!(enter_asks(&chat), ["Submit"]);
        chat.runtime().queue_key_rests.set(Some(Instant::now()));
        chat.does(Action::RequestsSettled(chat.target));
        assert_eq!(enter_asks(&chat), ["SendQueueByKey"]);
    }

    /// The Enter that closed the palette over this chat, pressed twice.
    #[test]
    fn a_key_that_closed_the_palette_leaves_the_queue_alone() {
        use crate::app::palette_ui;
        let mut chat = queued();
        drop(chat.app.workspace.resize_viewport(1600.0));
        let composer = chat.composer();
        let card = chat.card;
        let mut window = Keyboard::new(&mut chat.app);
        window.focus(&composer);
        window.update(Message::Palette(palette_ui::Action::Open));
        // Enter on nothing found closes it.
        let nothing = "zzqxv978unmatched".to_owned();
        window.update(Message::Palette(palette_ui::Action::Query(nothing)));
        press_in_overlay(&mut window, Named::Enter);
        assert_eq!(window.focused(), Some(composer));
        let again = asks_for(&mut window, Named::Enter);
        assert!(!again.contains(&"SendQueueByKey"), "{again:?}");

        rested(&mut window, card);
        let later = asks_for(&mut window, Named::Enter);
        assert!(later.contains(&"SendQueueByKey"), "{later:?}");
    }

    #[test]
    fn enter_sends_the_queue_only_where_send_now_is_all_it_could_mean() {
        let sends = |change: fn(&mut Runtime)| {
            let mut chat = queued();
            change(chat.runtime_mut());
            chat.runtime().send_key_sends_queue()
        };
        assert!(sends(|_| {}));
        assert!(!sends(|runtime| runtime.composer_actions = true));
        assert!(!sends(|runtime| runtime.permission_picker = true));
        assert!(!sends(|runtime| {
            Arc::make_mut(&mut runtime.snapshot).send_now = Some(chat::SendNow::Requested);
        }));
        assert!(!sends(|runtime| {
            Arc::make_mut(&mut runtime.snapshot)
                .capabilities
                .send_queued_now = false;
        }));

        let mut chat = queued();
        chat.types("Half a message");
        assert_eq!(enter_asks(&chat), ["Submit"]);

        // An approval that waits is what the reader may be answering, even
        // while the answer is still in flight.
        let mut chat = queued();
        chat.asks(&[approval("one")]);
        assert!(chat.runtime().can_send_now());
        assert!(!enter_asks(&chat).contains(&"SendQueueByKey"));
        chat.rests_no_more();
        let serial = chat.serial("one");
        chat.does(Action::RefuseRequest(chat.target, serial));
        assert!(chat.sent().is_some());
        assert!(chat.runtime().waiting_for_keys().is_none());
        assert!(!chat.runtime().snapshot.requests.is_empty());
        chat.rests_no_more();
        assert!(!chat.runtime().send_key_sends_queue());
        assert!(!enter_asks(&chat).contains(&"SendQueueByKey"));

        // An open Find bar is above the conversation too.
        assert!(!sends(|runtime| runtime.find = Some("needle".into())));
    }

    /// What is typed after the frame the key was read in is sent as written.
    #[test]
    fn text_typed_before_the_next_frame_is_sent_instead_of_the_queue() {
        let mut chat = queued();
        chat.types("One more thing");
        chat.does(Action::SendQueueByKey(chat.target, PromptMode::Queue));
        assert_eq!(chat.written(), "");
        let commands = &chat.runtime().commands;
        assert!(!commands.repeats(&Command::SendQueuedNow));
    }

    #[test]
    fn the_chosen_send_key_sends_the_queue() {
        let mut chat = queued();
        chat.app.settings.chat_enter_sends = false;
        let plain = enter_asks(&chat);
        assert!(!plain.contains(&"SendQueueByKey"), "{plain:?}");
        let mut chord = enter(false);
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut chord {
            *modifiers = keyboard::Modifiers::COMMAND;
        }
        let pressed = chat.presses_on(chat.composer(), chord);
        assert_eq!(names(&pressed), ["SendQueueByKey"]);
    }

    /// The queue says that a Send now went unanswered, until it is asked for
    /// again or the messages go.
    #[test]
    fn an_unanswered_send_now_says_so_beside_the_button() {
        let mut chat = queued();
        let mut shows = |change: &dyn Fn(&mut chat::Snapshot)| {
            let mut snapshot = (*chat.runtime().snapshot).clone();
            snapshot.generation += 1;
            change(&mut snapshot);
            show_chat_snapshot_for_test(&mut chat.app, chat.card, snapshot);
            let count = chat.runtime().snapshot.queued_messages.len();
            (
                chat.runtime().can_send_now(),
                chat.runtime().queue_title(count),
            )
        };
        let asked = |snapshot: &mut chat::Snapshot| {
            snapshot.send_now = Some(chat::SendNow::Requested);
        };
        let unanswered = |snapshot: &mut chat::Snapshot| snapshot.send_now = None;
        let again = (true, "Queued · 1 · not taken yet, try again".to_owned());
        assert_eq!(shows(&asked).1, "Queued · 1 · sending now…");
        assert_eq!(shows(&unanswered), again);
        // It stands while the turn goes on.
        assert_eq!(shows(&|_| {}), again);
        assert_eq!(shows(&asked).1, "Queued · 1 · sending now…");
        assert_eq!(shows(&unanswered), again);
        let taken = |snapshot: &mut chat::Snapshot| {
            snapshot.queued_messages = vec![chat::QueuedMessage::new("b".into(), "Another".into())];
        };
        assert_eq!(shows(&taken).1, "Queued · 1");
    }

    /// The controls that stand above the message go with their press, and what
    /// has the keyboard next is the message, whichever of them it was.
    #[test]
    fn a_key_pressed_twice_on_a_control_that_goes_sends_no_draft() {
        let mut plan = approval("plan");
        plan.kind = chat::RequestKind::Plan;
        plan.description = "Tidy the build".into();
        for (requests, pressed) in [
            (Vec::new(), "DismissComposerNote"),
            (vec![plan], "AskForChangesWithDraft"),
        ] {
            let mut chat = Chat::asked(&[]);
            chat.types("Half a message");
            chat.asks(&requests);
            if requests.is_empty() {
                let runtime = chat.runtime_mut();
                runtime.note_attempt("This provider can't take attachments.");
                runtime.settle_composer_note();
            }
            let back = |steps: usize| {
                (0..steps).fold(focus(chat.composer()), |walk, _| {
                    walk.chain(iced::widget::operation::focus_previous().map(cosmic::Action::App))
                })
            };
            let steps = (1..=4)
                .find(|steps| names(&chat.presses(back(*steps), enter(false))) == [pressed])
                .expect("Shift+Tab reaches the control");
            let walk = back(steps);
            let twice = [keys([enter(false)]), drawn(), keys([enter(false)])];
            let (asked, focused) = chat.plays(walk, twice);
            assert_eq!(asked, [pressed, "RequestKeyIgnored"]);
            assert_eq!(focused, Some(Some(chat.composer())));
            assert_eq!(chat.written(), "Half a message");
        }
    }

    #[test]
    fn an_approval_takes_the_keyboard_before_a_question() {
        let mut chat = Chat::asked(&[question("one"), approval("two")]);
        let first = chat.app.focus_request(chat.target);
        let (_, focused) = chat.plays(first, [drawn()]);
        assert_eq!(focused, Some(Some(chat.answer("two", chat::DENY))));
    }

    /// As when it is answered from a phone while the keyboard is on it.
    #[test]
    fn a_card_that_leaves_by_itself_leaves_the_keyboard_in_the_composer() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.types("My next message");
        let first = chat.app.focus_request(chat.target);
        let (_, focused) = chat.plays(first, [drawn()]);
        assert_eq!(focused, Some(Some(chat.answer("one", chat::DENY))));

        chat.asks(&[]);
        let (asked, focused) = chat.plays(Task::none(), [drawn(), keys([enter(false)])]);
        assert_eq!(focused, Some(Some(chat.composer())));
        assert_eq!(asked, ["RequestKeyIgnored"], "an Enter meant for the card");
        assert_eq!(chat.written(), "My next message");
    }

    /// The mouse put the keyboard in a box on the card, and nothing was typed
    /// there when it was answered elsewhere.
    #[test]
    fn a_box_reached_with_a_click_that_leaves_by_itself_sends_no_draft() {
        use crate::app::tests::Keyboard;
        let mut asked = question("one");
        asked.fields[0].choices.clear();
        for (request, note) in [(asked, false), (approval("one"), true)] {
            let mut chat = Chat::asked(std::slice::from_ref(&request));
            drop(chat.app.workspace.resize_viewport(1600.0));
            chat.types("My next message");
            let (card, target, composer) = (chat.card, chat.target, chat.composer());
            let written_in = if note {
                view::denial_note_id(target, &request.id)
            } else {
                view::question_start_id(target, &request, &chat.runtime().answers).unwrap()
            };
            let mut window = Keyboard::new(&mut chat.app);
            if note {
                // The button that opens the box gives it the keyboard.
                window.click(&composer);
                window.update(Message::ChatUi(Action::DenialNote(
                    target,
                    request.id.clone(),
                    true,
                )));
            } else {
                window.click(&written_in);
                window.click(&written_in);
            }
            assert_eq!(window.focused(), Some(written_in));

            let mut snapshot = (*chat_runtime(window.app, card).snapshot).clone();
            snapshot.generation += 1;
            snapshot.requests.clear();
            show_chat_snapshot_for_test(window.app, card, snapshot);
            assert_eq!(window.focused(), Some(composer.clone()));
            let entered = |window: &mut Keyboard<'_>| {
                let (messages, _) = window.deliver(Named::Enter);
                messages
                    .iter()
                    .filter_map(|message| match message {
                        Message::ChatUi(action) if !says_where(action) => Some(action.name()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(entered(&mut window), ["RequestKeyIgnored"], "note: {note}");

            // One pressed after a click in the message box is its own.
            window.click(&composer);
            assert_eq!(entered(&mut window), ["Submit"], "note: {note}");
        }
    }

    #[test]
    fn a_key_pressed_twice_on_a_card_does_nothing_in_the_composer() {
        for (key, answers, then) in [
            (escape(false), "RefuseRequest", "Interrupt"),
            (enter(false), "Answer", "Submit"),
        ] {
            let mut chat = Chat::asked(&[approval("one")]);
            chat.types("My next message");
            let first = chat.app.focus_request(chat.target);
            let twice = [keys([key.clone()]), keys([key.clone()])];
            let (asked, focused) = chat.plays(first, twice);
            assert_eq!(asked, [answers, "RequestKeyIgnored"]);
            assert_eq!(focused, Some(Some(chat.composer())));
            assert_eq!(chat.written(), "My next message");

            // A press of its own does what it always does there.
            chat.runtime().composer_rests.set(None);
            let (asked, _) = chat.plays(Task::none(), [keys([key])]);
            assert_eq!(asked, [then]);
        }
    }

    /// The second press is held until the composer takes every key again.
    #[test]
    fn a_key_held_past_the_rest_sends_nothing_and_stops_nothing() {
        for (key, answers, then) in [
            (
                escape as fn(bool) -> keyboard::Event,
                "RefuseRequest",
                "Interrupt",
            ),
            (enter as fn(bool) -> keyboard::Event, "Answer", "Submit"),
        ] {
            let mut chat = Chat::asked(&[approval("one")]);
            chat.types("My next message");
            let first = chat.app.focus_request(chat.target);
            let (asked, _) = chat.plays(first, [keys([key(false)]), keys([key(false)])]);
            assert_eq!(asked, [answers, "RequestKeyIgnored"]);

            chat.runtime().composer_rests.set(None);
            let (asked, _) = chat.plays(Task::none(), [keys([key(true)]), keys([key(true)])]);
            assert_eq!(asked, ["RequestKeyIgnored"; 2]);
            assert_eq!(chat.written(), "My next message");

            let (asked, _) = chat.plays(Task::none(), [keys([key(false)])]);
            assert_eq!(asked, [then], "a press of its own");
        }
    }

    #[test]
    fn a_held_enter_still_breaks_lines_where_it_sends_nothing() {
        let mut chat = Chat::asked(&[]);
        chat.app.settings.chat_enter_sends = false;
        chat.types("One");
        let composer = chat.composer();
        let held = [keys([enter(false)]), keys([enter(true)])];
        let (asked, _) = chat.plays(focus(composer), held);
        assert_eq!(asked, ["Composer"; 2]);
        assert_eq!(chat.runtime().composer.line_count(), 3);
    }

    #[test]
    fn an_enter_pressed_twice_on_a_card_breaks_no_line_in_the_composer() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.app.settings.chat_enter_sends = false;
        chat.types("My next message");
        let first = chat.app.focus_request(chat.target);
        let twice = [keys([enter(false)]), keys([enter(false)])];
        let (asked, _) = chat.plays(first, twice);
        assert_eq!(asked, ["Answer", "RequestKeyIgnored"]);
        assert_eq!(chat.runtime().composer.line_count(), 1);
    }

    /// Keys pressed while the window hangs are heard before the message that
    /// says it is time, however late that comes.
    #[test]
    fn the_composer_rests_until_it_hears_that_it_is_time() {
        let chat = Chat::asked(&[approval("one")]);
        let runtime = chat.runtime();
        assert_eq!(runtime.composer_rest_subscriptions().count(), 0);
        runtime.rest_composer_keys();
        runtime.composer_rested();
        assert!(runtime.composer_keys_rest(), "for an earlier press");
        assert_eq!(runtime.composer_rest_subscriptions().count(), 1);

        let resting = runtime.composer_rests.get().unwrap();
        runtime.composer_rests.set(Some(KeyRest {
            until: Instant::now(),
            ..resting
        }));
        assert!(runtime.composer_keys_rest());
        runtime.composer_rested();
        assert!(!runtime.composer_keys_rest());
    }

    #[test]
    fn what_is_typed_right_after_an_answer_arrives() {
        let mut chat = Chat::asked(&[approval("one")]);
        let first = chat.app.focus_request(chat.target);
        let (asked, _) = chat.plays(first, [keys([enter(false)]), keys([letter("a")])]);
        assert_eq!(asked, ["Answer", "Composer"]);
        assert_eq!(chat.written(), "a");
    }

    /// Both keys can arrive before the keyboard has moved.
    #[test]
    fn an_enter_right_behind_shift_tab_sends_no_draft() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.types("Half a message");
        let first = focus(chat.composer());
        let (asked, focused) = chat.plays(first, [keys([shift_tab(), enter(false)])]);
        assert_eq!(asked, ["FocusRequest", "RequestKeyIgnored"]);
        assert_eq!(focused, Some(Some(chat.answer("one", chat::DENY))));
        assert_eq!(chat.written(), "Half a message");
    }

    #[test]
    fn enter_on_an_answer_out_of_view_only_shows_it() {
        let ids = ["one", "two", "three", "four", "five", "six"];
        let mut chat = Chat::asked(&ids.map(approval));
        let first = focus(chat.answer("six", chat::DENY));
        let (asked, focused) = chat.plays(first, [keys([enter(false)])]);
        assert_eq!(asked, ["RevealRequestAnswer"]);
        assert_eq!(focused, Some(Some(chat.answer("six", chat::DENY))));
        assert!(chat.runtime().commands.is_idle());

        let (asked, _) = chat.plays(Task::none(), [keys([enter(false)])]);
        assert_eq!(asked, ["Answer"]);
        assert!(matches!(
            chat.sent(),
            Some(Command::Answer { request_id, .. }) if request_id == "six"
        ));
    }

    #[test]
    fn escape_over_text_selected_in_a_card_refuses_nothing() {
        let mut plan = approval("ask");
        plan.kind = chat::RequestKind::Plan;
        plan.description = "Tidy the build and then run every test again.".into();
        plan.fields.clear();
        // A change that isn't a patch is shown as the text it is.
        let mut change = approval("ask");
        let subject = change.subject.as_mut().unwrap();
        subject.literal.clear();
        subject.changes = vec![chat::FileChange {
            path: "notes.txt".into(),
            kind: chat::ChangeKind::Updated,
            diff: "Some words that are not a patch".into(),
            lines: chat::LineOrigin::File,
            patch_too_large: false,
        }];
        // A fact about the request is selectable text with an ID.
        let mut fact = approval("ask");
        fact.subject.as_mut().unwrap().details = vec![chat::Detail {
            label: "Folder".into(),
            value: "/project/with/a/long/enough/name".into(),
        }];
        for request in [approval("ask"), plan, change, fact] {
            let asked_for = request.description.clone();
            let card = || {
                let mut chat = Chat::asked(std::slice::from_ref(&request));
                chat.runtime_mut().request_cards.read_to_end_for_test();
                chat
            };
            let mut chat = card();
            let deny = chat.answer("ask", chat::DENY);
            let spots = chat.text_above(deny.clone());
            assert!(!spots.is_empty(), "{asked_for}: the card has text");
            let pointer = |position, event| {
                vec![
                    iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }),
                    iced::Event::Mouse(event),
                ]
            };
            let left = iced::mouse::Button::Left;
            for start in spots {
                // The keyboard was on the card before its text was selected.
                let mut chat = card();
                let deny = chat.answer("ask", chat::DENY);
                let (_, focused) = chat.plays(
                    focus(deny.clone()),
                    [
                        pointer(start, iced::mouse::Event::ButtonPressed(left)),
                        pointer(
                            start + iced::Vector::new(40.0, 0.0),
                            iced::mouse::Event::ButtonReleased(left),
                        ),
                    ],
                );
                assert_ne!(focused, Some(Some(deny)), "{asked_for}: {start:?}");
                let (asked, _) = chat.plays(Task::none(), [keys([escape(false)])]);
                assert!(
                    !asked.contains(&"RefuseRequest"),
                    "{asked_for}: {start:?} {asked:?}"
                );
            }

            let (asked, _) = chat.plays(focus(deny), [keys([escape(false)])]);
            assert_eq!(asked, ["RefuseRequest"]);
        }
    }

    /// Reading to the end highlights the answer that allows it. The keyboard
    /// stays on the one the reader moved to, and the card knows which.
    #[test]
    fn the_keyboard_never_follows_the_highlight() {
        let mut chat = Chat::asked(&[approval("one")]);
        let first = chat.app.focus_request(chat.target);
        chat.plays(first, [drawn()]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let (_, focused) = chat.plays(Task::none(), [drawn()]);
        assert_eq!(focused, Some(Some(chat.answer("one", chat::DENY))));
        assert_eq!(
            chat.runtime().request_keyboard(chat.serial("one")),
            Some(&CardFocus::Answer(chat::DENY.into()))
        );
        chat.plays(Task::none(), [keys([enter(false)])]);
        assert!(matches!(
            chat.sent(),
            Some(Command::Answer { action, .. }) if action == chat::DENY
        ));
    }

    #[test]
    fn an_escape_that_closed_a_links_card_refuses_nothing_pressed_again() {
        let mut chat = Chat::asked(&[approval("one")]);
        let deny = chat.answer("one", chat::DENY);
        // The Escape is the link card's own, which isn't drawn here.
        chat.plays(Task::none(), [keys([escape(false)])]);
        chat.does(Action::LinkCardClosed(chat.target));
        assert!(chat.runtime().composer_keys_rest());
        let (asked, _) = chat.plays(focus(deny.clone()), [keys([escape(false)])]);
        assert_eq!(asked, ["RequestKeyIgnored"]);
        assert!(chat.sent().is_none());

        chat.rests_no_more();
        let (asked, _) = chat.plays(focus(deny), [keys([escape(false)])]);
        assert!(chat.sent().is_some(), "{asked:?}");
    }

    #[test]
    fn escape_never_refuses_over_a_note() {
        let mut chat = Chat::asked(&[approval("one")]);
        let field = view::denial_note_id(chat.target, "one");
        let open = Action::DenialNote(chat.target, "one".into(), true);
        let twice = || [keys([escape(false)]), keys([escape(false)])];

        // Pressed twice in an empty note.
        chat.does(open);
        let (asked, _) = chat.plays(focus(field), twice());
        assert_eq!(asked, ["CloseDenialNote", "RequestKeyIgnored"]);
        assert!(chat.runtime().commands.is_idle());

        // From an answer, with a note half written: it is put away, and
        // refusing would then leave it out. The Enter that opened the note
        // is another key, so the first Escape counts, though no frame was
        // drawn since the button that Enter pressed went away.
        chat.rests_no_more();
        let opener = view::note_opener_id(chat.target, chat.serial("one"));
        let (asked, _) = chat.plays(focus(opener), [keys([enter(false)])]);
        assert_eq!(asked, ["DenialNote"]);
        assert!(!chat.runtime().denial_notes.is_empty());
        chat.does(Action::Field(
            chat.target,
            "one".into(),
            chat::DENIAL_NOTE.into(),
            "Use the".into(),
        ));
        let deny = chat.answer("one", chat::DENY);
        let (asked, _) = chat.plays(focus(deny), twice());
        assert!(chat.runtime().denial_notes.is_empty(), "{asked:?}");
        assert_eq!(asked, ["RefuseRequest", "RequestKeyIgnored"]);
        assert!(chat.runtime().commands.is_idle());
        chat.rests_no_more();
        let (asked, _) = chat.plays(Task::none(), twice());
        assert!(chat.runtime().commands.is_idle(), "{asked:?}");

        // Without a note it refuses again.
        chat.does(Action::DenialNote(chat.target, "one".into(), false));
        chat.rests_no_more();
        let deny = chat.answer("one", chat::DENY);
        let (asked, _) = chat.plays(focus(deny), [keys([escape(false)])]);
        assert!(chat.sent().is_some(), "{asked:?}");
    }

    #[test]
    fn enter_with_other_keys_answers_nothing() {
        let mut chat = Chat::asked(&[approval("one")]);
        let deny = chat.answer("one", chat::DENY);
        for held in [
            keyboard::Modifiers::SHIFT,
            keyboard::Modifiers::CTRL,
            keyboard::Modifiers::ALT,
            keyboard::Modifiers::LOGO,
        ] {
            let mut event = enter(false);
            if let keyboard::Event::KeyPressed { modifiers, .. } = &mut event {
                *modifiers = held;
            }
            let (asked, _) = chat.plays(focus(deny.clone()), [keys([event])]);
            assert_eq!(asked, ["RequestKeyIgnored"], "{held:?}");
        }
    }

    /// The Escape is for what is open over the card, whichever of the two
    /// hears it.
    #[test]
    fn escape_refuses_nothing_while_a_menu_is_open() {
        let open: [fn(&mut Runtime); 4] = [
            |runtime| runtime.permission_picker = true,
            |runtime| runtime.account_picker = true,
            |runtime| runtime.composer_actions = true,
            |runtime| runtime.branch_picker = true,
        ];
        for open in open {
            let mut chat = Chat::asked(&[approval("one")]);
            open(chat.runtime_mut());
            let deny = chat.answer("one", chat::DENY);
            let (asked, _) = chat.plays(focus(deny), [keys([escape(false)])]);
            assert!(chat.runtime().commands.is_idle(), "{asked:?}");

            open(chat.runtime_mut());
            chat.does(Action::RefuseRequest(chat.target, chat.serial("one")));
            assert!(chat.runtime().commands.is_idle());
        }
    }

    /// Presses `key` in the rename or the palette open over `window`, drawn
    /// as its own surface draws it, and then lets the window hear of it.
    fn press_in_overlay(window: &mut Keyboard<'_>, key: Named) {
        for message in asked_in_overlay(window, key) {
            window.update(message);
        }
    }

    /// What `key` pressed there asks for, without it being done.
    fn asked_in_overlay(window: &Keyboard<'_>, key: Named) -> Vec<Message> {
        use crate::app::dialog_ui::tests::{key_control, key_press};
        let app = &*window.app;
        let (surface, field) = match app.pane_rename_surface() {
            Some(rename) => (rename, crate::app::chrome_ui::RENAME_INPUT),
            None => (
                app.palette_surface().expect("a rename or the palette"),
                "palette.query",
            ),
        };
        let (mut messages, captured) = key_control(
            crate::interaction::notes_input(surface),
            widget::Id::new(field),
            key_press(key),
        );
        messages.push(KeyPress::named(key).message(captured));
        messages
    }

    /// Ends the rest that a second press falls in, as time does.
    fn rested(window: &mut Keyboard<'_>, card: CardId) {
        let runtime = chat_runtime_mut(window.app, card);
        runtime.composer_rests.set(None);
        runtime.request_cards.settle(Duration::ZERO);
    }

    /// What `key` asks the chats for in `window`, without it being done.
    fn asks_for(window: &mut Keyboard<'_>, key: Named) -> Vec<&'static str> {
        let (messages, _) = window.deliver(key);
        messages
            .iter()
            .filter_map(|message| match message {
                Message::ChatUi(action) => Some(action.name()),
                _ => None,
            })
            .collect()
    }

    /// "Allow once" has the keyboard, and has it again once a rename or the
    /// palette has closed over it. The key that closed it, pressed twice,
    /// neither allows nor refuses.
    #[test]
    fn a_key_that_closed_a_rename_or_the_palette_answers_nothing_pressed_again() {
        use crate::app::{chrome_ui, palette_ui};
        for palette in [false, true] {
            for key in [Named::Enter, Named::Escape] {
                let case = format!("palette {palette}, {key:?}");
                let mut chat = Chat::asked(&[approval("one")]);
                chat.runtime_mut().request_cards.read_to_end_for_test();
                drop(chat.app.workspace.resize_viewport(1600.0));
                let allow = chat.answer("one", "allow");
                let card = chat.card;
                let mut window = Keyboard::new(&mut chat.app);
                window.focus(&allow);
                let field = if palette {
                    window.update(Message::Palette(palette_ui::Action::Open));
                    // Enter on nothing found closes it, as Escape does.
                    let nothing = "zzqxv978unmatched".to_owned();
                    window.update(Message::Palette(palette_ui::Action::Query(nothing)));
                    "palette.query"
                } else {
                    window.update(Message::ChromeUi(chrome_ui::Action::Rename(card)));
                    chrome_ui::RENAME_INPUT
                };
                assert!(window.app.window_overlay_open(), "{case}");
                // What is typed goes to its field, and to no answer beneath.
                assert_eq!(window.focused(), Some(widget::Id::new(field)), "{case}");

                press_in_overlay(&mut window, key);
                assert!(!window.app.window_overlay_open(), "{case}");
                assert_eq!(window.focused().as_ref(), Some(&allow), "{case}");
                window.press(key);
                let runtime = chat_runtime(window.app, card);
                assert!(runtime.commands.is_idle(), "{case}: no answer was sent");

                rested(&mut window, card);
                assert_eq!(window.focused().as_ref(), Some(&allow), "{case}");
                window.press(key);
                let sent = chat_runtime(window.app, card).commands.in_flight();
                let given = sent.and_then(|pending| pending.answer().cloned());
                let expected = if key == Named::Enter {
                    "allow"
                } else {
                    chat::DENY
                };
                assert!(
                    matches!(&given, Some(Command::Answer { action, .. }) if action == expected),
                    "{case}: once it has rested, the key answers"
                );
            }
        }
    }

    /// Escape keeps a chat that works, rather than closing it. Pressed twice,
    /// it doesn't stop the turn from the message box it went back to.
    #[test]
    fn an_escape_that_kept_a_working_chat_open_stops_nothing_pressed_again() {
        let mut chat = Chat::asked(&[]);
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, composer) = (chat.card, chat.composer());
        let mut window = Keyboard::new(&mut chat.app);
        window.focus(&composer);
        let question = window.app.request_chat_close(card);
        window.run(question);
        assert!(window.app.chat_close_dialog_visible());

        window.press(Named::Escape);
        assert!(!window.app.chat_close_dialog_visible());
        assert_eq!(window.focused(), Some(composer));
        let again = asks_for(&mut window, Named::Escape);
        assert!(again.contains(&"RequestKeyIgnored"), "{again:?}");
        assert!(!again.contains(&"Interrupt"), "{again:?}");

        rested(&mut window, card);
        let later = asks_for(&mut window, Named::Escape);
        assert!(later.contains(&"Interrupt"), "{later:?}");
    }

    /// A request to change a file, whose changed lines the card shows.
    fn change(id: &str) -> chat::Request {
        let mut request = approval(id);
        let subject = request.subject.as_mut().expect("what it asks for");
        subject.changes = vec![chat::FileChange {
            path: "a.rs".into(),
            kind: chat::ChangeKind::Updated,
            diff: "@@ -1 +1 @@\n-a\n+b\n".into(),
            lines: chat::LineOrigin::File,
            patch_too_large: false,
        }];
        request
    }

    /// Selects every line the card of `request` shows of its change, which
    /// gives them the keyboard.
    fn select_lines(chat: &mut Chat, request: &str) -> Task<Message> {
        let every = patch_view::Event::Text(crate::repository_widget::DiffTextCommand::SelectAll);
        let every = request_card::FileEvent::Patch(every);
        let (target, serial) = (chat.target, chat.serial(request));
        chat.app.update(Message::ChatUi(Action::RequestFile(
            target, serial, 0, every,
        )))
    }

    /// Escape clears the lines selected in a card's change. Pressed twice, it
    /// doesn't refuse the request as well.
    #[test]
    fn an_escape_that_cleared_a_cards_selection_refuses_nothing_pressed_again() {
        let mut chat = Chat::asked(&[change("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let selected = select_lines(&mut chat, "one");
        let (_, focused) = chat.plays(selected, [drawn()]);
        assert!(focused.is_some(), "the lines have the keyboard");
        let twice = [keys([escape(false)]), keys([escape(false)])];
        let (asked, _) = chat.plays(Task::none(), twice);
        assert!(chat.sent().is_none(), "{asked:?}");

        chat.rests_no_more();
        let (asked, _) = chat.plays(Task::none(), [keys([escape(false)])]);
        assert!(
            matches!(
                chat.sent(),
                Some(Command::Answer { action, .. }) if action == chat::DENY
            ),
            "{asked:?}"
        );
    }

    /// Only the key that clears a selection rests: an answer chosen while the
    /// lines are still selected is given.
    #[test]
    fn an_answer_pressed_from_a_cards_selection_counts() {
        let mut chat = Chat::asked(&[change("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let selected = select_lines(&mut chat, "one");
        chat.plays(selected, [drawn()]);
        let allow = chat.answer("one", "allow");
        let (asked, _) = chat.plays(focus(allow), [keys([enter(false)])]);
        assert!(
            matches!(
                chat.sent(),
                Some(Command::Answer { action, .. }) if action == "allow"
            ),
            "{asked:?}"
        );
    }

    /// Closes the palette opened over `window` with `key`, which leaves the
    /// keyboard on `control`, where it was.
    fn close_palette_over(window: &mut Keyboard<'_>, control: &widget::Id, key: Named) {
        open_palette_over(window, control);
        press_in_overlay(window, key);
        assert!(!window.app.window_overlay_open());
        assert_eq!(window.focused().as_ref(), Some(control));
    }

    fn open_palette_over(window: &mut Keyboard<'_>, control: &widget::Id) {
        use crate::app::palette_ui;
        window.focus(control);
        window.update(Message::Palette(palette_ui::Action::Open));
        // Enter on nothing found closes it, as Escape does.
        let nothing = "zzqxv978unmatched".to_owned();
        window.update(Message::Palette(palette_ui::Action::Query(nothing)));
        assert!(window.app.window_overlay_open());
    }

    /// The answer on its way from `window`'s chat.
    fn answer_sent(window: &Keyboard<'_>, card: CardId) -> Option<String> {
        let sent = chat_runtime(window.app, card).commands.in_flight();
        sent.and_then(|pending| match pending.answer() {
            Some(Command::Answer { action, .. }) => Some(action.clone()),
            _ => None,
        })
    }

    /// Only the key that closed the palette rests. Another key, or a click,
    /// on "Allow once" behind it is the reader's answer.
    #[test]
    fn an_answer_counts_right_after_another_key_closed_the_palette() {
        for click in [false, true] {
            let mut chat = Chat::asked(&[approval("one")]);
            chat.runtime_mut().request_cards.read_to_end_for_test();
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, allow) = (chat.card, chat.answer("one", "allow"));
            let mut window = Keyboard::new(&mut chat.app);
            close_palette_over(&mut window, &allow, Named::Escape);
            if click {
                window.click(&allow);
            } else {
                window.press(Named::Enter);
            }
            assert_eq!(
                answer_sent(&window, card).as_deref(),
                Some("allow"),
                "click {click}"
            );
        }
    }

    /// Opens the status bar's menu in `window`, whose chat keeps the keyboard
    /// on `control`.
    fn open_status_bar_menu(window: &mut Keyboard<'_>, card: CardId, control: &widget::Id) {
        window.right_click_in(&card_control_id(card, "chat-footer"));
        window.focus(control);
    }

    /// A key that closed a right-click menu or chose in it, pressed twice,
    /// answers nothing behind the menu. Another key does, and so does the same
    /// one later.
    #[test]
    fn a_key_a_menu_took_answers_nothing_pressed_again() {
        let space = || KeyPress::character(" ").typing_event();
        let named = |key| KeyPress::named(key).event();
        for (key, chooses) in [
            (named(Named::Escape), false),
            (named(Named::Enter), true),
            (space(), true),
        ] {
            let mut chat = Chat::asked(&[approval("one")]);
            crate::interaction::set_second_press_for_test(SECOND_PRESS);
            chat.runtime_mut().request_cards.read_to_end_for_test();
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, allow) = (chat.card, chat.answer("one", "allow"));
            let shown = chat.app.settings.composer_status_bar;
            let mut window = Keyboard::new(&mut chat.app);
            open_status_bar_menu(&mut window, card, &allow);
            if chooses {
                window.press(Named::Home);
            }
            window.press_event(key.clone());
            let toggled = window.app.settings.composer_status_bar != shown;
            assert_eq!(toggled, chooses, "{key:?}: the menu took it");
            assert_eq!(answer_sent(&window, card), None, "{key:?}");

            // The card may have moved with the status bar, which rests it too.
            rested(&mut window, card);
            window.focus(&allow);
            window.press_event(key.clone());
            assert_eq!(answer_sent(&window, card), None, "{key:?}, again");

            crate::interaction::forget_presses_for_test();
            rested(&mut window, card);
            window.press(Named::Enter);
            let later = answer_sent(&window, card);
            assert_eq!(later.as_deref(), Some("allow"), "{key:?}, later");
        }
    }

    /// Escape closes the menu, and the Enter right behind it answers.
    #[test]
    fn an_answer_counts_right_after_another_key_closed_a_menu() {
        let mut chat = Chat::asked(&[approval("one")]);
        crate::interaction::set_second_press_for_test(SECOND_PRESS);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, allow) = (chat.card, chat.answer("one", "allow"));
        let mut window = Keyboard::new(&mut chat.app);
        open_status_bar_menu(&mut window, card, &allow);
        window.press(Named::Escape);
        window.press(Named::Enter);
        assert_eq!(answer_sent(&window, card).as_deref(), Some("allow"));
    }

    /// An Escape that closed a menu with the keyboard in the message box,
    /// pressed twice, doesn't stop the turn.
    #[test]
    fn an_escape_that_closed_a_menu_stops_nothing_pressed_again() {
        let mut chat = Chat::asked(&[]);
        crate::interaction::set_second_press_for_test(SECOND_PRESS);
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, composer) = (chat.card, chat.composer());
        let mut window = Keyboard::new(&mut chat.app);
        open_status_bar_menu(&mut window, card, &composer);
        window.press(Named::Escape);
        let again = asks_for(&mut window, Named::Escape);
        assert!(!again.contains(&"Interrupt"), "{again:?}");

        crate::interaction::forget_presses_for_test();
        let later = asks_for(&mut window, Named::Escape);
        assert!(later.contains(&"Interrupt"), "{later:?}");
    }

    /// Pressed again, the key that closed the palette allows nothing, whatever
    /// key came between.
    #[test]
    fn a_key_between_two_presses_does_not_make_the_second_an_answer() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, allow) = (chat.card, chat.answer("one", "allow"));
        let mut window = Keyboard::new(&mut chat.app);
        close_palette_over(&mut window, &allow, Named::Enter);
        window.press(Named::Tab);
        window.focus(&allow);
        window.press(Named::Enter);
        assert_eq!(answer_sent(&window, card), None);

        rested(&mut window, card);
        window.press(Named::Enter);
        assert_eq!(answer_sent(&window, card).as_deref(), Some("allow"));
    }

    /// A card that just appeared or moved is under a pointer that was meant
    /// for something else.
    #[test]
    fn a_click_on_a_card_that_just_moved_answers_nothing() {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, allow) = (chat.card, chat.answer("one", "allow"));
        chat.runtime_mut()
            .request_cards
            .settle(Duration::from_secs(60));
        let mut window = Keyboard::new(&mut chat.app);
        window.click(&allow);
        assert_eq!(answer_sent(&window, card), None);

        rested(&mut window, card);
        window.click(&allow);
        assert_eq!(answer_sent(&window, card).as_deref(), Some("allow"));
    }

    /// Escape closes the palette over the message box, and the Enter right
    /// behind it sends.
    #[test]
    fn an_enter_right_after_an_escape_closed_the_palette_sends() {
        let mut chat = Chat::asked(&[]);
        chat.types("My next message");
        drop(chat.app.workspace.resize_viewport(1600.0));
        let composer = chat.composer();
        let mut window = Keyboard::new(&mut chat.app);
        close_palette_over(&mut window, &composer, Named::Escape);
        let again = asks_for(&mut window, Named::Escape);
        assert!(again.contains(&"RequestKeyIgnored"), "{again:?}");
        let sends = asks_for(&mut window, Named::Enter);
        assert!(sends.contains(&"Submit"), "{sends:?}");
    }

    /// A subagent at work, whose transcript can be shown and which can be
    /// stopped.
    fn show_a_subagent(chat: &mut Chat) {
        let mut snapshot = (*chat.runtime().snapshot).clone();
        snapshot.generation += 1;
        snapshot.capabilities.stop_subagent = true;
        snapshot.subagents = vec![chat::Subagent {
            id: "scout".into(),
            kind: "Scout".into(),
            description: "Look around".into(),
            status: chat::ToolStatus::Running,
            waiting: false,
            model: None,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        }];
        show_chat_snapshot_for_test(&mut chat.app, chat.card, snapshot);
        chat.does(Action::SelectSubagent(chat.target, Some("scout".into())));
        assert!(chat.runtime().selected_subagent.is_some());
    }

    /// An Enter that closed the palette over Send or a Stop, pressed twice,
    /// presses neither.
    #[test]
    fn an_enter_that_closed_the_palette_presses_no_send_or_stop_behind_it() {
        type Case = (&'static str, fn(&mut Chat), fn(&Runtime) -> bool);
        let cases: [Case; 3] = [
            ("chat-stop", |_| {}, |runtime| !runtime.commands.is_idle()),
            (
                "chat-submit-0",
                |chat| chat.types("My next message"),
                |runtime| runtime.composer.is_empty(),
            ),
            (agents::HEADER_STOP_CONTROL, show_a_subagent, |runtime| {
                !runtime.commands.is_idle()
            }),
        ];
        for (control, prepare, pressed) in cases {
            let mut chat = Chat::asked(&[]);
            prepare(&mut chat);
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, id) = (chat.card, card_control_id(chat.card, control));
            let mut window = Keyboard::new(&mut chat.app);
            close_palette_over(&mut window, &id, Named::Enter);
            window.press(Named::Enter);
            assert!(!pressed(chat_runtime(window.app, card)), "{control}");
            assert_eq!(window.focused().as_ref(), Some(&id), "{control}");

            rested(&mut window, card);
            window.press(Named::Enter);
            assert!(pressed(chat_runtime(window.app, card)), "{control}");
        }
    }

    /// As over Send, for the controls of the messages that wait.
    #[test]
    fn an_enter_that_closed_the_palette_leaves_the_queue_as_it_was() {
        type Case = (fn(Target) -> Action, fn(&Runtime) -> bool);
        let taken = |runtime: &Runtime| runtime.followups.is_empty();
        let cases: [Case; 4] = [
            (
                |target| Action::RemoveQueued(target, QueueEntry::Local(7)),
                taken,
            ),
            (
                |target| Action::TakeBackQueued(target, Some(QueueEntry::Local(7))),
                taken,
            ),
            // With nothing left to send, it says so.
            (Action::SendQueuedNow, |runtime| {
                runtime.composer_note().is_some()
            }),
            // "Send this now" and "Send next".
            (
                |target| Action::Command(target, Command::StartQueued { id: "next".into() }),
                |runtime| !runtime.commands.is_idle(),
            ),
        ];
        for (index, (press, pressed)) in cases.into_iter().enumerate() {
            let mut chat = Chat::asked(&[]);
            if index < 2 {
                let waiting = Followup::new(7, "Then the docs".into(), Vec::new(), None);
                chat.runtime_mut().followups.push(waiting);
            }
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, target, composer) = (chat.card, chat.target, chat.composer());
            let mut window = Keyboard::new(&mut chat.app);
            close_palette_over(&mut window, &composer, Named::Enter);
            // The window notes the key, and the control asks for this.
            window.deliver(Named::Enter);
            window.update(Message::ChatUi(press(target)));
            assert!(!pressed(chat_runtime(window.app, card)), "case {index}");

            rested(&mut window, card);
            window.deliver(Named::Enter);
            window.update(Message::ChatUi(press(target)));
            assert!(pressed(chat_runtime(window.app, card)), "case {index}");
        }
    }

    /// Escape closes Find, the suggestions or a subagent's transcript first.
    /// Pressed twice, it doesn't stop the turn as well, and any other key is
    /// one of its own.
    #[test]
    fn an_escape_that_closed_something_in_the_chat_stops_nothing_pressed_again() {
        type Case = (&'static str, fn(&mut Chat), fn(&Runtime) -> bool);
        let cases: [Case; 4] = [
            (
                "chat-find",
                |chat| chat.does(Action::Find(chat.target, "docs".into())),
                |runtime| runtime.find.is_some(),
            ),
            (
                "chat-composer",
                |chat| chat.does(Action::Find(chat.target, "docs".into())),
                |runtime| runtime.find.is_some(),
            ),
            (
                "chat-composer",
                |chat| chat.types("/"),
                |runtime| runtime.completion().is_some(),
            ),
            ("chat-composer", show_a_subagent, |runtime| {
                runtime.selected_subagent.is_some()
            }),
        ];
        for (index, (control, open, is_open)) in cases.into_iter().enumerate() {
            let mut chat = Chat::asked(&[]);
            open(&mut chat);
            assert!(is_open(chat.runtime()), "case {index}");
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, composer) = (chat.card, chat.composer());
            let mut window = Keyboard::new(&mut chat.app);
            window.focus(&card_control_id(card, control));
            window.press(Named::Escape);
            assert!(!is_open(chat_runtime(window.app, card)), "case {index}");
            assert_eq!(window.focused(), Some(composer), "case {index}");

            let again = asks_for(&mut window, Named::Escape);
            assert!(!again.contains(&"Interrupt"), "case {index}: {again:?}");
            assert!(
                again.contains(&"RequestKeyIgnored"),
                "case {index}: {again:?}"
            );
            let enter = asks_for(&mut window, Named::Enter);
            assert!(
                !enter.contains(&"RequestKeyIgnored"),
                "case {index}: {enter:?}"
            );

            rested(&mut window, card);
            let later = asks_for(&mut window, Named::Escape);
            assert!(later.contains(&"Interrupt"), "case {index}: {later:?}");
        }
    }

    /// An image open over the transcript closes on Escape before an open Find
    /// bar behind it; a rested second Escape or an Escape from outside the
    /// panes leaves Find open, and once rested an uncaptured Escape in the
    /// pane closes Find and returns the keyboard to the composer.
    #[test]
    fn escape_closes_image_viewer_before_open_chat_find() {
        let mut chat = Chat::asked(&[]);
        new_chat_scope_tests::add_project(&mut chat.app, "acme-api", "/workspace/acme-api");
        chat.does(Action::Find(chat.target, "docs".into()));
        let attachment = Attachment {
            path: "/pictures/checkout-1.png".into(),
            reference: Some(chat::ImageReference {
                id: uuid::Uuid::from_u128(1),
                number: 1,
                device: uuid::Uuid::from_u128(1000),
                name: "checkout.png".into(),
                sha256: "a".repeat(64),
                extension: "png".into(),
            }),
        };
        let gallery = images::Gallery::attachment(
            None,
            attachment,
            iced::widget::image::Handle::from_rgba(1, 1, vec![255; 4]),
        );
        let (card, composer) = (chat.card, chat.composer());
        let actions = card_control_id(card, "chat-actions");
        chat.runtime_mut()
            .show_image(gallery, Some(actions.clone()));
        drop(chat.app.workspace.resize_viewport(1600.0));
        let mut window = Keyboard::new(&mut chat.app);
        window.focus(&images::viewer_focus(card));
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, card).image_viewer.is_none());
        assert!(chat_runtime(window.app, card).find.is_some());
        assert_eq!(window.focused(), Some(actions.clone()));

        // A quick second Escape on an unwrapped control inside the pane is
        // still rested and leaves Find open.
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, card).find.is_some());
        assert_eq!(window.focused(), Some(actions.clone()));

        // Escape on a sidebar control (with sidebar search closed) neither
        // closes Find in the pane nor steals focus into the composer.
        rested(&mut window, card);
        let sidebar_toggle = sidebar::search_toggle_focus_id();
        window.focus(&sidebar_toggle);
        assert_eq!(window.focused(), Some(sidebar_toggle.clone()));
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, card).find.is_some());
        assert_eq!(window.focused(), Some(sidebar_toggle));

        // Once rested and focused inside the pane, an uncaptured Escape
        // closes Find without interrupting the busy turn.
        window.focus(&actions);
        assert_eq!(window.focused(), Some(actions));
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, card).find.is_none());
        assert!(chat_runtime(window.app, card).commands.is_idle());
        assert_eq!(window.focused(), Some(composer));
    }

    /// The name of a control, and what puts it in a chat.
    type Pressable = (&'static str, fn(&mut Chat) -> widget::Id);

    /// An answer, Stop, Send and the queue's Send now.
    const PRESSABLE: [Pressable; 4] = [
        ("Allow once", |chat| {
            chat.asks(&[approval("one")]);
            chat.runtime_mut().request_cards.read_to_end_for_test();
            chat.answer("one", "allow")
        }),
        ("Stop", |chat| card_control_id(chat.card, "chat-stop")),
        ("Send", |chat| {
            chat.types("My next message");
            card_control_id(chat.card, "chat-submit-0")
        }),
        ("Send now", |chat| {
            let mut snapshot = (*chat.runtime().snapshot).clone();
            snapshot.generation += 1;
            snapshot.capabilities.send_queued_now = true;
            snapshot.queued_messages = vec![chat::QueuedMessage::new(
                "next".into(),
                "Then the docs".into(),
            )];
            show_chat_snapshot_for_test(&mut chat.app, chat.card, snapshot);
            card_control_id(chat.card, "chat-send-now")
        }),
    ];

    /// Whether one of them was pressed: a command is on its way, or a message
    /// waits for the turn.
    fn acted(window: &Keyboard<'_>, card: CardId) -> bool {
        let runtime = chat_runtime(window.app, card);
        !runtime.commands.is_idle() || !runtime.followups.is_empty()
    }

    /// A dialog can close by itself, long after the Enter that asked for what
    /// it did or with none pressed. An impatient Enter or Escape was for the
    /// dialog, and presses nothing the keyboard went back to.
    #[test]
    fn a_dialog_that_closed_by_itself_leaves_no_key_an_answer() {
        for (name, prepare) in PRESSABLE {
            for enter_before in [false, true] {
                let case = format!("{name}, after an Enter {enter_before}");
                let mut chat = Chat::asked(&[]);
                let control = prepare(&mut chat);
                drop(chat.app.workspace.resize_viewport(1600.0));
                let card = chat.card;
                let mut window = Keyboard::new(&mut chat.app);
                window.focus(&control);
                // Pressed in the dialog, neither reaches the chat.
                if enter_before {
                    drop(window.deliver(Named::Enter));
                    crate::interaction::age_answer_key_for_test(SECOND_PRESS);
                } else {
                    drop(window.deliver(Named::ArrowRight));
                }
                window.focus(&control);
                let returned = window.app.focus_after_dialog();
                window.run(returned);
                assert_eq!(window.focused().as_ref(), Some(&control), "{case}");
                for key in [Named::Escape, Named::Enter] {
                    window.press(key);
                    assert!(!acted(&window, card), "{case}: {key:?}");
                }

                rested(&mut window, card);
                window.press(Named::Enter);
                assert!(acted(&window, card), "{case}");
            }
        }
    }

    /// Opens the box for a new chat over `control` of `window`'s chat, and
    /// returns its chat, which has the keyboard.
    fn open_box_over(window: &mut Keyboard<'_>, control: &widget::Id) -> CardId {
        window.focus(control);
        window.press_key(
            KeyPress::character("a")
                .modified("A")
                .code(Code::KeyA)
                .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT),
        );
        let card = window.app.quick_chat.shown_card().expect("the box is open");
        assert_eq!(
            window.focused(),
            Some(card_control_id(card, "chat-composer"))
        );
        card
    }

    /// A chat that waits for an answer, in a window whose box can open.
    fn asked_behind_the_box() -> Chat {
        let mut chat = Chat::asked(&[approval("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        chat.app.settings.chat_enter_sends = true;
        new_chat_scope_tests::add_project(&mut chat.app, "acme-api", "/workspace/acme-api");
        drop(chat.app.workspace.resize_viewport(1600.0));
        chat
    }

    /// Escape in the box closes it and gives the keyboard to the chat behind
    /// it. Pressed again at once, it refuses nothing there.
    #[test]
    fn an_escape_that_left_one_chat_for_another_refuses_nothing_there() {
        let mut chat = asked_behind_the_box();
        let (card, allow) = (chat.card, chat.answer("one", "allow"));
        let mut window = Keyboard::new(&mut chat.app);
        open_box_over(&mut window, &allow);
        window.press(Named::Escape);
        assert!(!window.app.quick_chat.is_shown());
        assert_eq!(window.focused().as_ref(), Some(&allow));

        window.press(Named::Escape);
        assert!(!acted(&window, card));
        assert_eq!(window.focused().as_ref(), Some(&allow));

        rested(&mut window, card);
        window.press(Named::Escape);
        assert_eq!(answer_sent(&window, card).as_deref(), Some(chat::DENY));
    }

    /// Escape closes the suggestions in the box, and `leave` then closes the
    /// box, given its chat. The next Escape is one of its own, and refuses in
    /// the chat behind.
    fn escape_refuses_after(leave: impl FnOnce(&mut Keyboard<'_>, CardId)) {
        let mut chat = asked_behind_the_box();
        let (card, allow) = (chat.card, chat.answer("one", "allow"));
        let mut window = Keyboard::new(&mut chat.app);
        let boxed = open_box_over(&mut window, &allow);
        let target = chat_runtime(window.app, boxed).target;
        let slash = text_editor::Edit::Paste(Arc::new("/".into()));
        window.update(Message::ChatUi(Action::Composer(
            target,
            text_editor::Action::Edit(slash),
        )));
        assert!(chat_runtime(window.app, boxed).completion().is_some());
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, boxed).completion().is_none());
        assert_eq!(window.app.quick_chat.shown_card(), Some(boxed));

        leave(&mut window, boxed);
        assert!(!window.app.quick_chat.is_shown());
        assert_eq!(window.focused().as_ref(), Some(&allow));
        assert_eq!(answer_sent(&window, card), None);

        window.press(Named::Escape);
        assert_eq!(answer_sent(&window, card).as_deref(), Some(chat::DENY));
    }

    #[test]
    fn an_escape_refuses_in_a_chat_a_click_led_to() {
        // The box is in the middle of the window.
        escape_refuses_after(|window, _| window.click_at(iced::Point::new(4.0, 4.0)));
    }

    #[test]
    fn an_escape_refuses_in_a_chat_an_enter_led_to() {
        escape_refuses_after(|window, boxed| {
            chat_runtime_mut(window.app, boxed)
                .replace_draft(text_editor::Content::with_text("hello"));
            window.press(Named::Enter);
        });
    }

    /// The window may hang between a key and what it does. Pressed again
    /// meanwhile, it still answers nothing.
    #[test]
    fn a_key_whose_effect_came_late_answers_nothing_pressed_again() {
        for key in [Named::Enter, Named::Escape] {
            let mut chat = Chat::asked(&[approval("one")]);
            chat.runtime_mut().request_cards.read_to_end_for_test();
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, allow) = (chat.card, chat.answer("one", "allow"));
            let mut window = Keyboard::new(&mut chat.app);
            open_palette_over(&mut window, &allow);
            let asked = asked_in_overlay(&window, key);
            crate::interaction::age_answer_key_for_test(SECOND_PRESS);
            for message in asked {
                window.update(message);
            }
            assert!(!window.app.window_overlay_open(), "{key:?}");
            assert_eq!(window.focused().as_ref(), Some(&allow), "{key:?}");
            window.press(key);
            assert_eq!(answer_sent(&window, card), None, "{key:?}");

            rested(&mut window, card);
            window.press(Named::Enter);
            assert_eq!(answer_sent(&window, card).as_deref(), Some("allow"));
        }
    }

    /// The same for the Escape that closes the suggestions, which leaves the
    /// keyboard in the message box.
    #[test]
    fn an_escape_whose_effect_came_late_stops_nothing_pressed_again() {
        let mut chat = Chat::asked(&[]);
        chat.types("/");
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, composer) = (chat.card, chat.composer());
        let mut window = Keyboard::new(&mut chat.app);
        window.focus(&composer);
        let (messages, heard) = window.deliver(Named::Escape);
        crate::interaction::age_answer_key_for_test(SECOND_PRESS);
        for message in messages.into_iter().chain([heard]) {
            window.update(message);
        }
        assert!(chat_runtime(window.app, card).completion().is_none());
        let again = asks_for(&mut window, Named::Escape);
        assert!(!again.contains(&"Interrupt"), "{again:?}");

        rested(&mut window, card);
        let later = asks_for(&mut window, Named::Escape);
        assert!(later.contains(&"Interrupt"), "{later:?}");
    }

    /// Keys pressed close together are all heard before the first is
    /// answered. One that follows doesn't make a second Enter count.
    #[test]
    fn a_key_right_behind_a_second_enter_does_not_make_it_count() {
        for (name, prepare) in PRESSABLE {
            let mut chat = Chat::asked(&[]);
            let control = prepare(&mut chat);
            drop(chat.app.workspace.resize_viewport(1600.0));
            let card = chat.card;
            let mut window = Keyboard::new(&mut chat.app);
            close_palette_over(&mut window, &control, Named::Enter);
            let both = [Named::Enter, Named::ArrowRight];
            let both = both.map(|key| KeyPress::named(key).event());
            let (messages, heard) = window.deliver_together(both.into());
            for message in messages.into_iter().chain(heard) {
                window.update(message);
            }
            assert!(!acted(&window, card), "{name}");
        }
    }

    /// An Escape held down since it closed the suggestions stops nothing,
    /// however long it is held. Nor does one that was ignored for being
    /// pressed twice.
    #[test]
    fn an_escape_held_since_it_closed_something_stops_nothing() {
        for twice in [false, true] {
            let mut chat = Chat::asked(&[]);
            chat.types("/");
            drop(chat.app.workspace.resize_viewport(1600.0));
            let (card, composer) = (chat.card, chat.composer());
            let mut window = Keyboard::new(&mut chat.app);
            window.focus(&composer);
            window.press(Named::Escape);
            assert!(chat_runtime(window.app, card).completion().is_none());
            if twice {
                window.press(Named::Escape);
            }

            rested(&mut window, card);
            let stops = |messages: &[Message]| {
                messages
                    .iter()
                    .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(_))))
            };
            let (held, _) = window.deliver_event(escape(true));
            assert!(!stops(&held), "twice {twice}: {held:?}");
            let (pressed, _) = window.deliver_event(escape(false));
            assert!(stops(&pressed), "twice {twice}: {pressed:?}");
        }
    }

    /// A request with a wider yes behind its narrowest.
    fn widened(id: &str) -> chat::Request {
        let mut request = approval(id);
        request.actions.push(chat::Choice {
            id: chat::ALLOW_TOOL_IN_CHAT.into(),
            label: "Allow in this chat".into(),
            description: "Allows make in this chat.".into(),
        });
        request
    }

    fn others(chat: &Chat) -> widget::Id {
        view::others_id(chat.target, chat.serial("one"), Answered::Allowed)
    }

    fn open(chat: &Chat) -> bool {
        chat.runtime().request_cards.open_choices().is_some()
    }

    /// Enter on the chevron goes to the first wider answer, and pressed twice
    /// it doesn't give it.
    #[test]
    fn enter_twice_on_the_chevron_grants_nothing() {
        let mut chat = Chat::asked(&[widened("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let chevron = others(&chat);
        let wider = chat.answer("one", chat::ALLOW_TOOL_IN_CHAT);
        let (asked, focused) = chat.plays(
            focus(chevron),
            [
                drawn(),
                keys([enter(false)]),
                drawn(),
                keys([enter(false)]),
                drawn(),
            ],
        );
        assert_eq!(asked, ["RequestChoices", "RequestKeyIgnored"]);
        assert_eq!(focused, Some(Some(wider)));
        assert!(open(&chat));
        assert!(chat.sent().is_none());

        // On its own, the same key gives it.
        chat.rests_no_more();
        let (asked, _) = chat.plays(Task::none(), [keys([enter(false)])]);
        assert_eq!(asked, ["Answer"]);
    }

    /// The pointer opens the list without putting the keyboard on an answer.
    #[test]
    fn a_click_on_the_chevron_chooses_no_answer() {
        let mut chat = Chat::asked(&[widened("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        drop(chat.app.workspace.resize_viewport(1600.0));
        let (card, chevron) = (chat.card, others(&chat));
        let wider = chat.answer("one", chat::ALLOW_TOOL_IN_CHAT);
        let mut window = Keyboard::new(&mut chat.app);
        window.click(&chevron);
        assert_ne!(window.focused(), Some(wider));
        assert!(chat_runtime(window.app, card).shows_other_answers());
    }

    /// Escape puts the wider answers away and refuses nothing, from the card
    /// and from the message box, which keeps the keyboard.
    #[test]
    fn escape_puts_the_wider_answers_away_before_it_refuses() {
        let mut chat = Chat::asked(&[widened("one")]);
        chat.runtime_mut().request_cards.read_to_end_for_test();
        let (chevron, composer) = (others(&chat), chat.composer());
        chat.plays(
            focus(chevron.clone()),
            [drawn(), keys([enter(false)]), drawn()],
        );
        assert!(open(&chat));
        let (_, focused) = chat.plays(Task::none(), [keys([escape(false)]), drawn()]);
        assert!(!open(&chat));
        assert_eq!(focused, Some(Some(chevron)));
        assert!(chat.sent().is_none());

        let shown = OpenChoices {
            serial: chat.serial("one"),
            answered: Answered::Allowed,
        };
        chat.rests_no_more();
        chat.runtime_mut().request_cards.show_choices(Some(shown));
        let (asked, focused) = chat.plays(
            focus(composer.clone()),
            [drawn(), keys([escape(false)]), drawn()],
        );
        assert_eq!(asked, ["RequestChoices"]);
        assert_eq!(focused, Some(Some(composer)));
        assert!(!open(&chat));
        assert!(chat.sent().is_none());
    }

    /// The wider answers belong to one request: they go as it changes or is
    /// gone, and another's stay away.
    #[test]
    fn the_wider_answers_go_with_their_request() {
        let mut chat = Chat::asked(&[widened("one")]);
        let show = |chat: &mut Chat| {
            let shown = OpenChoices {
                serial: chat.serial("one"),
                answered: Answered::Allowed,
            };
            chat.does(Action::RequestChoices(chat.target, Some(shown)));
            assert!(open(chat));
        };
        show(&mut chat);
        let mut changed = widened("one");
        changed.subject.as_mut().unwrap().literal = "make clean".into();
        chat.asks(&[changed]);
        assert!(!open(&chat));
        chat.rests_no_more();
        show(&mut chat);
        chat.asks(&[widened("two")]);
        assert!(!open(&chat));
    }
}
