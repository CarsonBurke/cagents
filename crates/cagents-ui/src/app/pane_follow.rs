//! A pane moved out of the channel this window shows, by the person here, by
//! another window or by an agent.
//!
//! The shared model moves the pane, and this window applies the move as it
//! applies any other client's edit. Left at that, a window reading the pane
//! would be left on the channel it came from, often now empty, with the only
//! clue an unread mark in the sidebar. So a window that was showing the pane
//! goes with it and says where it went, offering the way back; a window that
//! showed the channel but was reading another pane stays where it is and
//! offers to open the pane where it went. So does the window the pane was moved
//! from: the person sent it away, and may have sent it to a channel they can't
//! see.
use super::notice_row::NoticeAction;
use super::*;
use crate::model::ChannelId;
use crate::workspace_model::ModelEdit;
use crate::workspace_model::views::{Change, Scope};

/// The focus identity of what the notice offers.
const MOVED_PANE_ACTION_ID: &str = "chrome.notices.moved-pane";

/// The pane a transfer took out of the channel this window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Departure {
    pub(super) card: CardId,
    pub(super) from: ChannelId,
    pub(super) to: ChannelId,
    /// This window was showing that very pane when someone else moved it, so
    /// it follows it.
    pub(super) follow: bool,
}

/// The pane in front that left the channel this window shows before the edit
/// that moved it was applied: where the channel it went to is read on its own,
/// that reading can hold the pane already.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReadAhead {
    card: CardId,
    from: ChannelId,
    /// What came to the front in its place, and when.
    front: Option<CardId>,
    at: Instant,
}

/// The worktree strip this window shows and the pane it is on, read before
/// whatever may move the strip's panes into a channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShownStrip {
    root: PathBuf,
    card: CardId,
}

/// The move the notice under [`NoticeKey::PaneMoved`] reports.
#[derive(Clone, Copy, Debug)]
pub(super) struct Reported {
    departure: Departure,
    /// The channel the window shows while the notice stands.
    here: ChannelId,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Back to the channel the pane left, after following it.
    GoBack,
    /// To the pane in its new channel, after staying behind.
    Open,
}

