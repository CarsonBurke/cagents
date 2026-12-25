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

/// Whether the turn the agent works on was asked to stop. Only a chat on
/// screen has a current snapshot: another's may tell of a stop that is long
/// over.
fn stopping(runtime: &CardRuntime) -> bool {
    matches!(runtime, CardRuntime::Chat(runtime)
        if runtime.is_hydrated_live() && runtime.stopping_turn())
}

impl Cagents {
    /// Has the sidebar count the agents that are stopping as such.
    pub(super) fn mark_stopping(&mut self) {
        let cards = self
            .cards
            .iter()
            .filter(|(_, runtime)| stopping(runtime))
            .map(|(card, _)| *card)
            .collect();
        self.sidebar_state.set_stopping(cards);
    }

    /// The agent in `card` and what it is doing, or `None` for a pane that
    /// holds none.
    pub(super) fn card_agent(&self, card: &CardState) -> Option<(Provider, Standing)> {
        let known = self.sidebar_state.card_evidence(card.id);
        let reported = self.sidebar_state.card_activity(card.id);
        let (provider, evidence) = match &card.kind {
            CardKind::Chat(session) => {
                let runtime = self.cards.get(&card.id);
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
                    || matches!(runtime, Some(CardRuntime::Chat(runtime))
                        if runtime.latest_snapshot().exited);
                // One this window has yet to open says nothing either way, and
                // one it won't open by itself isn't starting.
                let opening = !ended
                    && (matches!(runtime, None | Some(CardRuntime::Loading))
                        || self.chat_awaiting_admission(card.id)
                            && self.chat_opens_by_itself(card.id));
                // Its provider reports itself idle before it is up. Only a chat
                // on screen has a snapshot that says so.
                let coming_up = !ended
                    && matches!(runtime, Some(CardRuntime::Chat(runtime))
                        if runtime.is_hydrated_live()
                            && runtime.first_start_unfinished());
                let starting =
                    !lost && !quiet && (opening || coming_up || self.chat_start_pending(card.id));
                let connected = matches!(runtime, Some(CardRuntime::Chat(runtime))
                    if runtime.is_connected_live());
                (
                    session.launch.provider,
                    Evidence {
                        stopping: runtime.is_some_and(stopping),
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
