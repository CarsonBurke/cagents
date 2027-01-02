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
    /// How many messages on it is that the reader goes, this one included:
    /// one for each press that isn't answered yet.
    presses: usize,
    /// The reader's [`find_navigation::State::trip`] to it.
    trip: u64,
    /// The item the loaded window ended with then, on that side. It is looked
    /// for from there: what is loaded meanwhile may hold it. Asked for from
    /// rows kept over a reconnect, it is looked for from the reader's place.
    pub(super) known: String,
    /// The item it was found as.
    item: Option<String>,
    at: At,
}

#[derive(Debug, PartialEq, Eq)]
enum At {
    /// Where the reader is among the loaded messages is known once they are
    /// laid out.
    Unplaced,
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

/// Where so many presses lead among the loaded messages.
enum Onward {
    /// To this one, which answers so many of them.
    Message(String, usize),
    /// Past them all.
    Beyond,
    /// Nothing that is loaded has been laid out yet.
    Unplaced,
}

/// The item a transcript row belongs to, as the daemon knows it.
pub(super) fn stored_id(id: &str) -> &str {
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
/// the one that `presses` lead to on `side` of the message at the viewport's
/// top, or the last there is, and how many of them it takes.
fn onward<T>(
    messages: impl DoubleEndedIterator<Item = (T, f32)>,
    side: Side,
    presses: usize,
) -> Option<(T, usize)> {
    match side {
        Side::Earlier => messages
            .rev()
            .filter(|(_, at)| *at < REST - SLACK)
            .take(presses)
            .enumerate()
            .last(),
        Side::Later => messages
            .filter(|(_, at)| *at > REST + SLACK)
            .take(presses)
            .enumerate()
            .last(),
    }
    .map(|(passed, (message, _))| (message, passed + 1))
}

impl Runtime {
    /// The loaded message the person wrote that `presses` lead to on `side` of
    /// where they are, or are on the way to. Those not laid out yet are before
    /// or after the ones that are, as they are in the conversation.
    fn own_message_loaded(&self, side: Side, presses: usize) -> Onward {
        let items = &self.snapshot.items;
        let own: Vec<usize> = (self.turns.iter())
            .filter_map(|turn| {
                (turn.prompt.iter().copied()).find(|&index| {
                    (items.get(index)).is_some_and(|item| Author::of(item) == Author::Person)
                })
            })
            .collect();
        if own.is_empty() {
            return Onward::Beyond;
        }
        let memory = &self.scroll_memory;
        let edge = memory.edge(None);
        // The end they are going to is another window's.
        let elsewhere = match edge {
            Some(scroll::Edge::Start) => {
                self.snapshot.history.earlier() > 0
                    && (self.window_on_its_way()
                        || self.snapshot.history_loading
                        || self.deferred_page == Some(HistoryNavigation::ContinueSeek))
            }
            Some(scroll::Edge::End | scroll::Edge::Latest) => self.needs_latest_history(),
            None => false,
        };
        if elsewhere {
            return Onward::Unplaced;
        }
        let rows = memory
            .bound_for()
            .filter(|rows| {
                self.window_on_its_way() || items.iter().any(|item| rows.contains_key(&item.id))
            })
            .unwrap_or_else(|| memory.offsets());
        let laid_out = |index: &usize| rows.contains_key(&items[*index].id);
        let first = (0..items.len()).find(laid_out);
        let last = (0..items.len()).rev().find(laid_out);
        if edge.is_none() && first.is_none() {
            return Onward::Unplaced;
        }
        // One too near an end to be brought to its place is as near as it gets.
        let at_rest = memory.at_edge(match side {
            Side::Earlier => scroll::Edge::Start,
            Side::Later => scroll::Edge::End,
        });
        let place = |index: usize| match (edge, rows.get(&items[index].id)) {
            (Some(scroll::Edge::Start), _) => Some(f32::INFINITY),
            (Some(scroll::Edge::End | scroll::Edge::Latest), _) => Some(f32::NEG_INFINITY),
            (None, Some(at)) => (!at_rest).then_some(*at),
            (None, None) if first.is_some_and(|first| index < first) => Some(f32::NEG_INFINITY),
            (None, None) if last.is_some_and(|last| index > last) => Some(f32::INFINITY),
            (None, None) => None,
        };
        let messages: Vec<(usize, f32)> = (own.into_iter())
            .filter_map(|index| Some((index, place(index)?)))
            .collect();
        onward(messages.into_iter(), side, presses).map_or(Onward::Beyond, |(index, taken)| {
            Onward::Message(items[index].id.clone(), taken)
        })
    }

    /// Whether the reader is already on the way to the end on `side`.
    fn goes_to_end_on(&self, side: Side) -> bool {
        match self.scroll_memory.edge(None) {
            Some(scroll::Edge::Start) => side == Side::Earlier,
            Some(scroll::Edge::End | scroll::Edge::Latest) => side == Side::Later,
            None => false,
        }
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
        let trip = self.find_navigation.trip();
        (self.own_message.as_ref()).is_some_and(|going| going.trip == trip)
    }

    /// Whether they go on once the loaded messages are laid out.
    pub(super) fn awaits_own_place(&self) -> bool {
        self.goes_to_own_message()
            && (self.own_message.as_ref()).is_some_and(|going| going.at == At::Unplaced)
    }

    /// Whether earlier messages are being loaded to find it in.
    pub(super) fn loads_for_own_message(&self) -> bool {
        self.goes_to_own_message()
            && (self.own_message.as_ref()).is_some_and(|going| going.at == At::Loading)
    }

    /// The side the message they are on the way to is on.
    pub(super) fn own_message_side(&self) -> Option<Side> {
        let going = self.own_message.as_ref()?;
        self.goes_to_own_message().then_some(going.side)
    }

    /// Looks for the message they are on the way to from row `id`, which the
    /// window holds.
    pub(super) fn look_for_own_message_from(&mut self, id: &str) {
        if let Some(going) = &mut self.own_message {
            going.known = stored_id(id).to_owned();
        }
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
    /// past the newest its end. Each press goes one message on, also while an
    /// earlier one is still being looked for, and one the other way takes back
    /// the last of those.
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
        {
            if going.side != side {
                going.presses -= 1;
                return if going.presses > 0 {
                    Task::none()
                } else {
                    self.stay_before_own_message(target)
                };
            }
            going.presses += 1;
            // A window that didn't come is asked for again.
            if runtime.commands.is_idle() && matches!(going.at, At::Window { .. }) {
                going.at = At::Waiting;
            }
            return self.go_on_to_own_message(target);
        }
        runtime.find_navigation.cancel();
        let moves = runtime.window_may_leave();
        self.step_own_messages(target, side, 1, moves)
    }

    /// Gives up on a message still being looked for, and on the window that
    /// may be on its way to it.
    fn stay_before_own_message(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.cancel();
        let going = runtime.own_message.take();
        if !going.is_some_and(|going| matches!(going.at, At::Window { .. })) {
            return Task::none();
        }
        runtime.sought = None;
        match runtime.read_place() {
            Some(place) => self.keep_at(target, place, true),
            None => Task::none(),
        }
    }

    /// Takes the reader `presses` messages on from the one they are at, or are
    /// on the way to: through the loaded ones, and then to those beyond. A
    /// window on its way elsewhere, as `moves` says, may not hold the message.
    fn step_own_messages(
        &mut self,
        target: Target,
        side: Side,
        mut presses: usize,
        moves: bool,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.own_message = None;
        if runtime.goes_to_end_on(side) {
            return self.past_own_messages(target, side);
        }
        let mut at = At::Waiting;
        let mut kept = Task::none();
        match runtime.own_message_loaded(side, presses) {
            Onward::Unplaced => at = At::Unplaced,
            Onward::Beyond => {}
            Onward::Message(id, taken) => {
                runtime.arrive_at_own_message(&id);
                // They read on from there while a turn goes on below them.
                // Going toward the end, they had already left it.
                if side == Side::Earlier
                    && !runtime.window_held
                    && !runtime.snapshot.has_later
                    && !runtime.disconnected
                {
                    runtime.defer_history_hold();
                }
                if moves && let Some(place) = runtime.read_place() {
                    kept = self.keep_at(target, place, true);
                }
                presses -= taken;
                if presses == 0 {
                    return kept;
                }
            }
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return kept;
        };
        let placed = at != At::Unplaced;
        let beyond = match side {
            Side::Earlier => runtime.snapshot.has_earlier || runtime.snapshot.history.earlier() > 0,
            Side::Later => runtime.snapshot.has_later,
        };
        if placed && !beyond {
            return Task::batch([kept, self.past_own_messages(target, side)]);
        }
        // Beyond rows kept over a reconnect nothing is loaded yet, so this
        // waits for the window that holds the reader's place.
        let goes_on = if runtime.kept_place.is_some() {
            runtime.reaches_history()
        } else {
            runtime.can_page()
        };
        let known = runtime.window_edge(side);
        let Some(known) = known.filter(|_| !placed || goes_on) else {
            runtime.own_message_not_found(side);
            return kept;
        };
        runtime.own_message = Some(Going {
            side,
            presses,
            trip: runtime.find_navigation.trip(),
            known,
            item: None,
            at,
        });
        if placed {
            Task::batch([kept, self.go_on_to_own_message(target)])
        } else {
            kept
        }
    }

    /// Brings the reader to loaded row `id`, the message they were on the way
    /// to, and on from there as often as they pressed since.
    fn own_message_reached(&mut self, target: Target, id: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let going = runtime.own_message.take();
        runtime.arrive_at_own_message(id);
        match going {
            Some(going) if going.presses > 1 => {
                // The window that brought it is the one there is.
                self.step_own_messages(target, going.side, going.presses - 1, false)
            }
            _ => Task::none(),
        }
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
            return self.own_message_reached(target, &id);
        }
        match going.at {
            At::Unplaced => {
                let presses = going.presses;
                let moves = runtime.window_may_leave();
                return self.step_own_messages(target, side, presses, moves);
            }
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
        let trip = runtime.find_navigation.trip();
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
            action(Action::OwnMessage(target, trip, side, found))
        })
    }

