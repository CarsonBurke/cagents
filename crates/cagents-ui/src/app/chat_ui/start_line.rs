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

/// The attempt's side of its place in the line. Whatever takes the attempt
/// away, as a close does, drops this and lets the start through: a close
/// waits for its answer to end what it started.
pub(super) type Behind = oneshot::Sender<()>;

/// The start's side.
pub(super) struct Turn {
    let_through: oneshot::Receiver<()>,
    slots: Arc<Semaphore>,
}

fn slots() -> Arc<Semaphore> {
    application_capacity!(CONCURRENT)
}

fn line_up(slots: Arc<Semaphore>) -> (Behind, Turn) {
    let (behind, let_through) = oneshot::channel();
    (behind, Turn { let_through, slots })
}

impl Turn {
    /// Waits for a free slot, or for nothing more once it is let through,
    /// which takes none.
    pub(super) async fn come(self) -> Option<OwnedSemaphorePermit> {
        tokio::select! {
            biased;
            _ = self.let_through => None,
            slot = self.slots.acquire_owned() => slot.ok(),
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

impl Cagents {
    /// A place in the line for putting `card` back, unless it starts at once:
    /// it is on screen, somebody asked for it, or it can only join a provider
    /// that already runs.
    pub(super) fn line_up_chat(
        &self,
        card: CardId,
        intent: chat::Intent,
    ) -> Option<(Behind, Turn)> {
        (intent == chat::Intent::Restore && !self.shows_chat(card)).then(|| line_up(slots()))
    }

    /// Whether `card` belongs to what the reader looks at. A chat scrolled out
    /// of the strip on screen does: it is one gesture away.
    fn shows_chat(&self, card: CardId) -> bool {
        self.workspace.visibility(card).is_some()
            || self.chrome_ui.workspace_switcher_preview == Some(card)
            || self.quick_chat.shown_card() == Some(card)
    }

    /// Starts what came on screen while it stood in the line.
    pub(in crate::app) fn start_shown_chats(&mut self) {
        let shown = self
            .chat_ui
            .phases
            .iter()
            .filter(|(card, phase)| {
                matches!(phase, Phase::Starting(attempt) if attempt.behind.is_some())
                    && self.shows_chat(**card)
            })
            .map(|(card, _)| *card)
            .collect::<Vec<_>>();
        for card in shown {
            if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&card) {
                attempt.behind = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::FutureExt;

    /// The last of more than fit waits for a slot, or for its attempt to let
    /// it through, whichever comes first.
    #[tokio::test]
    async fn a_start_waits_for_a_slot_or_until_it_is_let_through() {
        let slots = Arc::new(Semaphore::new(1));
        let (_first, turn) = line_up(Arc::clone(&slots));
        let held = turn.come().await;
        assert!(held.is_some());

        let (behind, turn) = line_up(Arc::clone(&slots));
        let mut shown = Box::pin(turn.come());
        assert!(shown.as_mut().now_or_never().is_none(), "it stands behind");
        drop(behind);
        assert!(shown.await.is_none(), "let through, it takes no slot");

        let (_next, turn) = line_up(Arc::clone(&slots));
        let mut next = Box::pin(turn.come());
        assert!(next.as_mut().now_or_never().is_none());
        drop(held);
        assert!(next.await.is_some());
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

    fn stands_in_line(app: &Cagents, card: CardId) -> bool {
        app.chat_ui
            .attempt(card)
            .expect("its start is under way")
            .behind
            .is_some()
    }

    #[test]
    fn only_chats_put_back_out_of_sight_line_up_until_they_are_shown() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let shown = app.workspace.focused().unwrap();
        let hidden = CardId::new();
        assert!(app.workspace.visibility(hidden).is_none());

        for (card, intent, waits) in [
            (shown, chat::Intent::Restore, false),
            (hidden, chat::Intent::Resume, false),
            (hidden, chat::Intent::RestoreExisting, false),
            (hidden, chat::Intent::Restore, true),
        ] {
            drop(app.start_chat(card, saved_chat(), intent, None, false));
            assert_eq!(stands_in_line(&app, card), waits, "{intent:?}");
        }

        app.start_shown_chats();
        assert!(stands_in_line(&app, hidden), "it is still out of sight");
        app.chrome_ui.workspace_switcher_preview = Some(hidden);
        app.start_shown_chats();
        assert!(!stands_in_line(&app, hidden));
    }
}
