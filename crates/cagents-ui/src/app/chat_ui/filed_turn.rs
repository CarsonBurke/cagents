//! Takes the reader from a candidate to the turn that filed it, wherever that
//! is in its conversation.
//!
//! The chat may still be opening, and the turn may be outside the loaded
//! window or among earlier messages the provider has yet to hand over, so
//! this takes a few steps, a [`PAUSE`] apart. Each first makes sure that the
//! reader is still where they asked: one who scrolled, wrote or answered
//! something, searched or left since stays where they are.
use super::*;
use chat::find::{Earlier, Found, Place, Request, Start};

/// How soon what isn't there yet is looked for again.
const PAUSE: Duration = Duration::from_millis(250);
/// How long the chat may take to open. Opening it says itself what went wrong.
const OPENING: Duration = Duration::from_secs(30);
/// How long the turn is looked for once the chat is open.
const LOOKING: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct State {
    tickets: u64,
    /// Only what was last asked for counts.
    wish: Option<Wish>,
}

struct Wish {
    ticket: u64,
    session: TerminalId,
    /// The provider's name for the conversation, where the chat was closed
    /// and opens again as another session.
    conversation: Option<String>,
    item: String,
    /// The pane that shows the chat, once the reader is there.
    card: Option<CardId>,
    /// What [`find_navigation::State::moves`] was at the first step that found
    /// the reader in the chat. What they did there before they asked, such as
    /// sending its messages, is part of it.
    moves: Option<u64>,
    until: Instant,
    /// Whether the daemon was asked where the turn is.
    asked: bool,
}

impl State {
    /// The chat whose ID starts with `prefix` won't open here, so nobody is to
    /// be brought to its turn should it open later. What was asked for in
    /// another chat since still counts.
    pub(super) fn forget(&mut self, prefix: &str) {
        self.wish
            .take_if(|wish| wish.session.to_string().starts_with(prefix));
    }
}

impl Wish {
    fn is_for(&self, session: &chat::Session) -> bool {
        session.id == self.session
            || self.conversation.is_some() && self.conversation == session.launch.session_id
    }
}

impl Runtime {
    /// Whether [`Cagents::seek_history`] would move the window now.
    fn takes_a_seek(&self) -> bool {
        self.commands.is_idle()
            && self.queued.is_none()
            && self.can_page()
            && !self.snapshot.history_loading
            && !self.snapshot.items.is_empty()
    }

    /// The place in the conversation of the loaded item `item`, and the ID of
    /// the first row it is drawn in.
    pub(super) fn loaded_place(&self, item: &str) -> Option<(u64, String)> {
        self.window_items()
            .zip(self.snapshot.history.before..)
            .find_map(|(row, index)| {
                let id = self.snapshot.items[row].id.as_str();
                (find_navigation::canonical(id) == item).then(|| (index, id.to_owned()))
            })
    }
}

impl Cagents {
    /// Has the conversation itself shown, and nothing else on its way there.
    fn make_way_for_turn(&mut self, target: Target) -> Task<Message> {
        let shown = if self
            .chat_runtime(target)
            .is_some_and(|runtime| runtime.selected_subagent.is_some())
        {
            self.show_subagent(target, None)
        } else {
            Task::none()
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.find_navigation.cancel();
            runtime.scroll_memory.cancel_history_wheel();
        }
        shown
    }

    /// Opens `session` and goes to its transcript item `item`, the turn in
    /// which it filed a candidate.
    pub(in crate::app) fn open_filed_turn(
        &mut self,
        session: TerminalId,
        item: Option<String>,
    ) -> Task<Message> {
        self.chat_ui.filed_turn.tickets += 1;
        let ticket = self.chat_ui.filed_turn.tickets;
        self.chat_ui.filed_turn.wish = item.map(|item| Wish {
            ticket,
            session,
            conversation: None,
            item,
            card: None,
            moves: None,
            until: Instant::now() + OPENING,
            asked: false,
        });
        let opened = self.handle_chat_ui(Action::OpenSession(session.to_string()));
        Task::batch([opened, self.seek_filed_turn(ticket, None)])
    }

