//! Going from one of the person's own messages to the next: what they asked is
//! how they know their way around a conversation, whatever came of each.
use super::composer_note::Cause;
use super::*;
use crate::chat::find::{Author, Earlier, Found, Request, Side, Start};

/// Where a message gone to rests, below the transcript's top edge.
const REST: f32 = crate::interaction::OVERFLOW_FADE;
/// How far off that place a message can be and still be the one gone to.
const SLACK: f32 = 1.0;
/// How much of a message is said to someone who came to it.
const SAID_CHARS: usize = 120;
/// What is said where the previous, or the next, message can't be looked for.
const NOT_FOUND: [&str; 2] = [
    "Couldn't look for your previous message, which isn't loaded.",
    "Couldn't look for your next message, which isn't loaded.",
];
/// What is said where only the running agent can hand over what is before.
const NEEDS_RESUME: &str = "Resume this chat to load the messages before these.";
/// How soon messages the provider is still handing over are looked at again.
const EARLIER_PAUSE: Duration = Duration::from_millis(250);

/// The way to a message outside the loaded window. The message is kept until
/// the reader is at it or goes elsewhere: what arrives meanwhile can move the
/// window, or the place the message has in the conversation.
#[derive(Debug)]
pub(super) struct Going {
    side: Side,
    /// The reader's intent it was asked for with.
    intent: u64,
    /// The item the loaded window ended with then, on that side. It is looked
    /// for from there: what is loaded meanwhile may hold it.
    known: String,
    /// The item it was found as.
    item: Option<String>,
    at: At,
}

#[derive(Debug, PartialEq, Eq)]
enum At {
    /// To be looked for once nothing is moving the window.
    Waiting,
    /// The daemon is looking for it.
    Asked,
    /// It is looking on as the provider hands over earlier messages.
    Loading,
    /// The window is to move to it from where it had `before` items ahead of
    /// it.
    Window { before: u64 },
}

/// The item a transcript row belongs to, as the daemon knows it.
fn stored_id(id: &str) -> &str {
    chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
}

/// Whether Page Up and Page Down go between messages with these held, as they
/// go between prompts in a terminal.
pub(super) fn own_message_modifiers(modifiers: keyboard::Modifiers) -> bool {
    modifiers.shift() && modifiers.control() && !modifiers.alt() && !modifiers.logo()
}

/// The side `event` asks to go to a message of the person's own on.
pub(in crate::app) fn own_message_key(event: &keyboard::Event) -> Option<Side> {
    use keyboard::key::Named;
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    match key {
        Named::PageUp => Some(Side::Earlier),
        Named::PageDown => Some(Side::Later),
        _ => None,
    }
    .filter(|_| own_message_modifiers(*modifiers))
}

/// Of `messages`, each with how far below the viewport's top it is, in order,
/// the nearest one on `side` of the message at the viewport's top.
fn nearest<T>(mut messages: impl DoubleEndedIterator<Item = (T, f32)>, side: Side) -> Option<T> {
    match side {
        Side::Earlier => messages.rfind(|(_, at)| *at < REST - SLACK),
        Side::Later => messages.find(|(_, at)| *at > REST + SLACK),
    }
    .map(|(message, _)| message)
}

impl Runtime {
    /// The loaded message the person wrote on `side` of where they are.
    fn own_message_loaded(&self, side: Side) -> Option<String> {
        // One too near an end to be brought to its place is as near as it gets.
        if self.scroll_memory.at_edge(match side {
            Side::Earlier => scroll::Edge::Start,
            Side::Later => scroll::Edge::End,
        }) {
            return None;
        }
        let offsets = self.scroll_memory.offsets();
        let items = &self.snapshot.items;
        let messages: Vec<(&str, f32)> = self
            .turns
            .iter()
            .filter_map(|turn| {
                let own = (turn.prompt.iter())
                    .filter_map(|&index| items.get(index))
                    .find(|item| Author::of(item) == Author::Person)?;
                Some((own.id.as_str(), *offsets.get(&own.id)?))
            })
            .collect();
        nearest(messages.into_iter(), side).map(str::to_owned)
    }

    /// The item at the loaded window's end on `side`, as the daemon knows it.
    fn window_edge(&self, side: Side) -> Option<String> {
        let row = match side {
            Side::Earlier => self.window_items().next(),
            Side::Later => self.window_items().last(),
        }?;
        Some(stored_id(&self.snapshot.items[row].id).to_owned())
    }

