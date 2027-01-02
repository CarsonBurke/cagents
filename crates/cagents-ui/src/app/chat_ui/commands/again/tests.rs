use super::super::super::reattach::tests::{
    attempt, end_the_silence, make_attempt, nobody_is_there, test_app,
};
use super::super::super::tests::{
    KNOWN_THREAD, answer_start, chat_runtime, chat_runtime_mut, fixture_handle_continuing,
    provider_message, republish, settle, starting_chat_in, submit, visible_text, write,
};
use super::super::super::unsent_answers::tests::submit_answer;
use super::*;
use crate::model::DaemonTurn;
use chat::NativeContinuity;

const RETAINED: NativeContinuity = NativeContinuity::RetainedClaudeActor {
    protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
};

/// The two ways a command can be caught.
const CAUGHT: [Fate; 2] = [Fate::NotTaken, Fate::Unknown];

fn user_text(id: &str, text: &str) -> Arc<chat::Item> {
    Arc::new(chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    })
}

/// A Claude chat on screen, and the service that hosts it.
struct Chat {
    app: Cagents,
    card: CardId,
    turn: DaemonTurn,
    continuity: NativeContinuity,
}

impl Chat {
    /// Connected and idle, its provider in a process of its own.
    fn open() -> Self {
        Self::with(RETAINED)
    }

    fn with(continuity: NativeContinuity) -> Self {
        let mut chat = Self::starting(continuity);
        settle(&mut chat.app, chat.card, Ok(()));
        chat.publish(|_| {});
        assert!(chat.runtime().commands.is_idle());
        chat
    }

    /// As it has just started, with its first message on its way.
    fn starting(continuity: NativeContinuity) -> Self {
        let mut app = test_app();
        let (card, _) = starting_chat_in(&mut app, Provider::Claude, Path::new("/workspace"));
        let _ = app.workspace.resize_viewport(1200.0);
        let mut chat = Self {
            app,
            card,
            turn: DaemonTurn::FIRST,
            continuity,
        };
        chat.connects(|_| {});
        assert!(chat.runtime().queued.is_some());
        chat
    }

    fn runtime(&self) -> &Runtime {
        chat_runtime(&self.app, self.card)
    }

    fn target(&self) -> Target {
        self.runtime().target
    }

    fn update(&mut self, action: Action) {
        drop(self.app.update(Message::ChatUi(action)));
    }

    /// Answers the start that is out, with a chat that shows what it did but
    /// for `change`.
    fn connects(&mut self, change: impl FnOnce(&mut Snapshot)) {
        let target = attempt(&self.app, self.card).expect("a start is out");
        let mut handle = fixture_handle_continuing(
            &self.app,
            self.card,
            Some(KNOWN_THREAD),
            Some(self.continuity.clone()),
        );
        Arc::get_mut(&mut handle)
            .unwrap()
            .set_turn_for_test(self.turn);
        let shown = self.runtime().snapshot.clone();
        republish(&handle, |snapshot| {
            *snapshot = Snapshot {
                session_id: snapshot.session_id.clone(),
                generation: shown.generation + 1,
                ready: true,
                ..(*shown).clone()
            };
            change(snapshot);
        });
        answer_start(&mut self.app, target, Ok(handle));
        self.draws();
    }

    fn draws(&mut self) {
        preparation::drain_fixture(chat_runtime_mut(&mut self.app, self.card));
    }

    /// The provider's next report.
    fn publish(&mut self, change: impl FnOnce(&mut Snapshot)) {
        let target = self.target();
        chat_runtime_mut(&mut self.app, self.card).show(true);
        republish(self.runtime().handle().unwrap(), change);
        self.update(Action::Wake(target, Wake::Changed));
        self.draws();
    }

    /// The agent starts on its next turn.
    fn begins_a_turn(&mut self) {
        self.publish(|snapshot| {
            snapshot.turn_generation += 1;
            snapshot.busy = true;
        });
    }

    fn say(&mut self, text: &str) {
        write(&mut self.app, self.card, text);
        submit(&mut self.app, self.card);
    }

