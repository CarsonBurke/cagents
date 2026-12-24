//! Tabs closed while their chat carries on.
//!
//! Closing a tab never stops an agent. A chat that is running, asking,
//! scheduled, or has news the person hasn't seen only loses its tab: it keeps
//! its place in the channel and its row's mark in the sidebar, and comes back
//! from there, from a notification or search, from the button after the tabs,
//! or with Reopen closed pane. A chat that is done and seen closes as it
//! always did. Ending one that still works is its own action, End chat.
//!
//! Which tabs are away belongs to this window and is saved with it. The strip
//! still holds the pane, hidden as a closing one is, so everything that counts
//! or files a channel's panes finds it where it was.
use super::notice_row::NoticeAction;
use super::*;
use crate::agent::ActivityState;
use crate::model::{ChannelId, ProjectChannel};

const STOP_ID: &str = "chrome.notices.put-away.stop";
const OPEN_ID: &str = "chrome.notices.put-away.open";
/// The button after the tabs that lists the chats without one.
pub(super) const CONTROL_ID: &str = "chrome.put-away";

#[derive(Default)]
pub(super) struct State {
    /// The panes without a tab, in the order they were put away.
    cards: Vec<Away>,
    /// The one chat the notice names, and what kept it going then.
    told: Option<(CardId, Keeps)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Away {
    card: CardId,
    /// The pane this window had closed last by then, which Reopen closed pane
    /// orders the two by.
    after: Option<CardId>,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Puts a chat's tab back and goes to it.
    Open(CardId),
    /// Ends the chat the notice names, without asking again.
    Stop(CardId),
}

/// What keeps a chat going once its tab is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keeps {
    Asking,
    Working,
    /// Finished, with a command it started still running.
    LeftRunning,
    Scheduled,
    /// Idle, with messages here that wait to be sent.
    Queued,
    Unseen,
    /// This window hasn't heard yet what it is doing.
    Unknown,
}

impl Keeps {
    fn of(state: ActivityState) -> Option<Self> {
        match state {
            ActivityState::Waiting
            | ActivityState::Approval
            | ActivityState::Question
            | ActivityState::Plan => Some(Self::Asking),
            ActivityState::Working | ActivityState::Background => Some(Self::Working),
            ActivityState::LeftRunning => Some(Self::LeftRunning),
            ActivityState::Scheduled => Some(Self::Scheduled),
            ActivityState::Idle | ActivityState::Unknown => None,
        }
    }

    /// Whether something still runs or waits, which Stop it would end.
    const fn goes_on(self) -> bool {
        !matches!(self, Self::Unseen)
    }

    /// What the notice says of `name`.
    fn sentence(self, name: &str) -> String {
        match self {
            Self::Asking => format!("Still waiting for you: {name}"),
            Self::Working => format!("Still working: {name}"),
            Self::LeftRunning => format!("A command it started is still running: {name}"),
            Self::Scheduled => format!("Still scheduled: {name}"),
            Self::Queued => format!("Messages still waiting to be sent: {name}"),
            Self::Unseen | Self::Unknown => format!("Still open: {name}"),
        }
    }

    /// The caption under its name in the list.
    const fn caption(self) -> &'static str {
        match self {
            Self::Asking => "Waiting for you",
            Self::Working => "Working",
            Self::LeftRunning => "A command it started is still running",
            Self::Scheduled => "Scheduled",
            Self::Queued => "Messages waiting to be sent",
            Self::Unseen => "New since you last looked",
            Self::Unknown => "",
        }
    }
}

impl State {
    pub(super) fn restore(&mut self, cards: Vec<CardId>) {
        self.cards = cards
            .into_iter()
            .map(|card| Away { card, after: None })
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
}

impl Cagents {
    /// Why closing `card`'s tab leaves it going, or `None` when the close
    /// ends it as it always did.
    fn keeps_going(&self, card: CardId) -> Option<Keeps> {
        let state = self.card_state(card)?;
        if !state.existence.is_open()
            || self.closes_out_of_sight(card)
            || self.pane_close_owned(card)
            || self.shared_views.quarantined.contains(&card)
            || self.is_retained_chat_copy(card)
            || self.pane_transfer_pending(card)
        {
            return None;
        }
        let known = self
            .sidebar_state
            .card_activity(card)
            .and_then(|activity| Keeps::of(activity.state));
        match &state.kind {
            // A terminal stays only while its agent is known to be at work
            // or asking; any other one ends or asks as it always did.
            CardKind::Terminal(_) if !self.chat_has_parked_runtime(card) => {
                known.filter(|keeps| matches!(keeps, Keeps::Asking | Keeps::Working))
            }
            CardKind::Chat(_)
                if !self.chat_has_parked_runtime(card)
                    && self.blocked_draft_discard(card).is_none()
                    && !self.chat_close_owned(card)
                    && !self.holds_reopen(card)
                    && !self.reopen_pending(card)
                    && !self.chat_awaiting_admission(card) =>
            {
                known
                    .or_else(|| {
                        self.chat_working_session(card).map(|(_, certain)| {
                            if certain {
                                self.chat_keeps(card).unwrap_or(Keeps::Working)
                            } else {
                                Keeps::Unknown
                            }
                        })
                    })
                    .or_else(|| self.chat_has_queue(card).then_some(Keeps::Queued))
                    .or_else(|| {
                        // The one in front is being looked at.
                        (self.sidebar_state.has_card_update(card)
                            && self.workspace.focused() != Some(card))
                        .then_some(Keeps::Unseen)
                    })
                    .or_else(|| self.chat_state_unheard(card).then_some(Keeps::Unknown))
            }
            _ => None,
        }
    }

