//! A closed pane's terminal is released in the background.
//!
//! Close always closes. When the daemon can't release a pane's terminal as
//! the pane closes, because it can't be reached or can't say yet that the
//! terminal is gone, the pane goes anyway, and the window owes the daemon
//! that release. It keeps the debt with the workspace, so a restart still
//! pays it, and asks again, one terminal at a time: when the window opens,
//! once the daemon answers again, once the computer wakes, and, while a
//! release can't be made, again shortly and then once a minute.
//!
//! The release is the same identity-checked request the pane's Close made,
//! so it only ever ends the terminal that pane showed. A shared pane's
//! removal waits for it in the window's saved outbox, since other windows
//! drop the pane only once its terminal is released. If another window
//! runs the pane's terminal now, the pane stays closed here and stays there.
//!
//! A close that the registry won't take, as when another window changed the
//! pane meanwhile, closes the pane here only, the same way.
use super::*;
use crate::model::ReleasingTerminal;
use crate::workspace_model::removal::{TerminalCleanupAuthority, TerminalRemovalReceipt};

/// When the window asks again after a round in which a release couldn't be
/// made: soon after the first, as the daemon may just be coming back, then
/// once a minute.
const AGAIN: [Duration; 2] = [Duration::from_secs(15), Duration::from_secs(60)];

/// How a background release went.
#[derive(Debug, Clone)]
pub enum ReleaseOutcome {
    /// The daemon released the terminal or proved it gone, with its receipt
    /// for a shared pane's removal.
    Released(Option<TerminalRemovalReceipt>),
    /// Another window runs the pane's terminal now. It is left to that one.
    SourceChanged,
    /// Not released yet, for the reason given.
    NotYet(String),
}

/// The background releases under way, and the closes about to owe one.
#[derive(Debug, Default)]
pub(super) struct Releases {
    /// Releases owed by panes whose removal has not committed yet. Each is
    /// owed once its pane is gone, and dropped if the pane stays.
    staged: HashMap<CardId, ReleasingTerminal>,
    /// Panes that close here only, leaving the registry and the daemon as
    /// they are, until their removal commits or is given up.
    here_only: HashSet<CardId>,
    /// The release being asked for now.
    in_flight: Option<CardId>,
    /// Releases asked for in this round that couldn't be made.
    missed: HashSet<CardId>,
    /// Rounds in a row that ended with a release still owed.
    misses: usize,
    /// The instant the timer that is out fires.
    due: Option<Instant>,
}

impl Cagents {
    /// What `card`'s Close owes the terminal it held, should the daemon not
    /// release it now.
    pub(super) fn owed_release(
        &self,
        card: CardId,
        source: TerminalSession,
        proof: Option<HostSessionProof>,
        allow_active: bool,
        leave: Vec<crate::upgrade::UnreadableProcess>,
    ) -> ReleasingTerminal {
        ReleasingTerminal {
            card,
            source,
            proof,
            authority: Some(self.terminal_cleanup_authority(card)),
            last_worker: None,
            probe_only: false,
            allow_active,
            leave,
        }
    }

    /// Closes `card` now and owes its terminal `release`: the window asks
    /// the daemon for it in the background, and a shared pane's removal
    /// waits for it.
    pub(super) fn close_pane_releasing_later(
        &mut self,
        card: CardId,
        release: ReleasingTerminal,
    ) -> Task<Message> {
        if matches!(
            release.authority,
            Some(TerminalCleanupAuthority::Shared { .. })
        ) {
            self.hold_shared_removal_for_release(card);
        }
        self.terminal_releases.staged.insert(card, release);
        self.closed_terminal_cards.insert(card);
        self.request_card_removal(card)
    }

    /// Closes `card` here only: the registry keeps what it shows, and the
    /// daemon what it runs, for the windows that show it still.
    pub(super) fn close_pane_here(&mut self, card: CardId) -> Task<Message> {
        self.shared_views.removals.remove(&card);
        self.terminal_releases.here_only.insert(card);
        self.closed_terminal_cards.insert(card);
        self.request_card_removal(card)
    }

