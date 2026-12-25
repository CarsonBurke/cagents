//! The panes of a worktree's strip moving into the checkout's channel, so a
//! pane opened from them has a place beside them: the strip takes no new one.
use super::*;

/// Strip panes this window moved into a channel for a pane opened there.
#[derive(Clone, Debug)]
pub(in crate::app) struct StripMove {
    strip: PathBuf,
    channel: ChannelId,
    cards: Vec<CardId>,
    /// The pane they moved for, once it is placed.
    opened: Option<CardId>,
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

    /// Whether the panes last moved into `channel` can go back to their strip
    /// now that the daemon refused the channel, or `refused`, the pane they
    /// moved for. Once the daemon lists one of them in the channel, every
    /// window shows it there. A refusal for want of a connection is retried.
    pub(in crate::app) fn strip_panes_can_return(
        &self,
        channel: ChannelId,
        refused: Option<CardId>,
    ) -> bool {
        let scope = Scope::Channel(channel);
        self.channel_ui.strip_move.as_ref().is_some_and(|moved| {
            moved.channel == channel
                && refused.is_none_or(|card| moved.opened == Some(card))
                && !self.shared_views.transient_seed_failures.contains(&scope)
                && !moved
                    .cards
                    .iter()
                    .any(|&card| self.view_listed_pane(&scope, card))
        })
    }

    /// Puts the panes last moved into `channel` back in their strip, and the
    /// window with them if it still shows the channel, saying why. The refused
    /// pane stays in the channel, where it can be retried or closed: the strip
    /// can't take it.
    pub(in crate::app) fn return_refused_strip_panes(
        &mut self,
        channel: ChannelId,
        refused: Option<CardId>,
        error: String,
    ) -> Option<Task<Message>> {
        if !self.strip_panes_can_return(channel, refused) {
            return None;
        }
        let StripMove {
            strip,
            cards,
            opened,
            ..
        } = self.channel_ui.strip_move.take()?;
        // Without its hold the strip can't be shown, and its panes would be
        // out of sight there.
        if self.worktree_protections.protect_next(&strip).is_err() {
            return None;
        }
        let scope = Scope::Channel(channel);
        if let Some(card) = opened.filter(|&card| {
            self.unsent_creation(card) && !self.shared_views.refused_creations.contains_key(&card)
        }) {
            self.refuse_terminal_creation(&scope, card, &error);
        }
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
        let shown = if self.durable.active_channel == Some(channel) && !self.slots_shown() {
            self.sparing_default_chats(&cards, |app| app.select_worktree(strip, false))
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
                    "The new pane couldn't open in “{name}”, so your panes are back where they were"
                ),
            )
            .with_workspace_error(error),
        );
        Some(shown)
    }
}