    fn give(&mut self, command: Command) {
        let target = self.target();
        drop(self.app.chat_send(target, command, false));
        assert!(!self.runtime().commands.is_idle());
    }

    /// What is on its way to the provider, a message with its key.
    fn going(&self) -> Vec<(Command, Option<chat::DeliveryKey>)> {
        self.runtime()
            .commands
            .sent()
            .filter(|pending| !pending.is_put_off())
            .map(|pending| (pending.went.clone().unwrap(), pending.delivery()))
            .collect()
    }

    fn goes(&self, command: &Command) -> bool {
        matches!(&self.going()[..], [(going, _)] if going == command)
    }

    /// The service leaves, and `fate` is what is known of all it was sent.
    /// The window hears of the connection's end `before` it hears of that, or
    /// after.
    fn service_goes(&mut self, fate: Fate, before: bool) {
        let target = self.target();
        self.runtime().handle().unwrap().disconnect_for_test();
        if before {
            self.connection_ends();
        }
        for (id, command) in self
            .runtime()
            .commands
            .sent()
            .map(|pending| (pending.id, pending.went.clone().unwrap()))
            .collect::<Vec<_>>()
        {
            let failure = match (fate, command) {
                (Fate::Unknown, Command::Prompt { .. }) => {
                    chat::failure::delivery::LOST_DELIVERY_OUTCOME
                }
                _ => "fixture: failed to fill whole buffer",
            };
            self.update(Action::CommandFinished(
                target,
                id,
                Err(CommandFailure {
                    failure: failure.into(),
                    fate,
                }),
            ));
        }
        if !before {
            self.connection_ends();
        }
        assert!(self.runtime().reconnects_quietly());
        assert!(self.going().is_empty());
    }

    fn connection_ends(&mut self) {
        let target = self.target();
        let lost = Wake::Disconnected("fixture: failed to fill whole buffer".into());
        self.update(Action::Wake(target, lost));
    }

    /// The next service has the chat, which shows what it did but for
    /// `change`.
    fn is_back(&mut self, change: impl FnOnce(&mut Snapshot)) {
        self.turn = self.turn.next();
        make_attempt(&mut self.app, self.card);
        self.connects(change);
    }

    /// Nothing tells the reader that anything happened.
    fn says_nothing(&self) {
        let runtime = self.runtime();
        assert_eq!(runtime.composer_note(), None);
        assert!(runtime.failures.is_empty());
        assert_eq!(runtime.composer.text().trim(), "");
        assert!(runtime.commands.unconfirmed().is_empty());
        if !runtime.disconnected {
            assert_eq!(runtime.error, None);
        }
    }
}

/// A message caught between two services goes again once, under the key by
/// which a service knows one that was delivered, and its row stays as it was.
#[test]
fn a_message_goes_again_once_under_its_key() {
    for (fate, before) in CAUGHT
        .into_iter()
        .flat_map(|fate| [(fate, true), (fate, false)])
    {
        let mut chat = Chat::open();
        chat.say("Run the tests");
        chat.draws();
        let sent = chat.going();
        let shown = visible_text(&chat.app, chat.card);
        assert!(sent.len() == 1 && shown.iter().any(|line| line == "Run the tests"));

        chat.service_goes(fate, before);
        assert!(
            visible_text(&chat.app, chat.card)
                .iter()
                .any(|line| line == "Run the tests"),
            "{fate:?} {before}"
        );
        chat.says_nothing();
        // The window can go too before the chat is back.
        let saved = chat.app.persistent_workspace();
        let [saved] = &saved.chat_unconfirmed[&chat.card][..] else {
            panic!("{fate:?}: {:?}", saved.chat_unconfirmed);
        };
        assert_eq!(
            (&*saved.text, Some(saved.sending.key)),
            ("Run the tests", sent[0].1)
        );

        chat.is_back(|_| {});
        assert_eq!(chat.going(), sent, "{fate:?} {before}");
        assert_eq!(
            visible_text(&chat.app, chat.card),
            shown,
            "{fate:?} {before}"
        );
        chat.says_nothing();
        settle(&mut chat.app, chat.card, Ok(()));
        assert!(chat.going().is_empty(), "{fate:?} {before}");
        chat.says_nothing();
    }
}