    /// Whether `card` is closing here only.
    pub(super) fn closes_here_only(&self, card: CardId) -> bool {
        self.terminal_releases.here_only.contains(&card)
    }

    /// Whether the window still owes the daemon the release of the terminal
    /// `card` held.
    pub(super) fn terminal_release_owed(&self, card: CardId) -> bool {
        self.durable
            .releasing_terminals
            .iter()
            .any(|release| release.card == card)
    }

    /// `card`'s removal committed: the release its close staged is owed now,
    /// and kept with the workspace. A pane closed here only says where it
    /// stays.
    pub(super) fn commit_terminal_release(&mut self, card: CardId) -> Task<Message> {
        if self.terminal_releases.here_only.remove(&card) && self.listed_in_registry(card) {
            let title = self
                .card_state(card)
                .map(|state| self.card_display_title(state).to_owned());
            self.notices.record(TransientNotice::warning(
                super::shared_views::pane_closed_here_kept_elsewhere(title.as_deref()),
            ));
        }
        let Some(release) = self.terminal_releases.staged.remove(&card) else {
            return Task::none();
        };
        let releasing = &mut Arc::make_mut(&mut self.durable).releasing_terminals;
        releasing.retain(|owed| owed.card != card);
        releasing.push(release);
        // It was asked for just now, so the next look waits a little.
        if self.terminal_releases.due.is_none() && self.terminal_releases.in_flight.is_none() {
            self.arm_terminal_release(AGAIN[0])
        } else {
            Task::none()
        }
    }

    /// `card`'s removal was given up, so it owes nothing.
    pub(super) fn drop_staged_terminal_release(&mut self, card: CardId) {
        self.terminal_releases.staged.remove(&card);
        self.terminal_releases.here_only.remove(&card);
    }

    /// Lets Close go ahead on a pane whose shared removal couldn't be
    /// captured, as one whose views haven't answered yet, or that another
    /// window changed meanwhile. A pane no view shows closes as this
    /// window's own. One a view shows closes here only, and stays where it
    /// shows. Before the views have answered, an ended terminal closes here
    /// and its release waits for them; a running one, which Close would have
    /// to stop, waits for them too, and its pane stays.
    pub(super) fn close_despite_refused_capture(&mut self, card: CardId) -> bool {
        let Some(state) = self.card_state(card) else {
            return false;
        };
        if matches!(state.kind, CardKind::Chat(_)) {
            return false;
        }
        let ended = self.ended_terminal(card).cloned();
        let terminal = matches!(state.kind, CardKind::Terminal(_));
        match self.release_authority_once_known(card) {
            Some(Some(_)) => {
                self.shared_views.removals.insert(card, None);
            }
            Some(None) => {
                self.shared_views.removals.remove(&card);
                self.terminal_releases.here_only.insert(card);
            }
            None if !terminal => {
                self.shared_views.removals.remove(&card);
                self.terminal_releases.here_only.insert(card);
            }
            None => {
                let Some(session) = ended else {
                    return false;
                };
                let mut release = self.owed_release(card, session, None, true, Vec::new());
                release.authority = None;
                self.shared_views.removals.remove(&card);
                self.terminal_releases.here_only.insert(card);
                self.terminal_releases.staged.insert(card, release);
            }
        }
        if self
            .status
            .as_ref()
            .is_some_and(|notice| notice.message == super::shared_views::PANE_KEPT)
        {
            self.status = None;
        }
        true
    }

    /// Asks for the releases the window owes, from the first: as the window
    /// opens, once the daemon answers again, and once the computer wakes.
    pub(super) fn release_owed_terminals(&mut self) -> Task<Message> {
        self.terminal_releases.missed.clear();
        self.terminal_releases.misses = 0;
        self.next_terminal_release()
    }