impl Cagents {
    /// This window's own pane for the terminal `edit` gives a shared pane in a
    /// channel, that shared pane, and the channel. The shared pane takes the
    /// place of this window's, which is a move for the person reading it.
    fn takes_place_of(&self, edit: &ModelEdit) -> Option<(CardId, CardId, ChannelId)> {
        let ModelEdit::ChangeView {
            scope: Scope::Channel(to),
            change: Change::Insert { pane, .. },
            ..
        } = edit
        else {
            return None;
        };
        let CardKind::Terminal(shared) = &pane.kind else {
            return None;
        };
        let own = self.durable.cards.iter().find(|card| {
            card.id != pane.id
                && card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(own) if own.id == shared.id)
        })?;
        Some((own.id, pane.id, *to))
    }

    /// Whether `edit` moves a pane out of the channel this window shows to
    /// another channel, the only edit [`Self::pane_departure`] can answer.
    pub(super) fn moves_out_of_shown_channel(&self, edit: &ModelEdit) -> bool {
        self.takes_place_of(edit).is_some()
            || matches!(
                edit,
                ModelEdit::ChangeView {
                    scope: Scope::Channel(from),
                    change: Change::Transfer {
                        destination: Scope::Channel(to),
                        ..
                    },
                    ..
                } if from != to && self.durable.active_channel == Some(*from)
            )
    }

    /// The departure `edit` would make from the channel this window shows,
    /// read before the edit is applied. The registry answers this window's own
    /// move twice, with its receipt and with the edge every client sees;
    /// whichever comes second finds the pane gone from here.
    pub(super) fn pane_departure(&self, edit: &ModelEdit) -> Option<Departure> {
        let ModelEdit::ChangeView {
            scope: Scope::Channel(scope),
            operation,
            change,
            ..
        } = edit
        else {
            return None;
        };
        // The pane as this window shows it, and as it shows once moved.
        let (from, card, moved, to) = match change {
            Change::Transfer {
                id,
                destination: Scope::Channel(to),
                ..
            } => (*scope, *id, *id, *to),
            Change::Insert { .. } => {
                let (own, shared, to) = self.takes_place_of(edit)?;
                (self.durable.active_channel?, own, shared, to)
            }
            _ => return None,
        };
        let requested = self.shared_views.is_requested_transfer(*operation);
        if self.durable.active_channel != Some(from)
            || (card == moved
                && (from == to
                    || self
                        .shared_views
                        .pending
                        .iter()
                        .any(|(pending, _, _)| pending == operation)))
        {
            return None;
        }
        let shown = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == from)
            .is_some_and(|channel| channel.cards.contains(&card));
        let ahead = self
            .input_focus
            .read_ahead
            .filter(|ahead| !shown && ahead.card == card && ahead.from == from);
        let shown = shown || ahead.is_some();
        let focused = self.workspace.focused() == Some(card)
            || ahead.is_some_and(|ahead| self.still_on(ahead));
        (shown && (from != to || focused)).then(|| Departure {
            card: moved,
            from,
            to,
            follow: focused && !requested && self.may_follow(),
        })
    }

    /// Notes that `card`, in front until now, is in another channel than the
    /// one shown, for the edit that says so; see [`ReadAhead`].
    pub(super) fn note_read_ahead(&mut self, card: CardId) {
        let Some(from) = self.durable.active_channel else {
            return;
        };
        let mut elsewhere = false;
        for channel in channels_holding(&self.durable.channels, card) {
            if channel.id == from {
                return;
            }
            elsewhere = true;
        }
        if elsewhere {
            self.input_focus.read_ahead = Some(ReadAhead {
                card,
                from,
                front: self.workspace.focused(),
                at: Instant::now(),
            });
        }
    }

    /// Whether the person hasn't turned to what took the place of the pane
    /// that left: what they type is still for that one, or they did nothing.
    fn still_on(&self, ahead: ReadAhead) -> bool {
        let front = self.workspace.focused();
        front == ahead.front
            && (self.typing_waits(front) || !self.input_focus.input_trace.pressed_since(ahead.at))
    }

    /// Whether the window may change channel on its own: not while it is
    /// closing, saving or held still for an update, as when it goes to a
    /// pane asking for attention.
    pub(super) fn may_follow(&self) -> bool {
        self.window_exit.exit.is_none()
            && !self.workspace_inputs_blocked()
            && !self.focused_repository_is_saving()
            && !self.window_exit.update_prepared
    }

    /// After the transfer is applied: follows the pane when this window was
    /// showing it, and says where it went either way.
    pub(super) fn pane_departed(&mut self, mut departure: Departure) -> Task<Message> {
        self.input_focus.read_ahead = None;
        // A channel this window cannot show is not followed: it stays here
        // and offers the pane instead, without touching the sidebar first.
        departure.follow &= self.channel_directory(departure.to).is_some();
        let Some(destination) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == departure.to)
            .filter(|channel| channel.cards.contains(&departure.card))
            .cloned()
        else {
            // The pane is not where the edit put it, as when a later edit
            // already moved it on: there is nothing true to say.
            return Task::none();
        };
        // A shared pane that took the place of this window's own in the
        // channel it shows only keeps the keyboard, as it does in a slot,
        // whose strip has yet to show it.
        if departure.from == departure.to {
            return if departure.follow && !self.slots_shown() {
                self.follow_unasked(departure.card, |app| {
                    app.focus_workspace_card(departure.card)
                })
            } else {
                Task::none()
            };
        }
        let place = channel_ui::channel_display_title(
            &destination,
            self.sidebar_model.project(destination.project_id),
        );
        let task = if departure.follow {
            Arc::make_mut(&mut self.durable)
                .channels
                .iter_mut()
                .find(|channel| channel.id == departure.to)
                .expect("found above")
                .focused = Some(departure.card);
            // The pane was in front already, whoever moved it.
            self.follow_unasked(departure.card, |app| {
                app.reveal_channel_card(departure.to, departure.card)
            })
        } else {
            Task::none()
        };
        let text = if departure.follow {
            format!("Moved to {place}")
        } else {
            // The pane's own name: a chat leading a named channel is shown
            // by that channel's title, which here would read as the
            // destination moving into itself.
            let pane = self
                .card_state(departure.card)
                .map(|card| self.card_display_title_in_channel(card, || None))
                .filter(|title| !title.is_empty())
                .unwrap_or("A pane");
            format!("{pane} moved to {place}")
        };
        self.pane_follow = Some(Reported {
            departure,
            here: if departure.follow {
                departure.to
            } else {
                departure.from
            },
        });
        // What it says is fixed as the pane moves, so that a channel renamed
        // later doesn't rewrite it under the reader.
        self.report_notice(
            TransientNotice::success(Raised::Asked, text).with_key(NoticeKey::PaneMoved),
        );
        task
    }

    /// Whether `edit` moves the pane this window is on out of the worktree
    /// strip it shows and into a channel.
    pub(super) fn moves_out_of_shown_strip(&self, edit: &ModelEdit) -> bool {
        self.durable.active_channel.is_none()
            && self
                .takes_place_of(edit)
                .is_some_and(|(own, ..)| self.workspace.focused() == Some(own))
            || matches!(
                edit,
                ModelEdit::ChangeView {
                    scope: Scope::Worktree { .. },
                    change: Change::Transfer {
                        id,
                        destination: Scope::Channel(_),
                        ..
                    },
                    ..
                } if self.durable.active_channel.is_none()
                    && self.workspace.focused() == Some(*id)
            )
    }

    /// The strip on screen and the pane it is on, for
    /// [`Self::follow_strip`] once the strip's panes may have moved. A strip
    /// whose pane moved while the window couldn't follow is returned again
    /// for as long as the window shows nothing else.
    pub(super) fn strip_on_screen(&mut self) -> Option<ShownStrip> {
        let waiting = self.channel_ui.strip_left.take();
        if self.durable.active_channel.is_some()
            || self.slots_shown()
            || self.history_workspace().is_some()
        {
            return None;
        }
        let root = self.active_workspace.clone()?;
        let focused = self.workspace.focused();
        if let Some(waiting) = waiting
            && waiting.root == root
            && focused.is_none_or(|card| card == waiting.card)
        {
            return Some(waiting);
        }
        // Settings and its like stay in the strip, and a pane the person is
        // moving goes without the window.
        let card = focused.filter(|&card| {
            self.card_state(card)
                .is_some_and(|state| !state.kind.is_utility())
                && !self.pane_transfer_pending(card)
                && channels_holding(&self.durable.channels, card)
                    .next()
                    .is_none()
        })?;
        Some(ShownStrip { root, card })
    }

    /// `strip` with the shared pane that takes the place of the pane it is on,
    /// where `edit` brings one.
    pub(super) fn strip_after(
        &self,
        strip: Option<ShownStrip>,
        edit: Option<&ModelEdit>,
    ) -> Option<ShownStrip> {
        let mut strip = strip?;
        if let Some((own, shared, _)) = edit.and_then(|edit| self.takes_place_of(edit))
            && own == strip.card
        {
            strip.card = shared;
        }
        Some(strip)
    }

    /// Shows the channel that took the pane this window was on, with that
    /// pane still focused: the strip it was in is left empty. A window that
    /// showed anything else has no `strip` and stays as it is.
    pub(super) fn follow_strip(&mut self, strip: Option<ShownStrip>) -> Task<Message> {
        let Some(strip) = strip.filter(|strip| {
            self.durable.active_channel.is_none()
                && self.active_workspace.as_ref() == Some(&strip.root)
        }) else {
            return Task::none();
        };
        let card = strip.card;
        let Some(channel) = channels_holding(&self.durable.channels, card)
            .next()
            .map(|channel| channel.id)
        else {
            // The strip can lose the pane before its channel shows it: a
            // channel new to this window fills once the registry has settled
            // its view.
            if self.workspace.focused() != Some(card)
                && self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
            {
                self.channel_ui.strip_left = Some(strip);
            }
            return Task::none();
        };
        if !self.may_follow() || self.channel_directory(channel).is_none() {
            self.channel_ui.strip_left = Some(strip);
            return Task::none();
        }
        let destination = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
            .expect("found above");
        destination.focused = Some(card);
        let moved = destination.cards.clone();
        // Leaving a strip discards the unused chats it opened with, but these
        // left it before the window did.
        self.sparing_default_chats(&moved, |app| {
            app.follow_unasked(card, |app| app.reveal_channel_card(channel, card))
        })
    }

    /// Moves strip panes into their channels as [`Self::adopt_strip_cards`]
    /// does, and goes with them when this window was showing their strip.
    pub(super) fn adopt_strip_cards_and_follow(&mut self) -> Task<Message> {
        let strip = self.strip_on_screen();
        self.adopt_strip_cards();
        self.follow_strip(strip)
    }

    fn reveal_channel_card(&mut self, channel: ChannelId, card: CardId) -> Task<Message> {
        self.select_sidebar_rows(
            sidebar::SelectionRow::Channel(channel),
            sidebar::SelectionIntent::Navigate,
        );
        let scope = self.navigate_to_channel(channel);
        let focus = self.choose_workspace_card(card);
        Task::batch([scope, focus])
    }

    pub(super) fn update_pane_follow(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::GoBack => {
                let Some(notice) = self.take_moved_pane() else {
                    return Task::none();
                };
                // As the sidebar opens it: a channel the move emptied and
                // retired is gone, and so is the way back.
                let from = notice.departure.from;
                if !self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id == from)
                {
                    return Task::none();
                }
                self.select_sidebar_rows(
                    sidebar::SelectionRow::Channel(from),
                    sidebar::SelectionIntent::Navigate,
                );
                self.handle_channel_ui(channel_ui::Action::Open(from))
            }
            Action::Open => {
                let Some(notice) = self.take_moved_pane() else {
                    return Task::none();
                };
                let Departure { card, to, .. } = notice.departure;
                if channels_holding(&self.durable.channels, card).any(|channel| channel.id == to) {
                    self.reveal_channel_card(to, card)
                } else {
                    Task::none()
                }
            }
        }
    }

    fn take_moved_pane(&mut self) -> Option<Reported> {
        self.notices.resolve(NoticeKey::PaneMoved);
        self.pane_follow.take()
    }

    /// What the notice offers: the way to the pane, or back from it while the
    /// channel it left is still there.
    pub(super) fn moved_pane_action(&self) -> Option<NoticeAction> {
        let departure = self.pane_follow?.departure;
        let (label, name, action) = if departure.follow {
            self.durable
                .channels
                .iter()
                .find(|channel| channel.id == departure.from)?;
            (
                "Go back",
                "Go back to the channel the pane left",
                Action::GoBack,
            )
        } else {
            ("Open", "Open the pane in its new channel", Action::Open)
        };
        Some(NoticeAction::new(
            label,
            name,
            MOVED_PANE_ACTION_ID,
            Message::MovedPane(action),
        ))
    }

    /// Run after every update: the notice goes once it no longer describes
    /// this window. That is when the person goes to another channel, or,
    /// for a pane left elsewhere, when that pane leaves the channel the
    /// notice names and Open would have nowhere true to go. A pane that was
    /// the last in its channel retires it, and the window goes on to another
    /// channel by itself: that is when the notice is wanted most, so it
    /// carries over.
    pub(super) fn retire_pane_follow_notice(&mut self) {
        let Some(notice) = &mut self.pane_follow else {
            return;
        };
        if !self.notices.has(NoticeKey::PaneMoved) {
            self.pane_follow = None;
            return;
        }
        let Departure {
            card, to, follow, ..
        } = notice.departure;
        let channels = &self.durable.channels;
        let active = self.durable.active_channel;
        if !follow && !channels.iter().any(|channel| channel.id == notice.here) {
            notice.here = active.unwrap_or(notice.here);
        } else if active != Some(notice.here) {
            self.take_moved_pane();
            return;
        }
        let current = follow || channels_holding(channels, card).any(|channel| channel.id == to);
        if !current {
            self.take_moved_pane();
        }
    }
}
