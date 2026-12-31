//! Which of the chats a window puts back by itself go first.
//!
//! A window that opens, gets a lost connection back or finds its background
//! service replaced connects every chat it holds again, and after the computer
//! restarted it also starts a provider for each. They all share one service
//! and, in a window on another computer, one link, which the messages of
//! twenty chats can fill for many seconds. So the chats of the strip on screen
//! go at once, and the others line up behind them: they wait until nothing on
//! screen is still connecting, and then go a few at a time.
use super::*;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

/// How many chats out of sight go at once, as many as a window reconnects (see
/// `reattach`).
const CONCURRENT: usize = 4;
/// How long one start keeps others from beginning: those behind it in the
/// line or, for a chat on screen, the whole line. One that takes longer, as
/// with a provider that hangs, goes on beside them.
const LONGEST: Duration = Duration::from_secs(5);

/// What a start that stands in the line waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Its turn among those that may have a provider to start.
    Starts,
    /// Its turn among those whose provider already runs, so that there is only
    /// a connection to make.
    Connects,
    /// Nothing any longer: the reader looks at its chat.
    Shown,
}

/// The attempt's side of its place in the line. Whatever takes the attempt
/// away, as a close does, drops this, and the start is given up: nothing was
/// started that anyone would have to end.
#[derive(Debug)]
pub(super) struct Behind(watch::Sender<Standing>);

impl Behind {
    /// Whether its start has yet to begin.
    fn waits(&self) -> bool {
        !self.0.is_closed()
    }

    /// Lets the start know where it `stands` now.
    fn tell(&self, stands: Standing) {
        self.0
            .send_if_modified(|stood| std::mem::replace(stood, stands) != stands);
    }
}

/// How many starts of each kind may go at once. They are counted apart, so
/// that providers slow to start don't hold up chats that only connect.
#[derive(Clone)]
struct Slots {
    starts: Arc<Semaphore>,
    connections: Arc<Semaphore>,
}

impl Slots {
    fn of_the_application() -> Self {
        Self {
            starts: application_capacity!(CONCURRENT),
            connections: application_capacity!(CONCURRENT),
        }
    }
}

/// The start's side.
pub(super) struct Turn {
    standing: watch::Receiver<Standing>,
    slots: Slots,
    ahead: watch::Receiver<Option<Instant>>,
}

/// How a start's place in the line ended.
pub(super) enum Come {
    Slot(OwnedSemaphorePermit),
    /// Its chat is on screen, so it takes no slot.
    Shown,
    /// It must not begin.
    GivenUp,
}

/// Since when a chat on screen has been connecting, which the whole line
/// waits for.
pub(super) struct Ahead(watch::Sender<Option<Instant>>);

impl Default for Ahead {
    fn default() -> Self {
        Self(watch::Sender::new(None))
    }
}

impl Ahead {
    /// One more begins, and gets as long as any before it.
    fn begins(&self) {
        self.0.send_replace(Some(Instant::now()));
    }

    /// Whether any still `connects`. The line goes on once none does.
    fn remains(&self, connects: bool) {
        self.0.send_if_modified(|since| {
            let waited = since.is_some();
            *since = connects.then(|| since.unwrap_or_else(Instant::now));
            since.is_some() != waited
        });
    }
}

/// Waits until no chat on screen is connecting, or the last to begin has taken
/// too long.
async fn nothing_ahead(mut ahead: watch::Receiver<Option<Instant>>) {
    loop {
        let since = *ahead.borrow_and_update();
        let Some(since) = since else {
            return;
        };
        let changed = tokio::time::timeout_at(since + LONGEST, ahead.changed()).await;
        if !matches!(changed, Ok(Ok(()))) {
            return;
        }
    }
}

/// What a pane says whose start was given up while its card stayed, as when
/// deleting its worktree failed.
pub(super) const GIVEN_UP: &str =
    "This chat hadn't connected yet when its worktree or project was being removed.";

fn line_up(standing: Standing, slots: Slots, ahead: &Ahead) -> (Behind, Turn) {
    let (behind, standing) = watch::channel(standing);
    let turn = Turn {
        standing,
        slots,
        ahead: ahead.0.subscribe(),
    };
    (Behind(behind), turn)
}