    /// Asks for the next release owed that this round hasn't asked for yet.
    /// One goes at a time. Once every release has been asked for, a round
    /// that left any owed looks again after a while.
    fn next_terminal_release(&mut self) -> Task<Message> {
        if self.terminal_releases.in_flight.is_some() {
            return Task::none();
        }
        loop {
            let Some(release) = self
                .durable
                .releasing_terminals
                .iter()
                .find(|release| !self.terminal_releases.missed.contains(&release.card))
                .cloned()
            else {
                return self.terminal_release_round_ended();
            };
            let authority = match release.authority.clone() {
                Some(authority) => authority,
                None => match self.release_authority_once_known(release.card) {
                    Some(Some(authority)) => authority,
                    // Its views haven't answered yet; the release pass asks
                    // again once they have.
                    None => {
                        self.terminal_releases.missed.insert(release.card);
                        continue;
                    }
                    // Another window shows it: nothing here to release.
                    Some(None) => {
                        self.forget_terminal_release(release.card);
                        continue;
                    }
                },
            };
            self.terminal_releases.in_flight = Some(release.card);
            let card = release.card;
            let terminal = release.source.id;
            return cosmic::task::future(async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    super::terminal_close::release_owed_terminal(&release, &authority)
                })
                .await
                .unwrap_or_else(|error| ReleaseOutcome::NotYet(error.to_string()));
                Message::TerminalReleased {
                    card,
                    terminal,
                    outcome,
                }
            });
        }
    }

    /// Whether a pane closed before its views answered was this window's
    /// alone, once they have: `None` while they haven't; `Some(None)` when
    /// a view shows it, so another window may run it; else what releases it.
    /// A pane the window still holds as possibly shared, or whose creation
    /// is still on its way to the registry, isn't known to be its own yet.
    fn release_authority_once_known(
        &self,
        card: CardId,
    ) -> Option<Option<TerminalCleanupAuthority>> {
        if self.shared_registry_connecting()
            || self.shared_views.registry_unavailable
            || self.shared_views_startup_hold().is_some()
        {
            return None;
        }
        if self.listed_in_registry(card) {
            return Some(None);
        }
        if self.registry_may_list(card) {
            return None;
        }
        Some(Some(TerminalCleanupAuthority::Local))
    }

    /// A release the daemon answered, or that couldn't reach it.
    pub(super) fn terminal_released(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        outcome: ReleaseOutcome,
    ) -> Task<Message> {
        if self.terminal_releases.in_flight == Some(card) {
            self.terminal_releases.in_flight = None;
        }
        let owed = self
            .durable
            .releasing_terminals
            .iter()
            .any(|release| release.card == card && release.source.id == terminal);
        if owed {
            match outcome {
                ReleaseOutcome::Released(receipt) => {
                    if !self.complete_held_removal(card, receipt) {
                        // Released, but the registry holds another source
                        // for the pane now: it stays there.
                        self.report_closed_here_only(card);
                    }
                    self.forget_terminal_release(card);
                }
                ReleaseOutcome::SourceChanged => {
                    self.settle_held_removal(card);
                    self.report_closed_here_only(card);
                    self.forget_terminal_release(card);
                }
                ReleaseOutcome::NotYet(reason) => {
                    tracing::info!(%card, %reason, "a closed pane's terminal isn't released yet");
                    self.terminal_releases.missed.insert(card);
                }
            }
        }
        self.next_terminal_release()
    }

    /// The registry may show a pane this window closed, as another window
    /// runs it now.
    fn report_closed_here_only(&mut self, card: CardId) {
        if !self.listed_in_registry(card) {
            return;
        }
        let title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned());
        self.notices.record(TransientNotice::warning(
            super::shared_views::pane_closed_here_kept_elsewhere(title.as_deref()),
        ));
    }

    /// Drops what the window owed `card`'s terminal, and saves that.
    fn forget_terminal_release(&mut self, card: CardId) {
        Arc::make_mut(&mut self.durable)
            .releasing_terminals
            .retain(|release| release.card != card);
        self.persist();
    }

    /// Every release owed has been asked for once. One that couldn't be made
    /// is asked for again shortly, then once a minute.
    fn terminal_release_round_ended(&mut self) -> Task<Message> {
        if self.durable.releasing_terminals.is_empty() {
            self.terminal_releases.misses = 0;
            self.terminal_releases.due = None;
            return Task::none();
        }
        let after = AGAIN[self.terminal_releases.misses.min(AGAIN.len() - 1)];
        self.terminal_releases.misses += 1;
        if self.terminal_releases.due.is_some() {
            return Task::none();
        }
        self.arm_terminal_release(after)
    }

    fn arm_terminal_release(&mut self, after: Duration) -> Task<Message> {
        let due = Instant::now() + after;
        self.terminal_releases.due = Some(due);
        cosmic::task::future(async move {
            tokio::time::sleep_until(due.into()).await;
            Message::TerminalReleaseDue(due)
        })
    }

    /// The timer armed for `due` fired. One that a later arming replaced
    /// still fires, and has nothing left to do.
    pub(super) fn terminal_release_due(&mut self, due: Instant) -> Task<Message> {
        if self.terminal_releases.due != Some(due) {
            return Task::none();
        }
        self.terminal_releases.due = None;
        self.terminal_releases.missed.clear();
        self.next_terminal_release()
    }

    /// Whether a release is owed, which the wake watch waits on.
    pub(super) fn terminal_releases_owed(&self) -> bool {
        !self.durable.releasing_terminals.is_empty()
    }

    /// The pane whose terminal's release is being asked for now.
    #[cfg(test)]
    pub(super) fn terminal_release_in_flight(&self) -> Option<CardId> {
        self.terminal_releases.in_flight
    }
}