    /// Whether messages wait in `card`'s chat for its next turn.
    fn chat_has_queue(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if runtime.sends_while_hidden())
    }

    /// What `card`'s own connection says keeps it going, which can be ahead
    /// of the sidebar.
    fn chat_keeps(&self, card: CardId) -> Option<Keeps> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        // The provider says nothing of a message it hasn't been handed.
        if runtime.message_on_its_way() {
            return None;
        }
        Keeps::of(runtime.handle()?.snapshot().activity())
    }

    /// The chat whose tab was closed last, if that was after the pane at
    /// `reopenable` in the closed ones ended.
    pub(super) fn last_put_away(&self, reopenable: Option<usize>) -> Option<CardId> {
        let away = self
            .put_away
            .cards
            .iter()
            .rfind(|away| self.is_put_away(away.card))?;
        let newer = match (away.after, reopenable) {
            (_, None) => true,
            (None, Some(_)) => false,
            // A pane reopened since had closed after all that are left.
            (Some(after), Some(reopenable)) => self
                .recently_closed
                .iter()
                .position(|(closed, _)| closed.id == after)
                .is_none_or(|at| at >= reopenable),
        };
        newer.then_some(away.card)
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
        matches!(self.cards.get(&card), Some(CardRuntime::Loading))
            && self.card_state(card).is_some_and(
                |state| matches!(&state.kind, CardKind::Chat(session) if !session.is_unstarted()),
            )
            && self
                .sidebar_state
                .card_activity(card)
                .is_none_or(|activity| activity.state == ActivityState::Unknown)
    }

    /// Closes only `card`'s tab when its chat still has something going, and
    /// says so. `None` leaves the close to end the pane.
    pub(super) fn put_away(&mut self, card: CardId) -> Option<Task<Message>> {
        let keeps = self.keeps_going(card)?;
        let hidden = self.hide_tab(card);
        let name = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "this chat".to_owned());
        self.put_away.told = Some((card, keeps));
        self.tell_put_away(
            format!(
                "{}. Only its tab closed. {}",
                keeps.sentence(&name),
                self.way_back(card)
            ),
            keeps.goes_on(),
        );
        let landed = self.leave_emptied_strip();
        Some(Task::batch([hidden, landed, self.save_window_view_soon()]))
    }

    /// Where `card`, which just lost its tab, is opened again. Its channel's
    /// row does it only while the channel shows no tab: with others there it
    /// goes to those, and the button after them has the chat.
    fn way_back(&self, card: CardId) -> String {
        if let Some(button) = self.put_away_button_here() {
            return format!("Open it again from \u{201c}{button}\u{201d} beside the tabs.");
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card));
        if channel.is_some_and(|channel| self.channel_shows_a_tab(channel)) {
            "Its channel in the sidebar still has it.".to_owned()
        } else {
            "Its row in the sidebar opens it again.".to_owned()
        }
    }

    /// What the button after the tabs reads, while there are tabs before it.
    fn put_away_button_here(&self) -> Option<String> {
        let away = self.put_away_here().count();
        (away > 0 && self.workspace.shown().next().is_some())
            .then(|| Self::put_away_label(away, true))
    }

    /// Closes the tabs of a group of panes, and says how many carry on.
    pub(super) fn close_tabs(&mut self, cards: Vec<CardId>) -> Task<Message> {
        let closed = cards.len();
        let (away, ending): (Vec<_>, Vec<_>) = cards
            .into_iter()
            .partition(|card| self.keeps_going(*card).is_some());
        if let ([card], 1) = (away.as_slice(), closed) {
            return self.put_away(*card).unwrap_or_else(Task::none);
        }
        let mut tasks: Vec<_> = away.iter().map(|card| self.hide_tab(*card)).collect();
        if !away.is_empty() {
            self.put_away.told = None;
            let still = away.len();
            let still = match still {
                _ if still == closed => "All of them are".to_owned(),
                1 => "1 is".to_owned(),
                _ => format!("{still} are"),
            };
            let place = self.put_away_button_here().map_or_else(
                || "in the sidebar".to_owned(),
                |button| format!("under \u{201c}{button}\u{201d} beside the tabs"),
            );
            self.tell_put_away(
                format!("Closed {closed} tabs. {still} still open {place}."),
                false,
            );
            tasks.push(self.save_window_view_soon());
        }
        tasks.extend(ending.into_iter().map(|card| self.begin_card_close(card)));
        Task::batch(tasks)
    }

    /// Says what became of the tabs, until it is dismissed when it offers to
    /// stop a chat at work: people have closed a tab to stop its agent.
    fn tell_put_away(&mut self, text: String, offers_stop: bool) {
        let notice = TransientNotice::success(Raised::Asked, text).with_key(NoticeKey::PutAway);
        self.report_notice(if offers_stop {
            notice.until_dismissed()
        } else {
            notice
        });
    }

    /// Takes `card`'s tab out of the strip on screen, or its slot out of the
    /// workspace.
    fn hide_tab(&mut self, card: CardId) -> Task<Message> {
        self.put_away.remove(card);
        let after = self.recently_closed.last().map(|(closed, _)| closed.id);
        self.put_away.cards.push(Away { card, after });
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
    /// last pane ends. With none, it stays: the button after the tabs has the
    /// chats.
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

    /// The chat without a tab in `channel` that needs the person most: one
    /// asking, then one with news, then one at work.
    fn neediest_put_away(&self, channel: &ProjectChannel) -> Option<CardId> {
        self.put_away
            .cards()
            .rev()
            .filter(|card| channel.cards.contains(card) && self.is_put_away(*card))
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

    /// The chat a press on `channel`'s row puts back: the one that needs the
    /// person most when the channel shows no tab, or one that is asking while
    /// no tab there is.
    pub(super) fn put_away_behind_row(&self, channel: ChannelId) -> Option<CardId> {
        if self.put_away.cards.is_empty() {
            return None;
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)?;
        let card = self.neediest_put_away(channel)?;
        let asks = |card: CardId| self.sidebar_state.card_attention(card).waits_on_user();
        (!self.channel_shows_a_tab(channel)
            || (asks(card)
                && !channel
                    .cards
                    .iter()
                    .any(|shown| !self.put_away.holds(*shown) && asks(*shown))))
        .then_some(card)
    }

    /// The chats of the strip on screen that have no tab.
    pub(super) fn put_away_here(&self) -> impl Iterator<Item = CardId> + '_ {
        self.put_away.cards().filter(|card| {
            !self.slots_ui.installed && self.workspace.is_hidden(*card) && self.is_put_away(*card)
        })
    }

    pub(super) fn update_put_away(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open(card) => {
                self.close_put_away_list();
                self.focus_attention_card(card)
            }
            Action::Stop(card) => {
                if self.put_away.told.take().is_some() {
                    self.notices.resolve(NoticeKey::PutAway);
                }
                self.stop_and_end(card)
            }
        }
    }

    fn close_put_away_list(&mut self) {
        if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::PutAway) {
            self.chrome_ui.close();
        }
    }

    /// Ends `card`, asking first when that would stop its work.
    pub(super) fn end_chat_asking(&mut self, card: CardId) -> Task<Message> {
        self.close_put_away_list();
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

    /// Ends `card` at once: the person pressed Stop it, which says as much.
    fn stop_and_end(&mut self, card: CardId) -> Task<Message> {
        let Some(state) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
        else {
            return Task::none();
        };
        if !matches!(state.kind, CardKind::Chat(_)) {
            // A terminal's close hands focus on from its place in the strip.
            let entered = if self.workspace.order().any(|id| id == card) {
                Task::none()
            } else {
                self.focus_attention_card(card)
            };
            return Task::batch([entered, self.close_card_unasked(card)]);
        }
        self.reset_shared_removal_for_new_close(card);
        self.forget_close_loss(card);
        if !self.prepare_shared_removal(card) {
            return Task::none();
        }
        self.begin_chat_close(card)
    }

    /// What the notice offers: the chat's tab, or its end.
    pub(super) fn put_away_actions(&self) -> Vec<NoticeAction> {
        let Some((card, keeps)) = self.put_away.told else {
            return Vec::new();
        };
        let open = NoticeAction::new(
            "Open tab",
            "Open the chat's tab again",
            OPEN_ID,
            Message::PutAway(Action::Open(card)),
        );
        let stop = keeps.goes_on().then(|| {
            NoticeAction::new(
                "Stop it",
                "Stop the chat and end it",
                STOP_ID,
                Message::PutAway(Action::Stop(card)),
            )
        });
        std::iter::once(open).chain(stop).collect()
    }

    /// Run after every update: forgets the panes that ended, here or in
    /// another window, and withdraws the notice once the chat it names is
    /// back, gone or finished.
    pub(super) fn settle_put_away(&mut self) {
        if !self.put_away.cards.is_empty() {
            let durable = &self.durable;
            self.put_away.cards.retain(|away| {
                durable
                    .cards
                    .iter()
                    .any(|state| state.id == away.card && state.existence.is_open())
            });
        }
        if self.put_away.cards.is_empty() {
            self.close_put_away_list();
        }
        let Some((card, keeps)) = self.put_away.told else {
            return;
        };
        let finished = match self.keeps_going(card) {
            Some(now) => keeps.goes_on() && !now.goes_on(),
            None => true,
        };
        if !self.put_away.holds(card) || finished {
            self.put_away.told = None;
            self.notices.resolve(NoticeKey::PutAway);
        } else if !self.notices.has(NoticeKey::PutAway) {
            self.put_away.told = None;
        }
    }

    /// The button after the tabs that says how many of the channel's chats
    /// have none, and lists them.
    pub(super) fn put_away_control(&self) -> Option<Element<'_, Message>> {
        let away: Vec<_> = self.put_away_here().collect();
        if away.is_empty() {
            return None;
        }
        let enabled = !self.modal_is_open();
        let label = Self::put_away_label(away.len(), self.workspace.shown().next().is_some());
        let mut content = vec![design::body(label.clone()).into()];
        let attention =
            away.iter()
                .fold(sidebar::AttentionSummary::default(), |mut summary, card| {
                    summary.add(self.sidebar_state.card_attention(*card));
                    summary
                });
        content.extend(sidebar::attention_indicator(attention));
        let control = widget::button::custom(
            widget::row::with_children(content)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .height(Length::Fill),
        )
        .id(widget::Id::new(CONTROL_ID))
        .name(label)
        .class(crate::ui_controls::button::quiet_class())
        .padding([0.0, space::S])
        .height(design::PRIMARY_CONTROL_SIZE)
        .width(PUT_AWAY_CONTROL_WIDTH)
        .on_press_maybe(enabled.then_some(Message::ChromeUi(chrome_ui::Action::TogglePutAway)));
        let control = crate::interaction::tooltip(
            control,
            "Chats of this channel whose tab is closed. They carry on.",
        );
        Some(self.chrome_popover(
            chrome_ui::Popup::PutAway,
            control,
            self.chrome_ui.open_popup() == Some(chrome_ui::Popup::PutAway) && enabled,
        ))
    }

    fn put_away_label(count: usize, beside_tabs: bool) -> String {
        match (count, beside_tabs) {
            (1, true) => "1 more chat".to_owned(),
            (1, false) => "1 chat".to_owned(),
            (count, true) => format!("{count} more chats"),
            (count, false) => format!("{count} chats"),
        }
    }

    /// The list the button opens: each chat, which a press puts back, and
    /// its End chat.
    pub(super) fn put_away_list(&self) -> Element<'_, Message> {
        let rows = self.put_away_here().map(|card| {
            let name = self
                .card_state(card)
                .map(|state| self.card_display_title(state).to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Untitled chat".to_owned());
            let caption = self.keeps_going(card).map_or("Finished", Keeps::caption);
            widget::row::with_children(vec![
                crate::ui_controls::popover_item(
                    self.card_icon(card),
                    name.clone(),
                    caption,
                    Message::PutAway(Action::Open(card)),
                )
                .id(widget::Id::new(format!("chrome.put-away.open.{card}")))
                .into(),
                crate::ui_controls::button::quiet("End chat")
                    .id(widget::Id::new(format!("chrome.put-away.end.{card}")))
                    .name(format!("End chat {name}"))
                    .on_press(Message::EndCard(card))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS)
            .into()
        });
        widget::column::with_children(vec![
            widget::container(design::heading("Chats without a tab"))
                .padding([space::XS + space::XXS, space::S])
                .into(),
            crate::design::horizontal_rule(),
            dialog_ui::scrolled_region(
                widget::column::with_children(rows).spacing(space::XXS),
                320.0,
            ),
        ])
        .spacing(space::XS + space::XXS)
        .width(design::COMMAND_POPOVER_WIDTH)
        .into()
    }
}

/// The button's width, which the tabs leave free.
pub(super) const PUT_AWAY_CONTROL_WIDTH: f32 = 148.0;

#[cfg(test)]
mod tests;