impl Turn {
    /// Waits until it is this start's turn, or until it need not or must not
    /// wait any longer.
    pub(super) async fn come(mut self) -> Come {
        loop {
            let standing = *self.standing.borrow_and_update();
            let slots = Arc::clone(match standing {
                Standing::Starts => &self.slots.starts,
                Standing::Connects => &self.slots.connections,
                Standing::Shown => return Come::Shown,
            });
            let ahead = self.ahead.clone();
            // The slot comes first, so that the line keeps its order while all
            // of it waits for what is on screen.
            let turn = async move {
                let slot = slots.acquire_owned().await;
                nothing_ahead(ahead).await;
                slot
            };
            tokio::select! {
                biased;
                changed = self.standing.changed() => {
                    if changed.is_err() {
                        return Come::GivenUp;
                    }
                }
                slot = turn => return slot.map_or(Come::GivenUp, Come::Slot),
            }
        }
    }
}

/// What `start` answers, giving `slot` back once it has or has taken too long.
pub(super) async fn answer<T>(
    slot: Option<OwnedSemaphorePermit>,
    mut start: JoinHandle<T>,
) -> Result<T, JoinError> {
    if let Some(slot) = slot {
        let answered = tokio::time::timeout(LONGEST, &mut start).await;
        drop(slot);
        if let Ok(answer) = answered {
            return answer;
        }
    }
    start.await
}

/// Whether putting a chat back can only connect it to what runs, and never
/// starts a provider.
fn only_connects(intent: chat::Intent, attachment: Option<&SharedChatAttachment>) -> bool {
    intent == chat::Intent::RestoreExisting || attachment.is_some()
}

impl Phase {
    /// Whether this is a start that stands in the line and has begun nothing.
    fn waits_in_line(&self) -> bool {
        matches!(self, Self::Starting(attempt)
            if attempt.behind.as_ref().is_some_and(Behind::waits))
    }

    /// Whether the window can close or update over this, as the next one puts
    /// the chat back just the same. One whose card already names what its
    /// conversation became, or that carries recovery or a user-initiated
    /// transition, can't be left before that has answered.
    pub(super) fn can_be_left(&self) -> bool {
        match self {
            Self::Starting(attempt) => {
                matches!(
                    attempt.intent,
                    chat::Intent::Restore
                        | chat::Intent::RestoreExisting
                        | chat::Intent::OpenHistory
                ) && attempt.recovery.is_none()
                    && attempt.shared_attachment.is_none()
                    && !attempt.upgrade_committed
                    && !attempt.upgrade_unsaved
                    && !attempt.resume_committed
            }
            Self::SavingDraft { .. }
            | Self::SavingHistoryResume(_)
            | Self::Returning { .. }
            | Self::Closing { .. } => false,
        }
    }
}

impl State {
    /// Whether a chat is changing hands. One that only reconnects to what its
    /// card already names isn't: the window can close or update, and the next
    /// one puts it back just the same.
    pub(in crate::app) fn transition_pending(&self) -> bool {
        self.phases.values().any(|phase| !phase.can_be_left())
            || !self.abandoned.is_empty()
            || !self.retiring.is_empty()
            || !self.rebinding.is_empty()
    }

    /// Gives up the starts of `cards` that have yet to begin, before what
    /// they would run in is removed. Each answers at once that it failed.
    pub(in crate::app) fn give_up_waiting(&mut self, cards: impl IntoIterator<Item = CardId>) {
        for card in cards {
            if let Some(Phase::Starting(attempt)) = self.phases.get_mut(&card) {
                attempt.behind = None;
            }
        }
    }
}

impl Cagents {
    /// A place in the line for putting `card` back, unless the reader looks at
    /// it or somebody asked for it.
    pub(super) fn line_up_chat(
        &self,
        card: CardId,
        session: &chat::Session,
        intent: chat::Intent,
        attachment: Option<&SharedChatAttachment>,
    ) -> Option<(Behind, Turn)> {
        let standing = self.standing(card, session, only_connects(intent, attachment));
        if standing == Standing::Shown {
            self.chat_ui.ahead.begins();
            return None;
        }
        if !matches!(
            intent,
            chat::Intent::Restore | chat::Intent::RestoreExisting
        ) {
            return None;
        }
        self.chat_ui.ahead.remains(self.shown_chat_connects());
        Some(line_up(
            standing,
            Slots::of_the_application(),
            &self.chat_ui.ahead,
        ))
    }