/// A message the conversation shows once it is back had arrived. One that a
/// service said it hadn't taken is another that reads the same.
#[test]
fn a_message_the_chat_already_has_does_not_go_again() {
    for fate in CAUGHT {
        let mut chat = Chat::open();
        chat.say("Run the tests");
        chat.service_goes(fate, false);
        chat.is_back(|snapshot| {
            snapshot.turn_generation += 1;
            snapshot.busy = true;
            snapshot.items.push(user_text("u-1", "Run the tests"));
        });
        assert_eq!(chat.going().is_empty(), fate == Fate::Unknown);
        // The conversation's own row stands for it, or it has one beside that.
        assert_eq!(
            chat.runtime().commands.outgoing().count(),
            usize::from(fate == Fate::NotTaken)
        );
        chat.says_nothing();
    }
}

/// What was caught goes ahead of what is given before the chat takes anything,
/// and one at a time.
#[test]
fn what_was_caught_goes_first() {
    let mut chat = Chat::open();
    let model = Command::SetModel {
        model: "opus".into(),
        reasoning: None,
    };
    let compact = Command::Compact;
    chat.give(model.clone());
    chat.give(compact.clone());
    chat.service_goes(Fate::Unknown, true);

    // Its provider has yet to say that it takes anything.
    chat.is_back(|snapshot| snapshot.ready = false);
    let later = Command::SetPermissionMode {
        mode: "plan".into(),
    };
    chat.give(later.clone());
    assert!(chat.going().is_empty());
    chat.publish(|snapshot| snapshot.ready = true);
    assert!(chat.goes(&model));
    settle(&mut chat.app, chat.card, Ok(()));
    assert!(chat.goes(&compact));
    settle(&mut chat.app, chat.card, Ok(()));
    assert!(chat.goes(&later));
    chat.says_nothing();
}

/// An answer goes again while the very question it was given to waits. One to
/// a question that is gone has arrived, or answers nothing.
#[test]
fn an_answer_goes_again_while_its_question_waits() {
    let question = |title: &str| chat::Request {
        kind: Default::default(),
        id: "1".into(),
        title: title.into(),
        description: String::new(),
        fields: Vec::new(),
        actions: vec![chat::Choice {
            id: "submit".into(),
            label: "Submit".into(),
            description: String::new(),
        }],
        subject: None,
    };
    for fate in CAUGHT {
        for (asked, goes) in [
            (Some("Delete it?"), true),
            (Some("Another question"), false),
            (None, false),
        ] {
            let mut chat = Chat::open();
            chat.publish(|snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
                snapshot.requests = vec![question("Delete it?")];
            });
            submit_answer(&mut chat.app, chat.card);
            let answer = chat.going();
            chat.service_goes(fate, true);
            assert!(chat.runtime().commands.answering("1"));
            chat.says_nothing();

            chat.is_back(|snapshot| {
                snapshot.requests = asked.map(question).into_iter().collect();
            });
            let expected = if goes { answer } else { Vec::new() };
            assert_eq!(chat.going(), expected, "{fate:?} {asked:?}");
            assert_eq!(chat.runtime().commands.answering("1"), goes);
            chat.says_nothing();
        }
    }
}

/// Stop goes again for the turn it was pressed for, and names what the chat
/// shows now. It never stops a later one.
#[test]
fn stop_goes_again_only_for_its_turn() {
    for fate in CAUGHT {
        for (busy, begun, goes) in [
            (true, 0, true),
            (false, 0, false),
            (true, 1, false),
            (false, 1, false),
        ] {
            let mut chat = Chat::open();
            chat.begins_a_turn();
            let target = chat.target();
            chat.update(Action::Interrupt(target));
            assert!(chat.goes(&Command::Interrupt));
            chat.service_goes(fate, true);
            assert!(chat.runtime().commands.stopping(), "it still says so");
            chat.says_nothing();

            chat.is_back(|snapshot| {
                snapshot.busy = busy;
                snapshot.turn_generation += begun;
            });
            let case = format!("{fate:?} {busy} {begun}");
            assert_eq!(chat.goes(&Command::Interrupt), goes, "{case}");
            assert_eq!(chat.runtime().commands.stopping(), goes, "{case}");
            let shown = chat.runtime().snapshot.generation;
            let saw = chat.runtime().commands.sent().find_map(|stop| stop.saw);
            assert_eq!(saw, goes.then_some(shown), "{case}");
            // The first one can have stopped it.
            if goes {
                let id = chat.runtime().commands.sent().next().unwrap().id;
                let target = chat.target();
                chat.update(Action::StopCameLate(target, id));
                assert!(!chat.runtime().commands.stopping());
            }
            chat.says_nothing();
        }
    }
}

