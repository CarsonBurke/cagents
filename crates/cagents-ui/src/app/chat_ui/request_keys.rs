//! Answering a request from the keyboard.
//!
//! No key reaches a request from the composer: an Enter meant for a message
//! must never allow anything. The reader moves the keyboard to the card
//! first, onto a real button: the highlighted answer, or the one that refuses
//! while none is highlighted. From there Enter presses the button they see
//! focused, and Escape refuses.
//!
//! A key pressed twice does nothing the second time. Its first press may have
//! moved the keyboard, so the second lands somewhere it wasn't meant for.

use super::request_card::{Card, refusal};
use super::*;

/// How long after a key did something on a card a second press of it is taken
/// for the same one. As long as a card stands before its answers take a
/// press, which is the same mistake the other way round.
#[cfg(not(test))]
pub(super) const SECOND_PRESS: Duration = Duration::from_millis(500);
#[cfg(test)]
pub(super) const SECOND_PRESS: Duration = Duration::from_secs(60);

/// What on a card's answers has the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardFocus {
    /// The answer with this ID.
    Answer(String),
    /// A control that isn't an answer, such as the one that opens a note.
    Control,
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
            .filter(|card| !self.commands.answering(&card.request.id))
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
            self.rest_composer_keys();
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

    /// Has the composer ignore Enter and Escape for as long as a second press
    /// may take, after a key that brought the keyboard to it. After a press of
    /// the mouse the next key is one of its own. What is typed there still
    /// arrives.
    pub(in crate::app) fn rest_composer_keys(&self) {
        if !crate::interaction::pointer_pressed_last() {
            self.composer_rests.set(Some(Instant::now() + SECOND_PRESS));
        }
    }

    /// Whether they are ignored still. That ends with a message rather than
    /// at a time: keys pressed while the window hangs are heard before it.
    pub(super) fn composer_keys_rest(&self) -> bool {
        self.composer_rests.get().is_some()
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
            && self.selected_subagent.is_none()
            && !self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session)
            && self.waiting_for_keys().is_none()
    }

    /// Notes that the composer takes every key again, once it is time.
    pub(super) fn composer_rested(&self) {
        let now = Instant::now();
        for rests in [&self.composer_rests, &self.queue_key_rests] {
            if rests.get().is_some_and(|until| until <= now) {
                rests.set(None);
            }
        }
    }

    /// Says when the composer takes every key again.
    pub(super) fn composer_rest_subscriptions(
        &self,
    ) -> impl Iterator<Item = Subscription<Message>> + use<> {
        let target = self.target;
        [self.composer_rests.get(), self.queue_key_rests.get()]
            .into_iter()
            .flatten()
            .map(move |until| request_card::settles(target, until))
    }

    /// Has a second press of the key that just closed something do nothing,
    /// on the cards or in the composer.
    pub(super) fn rest_all_keys(&mut self) {
        self.request_cards.settle(SECOND_PRESS);
        self.rest_composer_keys();
    }
}

