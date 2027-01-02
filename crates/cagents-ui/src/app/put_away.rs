//! Tabs closed while their chat carries on.
//!
//! Closing a tab never stops an agent at work. A chat that is running,
//! scheduled, or has news the person hasn't seen only loses its tab: it keeps
//! its place in the channel and still marks its row in the sidebar as at work
//! or asking, while the row's icon and number are the tabs'. The tab stays
//! closed while the person goes about the channel. A press on the row brings
//! it back only when the chat asks them something, has news they haven't
//! read, or is all that is left there; the row's menu brings back the rest,
//! as do a notification, search and Reopen closed pane. A chat that is done
//! and seen closes as it always did. Ending one that still works is its own
//! action, End chat. One this window can't ask about for now, as while its
//! connection is lost or its projects load, may be at work, so it only loses
//! its tab too.
//!
//! A chat that waits for the person, or did when this window last heard from
//! it, goes no further without them, and closing its tab is their answer: it
//! ends as by End chat, which asks first. Without a tab it would go on
//! counting as waiting for them, and Next decision would bring back what they
//! just closed.
//!
//! Which tabs are away belongs to this window and is saved with it. The strip
//! still holds the pane, hidden as a closing one is, so everything that counts
//! or files a channel's panes finds it where it was.
use super::*;
use crate::agent::ActivityState;
use crate::model::{ChannelId, ProjectChannel};

#[derive(Default)]
pub(super) struct State {
    /// The panes without a tab, in the order they were put away.
    cards: Vec<Away>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Away {
    card: CardId,
    /// The closed panes this window could reopen by then. Reopen closed pane
    /// takes any other as closed after this tab.
    closed_before: Vec<CardId>,
}

/// Whether an agent in `state` still has something running or to come.
const fn goes_on(state: ActivityState) -> bool {
    !matches!(state, ActivityState::Idle | ActivityState::Unknown)
}

impl State {
    pub(super) fn restore(&mut self, cards: Vec<CardId>) {
        self.cards = cards
            .into_iter()
            .map(|card| Away {
                card,
                closed_before: Vec::new(),
            })
            .collect();
    }

    pub(super) fn cards(&self) -> impl DoubleEndedIterator<Item = CardId> + '_ {
        self.cards.iter().map(|away| away.card)
    }

    pub(super) fn holds(&self, card: CardId) -> bool {
        self.cards().any(|away| away == card)
    }

    /// Takes `card` off the list, as its tab comes back or it ends.
    pub(super) fn remove(&mut self, card: CardId) -> bool {
        let held = self.holds(card);
        self.cards.retain(|away| away.card != card);
        held
    }

    /// Counts `card`, which just closed, as closed after every tab here, even
    /// when it had closed before.
    pub(super) fn note_closed(&mut self, card: CardId) {
        for away in &mut self.cards {
            away.closed_before.retain(|closed| *closed != card);
        }
    }
}

impl Cagents {
    /// Whether closing `card`'s tab leaves it going, rather than ending it as
    /// it always did.
    fn keeps_going(&self, card: CardId) -> bool {
        let Some(state) = self.card_state(card) else {
            return false;
        };
        if !state.existence.is_open()
            || self.closes_out_of_sight(card)
            || self.pane_close_owned(card)
            || self.shared_views.quarantined.contains(&card)
            || self.is_retained_chat_copy(card)
            || self.pane_transfer_pending(card)
        {
            return false;
        }
        if self.agent_waits_on_person(card) {
            return false;
        }
        let activity = self
            .sidebar_state
            .card_activity(card)
            .map(|activity| activity.state);
        match &state.kind {
            // A terminal stays only while its agent is known to be at work;
            // any other one ends or asks as it always did.
            CardKind::Terminal(_) if !self.chat_has_parked_runtime(card) => {
                activity.is_some_and(|state| {
                    goes_on(state)
                        && !matches!(state, ActivityState::LeftRunning | ActivityState::Scheduled)
                })
            }
            CardKind::Chat(_)
                if !self.chat_has_parked_runtime(card)
                    && self.blocked_draft_discard(card).is_none()
                    && !self.chat_close_owned(card)
                    && !self.holds_reopen(card)
                    && !self.reopen_pending(card)
                    && (!self.chat_awaiting_admission(card) || self.chat_awaits_its_view(card)) =>
            {
                self.chat_goes_on(card)
                    // The one in front is being looked at.
                    || (self.sidebar_state.has_card_update(card)
                        && self.workspace.focused() != Some(card))
            }
            _ => false,
        }
    }