/// A turn that ended with its provider has nothing left to stop.
#[test]
fn stop_does_not_go_to_a_provider_started_in_place_of_its_own() {
    let mut chat = Chat::with(NativeContinuity::ReconnectOnly);
    chat.begins_a_turn();
    let target = chat.target();
    chat.update(Action::Interrupt(target));
    chat.service_goes(Fate::NotTaken, true);
    chat.is_back(|_| {});
    assert!(chat.going().is_empty());
    chat.says_nothing();
}

/// Nothing tells whether these ran, and they would run twice. One that wasn't
/// taken goes again all the same.
#[test]
fn what_nobody_can_tell_of_is_said_once_and_not_repeated() {
    for command in [
        Command::Compact,
        Command::StartQueued { id: "q-1".into() },
        Command::Branch { id: None },
    ] {
        for fate in CAUGHT {
            let mut chat = Chat::open();
            chat.publish(|snapshot| {
                snapshot.queued_messages = vec![provider_message("q-1", "And the docs")];
            });
            chat.give(command.clone());
            chat.service_goes(fate, true);
            chat.says_nothing();
            chat.is_back(|_| {});
            assert_eq!(chat.goes(&command), fate == Fate::NotTaken, "{command:?}");
            if fate == Fate::NotTaken {
                chat.says_nothing();
                // A fork is waited for from when it goes again.
                let forks = matches!(command, Command::Branch { .. });
                assert_eq!(chat.runtime().copy_under_way(), forks);
                continue;
            }
            let runtime = chat.runtime();
            let said = refused::untold(&command);
            assert_eq!(runtime.composer_note(), Some(&*said));
            assert_eq!(runtime.error, None);
            assert!(runtime.commands.is_idle());
        }
    }
}

/// A chat that isn't back in time ends what waited for it as any command that
/// fails: a message nobody took is the reader's again, one that may have
/// arrived reads as not confirmed, and the rest is said.
#[test]
fn a_chat_that_stays_away_gives_up_what_waited() {
    for fate in CAUGHT {
        let mut chat = Chat::open();
        chat.say("Run the tests");
        chat.service_goes(fate, true);
        end_the_silence(&mut chat.app);
        let runtime = chat.runtime();
        assert!(runtime.commands.is_idle(), "{fate:?}");
        let (draft, unconfirmed) = match fate {
            Fate::NotTaken => ("Run the tests", 0),
            _ => ("", 1),
        };
        assert_eq!(runtime.composer.text().trim(), draft);
        assert_eq!(runtime.commands.unconfirmed().len(), unconfirmed);

        let mut chat = Chat::open();
        chat.give(Command::Compact);
        chat.service_goes(fate, true);
        end_the_silence(&mut chat.app);
        let said = match fate {
            Fate::NotTaken => refused::not_taken(&Command::Compact).unwrap(),
            _ => refused::untold(&Command::Compact),
        };
        let runtime = chat.runtime();
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.error.as_deref(), Some(&*said));
        end_the_silence(&mut chat.app);
        assert_eq!(chat.runtime().failures.len(), 1, "it is said once");
    }
}