impl Cagents {
    /// Moves the keyboard from the composer to the first request that waits.
    pub(super) fn focus_request(&self, target: Target) -> Task<Message> {
        let Some((_, control)) = self
            .chat_runtime(target)
            .and_then(Runtime::waiting_for_keys)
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
    pub(super) fn key_goes_to_composer(&self, card: CardId) -> Task<Message> {
        if crate::interaction::pointer_pressed_last() || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        self.rest_composer_of(card);
        iced::widget::operation::focus(self.card_keyboard_focus(card)).map(cosmic::Action::App)
    }

    /// Closes the box of a refusal's note. What was written stays for when it
    /// is opened again, and isn't sent until then.
    pub(super) fn close_denial_note(&mut self, target: Target, request: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.denial_notes.remove(request);
        runtime.rest_all_keys();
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
        // A dialog and a picker close themselves with the key.
        if blocked || runtime.open_picker_opener().is_some() {
            return Task::none();
        }
        if runtime.has_open_menu() {
            runtime.rest_all_keys();
            return self.handle_chat_ui(Action::ComposerActions(target, false));
        }
        if runtime.image_viewer.is_some() {
            runtime.rest_all_keys();
            return self.handle_chat_ui(Action::CloseImage(images::ViewerHost::Pane(target)));
        }
        let Some(card) = runtime.request_cards.made(serial) else {
            return Task::none();
        };
        if card.request.kind == chat::RequestKind::Question {
            runtime.rest_all_keys();
            return iced::widget::operation::focus(self.card_keyboard_focus(target.card))
                .map(cosmic::Action::App);
        }
        if runtime.commands.answering(&card.request.id) {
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
    use super::super::tests::{chat_runtime, live_app_for};
    use super::*;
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
            _state: &mut dyn operation::Focusable,
        ) {
            match id {
                // A plan's text is one selection.
                None if !self.found => self.text.push(bounds),
                Some(id) if *id == self.control => self.found = true,
                _ => {}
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
        fn asked(requests: &[chat::Request]) -> Self {
            let (app, card, target) = live_app_for(Provider::Claude, Some("request-keys"));
            let mut chat = Self {
                app,
                card,
                target,
                cache: Cache::new(),
            };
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

        /// What `event` asks for once `focus` has moved the keyboard.
        fn presses(&self, focus: Task<Message>, event: keyboard::Event) -> Vec<Action> {
            let mut renderer = crate::app::tests::headless_renderer();
            let mut ui = UserInterface::build(
                self.app.card_view(self.card, true, false),
                WINDOW,
                Cache::new(),
                &mut renderer,
            );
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
                let mut ui = UserInterface::build(
                    self.app.card_view(self.card, true, false),
                    WINDOW,
                    std::mem::take(&mut self.cache),
                    &mut renderer,
                );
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
        let mut plan = approval("plan");
        plan.kind = chat::RequestKind::Plan;
        plan.description =
            "Follow [the notes](https://notes.example), then [the board](https://board.example)."
                .into();
        plan.fields.clear();
        let mut chat = Chat::asked(&[plan]);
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
        let presses: [fn(Target) -> Action; 2] = [Action::SendQueuedNow, |target| {
            Action::RemoveQueued(target, QueueEntry::Provider("gone".into()))
        }];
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
        // Opening its pane, by no press of the pointer, rested the send key.
        chat.runtime().queue_key_rests.set(None);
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
        assert_eq!(asked, ["Submit"]);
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

    /// The Enter that chose this chat in the palette, pressed twice.
    #[test]
    fn a_key_that_brings_the_keyboard_to_the_chat_leaves_its_queue_alone() {
        let mut chat = queued();
        assert_eq!(enter_asks(&chat), ["SendQueueByKey"]);
        drop(chat.app.focus_pane_keyboard(chat.card));
        assert!(!enter_asks(&chat).contains(&"SendQueueByKey"));
        assert!(!chat.runtime().composer_keys_rest(), "a draft still goes");
        chat.runtime().queue_key_rests.set(Some(Instant::now()));
        chat.does(Action::RequestsSettled(chat.target));
        assert_eq!(enter_asks(&chat), ["SendQueueByKey"]);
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

        // An approval that waits is what the reader may be answering.
        let mut chat = queued();
        chat.asks(&[approval("one")]);
        assert!(chat.runtime().can_send_now());
        assert!(!enter_asks(&chat).contains(&"SendQueueByKey"));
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
        // Opening its pane, by no press of the pointer, rested the send key.
        runtime.queue_key_rests.set(None);
        assert_eq!(runtime.composer_rest_subscriptions().count(), 0);
        runtime.rest_composer_keys();
        runtime.composer_rested();
        assert!(runtime.composer_keys_rest(), "for an earlier press");
        assert_eq!(runtime.composer_rest_subscriptions().count(), 1);

        runtime.composer_rests.set(Some(Instant::now()));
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
        for request in [approval("ask"), plan, change] {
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
        chat.does(Action::LinkCardClosed(chat.target));
        assert!(chat.runtime().composer_keys_rest());
        chat.plays(focus(deny.clone()), [keys([escape(false)])]);
        assert!(chat.sent().is_none());

        chat.runtime_mut().request_cards.settle(Duration::ZERO);
        chat.plays(focus(deny), [keys([escape(false)])]);
        assert!(chat.sent().is_some());
    }

    #[test]
    fn escape_never_refuses_over_a_note() {
        let mut chat = Chat::asked(&[approval("one")]);
        let field = view::denial_note_id(chat.target, "one");
        let open = Action::DenialNote(chat.target, "one".into(), true);
        let twice = || [keys([escape(false)]), keys([escape(false)])];

        // Pressed twice in an empty note.
        chat.does(open.clone());
        let (asked, _) = chat.plays(focus(field), twice());
        assert_eq!(asked, ["CloseDenialNote", "RefuseRequest"]);
        assert!(chat.runtime().commands.is_idle());

        // From an answer, with a note half written: it is put away, and
        // refusing would then leave it out.
        chat.runtime_mut().request_cards.settle(Duration::ZERO);
        chat.does(open);
        chat.does(Action::Field(
            chat.target,
            "one".into(),
            chat::DENIAL_NOTE.into(),
            "Use the".into(),
        ));
        let deny = chat.answer("one", chat::DENY);
        chat.plays(focus(deny), twice());
        assert!(chat.runtime().denial_notes.is_empty());
        chat.runtime_mut().request_cards.settle(Duration::ZERO);
        chat.plays(Task::none(), twice());
        assert!(chat.runtime().commands.is_idle());

        // Without a note it refuses again.
        chat.does(Action::DenialNote(chat.target, "one".into(), false));
        chat.runtime_mut().request_cards.settle(Duration::ZERO);
        let deny = chat.answer("one", chat::DENY);
        chat.plays(focus(deny), [keys([escape(false)])]);
        assert!(chat.sent().is_some());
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
            chat.plays(focus(deny), [keys([escape(false)])]);
            assert!(chat.runtime().commands.is_idle());

            open(chat.runtime_mut());
            chat.does(Action::RefuseRequest(chat.target, chat.serial("one")));
            assert!(chat.runtime().commands.is_idle());
        }
    }
}
