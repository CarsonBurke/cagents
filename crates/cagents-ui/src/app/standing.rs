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

impl Cagents {
    /// The agent in `card` and what it is doing, or `None` for a pane that
    /// holds none.
    pub(super) fn card_agent(&self, card: &CardState) -> Option<(Provider, Standing)> {
        let known = self.sidebar_state.card_evidence(card.id);
        let reported = self.sidebar_state.card_activity(card.id);
        let (provider, evidence) = match &card.kind {
            CardKind::Chat(session) => {
                let starting = self.chat_start_pending(card.id)
                    || matches!(self.cards.get(&card.id), Some(CardRuntime::Loading));
                // A chat reports an unknown state once its provider ended,
                // and before it started. Its last snapshot still says so once
                // the connection went too.
                let ended = session.is_unstarted()
                    || known.activity == Some(ActivityState::Unknown)
                    || matches!(self.cards.get(&card.id), Some(CardRuntime::Chat(runtime))
                        if runtime.latest_snapshot().exited);
                (
                    session.launch.provider,
                    Evidence {
                        starting,
                        ended,
                        // One that reported nothing here is one this window
                        // has no connection to.
                        out_of_reach: self.chat_out_of_reach(card.id)
                            || known.activity.is_none() && !ended,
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
                (
                    provider,
                    Evidence {
                        starting: self.pending_terminal_spawn(card.id),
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
        match &card.kind {
            // A chat whose provider has not started, or has ended, has no one
            // to show. One whose connection is being restored may be at work.
            CardKind::Chat(_)
                if self
                    .sidebar_state
                    .card_activity(card.id)
                    .is_none_or(|activity| activity.state == ActivityState::Unknown)
                    && !self.chat_out_of_reach(card.id) =>
            {
                None
            }
            CardKind::Terminal(session) => match self.card_agent(card) {
                Some((provider, standing)) => {
                    Some(sidebar::ChannelMember::Agent(provider, standing))
                }
                None => terminal_occupied(session).then_some(sidebar::ChannelMember::Terminal),
            },
            _ => self
                .card_agent(card)
                .map(|(provider, standing)| sidebar::ChannelMember::Agent(provider, standing)),
        }
    }
}

#[cfg(test)]
mod tests;