/// An attempt that comes to nothing says nothing of one before it, which may
/// have arrived. Back in the composer, the message would go under another key.
#[test]
fn a_message_that_may_have_arrived_never_comes_back_to_be_sent_anew() {
    for (first, refused) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut chat = Chat::starting(RETAINED);
        if !first {
            settle(&mut chat.app, chat.card, Ok(()));
            chat.publish(|_| {});
            chat.say("Run the tests");
        }
        let sent = chat.going();
        chat.service_goes(Fate::Unknown, true);
        chat.is_back(|_| {});
        assert_eq!(chat.going(), sent);
        chat.says_nothing();
        if refused {
            // It was turned down before anybody looked for its key.
            let refusal = "fixture: the messages sent before can't be read";
            settle(&mut chat.app, chat.card, Err(refusal.into()));
        } else {
            chat.service_goes(Fate::NotTaken, true);
            end_the_silence(&mut chat.app);
            if first {
                nobody_is_there(&mut chat.app, chat.card);
            }
        }
        let runtime = chat.runtime();
        assert!(runtime.commands.is_idle() && runtime.queued.is_none());
        assert_eq!(runtime.composer.text().trim(), "", "{first} {refused}");
        let [unconfirmed] = runtime.commands.unconfirmed() else {
            panic!("{first} {refused}: the message isn't kept as not confirmed");
        };
        assert_eq!(Some(unconfirmed.outgoing.delivery), sent[0].1);
    }
}

/// An answer that went ahead of a message still waits behind it once both go
/// again. Lost once more, it isn't told from one that arrived.
#[test]
fn an_answer_in_line_behind_its_message_is_let_go_of_with_its_question() {
    let mut chat = Chat::open();
    let question = chat::Request {
        kind: Default::default(),
        id: "1".into(),
        title: "Delete it?".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: vec![chat::Choice {
            id: "submit".into(),
            label: "Submit".into(),
            description: String::new(),
        }],
        subject: None,
    };
    chat.say("Run the tests");
    let message = chat.going();
    chat.publish(|snapshot| {
        snapshot.turn_generation += 1;
        snapshot.busy = true;
        snapshot.requests = vec![question.clone()];
    });
    submit_answer(&mut chat.app, chat.card);
    assert_eq!(chat.going().len(), 2);
    chat.service_goes(Fate::Unknown, true);
    chat.is_back(|snapshot| snapshot.busy = false);
    assert_eq!(chat.going(), message, "one at a time");
    assert!(chat.runtime().commands.answering("1"));

    chat.service_goes(Fate::Unknown, true);
    chat.is_back(|snapshot| {
        snapshot.requests.clear();
        snapshot.items.push(user_text("u-1", "Run the tests"));
    });
    assert!(chat.runtime().commands.is_idle());
    chat.says_nothing();
}

/// What waited behind a command that was answered as the service left was
/// never sent. It is given up in time all the same.
#[test]
fn what_waits_behind_an_answered_command_is_given_up_too() {
    let mut chat = Chat::open();
    chat.give(Command::SetModel {
        model: "opus".into(),
        reasoning: None,
    });
    chat.say("Run the tests");
    chat.runtime().handle().unwrap().disconnect_for_test();
    chat.connection_ends();
    settle(&mut chat.app, chat.card, Ok(()));
    assert!(chat.going().is_empty());
    chat.says_nothing();

    end_the_silence(&mut chat.app);
    let runtime = chat.runtime();
    assert!(runtime.commands.is_idle());
    assert_eq!(runtime.composer.text().trim(), "Run the tests");
}

/// A chat still connected can turn a command away for a moment. It goes again
/// by itself, for as long as a service may take to replace.
#[test]
fn a_command_turned_away_goes_again() {
    let mut chat = Chat::open();
    chat.say("Run the tests");
    let sent = chat.going();
    let target = chat.target();
    let id = chat.runtime().commands.in_flight().unwrap().id;
    let refusal = "fixture: the chat moves to another service";
    let turned_away = CommandFailure {
        failure: refusal.into(),
        fate: Fate::NotTaken,
    };
    for _ in 0..2 {
        chat.update(Action::CommandFinished(
            target,
            id,
            Err(turned_away.clone()),
        ));
        assert!(chat.going().is_empty());
        chat.says_nothing();
        chat.update(Action::CommandsDue(target));
        assert_eq!(chat.going(), sent);
    }

    let sent = &mut chat_runtime_mut(&mut chat.app, chat.card)
        .commands
        .in_flight;
    sent.as_mut().unwrap().attempts.turned_away = Instant::now().checked_sub(UNMENTIONED);
    chat.update(Action::CommandFinished(target, id, Err(turned_away)));
    let runtime = chat.runtime();
    assert!(runtime.commands.is_idle());
    assert_eq!(runtime.composer.text().trim(), "Run the tests");
    assert_eq!(runtime.error.as_deref(), Some(refusal));
}