    /// Whether the reader is still on the way to a message of their own: they
    /// have gone nowhere else since.
    pub(super) fn goes_to_own_message(&self) -> bool {
        let intent = self.find_navigation.intent_epoch();
        (self.own_message.as_ref()).is_some_and(|going| going.intent == intent)
    }

    /// Whether earlier messages are being loaded to find it in.
    pub(super) fn loads_for_own_message(&self) -> bool {
        self.goes_to_own_message()
            && (self.own_message.as_ref()).is_some_and(|going| going.at == At::Loading)
    }

    /// The reader stays where they are, whatever is still being looked for.
    pub(super) fn stay_from_own_message(&mut self) {
        self.own_message = None;
    }

    /// Brings the reader to loaded row `id`.
    fn arrive_at_own_message(&mut self, id: &str) {
        self.own_message = None;
        self.sought = None;
        self.deferred_page = None;
        for note in NOT_FOUND.into_iter().chain([NEEDS_RESUME]) {
            self.withdraw_attempt(note);
        }
        self.own_message_said = (self.own_message_said.0 + 1, self.own_message_start(id));
        self.open_fold_holding(id);
        self.scroll_memory.go_to(id, REST);
    }

    /// How the message that begins with loaded row `id` starts, to say where
    /// the reader came to.
    fn own_message_start(&self, id: &str) -> Option<String> {
        let provider = self.session.launch.provider;
        let key = |item: &chat::Item| {
            cagents_ui_composer::history::message_key(provider, &item.id).map(str::to_owned)
        };
        let mut items = self.snapshot.items.iter().skip_while(|item| item.id != id);
        let first = items.next()?;
        let message = key(first);
        // Its images can come before its words.
        std::iter::once(first)
            .chain(items.take_while(|item| message.is_some() && key(item) == message))
            .find_map(|item| match &item.content {
                ItemContent::Text { text, .. } => Some(chat::unfinished::one_line(
                    &prompt::queue_preview(text),
                    SAID_CHARS,
                ))
                .filter(|start| !start.is_empty()),
                _ => None,
            })
            .or_else(|| {
                matches!(first.content, ItemContent::Image { .. }).then(|| "Image".to_owned())
            })
    }

    /// The loaded row the conversation's `item` starts with.
    fn row_of(&self, item: &str) -> Option<String> {
        self.window_items()
            .map(|row| self.snapshot.items[row].id.as_str())
            .find(|id| stored_id(id) == item)
            .map(str::to_owned)
    }
}