    /// Whether the chat on `card` has something running or waiting, or may
    /// have, as this window hasn't heard from it yet.
    pub(super) fn chat_goes_on(&self, card: CardId) -> bool {
        self.sidebar_state
            .card_activity(card)
            .is_some_and(|activity| goes_on(activity.state))
            || self.chat_working_session(card).is_some()
            // Its messages wait here to be sent, or it continues by itself
            // once there is usage again.
            || matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.sends_while_hidden() || runtime.goes_on_after_limit())
            || self.chat_state_unheard(card)
    }

    /// The chat whose tab was closed last, if that was after the pane at
    /// `reopenable` in the closed ones ended.
    pub(super) fn last_put_away(&self, reopenable: Option<usize>) -> Option<CardId> {
        let away = self
            .put_away
            .cards
            .iter()
            .rfind(|away| self.is_put_away(away.card))?;
        reopenable
            .is_none_or(|at| away.closed_before.contains(&self.recently_closed[at].0.id))
            .then_some(away.card)
    }

    /// Whether `card` has no tab and goes on, so that only ending it closes it.
    pub(super) fn only_ending_closes(&self, card: CardId) -> bool {
        self.is_put_away(card) && self.keeps_going(card)
    }

    /// Whether `card` runs an agent, natively or in a terminal, which End chat
    /// ends.
    pub(super) fn holds_agent(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|state| match &state.kind {
                CardKind::Chat(_) => true,
                CardKind::Terminal(session) => {
                    self.sidebar_state.card_activity(card).is_some()
                        || crate::agent::Provider::recognize_launch(&session.launch).is_some()
                }
                _ => false,
            })
    }

    /// Whether this window is still connecting to a chat that was started
    /// before, and hasn't heard whether it is at work.
    fn chat_state_unheard(&self, card: CardId) -> bool {
        (matches!(self.cards.get(&card), Some(CardRuntime::Loading))
            || self.chat_opens_to_page(card))
            && self.card_state(card).is_some_and(
                |state| matches!(&state.kind, CardKind::Chat(session) if !session.is_unstarted()),
            )
            && self
                .sidebar_state
                .card_activity(card)
                .is_none_or(|activity| activity.state == ActivityState::Unknown)
    }

    /// Closes only `card`'s tab when its chat still has something going.
    /// `None` leaves the close to end the pane.
    pub(super) fn put_away(&mut self, card: CardId) -> Option<Task<Message>> {
        self.keeps_going(card).then(|| self.hide_tabs(&[card]))
    }

    /// Closes the tabs of a group of panes.
    pub(super) fn close_tabs(&mut self, cards: Vec<CardId>) -> Task<Message> {
        let (away, ending): (Vec<_>, Vec<_>) =
            cards.into_iter().partition(|card| self.keeps_going(*card));
        let mut tasks = Vec::new();
        if !away.is_empty() {
            tasks.push(self.hide_tabs(&away));
        }
        for card in ending {
            tasks.push(self.begin_card_close(card));
            self.held_close_is_of_tab(card);
        }
        Task::batch(tasks)
    }

    fn hide_tabs(&mut self, cards: &[CardId]) -> Task<Message> {
        // One closed in a channel the person has since left empties nothing.
        let on_screen = self.workspace.shown().any(|shown| cards.contains(&shown));
        let mut tasks: Vec<_> = cards.iter().map(|card| self.hide_tab(*card)).collect();
        if on_screen {
            tasks.push(self.leave_emptied_strip());
        }
        tasks.push(self.save_window_view_soon());
        Task::batch(tasks)
    }

    /// Takes `card`'s tab out of the strip on screen, or its slot out of the
    /// workspace.
    fn hide_tab(&mut self, card: CardId) -> Task<Message> {
        self.put_away.remove(card);
        let closed_before = self
            .recently_closed
            .iter()
            .map(|(closed, _)| closed.id)
            .collect();
        self.put_away.cards.push(Away {
            card,
            closed_before,
        });
        if self.slots_shown() {
            return if self.is_workspace_slot(card) {
                self.handle_slots(slots::Action::Remove(card))
            } else {
                Task::none()
            };
        }
        let Ok(update) = self.workspace.hide_card(card) else {
            return Task::none();
        };
        self.settle_hidden_pane(card, update)
    }

    /// With no tab left in the channel, the window goes to the nearest of the
    /// project's channels that still shows one, as it does when a channel's
    /// last pane ends. With none, it stays.
    fn leave_emptied_strip(&mut self) -> Task<Message> {
        if self.slots_shown() || self.workspace.shown().next().is_some() {
            return Task::none();
        }
        let next = self
            .durable
            .active_channel
            .and_then(|id| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
            })
            .and_then(|channel| self.nearest_channel_with_a_tab(channel));
        let Some(next) = next else {
            return Task::none();
        };
        self.select_sidebar_rows(
            sidebar::SelectionRow::Channel(next),
            sidebar::SelectionIntent::Navigate,
        );
        self.navigate_to_channel(next)
    }

    /// Whether `channel`'s row shows `card` in its icon and number: they are
    /// those of the tabs the channel shows or, with none, of the chat that
    /// opening it brings back.
    pub(super) fn row_counts(&self, channel: &ProjectChannel, card: CardId) -> bool {
        if self.closes_out_of_sight(card) {
            return false;
        }
        !self.put_away.holds(card) || self.neediest_in_emptied(channel) == Some(card)
    }

    /// Whether `channel` has an open pane with a tab.
    pub(super) fn channel_shows_a_tab(&self, channel: &ProjectChannel) -> bool {
        channel.cards.iter().any(|card| {
            !self.put_away.holds(*card)
                && !self.closes_out_of_sight(*card)
                && self
                    .card_state(*card)
                    .is_some_and(|state| state.existence.is_open())
        })
    }

    /// Hides the panes without a tab again after the strip was rebuilt. The
    /// workspace's slots hold only what was put in them.
    pub(super) fn rehide_put_away(&mut self) {
        if self.slots_ui.installed {
            return;
        }
        for away in &self.put_away.cards {
            let _ = self.workspace.hide_card(away.card);
        }
    }

    /// Puts `card`'s tab back in its place, for whatever goes to it next.
    pub(super) fn bring_back(&mut self, card: CardId) -> Task<Message> {
        if !self.put_away.remove(card) {
            return Task::none();
        }
        let shown = if self.slots_ui.installed {
            None
        } else {
            self.workspace.show_card(card)
        };
        let viewport = shown.map_or_else(Task::none, |update| {
            self.apply_viewport(update, false, DurableChange::None)
        });
        Task::batch([viewport, self.save_window_view_soon()])
    }

    /// The chat without a tab among those `there` that needs the person most:
    /// one asking, then one with news, then one at work, and of those the one
    /// closed last.
    fn neediest_put_away(&self, there: impl Fn(CardId) -> bool) -> Option<CardId> {
        self.put_away
            .cards()
            .rev()
            .filter(|card| there(*card) && self.is_put_away(*card))
            .min_by_key(|card| {
                let attention = self.sidebar_state.card_attention(*card);
                if attention.waits_on_user() {
                    0
                } else if attention.needs_attention() || attention.unread != 0 {
                    1
                } else if attention.only_in_progress() {
                    2
                } else {
                    3
                }
            })
    }

    pub(super) fn is_put_away(&self, card: CardId) -> bool {
        self.put_away.holds(card)
            && !self.closes_out_of_sight(card)
            && self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open())
    }

    /// The chat that opening `channel` puts back, which shows no tab without.
    pub(super) fn put_away_in_emptied(&self, channel: ChannelId) -> Option<CardId> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)?;
        self.neediest_in_emptied(channel)
    }

    fn neediest_in_emptied(&self, channel: &ProjectChannel) -> Option<CardId> {
        if self.channel_shows_a_tab(channel) {
            return None;
        }
        self.neediest_put_away(|card| channel.cards.contains(&card))
    }

    /// Whether `card` asks the person something or has news they haven't
    /// read, which its row says and a press on the row goes to see.
    fn calls_for_the_person(&self, card: CardId) -> bool {
        let attention = self.sidebar_state.card_attention(card);
        attention.waits_on_user() || attention.unread != 0
    }

    /// The chat that a press on the sidebar row of what is on screen now puts
    /// back: one that calls for the person or, with no other tab there, the
    /// neediest. One that only works on stays closed, or closing its tab
    /// would last no longer than the next press.
    ///
    /// The workspace switcher opens rows too, to return to the pane last in
    /// front there. And while the window shows its workspace, a row brings
    /// its pane into one slot, which this would take from it.
    pub(super) fn put_away_behind_row(&self) -> Option<CardId> {
        if self.slots_shown() || self.workspace_history.cycle_order().is_some() {
            return None;
        }
        let channel = self.durable.active_channel.and_then(|id| {
            self.durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
        });
        let emptied = self.workspace.shown().next().is_none();
        self.neediest_put_away(|card| {
            let here = match channel {
                Some(channel) => channel.cards.contains(&card),
                None => self.workspace.is_hidden(card),
            };
            here && (emptied || self.calls_for_the_person(card))
        })
    }

    /// The channels whose row's menu offers to reopen tabs: some of their
    /// chats go on without one. Not while the window shows its workspace,
    /// which has a slot for only what is put there. Run after every update.
    pub(super) fn channels_with_closed_tabs(&self) -> BTreeSet<ChannelId> {
        if self.put_away.cards.is_empty() || self.slots_shown() {
            return BTreeSet::new();
        }
        self.put_away
            .cards()
            .filter(|card| self.is_put_away(*card))
            .flat_map(|card| channels_holding(&self.durable.channels, card))
            .map(|channel| channel.id)
            .collect()
    }

    /// Goes to `channel` and puts back every tab closed there while its chat
    /// went on, with the chat that needs the person most in front.
    pub(super) fn reopen_tabs(&mut self, channel: ChannelId) -> Task<Message> {
        let Some(cards) = self
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
            .map(|channel| channel.cards.clone())
        else {
            return Task::none();
        };
        let Some(first) = self.neediest_put_away(|card| cards.contains(&card)) else {
            return Task::none();
        };
        let mut tasks = vec![self.focus_attention_card(first)];
        // Something keeps the window where it is for now.
        if self.put_away.holds(first) {
            return Task::batch(tasks);
        }
        let others: Vec<_> = self
            .put_away
            .cards()
            .filter(|card| cards.contains(card) && self.is_put_away(*card))
            .collect();
        tasks.extend(others.into_iter().map(|card| self.bring_back(card)));
        // A tab takes back the focus it had when it closed.
        if self.workspace.focused() != Some(first) {
            tasks.push(self.focus_workspace_card(first));
        }
        Task::batch(tasks)
    }

    /// Ends `card`, asking first when that would stop its work.
    pub(super) fn end_chat_asking(&mut self, card: CardId) -> Task<Message> {
        if self
            .card_state(card)
            .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
            || self.chat_has_parked_runtime(card)
        {
            self.request_chat_close(card)
        } else {
            self.begin_card_close(card)
        }
    }

    /// Run after every update: forgets the panes that ended, here or in
    /// another window.
    pub(super) fn settle_put_away(&mut self) {
        if self.put_away.cards.is_empty() {
            return;
        }
        let (cards, indices) = (&self.durable.cards, &self.card_indices);
        self.put_away.cards.retain(|away| {
            indices
                .position(cards, away.card)
                .and_then(|index| cards.get(index))
                .is_some_and(|state| state.existence.is_open())
        });
    }
}

#[cfg(test)]
mod tests;