    pub(super) fn own_message_found(
        &mut self,
        target: Target,
        trip: u64,
        side: Side,
        found: Result<Option<Box<Found>>, String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // The reader has gone somewhere else since.
        if !runtime.goes_to_own_message() || runtime.find_navigation.trip() != trip {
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
                return self.own_message_reached(target, &id);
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
    /// Returns whether there was one.
    pub(super) fn own_message_seek_failed(&mut self) -> bool {
        self.own_message
            .take_if(|going| matches!(going.at, At::Window { .. }))
            .is_some()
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
        let trip = runtime.find_navigation.trip();
        runtime.own_message = Some(Going {
            side: Side::Earlier,
            presses: 1,
            trip,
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
        app.own_message_found(target, trip, Side::Earlier, Ok(Some(Box::new(found))))
    }

    fn earlier_window(snapshot: &mut Snapshot) {
        snapshot.has_earlier = true;
        snapshot.has_later = true;
        snapshot.history.before = 36;
        snapshot.history.after = 164;
        snapshot.items = (36..164)
            .map(|index| presentation_text(&format!("old-{index}"), "Ran 2 commands"))
            .collect();
        snapshot.items[30] = own("asked-before");
        snapshot.items[70] = own("asked");
    }

    fn own(id: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            role: chat::Role::User,
            ..(*presentation_text(id, "Why is it slow?")).clone()
        })
    }

    /// Messages the person wrote, each with what came of it.
    fn exchanges(which: std::ops::Range<usize>) -> Vec<Arc<chat::Item>> {
        which
            .flat_map(|index| {
                let answer = presentation_text(&format!("answer-{index}"), "Done");
                [own(&format!("own-{index}")), answer]
            })
            .collect()
    }

    /// The one row the reader is on the way to.
    fn bound_for(app: &Cagents, card: CardId) -> Option<String> {
        let rows = chat_runtime(app, card).scroll_memory.bound_for()?;
        assert_eq!(rows.len(), 1);
        rows.into_keys().next()
    }

    fn laid_out(app: &Cagents, card: CardId, rows: &[&str]) {
        chat_runtime(app, card)
            .scroll_memory
            .save_window(None, rows);
    }

    #[test]
    fn quick_presses_each_go_one_loaded_message_on() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.has_later = false;
            snapshot.history = Default::default();
            snapshot.items = exchanges(0..4);
        });
        laid_out(&app, card, &["answer-3"]);
        let press = |app: &mut Cagents, side| drop(app.go_to_own_message(target, side));
        let edge = |app: &Cagents| chat_runtime(app, card).scroll_memory.edge(None);
        // Nothing is laid out between them.
        for wanted in ["own-3", "own-2", "own-1"] {
            press(&mut app, Side::Earlier);
            assert_eq!(bound_for(&app, card).as_deref(), Some(wanted));
        }
        press(&mut app, Side::Later);
        assert_eq!(bound_for(&app, card).as_deref(), Some("own-2"));
        for _ in 0..4 {
            press(&mut app, Side::Earlier);
        }
        assert_eq!(bound_for(&app, card), None);
        assert_eq!(edge(&app), Some(scroll::Edge::Start));
        for wanted in ["own-0", "own-1", "own-2", "own-3"] {
            press(&mut app, Side::Later);
            assert_eq!(bound_for(&app, card).as_deref(), Some(wanted));
        }
        press(&mut app, Side::Later);
        assert_eq!(edge(&app), Some(scroll::Edge::Latest));
        press(&mut app, Side::Earlier);
        assert_eq!(bound_for(&app, card).as_deref(), Some("own-3"));
    }

    /// A window that has just come says nothing of where the reader is in it
    /// until it is laid out, and may hold the message they want.
    #[test]
    fn a_window_not_laid_out_yet_is_not_looked_beyond() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.items = exchanges(0..4);
        });
        laid_out(&app, card, &["answer-3"]);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = true;
            snapshot.history.before = 200;
            snapshot.items = exchanges(100..104);
        });
        drop(app.go_to_own_message(target, Side::Earlier));
        drop(app.go_to_own_message(target, Side::Earlier));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), None, "the daemon isn't asked");
        assert!(runtime.awaits_own_place());

        laid_out(&app, card, &["answer-103"]);
        drop(app.handle_chat_ui(Action::HistoryViewportChanged(target)));
        assert_eq!(bound_for(&app, card).as_deref(), Some("own-102"));
        assert!(chat_runtime(&app, card).own_message.is_none());
    }

    #[test]
    fn a_press_the_other_way_takes_back_one_on_the_way() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        laid_out(&app, card, &["step-30"]);
        drop(asked_before_the_window(&mut app, target));
        drop(app.go_to_own_message(target, Side::Earlier));
        drop(app.go_to_own_message(target, Side::Later));
        assert!(chat_runtime(&app, card).goes_to_own_message());
        drop(app.go_to_own_message(target, Side::Later));
        // The window goes to the message all the same, and then back.
        let runtime = chat_runtime(&app, card);
        assert!(runtime.own_message.is_none());
        assert_eq!(runtime.scroll_memory.returning(), Some((230, 0.0)));
        assert_eq!(runtime.deferred_page, Some(HistoryNavigation::Seek));
    }

    /// The window that is still on its way to the message taken back doesn't
    /// hold the one they went to instead, which is asked for after it.
    #[test]
    fn a_loaded_message_is_kept_from_a_window_on_its_way() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            live_window(snapshot);
            snapshot.items[60] = own("asked-later");
        });
        laid_out(&app, card, &["step-30"]);
        drop(asked_before_the_window(&mut app, target));
        drop(app.go_to_own_message(target, Side::Later));
        drop(app.go_to_own_message(target, Side::Later));
        let runtime = chat_runtime(&app, card);
        assert_eq!(bound_for(&app, card).as_deref(), Some("asked-later"));
        assert_eq!(runtime.scroll_memory.returning(), Some((260, REST)));
        assert_eq!(runtime.deferred_page, Some(HistoryNavigation::Seek));
    }

    /// The daemon answers that it moved the window before the window arrives.
    /// The one asked for to bring them back holds what is loaded still.
    #[test]
    fn a_loaded_message_is_kept_from_a_window_that_was_answered_but_not_shown() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            live_window(snapshot);
            snapshot.items[60] = own("asked-later");
        });
        laid_out(&app, card, &["step-30"]);
        drop(asked_before_the_window(&mut app, target));
        drop(app.go_to_own_message(target, Side::Later));
        settle(&mut app, card, Ok(()));
        // As once the pane is laid out.
        app.chat_runtime_mut(target).unwrap().deferred_page = None;
        drop(app.seek_history(target, 230, Some(0.0)));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.repeats(&Command::Seek { index: 230 }));
        assert!(!runtime.window_on_its_way(), "nothing asked for moves it");

        drop(app.go_to_own_message(target, Side::Later));
        let runtime = chat_runtime(&app, card);
        assert_eq!(bound_for(&app, card).as_deref(), Some("asked-later"));
        assert_eq!(runtime.scroll_memory.returning(), Some((260, REST)));
        assert_eq!(runtime.deferred_page, Some(HistoryNavigation::Seek));
    }

    /// A reader who goes up from the live end has the window held with them,
    /// by one of its own items. That brings no other window to wait for.
    #[test]
    fn holding_the_window_they_read_brings_no_other() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            live_window(snapshot);
            snapshot.items[60] = own("asked");
        });
        laid_out(&app, card, &["step-120"]);
        drop(app.seek_history(target, 327, None));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.repeats(&Command::Seek { index: 327 }));
        assert!(!runtime.window_on_its_way());
        drop(app.go_to_own_message(target, Side::Earlier));
        assert_eq!(bound_for(&app, card).as_deref(), Some("asked"));
        assert_eq!(chat_runtime(&app, card).deferred_page, None);

        app.chat_runtime_mut(target).unwrap().sought = Some(100);
        assert!(chat_runtime(&app, card).window_on_its_way());
    }

    #[test]
    fn a_press_on_the_way_to_the_start_goes_on_from_there() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = true;
            snapshot.history.before = 200;
            snapshot.items = exchanges(100..104);
        });
        laid_out(&app, card, &["answer-103"]);
        drop(app.go_to_edge(target, scroll::Edge::Start));
        drop(app.go_to_own_message(target, Side::Later));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.repeats(&Command::Seek { index: 0 }));
        assert!(runtime.awaits_own_place(), "none of these is the first");

        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.has_later = true;
            snapshot.history.before = 0;
            snapshot.history.after = 200;
            snapshot.items = exchanges(0..4);
        });
        settle(&mut app, card, Ok(()));
        assert_eq!(bound_for(&app, card).as_deref(), Some("own-0"));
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
        laid_out(&app, card, &["step-30"]);
        drop(asked_before_the_window(&mut app, target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.commands.repeats(&Command::Seek { index: 100 }));
        // Output that arrives has the transcript report where the reader
        // still is, which gives up on the place alone.
        runtime.scroll_memory.cancel_landing();
        runtime.sought = None;
        // The keys pressed again on the way ask for nothing more yet, and go
        // one message further once this one is there.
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
        assert_eq!(bound_for(&app, card).as_deref(), Some("asked-before"));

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
        let trip = runtime.find_navigation.trip();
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
        drop(app.own_message_found(target, trip, Side::Earlier, Ok(Some(Box::new(found)))));
    }

    #[test]
    fn dismissing_that_earlier_messages_load_leaves_the_reader_where_they_are() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find_navigation.cancel();
        runtime.own_message = Some(Going {
            side: Side::Earlier,
            presses: 1,
            trip: runtime.find_navigation.trip(),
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
    fn a_resize_leaves_the_reader_on_the_way_and_the_wheel_does_not() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find_navigation.cancel();
        runtime.own_message = Some(Going {
            side: Side::Earlier,
            presses: 1,
            trip: runtime.find_navigation.trip(),
            known: "step-0".into(),
            item: None,
            at: At::Loading,
        });
        runtime.note_while(Cause::FindingOwnMessage, "Loading");
        let drawn = runtime.find_navigation.guard();
        drawn.outdate();
        let runtime = chat_runtime(&app, card);
        assert!(runtime.loads_for_own_message());
        assert_eq!(runtime.composer_note(), Some("Loading"));
        // The wheel turns before the pane is drawn at its new size.
        drawn.cancel();
        assert!(!runtime.goes_to_own_message());
        assert_eq!(runtime.composer_note(), None);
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

    /// The chat ended without the message, which the keys are answered with.
    #[test]
    fn a_message_an_ended_chat_did_not_keep_is_answered_at_the_composer() {
        let refusal = chat::failure::HISTORY_NOT_KEPT;
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, live_window);
        drop(asked_before_the_window(&mut app, target));
        settle(&mut app, card, Err(refusal.into()));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.goes_to_own_message());
        assert_eq!(runtime.composer_note(), Some(refusal));
        assert_eq!(runtime.error, None);
        assert!(runtime.failures.is_empty());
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
        let go = |top, side| onward(at(top).into_iter(), side, 1).map(|(to, _)| to);
        // Part of the way through what came of b.
        assert_eq!(go(3_000.0, Side::Earlier), Some("b"));
        assert_eq!(go(3_000.0, Side::Later), Some("c"));
        // At b, where a press before this one left them.
        assert_eq!(go(900.0 - REST, Side::Earlier), Some("a"));
        assert_eq!(go(900.0 - REST, Side::Later), Some("c"));
        assert_eq!(go(5_000.0 - REST, Side::Later), None);
        // Several at once, and more than there are.
        let several = |side, presses| onward(at(5_100.0).into_iter(), side, presses);
        assert_eq!(several(Side::Earlier, 2), Some(("b", 2)));
        assert_eq!(several(Side::Earlier, 5), Some(("a", 3)));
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