    fn standing(&self, card: CardId, session: &chat::Session, only_connects: bool) -> Standing {
        if self.shows_chat(card) {
            Standing::Shown
        } else if only_connects || self.runs_already(session) {
            Standing::Connects
        } else {
            Standing::Starts
        }
    }

    /// Whether `card` belongs to what the reader looks at. A chat scrolled out
    /// of the strip on screen does: it is one gesture away.
    fn shows_chat(&self, card: CardId) -> bool {
        self.workspace.visibility(card).is_some()
            || self.chrome_ui.workspace_switcher_preview == Some(card)
            || self.quick_chat.shown_card() == Some(card)
            || self.page_box_on_screen(card)
    }

    /// Whether a chat the reader looks at has yet to connect. One that waits
    /// for its view to admit it connects right after.
    fn shown_chat_connects(&self) -> bool {
        self.workspace
            .order()
            .chain(self.chrome_ui.workspace_switcher_preview)
            .chain(self.quick_chat.shown_card())
            .any(|card| self.chat_ui.connecting(card) || self.chat_awaits_its_view(card))
    }

    /// Whether the daemon that `session` names as its host still answers
    /// another chat of this window, so that this one is only attached to.
    fn runs_already(&self, session: &chat::Session) -> bool {
        session.proof.is_some()
            && self.cards.values().any(|runtime| {
                matches!(runtime, CardRuntime::Chat(chat)
                    if chat.startup_host_proof() == session.proof)
            })
    }