#[cfg(test)]
mod tests {
    use super::super::terminal_close::tests::retry_close_fixture;
    use super::*;
    use crate::workspace_model::removal::TerminalCleanupAuthority;

    fn owed(app: &Cagents, card: CardId) -> Option<&ReleasingTerminal> {
        app.durable
            .releasing_terminals
            .iter()
            .find(|release| release.card == card)
    }

    fn source(app: &Cagents, card: CardId) -> TerminalSession {
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            unreachable!();
        };
        session.clone()
    }

    /// An ended terminal pane whose Close won't ask, its release under way.
    fn releasing_ended_pane() -> (Cagents, CardId, TerminalSession) {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let session = source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.completed_release, Some(card));
        (app, card, session)
    }

    fn release_fails(app: &mut Cagents, card: CardId, session: &TerminalSession) {
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: session.clone(),
            allow_active: true,
            result: Err("the daemon went away".into()),
        }));
    }

    /// A release that fails as the pane closes doesn't keep the pane: it
    /// closes at once, and the window owes the release in its saved state,
    /// asking again until the daemon releases the terminal.
    #[test]
    fn a_failed_release_is_owed_until_the_daemon_releases_it() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        assert!(app.terminal_releases.staged.contains_key(&card));
        assert!(
            owed(&app, card).is_none(),
            "not owed before the pane is gone"
        );
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.terminal_releases.staged.is_empty());
        let release = owed(&app, card).expect("its release is owed").clone();
        assert_eq!(release.source, session);
        assert_eq!(release.proof, None);
        assert_eq!(release.authority, Some(TerminalCleanupAuthority::Local));
        assert!(release.allow_active);
        assert!(app.terminal_releases_owed(), "the wake watch waits on it");
        // Saved with the workspace, so a restart still pays it.
        let saved: crate::model::WorkspaceState =
            serde_json::from_value(serde_json::to_value(&*app.durable).unwrap()).unwrap();
        assert_eq!(saved.releasing_terminals, vec![release]);
        // It was asked for just now, so the next ask waits a little.
        assert_eq!(app.terminal_releases.in_flight, None);
        let due = app.terminal_releases.due.expect("asked again later");

        // Asked again, it isn't released yet: it stays owed, and is asked
        // for again later.
        drop(app.terminal_release_due(due));
        assert_eq!(app.terminal_releases.in_flight, Some(card));
        assert!(app.terminal_releases.due.is_none());
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::NotYet("the daemon can't be reached".into()),
        }));
        assert!(owed(&app, card).is_some(), "NotYet keeps it");
        assert_eq!(app.terminal_releases.in_flight, None);
        let again = app.terminal_releases.due.expect("a retry is armed");
        assert_eq!(app.terminal_releases.misses, 1);
        // A timer a later arming replaced does nothing.
        drop(app.terminal_release_due(again - Duration::from_secs(1)));
        assert_eq!(app.terminal_releases.in_flight, None);

        // A release for a terminal it doesn't owe changes nothing.
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: TerminalId::new(),
            outcome: ReleaseOutcome::Released(None),
        }));
        assert!(owed(&app, card).is_some());

        drop(app.terminal_release_due(again));
        assert_eq!(app.terminal_releases.in_flight, Some(card));
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::Released(None),
        }));
        assert!(owed(&app, card).is_none(), "released, it is owed no more");
        assert!(!app.terminal_releases_owed());
        assert_eq!(app.terminal_releases.in_flight, None);
        assert_eq!(app.terminal_releases.due, None, "nothing is left to ask");
        assert!(app.notices.entries.is_empty(), "a release paid is not news");
    }

    /// One release goes at a time: a pass started while one is in flight
    /// sends nothing more.
    #[test]
    fn owed_releases_are_asked_for_one_at_a_time() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let mut second = owed(&app, card).unwrap().clone();
        second.card = CardId::new();
        second.source.id = TerminalId::new();
        Arc::make_mut(&mut app.durable)
            .releasing_terminals
            .push(second.clone());
        drop(app.release_owed_terminals());
        assert_eq!(app.terminal_releases.in_flight, Some(card));
        drop(app.release_owed_terminals());
        assert_eq!(
            app.terminal_releases.in_flight,
            Some(card),
            "nothing else goes"
        );
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::NotYet("not yet".into()),
        }));
        assert_eq!(
            app.terminal_releases.in_flight,
            Some(second.card),
            "the next one goes once the first has answered"
        );
    }

    /// A removal given up owes nothing: the release its close staged goes
    /// with it, and the pane is back as it was.
    #[test]
    fn abandoning_a_removal_drops_its_staged_release() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        assert!(app.terminal_releases.staged.contains_key(&card));
        app.abandon_removal(card);
        assert!(app.terminal_releases.staged.is_empty());
        assert!(!app.closes_here_only(card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.card(card).is_some());
        assert!(owed(&app, card).is_none());
        assert!(!app.terminal_releases_owed());
    }

    /// A restored ended terminal whose views have not answered yet.
    fn restored_ended_terminal() -> (Cagents, CardId) {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let identity = uuid::Uuid::new_v4();
        app.workspace_model.identity = identity;
        Arc::make_mut(&mut app.durable).workspace_model_identity = Some(identity);
        app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
        (app, card)
    }

    /// A shared capture that can't be made no longer refuses Close. Once
    /// the views have answered, a pane none of them lists closes as this
    /// window's own, so its terminal is released as it closes.
    #[test]
    fn a_refused_capture_of_an_unlisted_pane_closes_as_local() {
        let (mut app, card) = restored_ended_terminal();
        drop(app.release_held_terminals());
        assert!(!app.listed_in_registry(card));
        assert!(app.close_despite_refused_capture(card));
        assert!(!app.closes_here_only(card));
        assert!(matches!(app.shared_views.removals.get(&card), Some(None)));
        assert_eq!(
            app.terminal_cleanup_authority(card),
            TerminalCleanupAuthority::Local
        );
        assert!(app.terminal_releases.staged.is_empty());
    }

    /// Before the views have answered, an ended terminal closes here, its
    /// release waiting for them; a running one, which Close would have to
    /// stop, waits for them too, and its pane stays.
    #[test]
    fn a_refused_capture_before_the_views_answer_closes_only_an_ended_terminal() {
        let (mut app, card) = restored_ended_terminal();
        assert!(app.shared_views.held_ended.contains(&card));
        assert!(app.close_despite_refused_capture(card));
        assert!(app.closes_here_only(card));
        let staged = app.terminal_releases.staged.get(&card).expect("staged");
        assert_eq!(staged.authority, None, "decided once the views answer");
        assert_eq!(staged.source, source(&app, card));

        // A restored window whose registry hasn't answered yet.
        let (mut app, card) = retry_close_fixture();
        Arc::make_mut(&mut app.durable).workspace_model_identity = Some(uuid::Uuid::new_v4());
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
        assert!(app.shared_views_startup_hold().is_some());
        assert!(!app.close_despite_refused_capture(card));
        assert!(!app.closes_here_only(card));
        assert!(app.terminal_releases.staged.is_empty());
    }
}
