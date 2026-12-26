//! The panes of a worktree's strip moving into the checkout's channel, so a
//! pane opened from them has a place beside them: the strip takes no new one.
use super::*;

/// Strip panes this window moved into a channel for a pane opened there, kept
/// only until the daemon answers for that pane: see
/// [`Cagents::settle_strip_move`] and [`Cagents::take_refused_strip_move`].
#[derive(Clone, Debug)]
pub(in crate::app) struct StripMove {
    strip: PathBuf,
    channel: ChannelId,
    cards: Vec<CardId>,
    /// The pane they moved for, once it is placed.
    opened: Option<CardId>,
}

/// A refused move whose panes go back.
pub(in crate::app) struct StripReturn {
    moved: StripMove,
    /// The pane in front when the refusal came.
    front: Option<CardId>,
}

impl StripMove {
    /// Records `card`, just placed in `channel`, if it is the pane the others
    /// moved for: the first one placed there since.
    pub(in crate::app) fn note_opened(&mut self, channel: ChannelId, card: CardId) {
        if self.channel == channel {
            self.opened.get_or_insert(card);
        }
    }
}

impl Cagents {
    /// The panes on screen in a worktree's strip that only this window has.
    /// The daemon places the ones it lists. A saved conversation opened to be
    /// read belongs to its worktree's history, not to a channel.
    pub(in crate::app) fn unshared_strip_panes(&self) -> Vec<CardId> {
        let listed: HashSet<CardId> = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(|pane| pane.id))
            .collect();
        self.workspace
            .order()
            .filter(|&id| {
                !listed.contains(&id)
                    && !self.shared_views.quarantined.contains(&id)
                    && self.card_state(id).is_some_and(|card| {
                        card.existence.is_open()
                            && !(self.durable.local_only_cards.contains(&id)
                                && super::super::worktree_ui::reads_saved_history(card))
                    })
            })
            .collect()
    }

    /// Shows channel `id` with `panes`, on screen in the strip being left,
    /// after its own panes. The focused one stays focused. Only where they are
    /// filed changes: what runs in them does not notice.
    pub(in crate::app) fn show_channel_with_strip_panes(
        &mut self,
        id: ChannelId,
        panes: Vec<CardId>,
    ) -> Task<Message> {
        self.channel_ui.strip_move = None;
        let (Some(strip), Some(&last)) = (self.active_workspace.clone(), panes.last()) else {
            return self.show_channel(id, DurableChange::Content);
        };
        let focused = self
            .placement_anchor()
            .filter(|card| panes.contains(card))
            .unwrap_or(last);
        let durable = Arc::make_mut(&mut self.durable);
        let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id) else {
            return Task::none();
        };
        let members = channel.cards.iter().copied().collect::<HashSet<_>>();
        // A strip shows its panes in the order they are saved.
        let order = durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && members.contains(&card.id))
            .map(|card| card.id)
            .chain(panes.iter().copied())
            .collect::<Vec<_>>();
        channel.cards.extend(panes.iter().copied());
        channel.focused = Some(focused);
        self.normalize_projected_card_order(&order);
        tracing::info!(?strip, panes = panes.len(), %id, "moved a strip's panes into its channel for a new pane");
        // Leaving a strip discards the unused chats it opened with, but these
        // left it before the window did.
        let shown =
            self.sparing_default_chats(&panes, |app| app.show_channel(id, DurableChange::Content));
        self.channel_ui.strip_move = Some(StripMove {
            strip,
            channel: id,
            cards: panes,
            opened: None,
        });
        self.refresh_sidebar_channels();
        self.persist();
        shown
    }

    /// Ends the last move once its new pane no longer waits for the daemon's
    /// answer: the daemon lists it, it was closed, or none was placed. A later
    /// refusal is about something else, and the panes stay where they went.
    pub(in crate::app) fn settle_strip_move(&mut self) {
        let waits = self.channel_ui.strip_move.as_ref().is_some_and(|moved| {
            moved.opened.is_some_and(|card| {
                self.open_in_channel(moved.channel, card) && !self.listed_in_registry(card)
            })
        });
        if !waits {
            self.channel_ui.strip_move = None;
        }
    }

    fn open_in_channel(&self, channel: ChannelId, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|state| state.existence.is_open())
            && self
                .durable
                .channels
                .iter()
                .any(|candidate| candidate.id == channel && candidate.cards.contains(&card))
    }

    fn shows_channel(&self, channel: ChannelId) -> bool {
        self.durable.active_channel == Some(channel) && !self.slots_shown()
    }

    /// Whether nothing is being done in `card`, a new pane the daemon refused:
    /// a terminal that never started, or a chat with nothing written in it.
    fn refused_pane_is_idle(&self, card: CardId) -> bool {
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Terminal(_)) => self.terminal_never_started(card),
            Some(CardKind::Chat(session)) => {
                session.is_unstarted() && !self.shared_chat_has_local_work(card)
            }
            _ => false,
        }
    }

    /// Ends the last move because the daemon refused its `channel`, or
    /// `refused`, the pane it was for, and returns what
    /// [`Self::return_strip_panes`] puts back: the panes still open there.
    ///
    /// `None` when they stay in the channel. Once the daemon lists one of
    /// them, every window shows it there. Going back would take the person
    /// out of another pane they are using, or the strip can't be held, where
    /// its panes would be out of sight. A refusal for want of a connection is
    /// retried, so the move goes on waiting.
    pub(in crate::app) fn take_refused_strip_move(
        &mut self,
        channel: ChannelId,
        refused: Option<CardId>,
    ) -> Option<StripReturn> {
        let scope = Scope::Channel(channel);
        if self.shared_views.transient_seed_failures.contains(&scope) {
            return None;
        }
        let mut moved = self.channel_ui.strip_move.take_if(|moved| {
            moved.channel == channel && refused.is_none_or(|card| moved.opened == Some(card))
        })?;
        moved
            .cards
            .retain(|&card| self.open_in_channel(channel, card));
        if moved.cards.is_empty()
            || moved
                .cards
                .iter()
                .any(|&card| self.view_listed_pane(&scope, card))
        {
            return None;
        }
        let front = self.workspace.focused();
        let in_use = front.is_some_and(|card| {
            !moved.cards.contains(&card)
                && !(moved.opened == Some(card) && self.refused_pane_is_idle(card))
        });
        if self.shows_channel(channel) && (in_use || !self.may_follow()) {
            return None;
        }
        self.worktree_protections.protect_next(&moved.strip).ok()?;
        Some(StripReturn { moved, front })
    }

    /// Ends the last move because the daemon refused to make its `channel`. The
    /// panes go back, or stay there in this window alone, and the window says
    /// which, with the reason. Nothing happens if none moved there.
    pub(in crate::app) fn refuse_strip_move_channel(
        &mut self,
        channel: ChannelId,
        error: String,
    ) -> Task<Message> {
        let Some(opened) = self
            .channel_ui
            .strip_move
            .as_ref()
            .filter(|moved| moved.channel == channel)
            .map(|moved| moved.opened)
        else {
            return Task::none();
        };
        if let Some(panes) = self.take_refused_strip_move(channel, None) {
            return self.return_strip_panes(panes, error);
        }
        let scope = Scope::Channel(channel);
        self.refuse_unsent_pane(&scope, opened, &error);
        let name = self.seed_scope_name(&scope);
        self.status = Some(
            TransientNotice::warning(
                Raised::Asked,
                format!("“{name}” couldn't be shared, so its panes are only in this window"),
            )
            .with_workspace_error(error),
        );
        Task::none()
    }

    /// Has the new terminal of a refused move say why it didn't open, if it
    /// still waited to be asked for.
    fn refuse_unsent_pane(&mut self, scope: &Scope, opened: Option<CardId>, error: &str) {
        if let Some(card) = opened.filter(|&card| {
            self.unsent_creation(card) && !self.shared_views.refused_creations.contains_key(&card)
        }) {
            self.refuse_terminal_creation(scope, card, error);
        }
    }

    /// Puts the panes of a refused move back in their strip, and the window
    /// with them if it still shows the channel, saying why. The refused pane
    /// stays in the channel, where it can be retried or closed: the strip
    /// can't take it.
    pub(in crate::app) fn return_strip_panes(
        &mut self,
        StripReturn {
            moved:
                StripMove {
                    strip,
                    channel,
                    cards,
                    opened,
                },
            front,
        }: StripReturn,
        error: String,
    ) -> Task<Message> {
        let scope = Scope::Channel(channel);
        self.refuse_unsent_pane(&scope, opened, &error);
        let returning = cards.iter().copied().collect::<HashSet<_>>();
        self.forget_pending_view_edits(&scope, &returning);
        if let Some(baseline) = self.shared_views.baseline.get_mut(&scope) {
            baseline.retain(|pane| !returning.contains(&pane.id));
        }
        if let Some(channel) = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
        {
            channel.cards.retain(|card| !returning.contains(card));
        }
        let shown = if self.shows_channel(channel) {
            self.sparing_default_chats(&cards, |app| {
                match front.filter(|card| returning.contains(card)) {
                    Some(card) => app.follow_unasked(card, |app| {
                        let shown = app.select_worktree(strip, false);
                        Task::batch([shown, app.focus_workspace_card(card)])
                    }),
                    None => app.unasked(|app| app.select_worktree(strip, false)),
                }
            })
        } else {
            Task::none()
        };
        self.refresh_sidebar_channels();
        self.persist();
        let name = self.seed_scope_name(&scope);
        self.status = Some(
            TransientNotice::warning(
                Raised::Asked,
                format!(
                    "“{name}” couldn't take the new pane, so your other panes are back where they were"
                ),
            )
            .with_workspace_error(error),
        );
        shown
    }
}