impl Cagents {
    /// Takes the reader to the message they wrote before, or after, the one
    /// they are at. Past the first there is only the conversation's start, and
    /// past the newest its end.
    pub(super) fn go_to_own_message(&mut self, target: Target, side: Side) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // What a helper was asked is all in the one message it began with.
        if runtime.selected_subagent.is_some() {
            return match side {
                Side::Earlier => self.go_to_edge(target, scroll::Edge::Start),
                Side::Later => self.go_to_edge(target, scroll::Edge::End),
            };
        }
        // Already on the way to it, from where they still are.
        if runtime.goes_to_own_message()
            && let Some(going) = &mut runtime.own_message
            && going.side == side
        {
            // A window that didn't come is asked for again.
            if runtime.commands.is_idle() && matches!(going.at, At::Window { .. }) {
                going.at = At::Waiting;
            }
            return self.go_on_to_own_message(target);
        }
        runtime.find_navigation.cancel();
        runtime.own_message = None;
        if let Some(id) = runtime.own_message_loaded(side) {
            runtime.arrive_at_own_message(&id);
            // They read on from there while a turn goes on below them. Going
            // toward the end, they had already left it.
            if side == Side::Earlier
                && !runtime.window_held
                && !runtime.snapshot.has_later
                && !runtime.disconnected
            {
                runtime.defer_history_hold();
            }
            return Task::none();
        }
        let beyond = match side {
            Side::Earlier => runtime.snapshot.has_earlier || runtime.snapshot.history.earlier() > 0,
            Side::Later => runtime.snapshot.has_later,
        };
        if !beyond {
            return self.past_own_messages(target, side);
        }
        let Some(known) = runtime.window_edge(side).filter(|_| runtime.can_page()) else {
            runtime.own_message_not_found(side);
            return Task::none();
        };
        runtime.own_message = Some(Going {
            side,
            intent: runtime.find_navigation.intent_epoch(),
            known,
            item: None,
            at: At::Waiting,
        });
        self.go_on_to_own_message(target)
    }

    fn past_own_messages(&mut self, target: Target, side: Side) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.own_message = None;
            runtime.own_message_said.1 = None;
        }
        match side {
            Side::Earlier => self.go_to_edge(target, scroll::Edge::Start),
            Side::Later => self.handle_chat_action(Action::Latest(target)),
        }
    }

    /// Takes the next step toward the message the reader is going to, once
    /// nothing under way can move the conversation's window first.
    pub(super) fn go_on_to_own_message(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.goes_to_own_message() {
            runtime.own_message = None;
            return Task::none();
        }
        let Some(going) = &runtime.own_message else {
            return Task::none();
        };
        let side = going.side;
        if let Some(id) = going.item.as_deref().and_then(|item| runtime.row_of(item)) {
            runtime.arrive_at_own_message(&id);
            return Task::none();
        }
        match going.at {
            At::Asked | At::Loading => return Task::none(),
            At::Window { before } if runtime.snapshot.history.before == before => {
                return Task::none();
            }
            // Items that arrived ahead of it moved it out of the window that
            // was to hold it.
            At::Window { .. } | At::Waiting => {}
        }
        if let Some(going) = &mut runtime.own_message {
            going.at = At::Waiting;
        }
        if runtime.history_moves() {
            return Task::none();
        }
        self.look_for_own_message(target, side, Start::Newest, Duration::ZERO)
    }

    /// Asks the daemon, `after` a pause, for the message beyond the window.
    fn look_for_own_message(
        &mut self,
        target: Target,
        side: Side,
        from: Start,
        after: Duration,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let reader = runtime
            .reader()
            .filter(|handle| handle.is_connected() && handle.finds())
            .cloned();
        let known = (runtime.own_message.as_ref()).map(|going| going.known.clone());
        let Some((handle, known)) = reader.zip(known) else {
            runtime.own_message_not_found(side);
            return Task::none();
        };
        let intent = runtime.find_navigation.intent_epoch();
        // What failed to load before is asked for once more by those who come
        // for it now, not each time they look whether it came.
        let retry = !runtime.loads_for_own_message();
        if let Some(going) = &mut runtime.own_message
            && retry
        {
            going.at = At::Asked;
        }
        let request = Request {
            chat: handle.id(),
            query: String::new(),
            from,
            directory: String::new(),
            home: None,
            retry,
            known: Some(known),
            words: false,
            message: Some(side),
        };
        cosmic::task::future(async move {
            if !after.is_zero() {
                tokio::time::sleep(after).await;
            }
            let found = tokio::task::spawn_blocking(move || handle.find(&request))
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
                .map(|found| found.map(Box::new));
            action(Action::OwnMessage(target, intent, side, found))
        })
    }

    pub(super) fn own_message_found(
        &mut self,
        target: Target,
        intent: u64,
        side: Side,
        found: Result<Option<Box<Found>>, String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // The reader has gone somewhere else since.
        if !runtime.goes_to_own_message() || runtime.find_navigation.intent_epoch() != intent {
            return Task::none();
        }
        let Some(going) = &mut runtime.own_message else {
            return Task::none();
        };
        let found = match found {
            Ok(Some(found)) => *found,
            Ok(None) => {
                runtime.own_message_not_found(side);
                return Task::none();
            }
            Err(error) => {
                tracing::debug!(%error, "a message of the person's own was not found");
                runtime.own_message_not_found(side);
                return Task::none();
            }
        };
        if let Some(message) = found.matches.into_iter().next() {
            // What is arriving can move it, so it is looked for again then.
            going.at = At::Waiting;
            going.item = Some(message.item.clone());
            if let Some(id) = runtime.row_of(&message.item) {
                runtime.arrive_at_own_message(&id);
                return Task::none();
            }
            if runtime.history_moves() {
                return Task::none();
            }
            let before = runtime.snapshot.history.before;
            if let Some(going) = &mut runtime.own_message {
                going.at = At::Window { before };
            }
            runtime.sought = None;
            return self.seek_history(target, message.index, Some(REST));
        }
        let on = match side {
            Side::Earlier => Start::Before(found.next),
            Side::Later => Start::After(found.next),
        };
        match found.earlier {
            _ if !found.done => self.look_for_own_message(target, side, on, Duration::ZERO),
            Earlier::Loading => {
                // Said once: each look after this one finds it still loading.
                if std::mem::replace(&mut going.at, At::Loading) != At::Loading {
                    runtime.note_while(
                        Cause::FindingOwnMessage,
                        "Loading earlier messages to find your previous one…",
                    );
                }
                self.look_for_own_message(target, side, on, EARLIER_PAUSE)
            }
            Earlier::Failed => {
                runtime.own_message_not_found(side);
                Task::none()
            }
            Earlier::NeedsResume => {
                runtime.own_message = None;
                runtime.note_attempt(NEEDS_RESUME);
                Task::none()
            }
            Earlier::None => self.past_own_messages(target, side),
        }
    }
}