/// The message that started a chat is one like any other. Its draft is back
/// only if the chat isn't in time.
#[test]
fn a_first_message_goes_again_before_its_draft_is_back() {
    for comes_back in [true, false] {
        let mut chat = Chat::starting(RETAINED);
        let sent = chat.going();
        assert_eq!(sent.len(), 1);
        chat.service_goes(Fate::NotTaken, true);
        make_attempt(&mut chat.app, chat.card);
        nobody_is_there(&mut chat.app, chat.card);
        assert!(chat.runtime().queued.is_some());
        chat.says_nothing();
        if comes_back {
            chat.is_back(|_| {});
            assert_eq!(chat.going(), sent);
            settle(&mut chat.app, chat.card, Ok(()));
            assert!(chat.runtime().queued.is_none());
            chat.says_nothing();
        } else {
            // An attempt that is out decides whether there is a chat.
            make_attempt(&mut chat.app, chat.card);
            end_the_silence(&mut chat.app);
            assert!(chat.runtime().queued.is_some());
            nobody_is_there(&mut chat.app, chat.card);
            let runtime = chat.runtime();
            assert!(runtime.queued.is_none());
            assert_eq!(runtime.composer.text().trim(), "hello");
        }
    }
}

/// Another device's service is waited for, whether or not it said that it
/// gives way to the next.
#[test]
fn a_remote_chat_reconnects_quietly() {
    for leaves in [true, false] {
        let mut chat = Chat::open();
        crate::app::device_keys::place_card_on(
            &mut chat.app,
            chat.card,
            crate::app::device_keys::away(),
        );
        let handle = chat.runtime().handle().unwrap();
        if leaves {
            handle.leave_for_test();
        } else {
            handle.disconnect_for_test();
        }
        chat.connection_ends();
        assert!(chat.runtime().reconnects_quietly(), "{leaves}");
    }
}

/// A message that may have reached a provider which ended with its service
/// isn't given to the next one: the service knows its key, so it would count
/// as delivered and be lost. The reader is told that it isn't confirmed.
#[test]
fn a_message_a_lost_provider_may_have_taken_is_not_taken_for_delivered() {
    for (fate, goes) in [(Fate::NotTaken, true), (Fate::Unknown, false)] {
        let mut chat = Chat::with(NativeContinuity::ReconnectOnly);
        chat.say("Run the tests");
        chat.service_goes(fate, true);
        chat.is_back(|_| {});
        assert_eq!(!chat.going().is_empty(), goes, "{fate:?}");
        let unconfirmed = chat.runtime().commands.unconfirmed();
        assert_eq!(unconfirmed.len(), usize::from(!goes), "{fate:?}");
        if !goes {
            assert_eq!(
                unconfirmed[0].outgoing.prompt.text().trim_end(),
                "Run the tests"
            );
            assert!(unconfirmed[0].outgoing.lost);
        }
    }
}