    /// Brings the line up to date with what is on screen, and with what the
    /// first chats to connect showed to be running.
    pub(in crate::app) fn advance_start_line(&mut self) {
        let mut waiting = self
            .chat_ui
            .phases
            .iter()
            .filter_map(|(card, phase)| match phase {
                Phase::Starting(attempt) if phase.waits_in_line() => {
                    let connects =
                        only_connects(attempt.intent, attempt.shared_attachment.as_ref());
                    let standing = self.standing(*card, &attempt.session, connects);
                    Some((attempt.target.generation, *card, standing))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // They change lines in the order they lined up.
        waiting.sort_unstable_by_key(|(generation, ..)| *generation);
        for (_, card, standing) in waiting {
            let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&card) else {
                continue;
            };
            match standing {
                Standing::Starts => {}
                Standing::Connects => {
                    if let Some(behind) = &attempt.behind {
                        behind.tell(standing);
                    }
                }
                Standing::Shown => {
                    if let Some(behind) = attempt.behind.take() {
                        behind.tell(standing);
                    }
                    self.chat_ui.ahead.begins();
                }
            }
        }
        self.chat_ui.ahead.remains(self.shown_chat_connects());
    }
}

/// Every slot of this test's line, so that whatever lines up waits.
#[cfg(test)]
pub(in crate::app) fn take_every_slot_for_test() -> [OwnedSemaphorePermit; 2] {
    let slots = Slots::of_the_application();
    [slots.starts, slots.connections].map(|slots| {
        slots
            .try_acquire_many_owned(CONCURRENT as u32)
            .expect("nothing else starts in this test")
    })
}

/// The one message `task` answers with, once it does.
#[cfg(test)]
pub(in crate::app) async fn answer_for_test(task: Task<Message>) -> Message {
    use iced::futures::StreamExt;
    let mut stream = iced::runtime::task::into_stream(task).expect("a start answers");
    match stream.next().await {
        Some(iced::runtime::Action::Output(cosmic::Action::App(message))) => message,
        _ => panic!("a start answers the application"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::FutureExt;

    /// A line with one slot of each kind, and nothing on screen to wait for.
    fn line() -> (Slots, Ahead) {
        let one = || Arc::new(Semaphore::new(1));
        let slots = Slots {
            starts: one(),
            connections: one(),
        };
        (slots, Ahead::default())
    }

    /// The last of more than fit waits for a slot, or until its chat is shown
    /// or its attempt goes away, whichever comes first.
    #[tokio::test]
    async fn a_start_waits_for_a_slot_unless_shown_or_given_up() {
        let (slots, ahead) = line();
        let wait = || line_up(Standing::Starts, slots.clone(), &ahead);
        let (_first, turn) = wait();
        let Come::Slot(held) = turn.come().await else {
            panic!("the first finds a slot");
        };

        let (behind, turn) = wait();
        let mut shown = Box::pin(turn.come());
        assert!(shown.as_mut().now_or_never().is_none(), "it stands behind");
        assert!(behind.waits());
        behind.tell(Standing::Shown);
        drop(behind);
        assert!(matches!(shown.await, Come::Shown));

        let (behind, turn) = wait();
        let mut closed = Box::pin(turn.come());
        assert!(closed.as_mut().now_or_never().is_none());
        drop(behind);
        assert!(matches!(closed.await, Come::GivenUp));

        let (behind, turn) = wait();
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        drop(held);
        assert!(matches!(next.await, Come::Slot(_)));
        assert!(!behind.waits(), "its start has begun");
    }

    /// A provider slow to start holds up those behind it that start one too,
    /// but no chat whose provider runs, even where that shows only later.
    #[tokio::test]
    async fn chats_that_only_connect_do_not_wait_for_providers() {
        let (slots, ahead) = line();
        let _slow = Arc::clone(&slots.starts).acquire_owned().await.unwrap();
        let (_behind, turn) = line_up(Standing::Connects, slots.clone(), &ahead);
        let Come::Slot(connecting) = turn.come().await else {
            panic!("no other connects");
        };

        let (behind, turn) = line_up(Standing::Starts, slots, &ahead);
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        behind.tell(Standing::Connects);
        assert!(next.as_mut().now_or_never().is_none(), "another connects");
        drop(connecting);
        assert!(matches!(next.await, Come::Slot(_)));
    }

    /// Chats out of sight leave the service and the link to those on screen
    /// until they have connected, but not to one that hangs.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_line_waits_for_what_is_on_screen_but_not_forever() {
        let (slots, ahead) = line();
        ahead.begins();
        let (_behind, turn) = line_up(Standing::Connects, slots.clone(), &ahead);
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        ahead.remains(true);
        assert!(next.as_mut().now_or_never().is_none(), "one still connects");
        ahead.remains(false);
        assert!(matches!(next.await, Come::Slot(_)));

        ahead.begins();
        let (_behind, turn) = line_up(Standing::Connects, slots, &ahead);
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        tokio::time::advance(LONGEST / 2).await;
        ahead.begins();
        tokio::time::advance(LONGEST / 2).await;
        assert!(
            next.as_mut().now_or_never().is_none(),
            "the last to begin has had half its time"
        );
        ahead.remains(true);
        tokio::time::advance(LONGEST / 2).await;
        assert!(matches!(next.as_mut().now_or_never(), Some(Come::Slot(_))));
    }

    /// One provider that hangs doesn't keep the rest from starting, and its
    /// own answer still arrives.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_start_that_hangs_gives_its_slot_back() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = Arc::clone(&slots).acquire_owned().await.unwrap();
        let (finish, finished) = tokio::sync::oneshot::channel::<u8>();
        let start = tokio::spawn(async move { finished.await.unwrap() });
        let mut answered = Box::pin(answer(Some(slot), start));
        assert!(answered.as_mut().now_or_never().is_none());
        assert_eq!(slots.available_permits(), 0);
        tokio::time::advance(LONGEST).await;
        assert!(answered.as_mut().now_or_never().is_none());
        assert_eq!(slots.available_permits(), 1);
        finish.send(7).unwrap();
        assert_eq!(answered.await.unwrap(), 7);
    }

    fn saved_chat() -> chat::Session {
        chat::Session {
            id: TerminalId::new(),
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
            launch: chat::Launch {
                provider: Provider::Codex,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                recipe: LaunchRecipe {
                    program: "never-executed".into(),
                    arguments: vec![],
                    working_directory: "/".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        }
    }

    /// A window with a chat of an earlier daemon that isn't on screen.
    fn window_with_a_hidden_chat() -> (Cagents, CardId, chat::Session) {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let session = saved_chat();
        let card = add_hidden_chat(&mut app, session.clone());
        (app, card, session)
    }

    fn add_hidden_chat(app: &mut Cagents, session: chat::Session) -> CardId {
        let mut state = app.durable.cards[0].clone();
        state.id = CardId::new();
        state.kind = CardKind::Chat(session);
        let card = state.id;
        Arc::make_mut(&mut app.durable).cards.push(state);
        app.cards.insert(card, CardRuntime::Loading);
        card
    }

    /// Where the start of `card` stands in the line, if it does.
    fn stands(app: &Cagents, card: CardId) -> Option<Standing> {
        let Some(Phase::Starting(attempt)) = app.chat_ui.phases.get(&card) else {
            panic!("its start is under way");
        };
        let behind = attempt.behind.as_ref().filter(|behind| behind.waits())?;
        Some(*behind.0.borrow())
    }

    /// Whether the line waits for a chat on screen.
    fn waits_for_what_is_shown(app: &Cagents) -> bool {
        app.chat_ui.ahead.0.borrow().is_some()
    }

    fn connected(app: &Cagents, card: CardId, session: &chat::Session) -> Message {
        ready_message_for_pending_switch(
            app,
            card,
            chat::Snapshot {
                ready: true,
                session_id: session.launch.session_id.clone(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn only_chats_put_back_out_of_sight_line_up_until_they_are_shown() {
        let _busy = take_every_slot_for_test();
        let (mut app, hidden, session) = window_with_a_hidden_chat();
        let shown = app.workspace.focused().unwrap();
        assert!(app.workspace.visibility(hidden).is_none());

        for (card, intent, standing) in [
            (shown, chat::Intent::Restore, None),
            (hidden, chat::Intent::Resume, None),
            (
                hidden,
                chat::Intent::RestoreExisting,
                Some(Standing::Connects),
            ),
            (hidden, chat::Intent::Restore, Some(Standing::Starts)),
        ] {
            let _start = app.start_chat(card, session.clone(), intent, None, false);
            assert_eq!(stands(&app, card), standing, "{intent:?}");
        }

        let _start = app.start_chat(hidden, session, chat::Intent::Restore, None, false);
        app.advance_start_line();
        assert!(stands(&app, hidden).is_some(), "it is still out of sight");
        let item = WorkspaceCard::new(hidden, "Hidden", CardWidth::Fraction(0.5)).unwrap();
        let at = app.workspace.cards().len();
        let update = app.workspace.add_card(item, at, true).unwrap();
        drop(app.apply_viewport(update, false, DurableChange::None));
        assert_eq!(stands(&app, hidden), None, "its strip shows it now");
        assert!(waits_for_what_is_shown(&app), "it goes before the others");
    }

    /// The line waits from when a chat on screen begins to connect until it
    /// has. One that waits for its view to admit it, as after the service was
    /// replaced, is about to connect too.
    #[test]
    fn the_line_waits_while_a_chat_on_screen_connects() {
        let (mut app, hidden, session) = window_with_a_hidden_chat();
        let shown = app.workspace.focused().unwrap();
        let on_screen = saved_chat();
        app.card_state_mut(shown).unwrap().kind = CardKind::Chat(on_screen.clone());
        let _hidden = app.start_chat(hidden, session, chat::Intent::Restore, None, false);
        assert!(!waits_for_what_is_shown(&app));

        drop(app.start_chat(shown, on_screen.clone(), chat::Intent::Restore, None, false));
        assert!(waits_for_what_is_shown(&app));
        app.advance_start_line();
        assert!(waits_for_what_is_shown(&app), "it still connects");
        let ready = connected(&app, shown, &on_screen);
        drop(app.update(ready));
        assert!(!waits_for_what_is_shown(&app));

        super::super::tests::share_close_source(&mut app, shown);
        super::super::tests::chat_runtime_mut(&mut app, shown).connection =
            Connection::AwaitingAdmission;
        app.advance_start_line();
        assert!(waits_for_what_is_shown(&app));
    }

    /// The first chat to connect shows that the daemon other chats name as
    /// their host still runs, so those have no provider to start.
    #[test]
    fn a_chat_whose_daemon_still_runs_only_waits_to_connect() {
        let _busy = take_every_slot_for_test();
        let (mut app, hidden, mut session) = window_with_a_hidden_chat();
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("fixture-host"),
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        session.proof = Some(proof.clone());
        let _start = app.start_chat(hidden, session, chat::Intent::Restore, None, false);
        assert_eq!(
            stands(&app, hidden),
            Some(Standing::Starts),
            "nothing says yet that it runs"
        );

        let mut running = saved_chat();
        running.proof = Some(proof);
        let first = add_hidden_chat(&mut app, running.clone());
        drop(app.start_chat(first, running.clone(), chat::Intent::Restore, None, false));
        let ready = connected(&app, first, &running);
        drop(app.update(ready));
        assert_eq!(stands(&app, hidden), Some(Standing::Connects));
    }

    /// A card that already names what its conversation became waits like any
    /// other, but the window stays until that has answered.
    #[test]
    fn a_window_does_not_close_over_a_waiting_upgrade() {
        let (mut app, hidden, source) = window_with_a_hidden_chat();
        let _start = app.start_shared_chat_attachment(
            hidden,
            source,
            SharedChatAttachment::Upgrade(saved_chat()),
        );
        assert_eq!(stands(&app, hidden), Some(Standing::Connects));
        assert!(app.chat_ui.transition_pending());
        assert!(app.chat_ui.holds_window_close());
    }

    /// A chat that another window closed, or this one, has nobody left to
    /// show or stop what its start would run.
    #[tokio::test]
    async fn a_waiting_chat_that_goes_away_starts_nothing() {
        for closed_elsewhere in [true, false] {
            let _busy = take_every_slot_for_test();
            let (mut app, card, session) = window_with_a_hidden_chat();
            let start = app.start_chat(card, session, chat::Intent::Restore, None, false);
            assert!(!app.chat_ui.transition_pending(), "the window can close");
            assert!(!app.chat_ui.holds_window_close(), "the window can close");
            if closed_elsewhere {
                app.shared_chat_detach(card);
            } else {
                app.chat_abandon_start(card);
            }
            let Message::ChatUi(Action::Ready(_, ready)) = answer_for_test(start).await else {
                panic!("a start answers whether it is ready");
            };
            let Some(Err(failure)) = ready.0.lock().unwrap().take() else {
                panic!("it must not connect");
            };
            assert_eq!(failure.message, GIVEN_UP);
        }
    }

    /// Reconnecting a visible chat to its saved conversation (as happens right
    /// after the background service is replaced) must not block updating or
    /// version takeover, whereas user-initiated starts and handoffs still do.
    #[test]
    fn a_visible_chat_reconnecting_after_service_replacement_does_not_block_update() {
        let (mut app, _, session) = window_with_a_hidden_chat();
        let shown = app.workspace.focused().unwrap();
        app.card_state_mut(shown).unwrap().kind = CardKind::Chat(session.clone());

        for intent in [
            chat::Intent::Restore,
            chat::Intent::RestoreExisting,
            chat::Intent::OpenHistory,
        ] {
            let _start = app.start_chat(shown, session.clone(), intent, None, false);
            assert!(
                app.chat_ui.phases.contains_key(&shown),
                "{intent:?} is in flight"
            );
            assert_eq!(stands(&app, shown), None, "visible chat starts at once");
            assert!(
                !app.chat_ui.transition_pending(),
                "{intent:?} must not falsely block update"
            );
            assert!(!app.chat_ui.holds_window_close());
            assert_eq!(app.window_update_blocker(), None);
            app.chat_ui.phases.remove(&shown);
        }

        for intent in [
            chat::Intent::Start,
            chat::Intent::RetryStart,
            chat::Intent::Resume,
        ] {
            let _start = app.start_chat(shown, session.clone(), intent, None, false);
            assert!(
                app.chat_ui.transition_pending(),
                "{intent:?} must still block update"
            );
            assert!(app.chat_ui.holds_window_close());
            assert!(app.window_update_blocker().is_some());
            app.chat_ui.phases.remove(&shown);
        }
    }
}
