//! Which of the conversations a window puts back start first.
//!
//! A restarted computer has no conversation running, so a window that opens
//! starts a provider for each one it holds. Those of the strip on screen start
//! at once. The others line up behind them, a few at a time, so that a
//! hundred open chats don't compete with the one the reader looks at.
use super::*;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::{JoinError, JoinHandle};

/// How many conversations out of sight start at once, as for those a window
/// reconnects (see `reattach`).
const CONCURRENT: usize = 4;
/// How long one start keeps the next from beginning. One that takes longer,
/// as with a provider that hangs, goes on beside those behind it.
const LONGEST: Duration = Duration::from_secs(5);

/// Why a start need not wait for a slot any longer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Because {
    /// The reader looks at its chat.
    Shown,
    /// Its provider already runs, so there is only a connection to make.
    Runs,
}

/// The attempt's side of its place in the line. Whatever takes the attempt
/// away, as a close does, drops this, and the start is given up: nothing was
/// started that anyone would have to end.
#[derive(Debug)]
pub(super) struct Behind(oneshot::Sender<Because>);

impl Behind {
    /// Whether its start has yet to begin.
    fn waits(&self) -> bool {
        !self.0.is_closed()
    }
}

/// The start's side.
pub(super) struct Turn {
    let_through: oneshot::Receiver<Because>,
    slots: Arc<Semaphore>,
}

/// How a start's place in the line ended.
pub(super) enum Come {
    Slot(OwnedSemaphorePermit),
    /// It takes no slot.
    LetThrough(Because),
    /// It must not begin.
    GivenUp,
}

/// What a pane says whose start was given up while its card stayed, as when
/// deleting its worktree failed.
pub(super) const GIVEN_UP: &str =
    "This chat hadn't connected yet when its worktree or project was being removed.";

fn slots() -> Arc<Semaphore> {
    application_capacity!(CONCURRENT)
}

fn line_up(slots: Arc<Semaphore>) -> (Behind, Turn) {
    let (behind, let_through) = oneshot::channel();
    (Behind(behind), Turn { let_through, slots })
}