/// What was written after a message that isn't confirmed may rest on it, so it
/// doesn't go to the next provider alone: it is the reader's again, in order,
/// ahead of what was written since. The rest still goes.
#[test]
fn messages_behind_a_lost_one_return_to_the_composer() {
    for (fate, lost) in [(Fate::Unknown, true), (Fate::NotTaken, false)] {
        let mut chat = Chat::with(NativeContinuity::ReconnectOnly);
        chat.publish(|snapshot| snapshot.capabilities.queue = true);
        chat.say("Read the plan");
        for text in ["Now carry it out", "Then run the tests"] {
            write(&mut chat.app, chat.card, text);
            chat.update(Action::Submit(chat.target(), PromptMode::Queue));
            assert_eq!(chat.runtime().composer.text().trim(), "");
        }
        let model = Command::SetModel {
            model: "opus".into(),
            reasoning: None,
        };
        chat.give(model.clone());
        chat.service_goes(fate, true);
        write(&mut chat.app, chat.card, "And commit");
        chat.is_back(|_| {});
        let runtime = chat.runtime();
        if lost {
            assert!(chat.goes(&model));
            assert_eq!(runtime.commands.unconfirmed().len(), 1);
            assert!(runtime.followups.is_empty());
            assert_eq!(
                runtime.composer.text().trim(),
                "Now carry it out\nThen run the tests\nAnd commit"
            );
            assert_eq!(runtime.composer_note(), Some(EARLIER_UNCONFIRMED));
        } else {
            assert!(
                matches!(&chat.going()[..], [(Command::Prompt { text, .. }, _)]
                if text.trim() == "Read the plan")
            );
            assert_eq!(runtime.composer.text().trim(), "And commit");
            assert_eq!(runtime.composer_note(), None);
        }
    }
}

/// A Stop pressed while the chat was away reaches the turn it was pressed
/// for, once, along with what was caught before it.
#[test]
fn a_stop_pressed_meanwhile_joins_the_one_that_was_caught() {
    let mut chat = Chat::open();
    chat.begins_a_turn();
    let target = chat.target();
    chat.update(Action::Interrupt(target));
    chat.service_goes(Fate::NotTaken, true);
    let target = chat.target();
    chat.update(Action::Interrupt(target));
    chat.is_back(|_| {});
    let stops = chat.runtime().commands.iter();
    assert_eq!(stops.filter(|pending| pending.stops_turn()).count(), 1);
    assert!(chat.goes(&Command::Interrupt));
    // The second press is answered for as long as that Stop is on its way.
    assert_eq!(
        chat.runtime().composer_note(),
        Some("Claude Code is already stopping this turn.")
    );
    settle(&mut chat.app, chat.card, Ok(()));
    chat.publish(|snapshot| snapshot.busy = false);
    chat.says_nothing();
}

/// A message cut off by a lost connection goes again only once the mode chosen
/// meanwhile is set, and not at all where that is refused.
#[test]
fn a_message_goes_again_after_the_mode_chosen_meanwhile() {
    let plan = Command::SetPermissionMode {
        mode: "plan".into(),
    };
    for (fate, refused) in CAUGHT
        .into_iter()
        .flat_map(|fate| [(fate, false), (fate, true)])
    {
        let case = format!("{fate:?}, refused: {refused}");
        let mut chat = Chat::open();
        chat.publish(|snapshot| {
            snapshot.capabilities.permission_modes = vec!["default".into(), "plan".into()];
            snapshot.permission_mode = Some("default".into());
        });
        chat.say("Go on");
        let key = chat.going()[0].1;
        chat.service_goes(fate, true);
        let target = chat.target();
        chat.update(Action::PermissionMode(target, "plan".into(), false));
        assert!(!chat.runtime().held_choices.is_empty(), "{case}");

        chat.is_back(|_| {});
        assert!(chat.goes(&plan), "{case}: {:?}", chat.going());
        if refused {
            settle(&mut chat.app, chat.card, Err("Not in this folder.".into()));
            assert!(chat.runtime().commands.is_idle(), "{case}");
            // One that may have arrived isn't offered as if it hadn't.
            let returned = chat.runtime().composer.text().trim() == "Go on";
            let doubtful = !chat.runtime().commands.unconfirmed().is_empty();
            assert_eq!(
                (returned, doubtful),
                (fate == Fate::NotTaken, fate == Fate::Unknown)
            );
        } else {
            settle(&mut chat.app, chat.card, Ok(()));
            let going = chat.going();
            assert!(
                matches!(&going[..], [(Command::Prompt { text, .. }, again)]
                    if text == "Go on" && *again == key),
                "{case}: {going:?}"
            );
        }
    }
}

