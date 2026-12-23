//! Answering a request from the keyboard.
//!
//! No key reaches a request from the composer: an Enter meant for a message
//! must never allow anything. The reader moves the keyboard to the card
//! first, onto a real button: the highlighted answer, or the one that refuses
//! while none is highlighted. From there Enter presses the button they see
//! focused, and Escape refuses.

use super::request_card::{Card, refusal};
use super::*;

impl Runtime {
    /// The first waiting request that keys can answer, and the answer the
    /// keyboard moves to. A question is a form, with fields of its own.
    pub(super) fn request_for_keys(&self) -> Option<(&Card, &chat::Choice)> {
        self.request_cards
            .in_order()
            .filter(|card| {
                card.request.kind != chat::RequestKind::Question
                    && !self.commands.answering(&card.request.id)
            })
            .find_map(|card| {
                let request = &*card.request;
                let answer = view::highlighted_answer(
                    request,
                    Some(card),
                    &self.answers,
                    self.denial_notes.contains(&request.id),
                    self.revises(card),
                )
                .or_else(|| refusal(request))?;
                Some((card, answer))
            })
    }

    /// Whether an answer on the card `serial` has the keyboard.
    pub(super) fn request_has_keyboard(&self, serial: u64) -> bool {
        self.keyboard_card == Some(serial)
    }

    pub(super) fn note_request_keyboard(&mut self, serial: u64, held: bool) {
        if held {
            self.keyboard_card = Some(serial);
        } else if self.request_has_keyboard(serial) {
            self.keyboard_card = None;
        }
    }
}

impl Cagents {
    /// Moves the keyboard from the composer to the first request that waits.
    pub(super) fn focus_request(&self, target: Target) -> Task<Message> {
        let Some((card, answer)) = self
            .chat_runtime(target)
            .and_then(Runtime::request_for_keys)
        else {
            return Task::none();
        };
        workspace_widget::focus_or(
            view::card_answer_id(target, card.serial, &answer.id),
            card_control_id(target.card, "chat-composer"),
        )
        .map(cosmic::Action::App)
        .chain(crate::interaction::reveal_focused())
    }

    /// Closes the box of a refusal's note. What was written stays for when it
    /// is opened again, and isn't sent until then.
    pub(super) fn close_denial_note(&mut self, target: Target, request: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.denial_notes.remove(request);
        let composer = card_control_id(target.card, "chat-composer");
        let opener = runtime.request_cards.get(request).map_or_else(
            || composer.clone(),
            |card| view::note_opener_id(target, card.serial),
        );
        workspace_widget::focus_or(opener, composer).map(cosmic::Action::App)
    }

    /// Gives the answer that refuses the request on the card `serial`, if
    /// that card is still there.
    pub(super) fn refuse_request(&mut self, target: Target, serial: u64) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        // The Escape that closes a picker over the card isn't for the card.
        if runtime.open_picker_opener().is_some() {
            return Task::none();
        }
        let Some(card) = runtime.request_cards.made(serial) else {
            return Task::none();
        };
        if runtime.commands.answering(&card.request.id) {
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
            session,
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
        let sent = self.enqueue_chat_command(
            target,
            Command::Answer {
                request_id: request.id.clone(),
                action,
                answers,
            },
            Carrying::Nothing,
            None,
            LatestReader::Follow,
        )?;
        self.decision_inbox.note_answer_sent(session, &request.id);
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
    use iced::advanced::widget::operation;
    use iced::futures::{StreamExt, executor::block_on};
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
    }

    impl Chat {
        fn asked(requests: &[chat::Request]) -> Self {
            let (app, card, target) = live_app_for(Provider::Claude, Some("request-keys"));
            let mut chat = Self { app, card, target };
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
                iced::Size::new(720.0, 800.0),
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
                    // Where the keyboard is, which is said beside any key.
                    Message::ChatUi(Action::RequestKeyboard(..) | Action::RequestEndSeen(..)) => {
                        None
                    }
                    Message::ChatUi(action) => Some(action),
                    _ => None,
                })
                .collect()
        }

        fn presses_on(&self, control: widget::Id, event: keyboard::Event) -> Vec<Action> {
            self.presses(
                iced::widget::operation::focus(control).map(cosmic::Action::App),
                event,
            )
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
        assert!(chat.runtime().request_for_keys().is_none());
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
                    matches!(pressed.as_slice(), [Action::RequestKeyHeld]),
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
        assert!(chat.runtime().request_for_keys().is_none());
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
}