impl Runtime {
    /// Whether something under way can move what the window holds.
    fn history_moves(&self) -> bool {
        !self.commands.is_idle()
            || self.queued.is_some()
            || !self.can_page()
            || self.snapshot.history_loading
    }

    /// The window didn't move to where a message was asked for from. One the
    /// reader is on the way to stays where it is; the failure says why.
    pub(super) fn own_message_seek_failed(&mut self) {
        self.own_message
            .take_if(|going| matches!(going.at, At::Window { .. }));
    }

    /// Says that the message couldn't be looked for.
    fn own_message_not_found(&mut self, side: Side) {
        self.own_message = None;
        let [previous, next] = NOT_FOUND;
        self.note_attempt(match side {
            Side::Earlier => previous,
            Side::Later => next,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::announced;
    use super::super::tests::{chat_runtime, history_app_for, presentation_text, publish, settle};
    use super::*;

    /// The daemon's answer that the message before the loaded window is
    /// `asked`, a hundred items into the conversation.
    fn asked_before_the_window(app: &mut Cagents, target: Target) -> Task<Message> {
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find_navigation.cancel();
        let intent = runtime.find_navigation.intent_epoch();
        runtime.own_message = Some(Going {
            side: Side::Earlier,
            intent,
            known: "step-0".into(),
            item: None,
            at: At::Asked,
        });
        let found = Found {
            matches: vec![chat::find::Match {
                item: "asked".into(),
                index: 100,
                ..Default::default()
            }],
            start: 200,
            end: 100,
            next: Default::default(),
            known: Some(200),
            newest: None,
            since: None,
            done: false,
            earlier: Earlier::None,
            words: false,
        };
        app.own_message_found(target, intent, Side::Earlier, Ok(Some(Box::new(found))))
    }

    fn earlier_window(snapshot: &mut Snapshot) {
        snapshot.has_earlier = true;
        snapshot.has_later = true;
        snapshot.history.before = 36;
        snapshot.history.after = 164;
        snapshot.items = (36..164)
            .map(|index| presentation_text(&format!("old-{index}"), "Ran 2 commands"))
            .collect();
        snapshot.items[70] = Arc::new(chat::Item {
            role: chat::Role::User,
            ..(*presentation_text("asked", "Why is it slow?")).clone()
        });
    }

    fn live_window(snapshot: &mut Snapshot) {
        snapshot.has_earlier = true;
        snapshot.history.before = 200;
        snapshot.items = (0..128)
            .map(|index| presentation_text(&format!("step-{index}"), "Ran 2 commands"))
            .collect();
    }

    #[test]
    fn a_message_outside_the_window_is_gone_to_whatever_arrives_first() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        drop(asked_before_the_window(&mut app, target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.commands.repeats(&Command::Seek { index: 100 }));
        // Output that arrives has the transcript report where the reader
        // still is, which gives up on the place alone.
        runtime.scroll_memory.cancel_landing();
        runtime.sought = None;
        // The keys pressed again on the way ask for nothing more.
        drop(app.go_to_own_message(target, Side::Earlier));
        assert_eq!(chat_runtime(&app, card).own_message_said.1, None);
        settle(&mut app, card, Ok(()));
        assert!(chat_runtime(&app, card).commands.is_idle());
        assert!(chat_runtime(&app, card).goes_to_own_message());

        publish(&mut app, target, &handle, earlier_window);
        drop(app.resume_history_navigation(target));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.own_message.is_none(), "they are at it");
        assert!(runtime.commands.is_idle());

        // Which one it is is said, and said again on coming back to it.
        let said = |app: &Cagents| {
            announced(app, card)
                .iter()
                .any(|said| said == "Why is it slow?")
        };
        assert!(said(&app));
        let (arrivals, _) = chat_runtime(&app, card).own_message_said;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.arrive_at_own_message("asked");
        assert_eq!(runtime.own_message_said.0, arrivals + 1);
        assert!(said(&app));
        drop(app.past_own_messages(target, Side::Later));
        assert!(!said(&app), "past the newest is no message");
    }

    #[test]
    fn a_page_that_brings_the_message_meanwhile_shows_it() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            live_window(snapshot);
            snapshot.history_loading = true;
        });
        drop(asked_before_the_window(&mut app, target));
        assert!(chat_runtime(&app, card).goes_to_own_message());
        // Its rows now begin before the message, which isn't skipped for one
        // before them.
        publish(&mut app, target, &handle, earlier_window);
        drop(app.resume_history_navigation(target));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.own_message.is_none(), "they are at it");
        assert!(runtime.commands.is_idle());
    }

    /// The daemon's answer that the provider still hands over what is before.
    fn still_loading(app: &mut Cagents, target: Target) {
        let runtime = app.chat_runtime_mut(target).unwrap();
        let intent = runtime.find_navigation.intent_epoch();
        let found = Found {
            matches: Vec::new(),
            start: 0,
            end: 0,
            next: Default::default(),
            known: Some(200),
            newest: None,
            since: None,
            done: true,
            earlier: Earlier::Loading,
            words: false,
        };
        drop(app.own_message_found(target, intent, Side::Earlier, Ok(Some(Box::new(found)))));
    }

    #[test]
    fn dismissing_that_earlier_messages_load_leaves_the_reader_where_they_are() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find_navigation.cancel();
        runtime.own_message = Some(Going {
            side: Side::Earlier,
            intent: runtime.find_navigation.intent_epoch(),
            known: "step-0".into(),
            item: None,
            at: At::Loading,
        });
        runtime.note_while(Cause::FindingOwnMessage, "Loading");
        // Output that arrives is no other place to go.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot
                .items
                .push(presentation_text("step-128", "Ran 2 commands"));
        });
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.goes_to_own_message());
        assert_eq!(runtime.composer_note(), Some("Loading"));
        runtime.dismiss_composer_note();
        assert!(!runtime.goes_to_own_message());
        still_loading(&mut app, target);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.goes_to_own_message());
    }

    #[test]
    fn a_window_that_fails_to_move_gives_up_on_the_message() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        drop(asked_before_the_window(&mut app, target));
        assert!(chat_runtime(&app, card).goes_to_own_message());
        settle(&mut app, card, Err("The conversation can't be read".into()));
        assert!(!chat_runtime(&app, card).goes_to_own_message());
    }

    #[test]
    fn a_message_found_while_history_loads_waits_for_it() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            live_window(snapshot);
            snapshot.history_loading = true;
        });
        drop(asked_before_the_window(&mut app, target));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "its place can still change");
        assert!(runtime.goes_to_own_message());
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = false;
        });
        drop(app.resume_history_navigation(target));
        // This connection's daemon can't look, and the reader is told.
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.goes_to_own_message());
        assert!(
            runtime
                .composer_note()
                .is_some_and(|note| note.starts_with("Couldn't look for your previous message"))
        );
    }

    #[test]
    fn going_elsewhere_gives_up_on_the_message() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        drop(asked_before_the_window(&mut app, target));
        drop(app.handle_chat_ui(Action::Latest(target)));
        assert!(!chat_runtime(&app, card).goes_to_own_message());
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, earlier_window);
        drop(app.go_on_to_own_message(target));
        assert!(chat_runtime(&app, card).own_message.is_none());
    }

    #[test]
    fn each_press_goes_on_from_the_message_at_the_top() {
        let at = |top: f32| [("a", 0.0 - top), ("b", 900.0 - top), ("c", 5_000.0 - top)];
        let go = |top, side| nearest(at(top).into_iter(), side);
        // Part of the way through what came of b.
        assert_eq!(go(3_000.0, Side::Earlier), Some("b"));
        assert_eq!(go(3_000.0, Side::Later), Some("c"));
        // At b, where a press before this one left them.
        assert_eq!(go(900.0 - REST, Side::Earlier), Some("a"));
        assert_eq!(go(900.0 - REST, Side::Later), Some("c"));
        assert_eq!(go(5_000.0 - REST, Side::Later), None);
        // The transcript's top holds the first one lower than others rest.
        assert_eq!(go(-REST, Side::Earlier), None);
    }

    #[test]
    fn only_the_terminals_chord_goes_between_messages() {
        use keyboard::Modifiers;
        assert!(own_message_modifiers(Modifiers::CTRL | Modifiers::SHIFT));
        for other in [
            Modifiers::empty(),
            Modifiers::SHIFT,
            Modifiers::CTRL,
            Modifiers::CTRL | Modifiers::SHIFT | Modifiers::ALT,
        ] {
            assert!(!own_message_modifiers(other));
        }
    }
}