/// "Allow edits" caught by a lost connection goes again only where edits are
/// still all it changes. Another window can have chosen other permissions, and
/// what was written to be answered with edits allowed then stays unsent.
#[test]
fn allow_edits_goes_again_only_where_it_still_fits() {
    let edits = Command::SetPermissionMode {
        mode: EDITING_MODE.into(),
    };
    for (mode, goes, says) in [
        ("on-request/read-only", true, false),
        ("never/read-only", false, true),
        ("yolo", false, true),
        // The other window allowed them too.
        (EDITING_MODE, false, false),
    ] {
        for (fate, written) in CAUGHT
            .into_iter()
            .flat_map(|fate| [(fate, false), (fate, true)])
        {
            let case = format!("{mode}, {fate:?}, written: {written}");
            let mut chat = Chat::open();
            chat.publish(|snapshot| snapshot.permission_mode = Some("readOnly".into()));
            chat.give(edits.clone());
            let runtime = chat_runtime_mut(&mut chat.app, chat.card);
            runtime.commands.pressed_as_edits(runtime.next_command);
            if written {
                chat.say("Fix it");
            }
            chat.service_goes(fate, true);
            chat.is_back(|snapshot| snapshot.permission_mode = Some(mode.into()));

            assert_eq!(chat.goes(&edits), goes, "{case}: {:?}", chat.going());
            let runtime = chat.runtime();
            if !says {
                assert_eq!(runtime.composer_note(), None, "{case}");
                assert_eq!(runtime.composer.text().trim(), "", "{case}");
                assert_eq!(runtime.commands.is_idle(), !goes && !written, "{case}");
                continue;
            }
            assert!(runtime.commands.is_idle(), "{case}");
            assert!(runtime.followups.is_empty(), "{case}");
            assert_eq!(runtime.chosen_permission_mode(), Some(mode), "{case}");
            let (left, note) = if written {
                (
                    "Fix it",
                    format!("{EDITS_NO_LONGER_FIT} Your message wasn't sent."),
                )
            } else {
                ("", EDITS_NO_LONGER_FIT.to_owned())
            };
            assert_eq!(runtime.composer.text().trim(), left, "{case}");
            assert_eq!(runtime.composer_note(), Some(note.as_str()), "{case}");
        }
    }
}

/// A message that waits for the turn to end was written to be answered with
/// edits allowed too, so it comes back with an "Allow edits" that doesn't fit.
#[test]
fn a_message_waiting_for_the_turn_comes_back_where_allow_edits_no_longer_fits() {
    let mut chat = Chat::open();
    chat.publish(|snapshot| snapshot.permission_mode = Some("readOnly".into()));
    chat.begins_a_turn();
    chat.give(Command::SetPermissionMode {
        mode: EDITING_MODE.into(),
    });
    let runtime = chat_runtime_mut(&mut chat.app, chat.card);
    runtime.commands.pressed_as_edits(runtime.next_command);
    write(&mut chat.app, chat.card, "Fix it");
    let target = chat.target();
    chat.update(Action::Submit(target, PromptMode::Queue));
    assert_eq!(chat.runtime().followups.len(), 1);

    chat.service_goes(Fate::NotTaken, true);
    chat.is_back(|snapshot| snapshot.permission_mode = Some("yolo".into()));
    let runtime = chat.runtime();
    assert!(runtime.commands.is_idle() && runtime.followups.is_empty());
    assert_eq!(runtime.composer.text().trim(), "Fix it");
    assert_eq!(
        runtime.composer_note(),
        Some(format!("{EDITS_NO_LONGER_FIT} Your message wasn't sent.").as_str())
    );
}

/// A mode chosen in the menu was chosen whatever the chat was in, so it goes
/// again as it was.
#[test]
fn a_chosen_mode_goes_again_in_any_other() {
    let chosen = Command::SetPermissionMode {
        mode: EDITING_MODE.into(),
    };
    let mut chat = Chat::open();
    chat.publish(|snapshot| snapshot.permission_mode = Some("readOnly".into()));
    chat.give(chosen.clone());
    chat.service_goes(Fate::NotTaken, true);
    chat.is_back(|snapshot| snapshot.permission_mode = Some("yolo".into()));
    assert!(chat.goes(&chosen));
    chat.says_nothing();
}
