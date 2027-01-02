//! What the agent in a pane is doing, for every view that names it: the
//! worktrees page, a channel's members and the palette.
use super::*;
use crate::agent::{
    ActivityState, Provider,
    standing::{Evidence, Standing},
};

/// Whether a terminal still has a shell or an agent in it. One that ended,
/// or whose runtime failed, has nobody.
pub(super) fn terminal_occupied(session: &TerminalSession) -> bool {
    !terminal_ended(session) && !matches!(session.continuity, TerminalContinuity::Failed { .. })
}

/// What the rows that speak for a chat read of its runtime. The connection's
/// own thread changes some of it before the chat's next wake is handled, and
/// going off screen or coming back changes more. So whether a row is out of
/// date shows only against what it was last projected from, never by reading
/// the runtime before and after an update: see
/// [`Cagents::chat_row_outdated`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChatReading {
    connected: bool,
    /// Its provider ended.
    exited: bool,
    /// Its provider reports itself idle before it is up. Only a chat on
    /// screen has a snapshot that says so.
    coming_up: bool,
    stopping: bool,
    /// A turn runs in a chat that waits for usage, whose row leaves the wait
    /// out meanwhile.
    hides_wait: bool,
}

/// Whether the turn the agent works on was asked to stop. Only a chat on
/// screen has a current snapshot: another's may tell of a stop that is long
/// over.
fn stopping(runtime: &CardRuntime) -> bool {
    matches!(runtime, CardRuntime::Chat(runtime)
        if runtime.is_hydrated_live() && runtime.stopping_turn())
}

impl Cagents {
    /// Has the sidebar count the agents that are stopping as such.
    ///
    /// Every refresh of the rows does so, also one that projects nothing else.
    /// Where that reads something else of a chat than the last full projection
    /// did, the views no longer agree on it, so nothing the chat says next
    /// counts as projected until they are all projected again, not even what
    /// it said before.
    pub(super) fn mark_stopping(&mut self) {
        let readings: HashMap<_, _> = self.chat_readings().collect();
        for (card, projected) in &mut self.chat_ui.projected_readings {
            if projected.as_ref() != readings.get(card) {
                *projected = None;
            }
        }
        let stopping = readings
            .into_iter()
            .filter_map(|(card, reading)| reading.stopping.then_some(card))
            .collect();
        self.sidebar_state.set_stopping(stopping);
    }

    /// Updates `stopping` in `sidebar_state` for `cards` alone without scanning
    /// every mounted chat.
    pub(super) fn mark_stopping_for_cards(&mut self, cards: &[CardId]) {
        for &card in cards {
            let is_stopping = self.cards.get(&card).is_some_and(stopping);
            self.sidebar_state.set_card_stopping(card, is_stopping);
        }
    }

    /// Whether a turn runs in the `chat` in `card`, as its provider last said.
    /// Only a chat on screen is sent its turns. Of another the window hears
    /// just what its agent does, and its snapshot stays as it was when it left.
    pub(super) fn turn_runs(&self, card: CardId, chat: &chat_ui::Runtime) -> bool {
        if chat.is_hydrated_live() {
            chat.turn_runs()
        } else {
            self.sidebar_state
                .card_activity(card)
                .is_some_and(|activity| activity.state.is_unfinished())
        }
    }

