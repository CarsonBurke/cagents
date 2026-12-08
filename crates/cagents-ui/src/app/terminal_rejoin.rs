//! Terminals that lost their connection rejoin what the daemon still hosts.
//!
//! A terminal's client gives its connection up a few seconds after it drops,
//! and the pane's one recovery attempt follows at once, while whatever cut
//! it, a sleeping computer or a lost link to a device, is usually still in
//! the way. The pane then waits on Retry, though its process may run on
//! untouched. So once the daemon answers again, or the computer wakes, the
//! window looks for each such terminal and attaches to it if the same daemon
//! still hosts it.
//!
//! Rejoining is attach-only. It reaches only a daemon that already runs,
//! over a device's no-start bridge in a device window, and only the exact
//! terminal the pane was showing, as that daemon still hosts it. It never
//! starts a daemon or launches a command. A terminal that is gone keeps its
//! pane and Retry, since starting it again is the reader's decision.
use super::*;

/// After a wake the network may take a while to come back, and nothing else
/// says when it has. These are when the window looks again.
const AFTER_WAKE: [Duration; 2] = [Duration::from_secs(15), Duration::from_secs(60)];
/// How many terminals rejoin at once.
const CONCURRENT: usize = 4;

/// The terminals of one round of rejoining.
#[derive(Debug, Default)]
pub(super) struct Rejoins {
    /// Waiting their turn, in the order they go.
    queued: std::collections::VecDeque<CardId>,
    /// Rejoining now.
    in_flight: HashSet<CardId>,
}