    /// The chat that was asked for is closed, and `source` is reopened as
    /// another session.
    pub(super) fn filed_turn_reopens(&mut self, source: &chat::Session) {
        if let Some(wish) = &mut self.chat_ui.filed_turn.wish
            && wish.session == source.id
        {
            wish.conversation = source.launch.session_id.clone();
        }
    }

    /// The next step toward the turn asked for by `ticket`, with the daemon's
    /// `answer` where it was asked for one.
    pub(super) fn seek_filed_turn(
        &mut self,
        ticket: u64,
        answer: Option<Result<Option<Box<Found>>, String>>,
    ) -> Task<Message> {
        let Some(mut wish) = (self.chat_ui.filed_turn.wish).take_if(|wish| wish.ticket == ticket)
        else {
            return Task::none();
        };
        let now = Instant::now();
        let focused = self.workspace.focused();
        // Where focus follows the pointer, brushing another pane isn't leaving
        // this one while it is still shown.
        let follows = self.settings.focus_follows_mouse;
        let is_here = |card: CardId, visible: bool| focused == Some(card) || (follows && visible);
        let here = self.cards.iter().find_map(|(card, runtime)| match runtime {
            CardRuntime::Chat(runtime)
                if wish.is_for(&runtime.session) && is_here(*card, runtime.is_visible()) =>
            {
                Some(*card)
            }
            _ => None,
        });
        if wish.card.is_none() && here.is_some() {
            wish.card = here;
            wish.until = now + LOOKING;
        }
        let Some(card) = wish.card else {
            return if now < wish.until {
                self.await_filed_turn(wish)
            } else {
                Task::none()
            };
        };
        let starting = self.chat_start_pending(card);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let moves = runtime.find_navigation.moves();
        if !is_here(card, runtime.is_visible()) || *wish.moves.get_or_insert(moves) != moves {
            return Task::none();
        }
        if now >= wish.until {
            return self.filed_turn_not_found();
        }
        // They asked to go to the turn, not to stay at rows from before.
        runtime.let_go_of_kept_place();
        // An index from the daemon holds only until earlier messages arrive,
        // so one that can't be used now is asked for again.
        if starting || !runtime.takes_a_seek() {
            return self.await_filed_turn(wish);
        }
        let target = runtime.target;
        if let Some((index, id)) = runtime.loaded_place(&wish.item) {
            let shown = self.make_way_for_turn(target);
            // It lands on the item, not on the line of a fold holding it.
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.open_fold_holding(&id);
            }
            return Task::batch([shown, self.seek_history(target, index, Some(0.0))]);
        }
        let Some(answer) = answer else {
            // The window may still be on its way there.
            return if runtime.sought.is_some() {
                self.await_filed_turn(wish)
            } else {
                self.ask_filed_turn(card, wish)
            };
        };
        match answer {
            Ok(Some(found)) => match (found.known, found.earlier) {
                (Some(index), _) => {
                    let shown = self.make_way_for_turn(target);
                    wish.moves =
                        (self.chat_runtime(target)).map(|runtime| runtime.find_navigation.moves());
                    let seek = self.seek_history(target, index, Some(0.0));
                    // Once it is loaded, a fold holding it can be opened.
                    Task::batch([shown, seek, self.await_filed_turn(wish)])
                }
                (None, Earlier::Loading) => self.await_filed_turn(wish),
                (None, Earlier::None | Earlier::Failed | Earlier::NeedsResume) => {
                    self.filed_turn_not_found()
                }
            },
            // A daemon that predates the search can't say.
            Ok(None) => self.filed_turn_not_found(),
            Err(error) => {
                tracing::warn!(%error, "the turn that filed a candidate could not be looked for");
                self.await_filed_turn(wish)
            }
        }
    }

    /// Asks the daemon where the turn is, off the UI thread.
    fn ask_filed_turn(&mut self, card: CardId, mut wish: Wish) -> Task<Message> {
        let handle = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.reader().cloned(),
            _ => None,
        };
        let Some(handle) = handle else {
            return self.await_filed_turn(wish);
        };
        let request = Request {
            chat: handle.id(),
            // Nothing comes before the first item, so no text is searched:
            // only the place of the known item is wanted.
            query: wish.item.clone(),
            from: Start::Before(Place {
                item: i64::MIN,
                ..Place::default()
            }),
            directory: String::new(),
            home: None,
            retry: !wish.asked,
            known: Some(wish.item.clone()),
            message: None,
            words: false,
        };
        wish.asked = true;
        let ticket = wish.ticket;
        let until = wish.until;
        self.chat_ui.filed_turn.wish = Some(wish);
        cosmic::task::future(async move {
            let answer = tokio::task::spawn_blocking(move || {
                handle.find_within(&request, until.saturating_duration_since(Instant::now()))
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
            .map(|found| found.map(Box::new));
            action(Action::SeekFiledTurn(ticket, Some(answer)))
        })
    }

    fn await_filed_turn(&mut self, wish: Wish) -> Task<Message> {
        let ticket = wish.ticket;
        self.chat_ui.filed_turn.wish = Some(wish);
        cosmic::task::future(async move {
            tokio::time::sleep(PAUSE).await;
            action(Action::SeekFiledTurn(ticket, None))
        })
    }

    fn filed_turn_not_found(&mut self) -> Task<Message> {
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            "Couldn't find the turn that filed this.",
        ));
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, history_app_for, presentation_text, publish};
    use super::*;

    const NOT_FOUND: &str = "Couldn't find the turn that filed this.";

    /// An open chat whose loaded window holds items 200 to 327.
    fn long_chat() -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        show_window(&mut app, target, &handle, 200);
        assert_eq!(app.workspace.focused(), Some(card));
        (app, card, target, handle)
    }

    /// Has the window hold the 128 items from `before`.
    fn show_window(app: &mut Cagents, target: Target, handle: &ClientHandle, before: u64) {
        publish(app, target, handle, |snapshot| {
            snapshot.has_earlier = true;
            snapshot.history.before = before;
            snapshot.items = (before..before + 128)
                .map(|index| presentation_text(&format!("item-{index}"), "Ran 2 commands"))
                .collect();
        });
    }

    fn ask(app: &mut Cagents, card: CardId, item: &str) {
        let session = chat_runtime(app, card).session.id;
        drop(app.open_filed_turn(session, Some(item.into())));
    }

    fn step(app: &mut Cagents, answer: Option<Result<Option<Box<Found>>, String>>) {
        let ticket = app.chat_ui.filed_turn.tickets;
        drop(app.handle_chat_ui(Action::SeekFiledTurn(ticket, answer)));
    }

    fn answer(known: Option<u64>, earlier: Earlier) -> Option<Result<Option<Box<Found>>, String>> {
        Some(Ok(Some(Box::new(Found {
            matches: Vec::new(),
            start: 0,
            end: 0,
            next: Place::default(),
            known,
            newest: None,
            since: None,
            done: true,
            earlier,
            words: false,
        }))))
    }

    fn waits(app: &Cagents) -> bool {
        app.chat_ui.filed_turn.wish.is_some()
    }

    fn says_not_found(app: &Cagents) -> bool {
        (app.status.as_ref()).is_some_and(|notice| notice.message == NOT_FOUND)
    }

    #[test]
    fn filed_by_goes_to_a_loaded_turn_at_once() {
        let (mut app, card, ..) = long_chat();
        ask(&mut app, card, "item-205");
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.repeats(&Command::Seek { index: 205 }));
        assert_eq!(runtime.scroll_memory.landing(), Some(205));
        assert!(!waits(&app));
    }

    #[test]
    fn filed_by_reaches_a_turn_outside_the_loaded_window() {
        let (mut app, card, target, handle) = long_chat();
        ask(&mut app, card, "item-100");
        assert!(chat_runtime(&app, card).commands.is_idle());
        // What the agent adds meanwhile isn't the reader moving.
        show_window(&mut app, target, &handle, 201);

        step(&mut app, answer(Some(100), Earlier::None));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.repeats(&Command::Seek { index: 100 }));
        assert_eq!(runtime.scroll_memory.landing(), Some(100));

        let id = chat_runtime(&app, card).commands.in_flight().unwrap().id;
        drop(app.handle_chat_ui(Action::CommandFinished(target, id, Ok(()))));
        step(&mut app, None);
        assert!(waits(&app), "the window is still on its way");
        show_window(&mut app, target, &handle, 36);
        step(&mut app, None);
        assert_eq!(chat_runtime(&app, card).scroll_memory.landing(), Some(100));
        assert!(!waits(&app));
        assert!(!says_not_found(&app));
    }

    #[test]
    fn filed_by_waits_for_a_chat_still_opening() {
        let (mut app, card, target, handle) = long_chat();
        let session = TerminalId::new();
        drop(app.open_filed_turn(session, Some("item-205".into())));
        assert!(waits(&app));

        app.chat_runtime_mut(target).unwrap().session.id = session;
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true;
        });
        step(&mut app, None);
        assert!(waits(&app));
        assert!(chat_runtime(&app, card).commands.is_idle());

        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = false;
        });
        step(&mut app, None);
        assert!(
            chat_runtime(&app, card)
                .commands
                .repeats(&Command::Seek { index: 205 })
        );
    }

    /// Reopened, a closed chat is another session of the same conversation.
    #[test]
    fn filed_by_knows_the_chat_it_reopens() {
        let (mut app, card, target, _handle) = long_chat();
        let session = &mut app.chat_runtime_mut(target).unwrap().session;
        session.launch.session_id = Some("the-conversation".into());
        let mut closed = session.clone();
        closed.id = TerminalId::new();
        drop(app.open_filed_turn(closed.id, Some("item-205".into())));
        step(&mut app, None);
        assert!(chat_runtime(&app, card).commands.is_idle());

        app.filed_turn_reopens(&closed);
        step(&mut app, None);
        assert!(
            chat_runtime(&app, card)
                .commands
                .repeats(&Command::Seek { index: 205 })
        );
    }

    #[test]
    fn filed_by_looks_again_while_earlier_messages_load_but_not_for_ever() {
        let (mut app, card, ..) = long_chat();
        ask(&mut app, card, "item-100");
        for _ in 0..3 {
            step(&mut app, answer(None, Earlier::Loading));
            assert!(waits(&app));
        }
        assert!(!says_not_found(&app));

        app.chat_ui.filed_turn.wish.as_mut().unwrap().until = Instant::now();
        step(&mut app, answer(Some(100), Earlier::None));
        assert!(!waits(&app));
        assert!(says_not_found(&app));
        assert!(chat_runtime(&app, card).commands.is_idle());
    }

    #[test]
    fn a_turn_that_is_gone_leaves_the_reader_where_they_are_and_says_so() {
        for answer in [answer(None, Earlier::None), Some(Ok(None))] {
            let (mut app, card, ..) = long_chat();
            ask(&mut app, card, "gone");
            step(&mut app, answer);
            assert!(!waits(&app));
            assert!(says_not_found(&app));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle());
            assert_eq!(runtime.scroll_memory.landing(), None);
        }
    }

    /// A chat that didn't open here and is opened later by hand stays where it
    /// opens.
    #[test]
    fn a_chat_that_cannot_open_here_is_not_waited_for() {
        use crate::persistence::SavedConversation;
        use session_links::Destination;
        type Resolves = fn(chat::Session) -> Result<Destination, String>;
        let resolves: [Resolves; 3] = [
            |_| Err("That session is no longer open.".into()),
            |session| Ok(Destination::Window("other".into(), session.id)),
            // Behind an open dialog, it isn't reopened.
            |session| {
                Ok(Destination::Saved(Box::new(SavedConversation {
                    card: CardId::new(),
                    title: String::new(),
                    session,
                    open: false,
                    updated_at_unix_ms: 0,
                })))
            },
        ];
        for resolve in resolves {
            let (mut app, card, target, _handle) = long_chat();
            let mut session = chat_runtime(&app, card).session.clone();
            session.id = TerminalId::new();
            drop(app.open_filed_turn(session.id, Some("item-205".into())));
            assert!(waits(&app));
            app.resume_ui.open = true;
            let link = session.id.to_string();
            // Another link's late answer says nothing about this chat.
            let other = TerminalId::new().to_string();
            drop(app.session_link_resolved(&other, resolve(session.clone())));
            assert!(waits(&app));
            drop(app.session_link_resolved(&link, resolve(session.clone())));
            assert!(!waits(&app));

            app.chat_runtime_mut(target).unwrap().session = session;
            step(&mut app, None);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle());
            assert_eq!(runtime.scroll_memory.landing(), None);
        }
    }

    #[test]
    fn brushing_another_pane_does_not_end_the_way_where_focus_follows_the_pointer() {
        for follows in [true, false] {
            let (mut app, card, target, _handle) = long_chat();
            app.settings.focus_follows_mouse = follows;
            let other = super::super::tests::live_chat(&mut app, Some("another"));
            drop(app.workspace.focus(card));
            app.chat_runtime_mut(target).unwrap().show(true);
            ask(&mut app, card, "item-100");
            drop(app.workspace.focus(other));
            assert_eq!(app.workspace.focused(), Some(other));
            step(&mut app, answer(Some(100), Earlier::None));
            let landing = chat_runtime(&app, card).scroll_memory.landing();
            assert_eq!(landing, follows.then_some(100));
        }
    }

    /// A late answer moves nobody who has done something in the chat since.
    #[test]
    fn a_reader_who_went_on_is_left_where_they_are() {
        type Goes = fn(&mut Cagents, Target);
        let went: [(&str, Goes); 8] = [
            ("scrolled near an end", |app, target| {
                let scroll = view::Scroll::new(100.0, 25_000.0, 600.0);
                let page = Some(view::Page::Earlier);
                drop(app.handle_chat_ui(Action::Scrolled(target, None, scroll, page)));
            }),
            // The transcript hears of the wheel, a drag and touch itself.
            ("moved in the transcript", |app, target| {
                let runtime = app.chat_runtime(target).unwrap();
                runtime.find_navigation.guard().cancel();
            }),
            ("went to the end", |app, target| {
                drop(app.handle_chat_ui(Action::Latest(target)));
            }),
            ("wrote something", |app, target| {
                let edit = text_editor::Edit::Insert('a');
                let edit = text_editor::Action::Edit(edit);
                drop(app.handle_chat_ui(Action::Composer(target, edit)));
            }),
            ("answered a request", |app, target| {
                let [request, field, value] = ["request", "field", "value"].map(String::from);
                drop(app.handle_chat_ui(Action::Field(target, request, field, value)));
            }),
            ("sent something", |app, target| {
                drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            }),
            ("searched", |app, target| {
                drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
            }),
            ("left and came back", |app, target| {
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.show(false);
                runtime.show(true);
            }),
        ];
        for (what, goes) in went {
            let (mut app, card, target, _handle) = long_chat();
            ask(&mut app, card, "item-100");
            goes(&mut app, target);
            step(&mut app, answer(Some(100), Earlier::None));
            let runtime = chat_runtime(&app, card);
            assert!(
                !runtime.commands.repeats(&Command::Seek { index: 100 }),
                "{what}"
            );
            assert_eq!(runtime.scroll_memory.landing(), None, "{what}");
            assert!(!waits(&app), "{what}");
            assert!(!says_not_found(&app), "{what}");
        }
    }
}