    fn chat_readings(&self) -> impl Iterator<Item = (CardId, ChatReading)> + '_ {
        self.cards
            .iter()
            .filter_map(|(card, runtime)| Some((*card, self.chat_reading(*card, runtime)?)))
    }

    fn chat_reading(&self, card: CardId, runtime: &CardRuntime) -> Option<ChatReading> {
        let CardRuntime::Chat(chat) = runtime else {
            return None;
        };
        Some(ChatReading {
            connected: chat.is_connected_live(),
            exited: chat.latest_snapshot().exited,
            coming_up: chat.first_start_unfinished(),
            stopping: stopping(runtime),
            hides_wait: self.turn_runs(card, chat)
                && self.daemon_continues_after_limit(chat.session.id),
        })
    }

    /// Notes what the chats' rows are about to be projected from. The full
    /// projection does so before it reads any of it, so what the connection's
    /// thread changes meanwhile counts as not projected yet.
    pub(super) fn note_chat_readings(&mut self) {
        let mut readings = std::mem::take(&mut self.chat_ui.projected_readings);
        readings.clear();
        readings.extend(
            self.chat_readings()
                .map(|(card, reading)| (card, Some(reading))),
        );
        self.chat_ui.projected_readings = readings;
    }

    /// Notes what `cards`' rows are about to be projected from without scanning
    /// every mounted chat.
    pub(super) fn note_chat_readings_for_cards(&mut self, cards: &[CardId]) {
        for &card in cards {
            match self
                .cards
                .get(&card)
                .and_then(|runtime| self.chat_reading(card, runtime))
            {
                Some(reading) => {
                    self.chat_ui.projected_readings.insert(card, Some(reading));
                }
                None => {
                    self.chat_ui.projected_readings.remove(&card);
                }
            }
        }
    }

    /// Whether the rows that speak for the chat in `card` were projected from
    /// something else than its runtime says now.
    pub(super) fn chat_row_outdated(&self, card: CardId) -> bool {
        let now = self
            .cards
            .get(&card)
            .and_then(|runtime| self.chat_reading(card, runtime));
        self.chat_ui.projected_readings.get(&card).copied() != now.map(Some)
    }

    /// The agent in `card` and what it is doing, or `None` for a pane that
    /// holds none.
    pub(super) fn card_agent(&self, card: &CardState) -> Option<(Provider, Standing)> {
        let known = self.sidebar_state.card_evidence(card.id);
        let reported = self.sidebar_state.card_activity(card.id);
        let (provider, evidence) = match &card.kind {
            CardKind::Chat(session) => {
                let runtime = self.cards.get(&card.id);
                let reading = runtime.and_then(|runtime| self.chat_reading(card.id, runtime));
                // An automatic attempt to reconnect starts nothing: until it
                // succeeds, nobody can say what the agent does. For the moment
                // that it takes as a rule, what it did last stands.
                let quiet = self.chat_reconnects_quietly(card.id);
                let lost = !quiet && self.chat_out_of_reach(card.id);
                // A chat reports an unknown state once its provider ended,
                // and before it started. Its last snapshot still says so once
                // the connection went too.
                let ended = session.is_unstarted()
                    || known.activity == Some(ActivityState::Unknown)
                    || reading.is_some_and(|reading| reading.exited);
                // One this window has yet to open says nothing either way, and
                // one it won't open by itself isn't starting.
                let opening = !ended
                    && (matches!(runtime, None | Some(CardRuntime::Loading))
                        || self.chat_awaiting_admission(card.id)
                            && self.chat_opens_by_itself(card.id));
                let coming_up = !ended && reading.is_some_and(|reading| reading.coming_up);
                let starting =
                    !lost && !quiet && (opening || coming_up || self.chat_start_pending(card.id));
                let connected = reading.is_some_and(|reading| reading.connected);
                (
                    session.launch.provider,
                    Evidence {
                        stopping: reading.is_some_and(|reading| reading.stopping),
                        starting,
                        ended,
                        out_of_reach: lost
                            || known.activity.is_none() && !ended && !connected && !quiet,
                        ..known
                    },
                )
            }
            CardKind::Terminal(session) => {
                let provider = match reported {
                    Some(activity) => activity.provider,
                    None if terminal_occupied(session) => {
                        Provider::recognize_launch(&session.launch)?
                    }
                    None => return None,
                };
                // One saved by an earlier window is looked for first, and
                // runs nothing unless it is found.
                let looked_for = self.saved_terminal_status(card.id).map(|(_, busy)| busy);
                (
                    provider,
                    Evidence {
                        starting: self.pending_terminal_spawn(card.id) || looked_for == Some(true),
                        out_of_reach: self.terminal_rejoin_state(card.id).is_some()
                            || looked_for == Some(false),
                        ended: looked_for.is_none()
                            && self.saved_terminal_current(card.id).is_some(),
                        ..known
                    },
                )
            }
            _ => return None,
        };
        Some((provider, evidence.standing()))
    }

    /// Who a channel's row counts for `card`: its agent, a shell, or nobody.
    pub(super) fn channel_member(&self, card: &CardState) -> Option<sidebar::ChannelMember> {
        match (self.card_agent(card), &card.kind) {
            // A chat whose provider has not started, or has ended, has no one
            // to show, unless something is left to say of how it ended.
            (Some((_, Standing::NotRunning)), CardKind::Chat(_)) => None,
            (Some((_, Standing::Starting)), CardKind::Chat(_))
                if self
                    .sidebar_state
                    .card_activity(card.id)
                    .is_none_or(|activity| activity.state == ActivityState::Unknown) =>
            {
                None
            }
            (Some((provider, standing)), _) => {
                Some(sidebar::ChannelMember::Agent(provider, standing))
            }
            (None, CardKind::Terminal(session)) => {
                terminal_occupied(session).then_some(sidebar::ChannelMember::Terminal)
            }
            (None, _) => None,
        }
    }
}

#[cfg(test)]
mod tests;