impl Cagents {
    /// Whether `card` is a terminal pane that failed because its connection
    /// to the daemon was lost, and that nothing else is putting back.
    fn terminal_rejoins(&self, card: CardId) -> Option<TerminalSession> {
        let state = self.card_state(card)?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        let lost = state.existence.is_open()
            && session.continuity.live_proof().is_some()
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Failed(terminal_failure::Failure::Terminal(_)))
            )
            // The pane's connection, not its terminal, is what failed.
            && self.uncertain_terminal_proofs.contains_key(&card)
            && self.ended_terminal(card).is_none()
            && !self.terminal_start_in_flight(card)
            && !self.terminal_retry_pending(card)
            && !self.terminal_close_pending(card)
            && !self.pane_close_owned(card)
            && self.saved_terminal_current(card).is_none();
        lost.then(|| session.clone())
    }

    /// Attaches every terminal that lost its connection to what the daemon
    /// still hosts, the panes on screen first. A few go at once, as with
    /// chats, so a window full of terminals doesn't open a connection for
    /// each in the same instant; each answer starts the next. Each attempt
    /// is the only one for its pane in this round.
    pub(super) fn rejoin_lost_terminals(&mut self) -> Task<Message> {
        let mut lost = self
            .durable
            .cards
            .iter()
            .map(|state| state.id)
            .filter(|card| {
                !self.rejoining_terminals.queued.contains(card)
                    && !self.rejoining_terminals.in_flight.contains(card)
                    && self.terminal_rejoins(*card).is_some()
            })
            .collect::<Vec<_>>();
        lost.sort_by_key(|card| self.exposure(*card) != Exposure::Visible);
        self.rejoining_terminals.queued.extend(lost);
        self.pump_terminal_rejoins()
    }

    /// Starts queued rejoins while fewer than [`CONCURRENT`] are under way.
    /// A pane that something else took up meanwhile is passed over.
    fn pump_terminal_rejoins(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        while self.rejoining_terminals.in_flight.len() < CONCURRENT {
            let Some(card) = self.rejoining_terminals.queued.pop_front() else {
                break;
            };
            let Some(session) = self.terminal_rejoins(card) else {
                continue;
            };
            tracing::debug!(%card, terminal = %session.id, "rejoining a terminal that lost its connection");
            self.rejoining_terminals.in_flight.insert(card);
            self.begin_terminal_start(card);
            let sender = self.terminal_wake_tx.clone();
            let terminal = session.id;
            tasks.push(cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    attach_initial_terminal(card, session, sender)
                })
                .await
                .map_err(|error| format!("terminal worker join failed: {error}"))
                .and_then(|result| result);
                Message::TerminalRejoined {
                    card,
                    terminal,
                    result: result.map(Box::new),
                }
            }));
        }
        Task::batch(tasks)
    }

    /// The computer woke: look now, and again as its network comes back.
    pub(super) fn rejoin_lost_terminals_after_wake(&mut self) -> Task<Message> {
        let later = AFTER_WAKE.map(|delay| {
            cosmic::task::future(async move {
                tokio::time::sleep(delay).await;
                Message::RejoinLostTerminals
            })
        });
        Task::batch(std::iter::once(self.rejoin_lost_terminals()).chain(later))
    }

    /// A rejoin was answered. A terminal the daemon still hosted is back in
    /// its pane; any other answer leaves the pane as it was, with its Retry.
    pub(super) fn terminal_rejoined(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, String>,
    ) -> Task<Message> {
        self.rejoining_terminals.in_flight.remove(&card);
        let answered = self.answer_terminal_rejoin(card, terminal, result);
        Task::batch([answered, self.pump_terminal_rejoins()])
    }

    fn answer_terminal_rejoin(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, String>,
    ) -> Task<Message> {
        let still_lost = self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal),
        ) && matches!(self.cards.get(&card), Some(CardRuntime::Failed(_)))
            && !self.terminal_retry_pending(card)
            && !self.terminal_close_pending(card)
            && !self.pane_close_owned(card);
        match result {
            Ok(started) if still_lost => {
                tracing::debug!(%card, %terminal, "a terminal rejoined what its daemon still hosts");
                // The pane takes the attachment as a start of its own does.
                let visible = self.exposure(card) == Exposure::Visible;
                let residency = Residency::Hydrating {
                    epoch: unix_millis().max(1) as u64,
                };
                self.set_residency(card, residency.clone());
                self.lifecycle.register(
                    card,
                    if visible {
                        Exposure::Visible
                    } else {
                        Exposure::Offscreen
                    },
                    residency,
                    Instant::now(),
                );
                self.cards.insert(card, CardRuntime::Loading);
                self.resolve_notice(NoticeKey::TerminalStart(card));
                self.terminal_started(
                    card,
                    TerminalStartIntent::Background,
                    terminal,
                    Ok(*started),
                )
            }
            Ok(started) => {
                // The reader acted on the pane meanwhile; theirs stands.
                // Disconnecting this client never stops the terminal.
                self.retire_terminal_surface(started.handle, false);
                self.finish_terminal_start(card)
            }
            Err(reason) => {
                tracing::debug!(%card, %terminal, reason, "a terminal could not rejoin");
                self.finish_terminal_start(card)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::terminal_output_tests::{Peer, fixture};
    use super::*;

    /// `card`'s connection to its daemon is lost for good, as its client
    /// reports once it gives up, and the pane's own recovery failed too.
    fn lose(app: &mut Cagents, card: CardId, peer: &Peer) -> (TerminalSession, HostSessionProof) {
        let proof = peer.handle.proof().expect("an attached terminal");
        app.uncertain_terminal_proofs.insert(card, proof.clone());
        app.fail_runtime(
            card,
            "terminal connect to cagents daemon: daemon connection was lost".into(),
        );
        let CardKind::Terminal(session) = app.card_state(card).unwrap().kind.clone() else {
            panic!("a terminal card")
        };
        (session, proof)
    }

    fn answer(
        app: &mut Cagents,
        card: CardId,
        session: &TerminalSession,
        result: Result<Box<StartedTerminal>, String>,
    ) {
        app.begin_terminal_start(card);
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result,
        }));
        assert!(!app.terminal_start_in_flight(card), "the start is released");
    }

    /// A window full of terminals rejoins a few at a time, each answer
    /// starting the next, and none twice in one round.
    #[test]
    fn terminals_rejoin_a_few_at_a_time() {
        let (mut app, first, peer) = fixture();
        let (_, proof) = lose(&mut app, first, &peer);
        let template = app.card_state(first).unwrap().clone();
        let mut cards = vec![first];
        for _ in 0..CONCURRENT + 1 {
            let mut state = template.clone();
            state.id = CardId::new();
            let CardKind::Terminal(session) = &mut state.kind else {
                panic!("a terminal card")
            };
            session.id = TerminalId::new();
            let other = Peer::new(session.clone(), proof.clone());
            Arc::make_mut(&mut app.durable).cards.push(state.clone());
            app.cards
                .insert(state.id, CardRuntime::Terminal(other.handle.clone().into()));
            lose(&mut app, state.id, &other);
            cards.push(state.id);
        }
        assert!(
            cards
                .iter()
                .all(|card| app.terminal_rejoins(*card).is_some())
        );

        drop(app.rejoin_lost_terminals());
        let rejoining = &app.rejoining_terminals;
        assert_eq!(rejoining.in_flight.len(), CONCURRENT);
        assert_eq!(rejoining.queued.len(), cards.len() - CONCURRENT);
        // Looking again meanwhile adds nothing already on its way.
        drop(app.rejoin_lost_terminals());
        assert_eq!(
            app.rejoining_terminals.queued.len(),
            cards.len() - CONCURRENT
        );

        // Each answer starts the next.
        let answered = *app.rejoining_terminals.in_flight.iter().next().unwrap();
        let CardKind::Terminal(session) = app.card_state(answered).unwrap().kind.clone() else {
            panic!("a terminal card")
        };
        drop(app.update(Message::TerminalRejoined {
            card: answered,
            terminal: session.id,
            result: Err("fixture: not hosted".into()),
        }));
        assert_eq!(app.rejoining_terminals.in_flight.len(), CONCURRENT);
        assert_eq!(
            app.rejoining_terminals.queued.len(),
            cards.len() - CONCURRENT - 1
        );
        assert!(!app.rejoining_terminals.in_flight.contains(&answered));
    }

    #[test]
    fn a_terminal_that_lost_its_connection_rejoins_what_its_daemon_still_hosts() {
        let (mut app, card, peer) = fixture();
        let (session, proof) = lose(&mut app, card, &peer);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(
            app.terminal_rejoins(card).map(|session| session.id),
            Some(session.id)
        );

        let hosted = Peer::new(session.clone(), proof);
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        answer(&mut app, card, &session, Ok(Box::new(started)));
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Terminal(_))
        ));
        assert!(app.terminal_rejoins(card).is_none());
    }

    /// A terminal the daemon no longer hosts, or a daemon still out of
    /// reach, leaves the pane as it was: Retry is still the reader's.
    #[test]
    fn a_terminal_that_cannot_rejoin_keeps_its_pane_and_retry() {
        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        let notices = app.notices.entries.len();
        answer(
            &mut app,
            card,
            &session,
            Err("The terminal is no longer hosted".into()),
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(app.notices.entries.len(), notices, "nothing new is said");
        assert!(
            app.terminal_rejoins(card).is_some(),
            "the next reachability or wake looks again"
        );
    }

    /// Only a lost connection is rejoined. A pane that failed for another
    /// reason, or one the reader is already starting, is left to them.
    #[test]
    fn only_a_lost_connection_that_nothing_else_is_answering_rejoins() {
        let (mut app, card, peer) = fixture();
        let (session, proof) = lose(&mut app, card, &peer);
        app.uncertain_terminal_proofs.remove(&card);
        assert!(
            app.terminal_rejoins(card).is_none(),
            "it failed for its own reason"
        );

        app.uncertain_terminal_proofs.insert(card, proof.clone());
        app.begin_terminal_start(card);
        assert!(
            app.terminal_rejoins(card).is_none(),
            "a start of its own is out"
        );
        drop(app.finish_terminal_start(card));

        // The reader pressed Retry while the rejoin was out: theirs stands.
        app.cards.insert(card, CardRuntime::Loading);
        let hosted = Peer::new(session.clone(), proof);
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        answer(&mut app, card, &session, Ok(Box::new(started)));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    }
}