impl Turn {
    /// Waits for a free slot, or until it need not or must not wait.
    pub(super) async fn come(self) -> Come {
        tokio::select! {
            biased;
            because = self.let_through => because.map_or(Come::GivenUp, Come::LetThrough),
            slot = self.slots.acquire_owned() => slot.map_or(Come::GivenUp, Come::Slot),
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

impl Phase {
    /// Whether this is a start that stands in the line and has begun nothing.
    pub(super) fn waits_in_line(&self) -> bool {
        matches!(self, Self::Starting(attempt)
            if attempt.behind.as_ref().is_some_and(Behind::waits))
    }
}

impl State {
    /// Whether a chat is changing hands. One that only stands in the line
    /// isn't: the window can close or update, and the next one starts it.
    pub(in crate::app) fn transition_pending(&self) -> bool {
        self.phases.values().any(|phase| !phase.waits_in_line())
            || !self.abandoned.is_empty()
            || !self.retiring.is_empty()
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
    /// A place in the line for putting `card` back, unless its start need not
    /// wait, somebody asked for it, or it can never start a provider.
    pub(super) fn line_up_chat(
        &self,
        card: CardId,
        session: &chat::Session,
        intent: chat::Intent,
    ) -> Option<(Behind, Turn)> {
        (intent == chat::Intent::Restore && self.need_not_wait(card, session).is_none())
            .then(|| line_up(slots()))
    }

    fn need_not_wait(&self, card: CardId, session: &chat::Session) -> Option<Because> {
        if self.shows_chat(card) {
            Some(Because::Shown)
        } else {
            self.runs_already(session).then_some(Because::Runs)
        }
    }

    /// Whether `card` belongs to what the reader looks at. A chat scrolled out
    /// of the strip on screen does: it is one gesture away.
    fn shows_chat(&self, card: CardId) -> bool {
        self.workspace.visibility(card).is_some()
            || self.chrome_ui.workspace_switcher_preview == Some(card)
            || self.quick_chat.shown_card() == Some(card)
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

    /// Starts what need not wait in the line any longer: what came on screen,
    /// and what the first chats to connect showed to be running.
    pub(in crate::app) fn advance_start_line(&mut self) {
        let ready = self
            .chat_ui
            .phases
            .iter()
            .filter(|(_, phase)| phase.waits_in_line())
            .filter_map(|(card, phase)| match phase {
                Phase::Starting(attempt) => self
                    .need_not_wait(*card, &attempt.session)
                    .map(|because| (*card, because)),
                _ => None,
            })
            .collect::<Vec<_>>();
        for (card, because) in ready {
            if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&card)
                && let Some(behind) = attempt.behind.take()
            {
                let _ = behind.0.send(because);
            }
        }
    }
}

/// Every slot of this test's line, so that whatever lines up waits.
#[cfg(test)]
pub(in crate::app) fn take_every_slot_for_test() -> OwnedSemaphorePermit {
    slots()
        .try_acquire_many_owned(CONCURRENT as u32)
        .expect("nothing else starts in this test")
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

    /// The last of more than fit waits for a slot, or until it is let
    /// through or its attempt goes away, whichever comes first.
    #[tokio::test]
    async fn a_start_waits_for_a_slot_unless_let_through_or_given_up() {
        let slots = Arc::new(Semaphore::new(1));
        let (_first, turn) = line_up(Arc::clone(&slots));
        let Come::Slot(held) = turn.come().await else {
            panic!("the first finds a slot");
        };

        let (behind, turn) = line_up(Arc::clone(&slots));
        let mut shown = Box::pin(turn.come());
        assert!(shown.as_mut().now_or_never().is_none(), "it stands behind");
        assert!(behind.waits());
        behind.0.send(Because::Shown).unwrap();
        assert!(matches!(shown.await, Come::LetThrough(Because::Shown)));

        let (behind, turn) = line_up(Arc::clone(&slots));
        let mut closed = Box::pin(turn.come());
        assert!(closed.as_mut().now_or_never().is_none());
        drop(behind);
        assert!(matches!(closed.await, Come::GivenUp));

        let (behind, turn) = line_up(Arc::clone(&slots));
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        drop(held);
        assert!(matches!(next.await, Come::Slot(_)));
        assert!(!behind.waits(), "its start has begun");
    }

    /// One provider that hangs doesn't keep the rest from starting, and its
    /// own answer still arrives.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_start_that_hangs_gives_its_slot_back() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = Arc::clone(&slots).acquire_owned().await.unwrap();
        let (finish, finished) = oneshot::channel::<u8>();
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

    fn waits(app: &Cagents, card: CardId) -> bool {
        app.chat_ui
            .phases
            .get(&card)
            .expect("its start is under way")
            .waits_in_line()
    }

    #[test]
    fn only_chats_put_back_out_of_sight_line_up_until_they_are_shown() {
        let _busy = take_every_slot_for_test();
        let (mut app, hidden, session) = window_with_a_hidden_chat();
        let shown = app.workspace.focused().unwrap();
        assert!(app.workspace.visibility(hidden).is_none());

        for (card, intent, lines_up) in [
            (shown, chat::Intent::Restore, false),
            (hidden, chat::Intent::Resume, false),
            (hidden, chat::Intent::RestoreExisting, false),
            (hidden, chat::Intent::Restore, true),
        ] {
            let _start = app.start_chat(card, session.clone(), intent, None, false);
            assert_eq!(waits(&app, card), lines_up, "{intent:?}");
        }

        let _start = app.start_chat(hidden, session, chat::Intent::Restore, None, false);
        app.advance_start_line();
        assert!(waits(&app, hidden), "it is still out of sight");
        let item = WorkspaceCard::new(hidden, "Hidden", CardWidth::Fraction(0.5)).unwrap();
        let at = app.workspace.cards().len();
        let update = app.workspace.add_card(item, at, true).unwrap();
        drop(app.apply_viewport(update, false, DurableChange::None));
        assert!(!waits(&app, hidden), "its strip shows it now");
    }

    /// The first chat to connect shows that the daemon other chats name as
    /// their host still runs, so those have no provider to start.
    #[test]
    fn a_chat_whose_daemon_still_runs_does_not_wait() {
        let _busy = take_every_slot_for_test();
        let (mut app, hidden, mut session) = window_with_a_hidden_chat();
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("fixture-host"),
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        session.proof = Some(proof.clone());
        let _start = app.start_chat(hidden, session, chat::Intent::Restore, None, false);
        assert!(waits(&app, hidden), "nothing says yet that it runs");

        let mut running = saved_chat();
        running.proof = Some(proof);
        let first = add_hidden_chat(&mut app, running.clone());
        drop(app.start_chat(first, running.clone(), chat::Intent::Restore, None, false));
        let ready = ready_message_for_pending_switch(
            &app,
            first,
            chat::Snapshot {
                ready: true,
                session_id: running.launch.session_id.clone(),
                ..Default::default()
            },
        );
        drop(app.update(ready));
        assert!(!waits(&app, hidden));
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
}
