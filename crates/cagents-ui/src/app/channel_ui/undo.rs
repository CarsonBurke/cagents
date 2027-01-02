//! Undoing the deletion of a channel, as closing a pane, discarding changes
//! and deleting worktrees can be undone.
//!
//! The registry never gives a deleted identity out again, so the channel comes
//! back as a new one under its name, as one that retired empty does when a pane
//! of it is reopened, and its panes reopen in it the same way. Every other
//! window sees a channel created with its panes. What ended for good with the
//! channel can't be given back, so nothing is offered where something did.

use super::*;
use crate::workspace_model::NavigationItem;

/// A channel as the person deleted it, when undoing that can give it back.
#[derive(Debug)]
pub(super) struct DeletedChannel {
    /// The registry it was deleted from. Another never had it.
    registry: uuid::Uuid,
    channel: EmptiedChannel,
    /// What the notice calls it.
    name: String,
    /// Its open panes, in the order its strip had them.
    panes: Vec<DeletedPane>,
    focused: Option<CardId>,
    /// What came after it in the sidebar, where the person had arranged that
    /// project's list. Any other list shows the newest channel first.
    followed_by: Option<Vec<NavigationItem>>,
}

#[derive(Debug)]
struct DeletedPane {
    card: CardState,
    /// The person's own name for it.
    user_title: Option<String>,
    /// Whether closing its channel kept unsent work for this pane.
    had_kept_draft: bool,
}

impl Cagents {
    /// Deletes channel `id`, which the person chose by itself, and offers to
    /// undo that once it is gone. Several deleted together aren't offered.
    pub(super) fn delete_channel_with_undo(&mut self, id: ChannelId) -> Task<Message> {
        // Read before anything closes: an empty channel can go at once.
        self.channel_ui.undo.remove(&id);
        if let Some(deleted) = self.deletion_to_undo(id) {
            self.channel_ui.undo.insert(id, deleted);
        }
        let deletion = self.delete_channel(id);
        if !self.channel_deletion_started(id) {
            self.channel_ui.undo.remove(&id);
        }
        deletion
    }

    /// Whether deleting channel `id` now ends nothing that can't come back.
    ///
    /// Its idle chats can be resumed and its files opened again. A terminal, a
    /// page, a turn under way and what a chat left running can't, nor can an
    /// agent that another session works with, and a bot that loses its channel
    /// makes another for itself. Nor does a channel come back to a worktree that
    /// is gone.
    pub(super) fn deletion_can_be_undone(&self, id: ChannelId) -> bool {
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return false;
        };
        if !channel
            .checkout
            .as_deref()
            .is_none_or(|checkout| self.checkout_is_listed(channel.project_id, checkout))
        {
            return false;
        }
        let holds_agent = self.workspace_model.agents.iter().any(|agent| {
            !agent.closed
                && (agent.channel() == Some(id)
                    || channel
                        .cards
                        .contains(&CardId::from_uuid(agent.id.as_uuid())))
        });
        let holds_bot = self
            .automation_ui
            .summaries()
            .iter()
            .any(|bot| bot.channel == Some(id));
        !holds_agent
            && !holds_bot
            && (!channel.title.is_empty() || self.panes_to_bring_back(channel).next().is_some())
            && self
                .panes_to_bring_back(channel)
                .all(|card| self.pane_comes_back(card))
    }

    /// The open panes of `channel` in strip order, without an automatic
    /// composer nobody used, which the channel gets again when it is opened.
    fn panes_to_bring_back<'a>(
        &'a self,
        channel: &'a ProjectChannel,
    ) -> impl Iterator<Item = &'a CardState> + 'a {
        self.durable.cards.iter().filter(move |card| {
            channel.cards.contains(&card.id)
                && card.existence.is_open()
                && !card.kind.is_utility()
                && (!self.chat_is_unused_default(card.id)
                    || self.chrome_ui.user_titles.contains_key(&card.id))
                && !self.shared_views.defaults.contains_key(&card.id)
        })
    }

    fn pane_comes_back(&self, card: &CardState) -> bool {
        match &card.kind {
            CardKind::Chat(session) => {
                // A chat this window never loaded may be at work elsewhere.
                let heard_from = session.is_unstarted()
                    || matches!(self.cards.get(&card.id), Some(CardRuntime::Chat(_)))
                    || self
                        .sidebar_state
                        .card_activity(card.id)
                        .is_some_and(|activity| {
                            activity.state == crate::agent::ActivityState::Idle
                        });
                let unsettled = super::super::resume_ui::closed_chat(card)
                    .is_some_and(|entry| self.unsent_unsettled(&entry));
                heard_from
                    && (session.launch.session_id.is_some() || session.is_unstarted())
                    && !unsettled
                    && !self.reopen_pending(card.id)
                    && !self.chat_goes_on(card.id)
                    && !self.chat_start_pending(card.id)
                    && !self.chat_has_parked_runtime(card.id)
                    && !self.durable.pending_chat_admissions.contains_key(&card.id)
                    && !self.durable.history_chat_readers.contains_key(&card.id)
                    && !self.shared_views.quarantined.contains(&card.id)
                    && self.automation_for_card(card.id).is_none()
            }
            CardKind::Repository(_) | CardKind::PullRequests(_) => true,
            _ => false,
        }
    }

    /// What to keep of channel `id`, about to be deleted. Nothing of one that
    /// holds neither a name nor a pane, which is a new channel again.
    fn deletion_to_undo(&self, id: ChannelId) -> Option<DeletedChannel> {
        if !self.deletion_can_be_undone(id) {
            return None;
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let panes: Vec<_> = self
            .panes_to_bring_back(channel)
            .map(|card| DeletedPane {
                user_title: self.resume_pane_user_title(card.id),
                card: card.clone(),
                had_kept_draft: false,
            })
            .collect();
        if panes.is_empty() && channel.title.is_empty() {
            return None;
        }
        let project = self.sidebar_model.project(channel.project_id);
        let followed_by = project.and_then(|project| {
            let order = &project.navigation_order;
            let index = order
                .iter()
                .position(|item| *item == NavigationItem::Channel(id))?;
            Some(order[index + 1..].to_vec())
        });
        Some(DeletedChannel {
            registry: self.workspace_model.identity,
            name: channel_display_title(channel, project).into_owned(),
            focused: channel.focused,
            channel: EmptiedChannel {
                id,
                project_id: channel.project_id,
                title: channel.title.clone(),
                title_source: channel.title_source,
                checkout: channel.checkout.clone(),
            },
            panes,
            followed_by,
        })
    }

    /// Says that channel `id`, which this window has just retired as
    /// `removal`, is deleted, where that can be undone.
    pub(super) fn offer_channel_undo(&mut self, id: ChannelId, removal: Removal) {
        let Some(mut deleted) = self.channel_ui.undo.remove(&id) else {
            return;
        };
        // A pane someone moved out of the channel meanwhile stays where it is.
        deleted.panes.retain(|pane| {
            self.card_state(pane.card.id)
                .is_none_or(|state| !state.existence.is_open())
        });
        // What a stopped chat still had queued is settled as that chat reopens
        // alone, from the notice that says it is kept.
        let unsettled = deleted
            .panes
            .iter()
            .filter_map(|pane| super::super::resume_ui::closed_chat(&pane.card))
            .any(|entry| self.unsent_unsettled(&entry));
        if removal != Removal::Here
            || unsettled
            || (deleted.panes.is_empty() && deleted.channel.title.is_empty())
        {
            return;
        }
        for pane in &mut deleted.panes {
            if matches!(&pane.card.kind, CardKind::Chat(session) if session.is_unstarted()) {
                pane.had_kept_draft = self.kept_chat_entry(pane.card.id).is_some();
            }
        }
        let message = format!("Deleted {}", deleted.name);
        self.channel_ui.undo.insert(id, deleted);
        self.report_notice(
            TransientNotice::success(Raised::Asked, message)
                .with_key(NoticeKey::ChannelDeleted(id)),
        );
        // An offer goes with its notice.
        let notices = &self.notices;
        let State { undo, deleting, .. } = &mut self.channel_ui;
        undo.retain(|id, _| {
            deleting.contains_key(id) || notices.has(NoticeKey::ChannelDeleted(*id))
        });
    }

    /// The deleted channel `id` while it can still be brought back: in the
    /// registry, project and worktree it was deleted from.
    fn channel_undo(&self, id: ChannelId) -> Option<&DeletedChannel> {
        self.channel_ui.undo.get(&id).filter(|deleted| {
            deleted.registry == self.workspace_model.identity
                && !self.channel_ui.is_deleting(id)
                && self
                    .sidebar_model
                    .project(deleted.channel.project_id)
                    .is_some()
                && deleted.channel.checkout.as_deref().is_none_or(|checkout| {
                    self.checkout_is_listed(deleted.channel.project_id, checkout)
                })
        })
    }

    pub(in crate::app) fn channel_undo_action(
        &self,
        id: ChannelId,
        control: String,
    ) -> Option<NoticeAction> {
        let deleted = self.channel_undo(id)?;
        Some(NoticeAction::new(
            "Undo",
            format!("Bring back the channel {}", deleted.name),
            control,
            Message::NoticeRow(super::super::notice_row::Action::UndoChannelDeletion(id)),
        ))
    }

    /// Brings back channel `id` with the panes it had, and goes to it.
    pub(in crate::app) fn undo_channel_deletion(&mut self, id: ChannelId) -> Task<Message> {
        if self.workspace_inputs_blocked()
            || self.window_exit.update_prepared
            || self.channel_undo(id).is_none()
        {
            return Task::none();
        }
        if self.focused_repository_is_saving() {
            self.report_command_awaits_save();
            return Task::none();
        }
        // Chats can't resume meanwhile, and its notice says so.
        if self.refuse_workspace_write() || self.refuse_busy_resume() {
            return Task::none();
        }
        let Some(deleted) = self.channel_ui.undo.remove(&id) else {
            return Task::none();
        };
        self.remember_emptied(deleted.channel.clone());
        let Some(revived) = self.revive_channel(id) else {
            // Its own notice says why, and this one can be tried again.
            self.channel_ui.emptied.retain(|emptied| emptied.id != id);
            self.channel_ui.undo.insert(id, deleted);
            return Task::none();
        };
        self.resolve_notice(NoticeKey::ChannelDeleted(id));
        let DeletedChannel {
            panes,
            focused,
            followed_by,
            ..
        } = deleted;
        let mut tasks = Vec::new();
        // In the workspace, panes opened would join the channel of the one in
        // the marked slot.
        if self.slots_shown() {
            self.slots_ui.slots.set_active(false);
            tasks.extend(self.reconcile_slots());
            tasks.push(self.save_window_view_soon());
        }
        let mut front = None;
        for pane in panes {
            let closed = pane.card.id;
            self.channel_ui.deleted_cards.remove(&closed);
            if self.reopened_since_deletion(&pane) {
                continue;
            }
            let DeletedPane {
                card, user_title, ..
            } = pane;
            let width = card.width_fraction;
            let had_user_title = self.chrome_ui.user_titles.contains_key(&closed);
            if let Some(title) = &user_title {
                self.chrome_ui
                    .user_titles
                    .entry(closed)
                    .or_insert_with(|| title.clone());
            }
            let existing_closed_count = self
                .recently_closed
                .iter()
                .filter(|(c, _)| c.id == closed)
                .count();
            // Closed in the old channel, which now resolves to the new one.
            self.log_closed_pane(card, Some(WorkspaceDestination::Channel(id)));
            let before = self.channel_cards(revived);
            tasks.push(self.reopen_closed_pane(closed));
            if existing_closed_count == 0 {
                self.recently_closed.retain(|(c, _)| c.id != closed);
            } else if self
                .recently_closed
                .iter()
                .filter(|(c, _)| c.id == closed)
                .count()
                > existing_closed_count
                && let Some(pos) = self
                    .recently_closed
                    .iter()
                    .rposition(|(c, _)| c.id == closed)
            {
                self.recently_closed.remove(pos);
            }
            let Some(reopened) = self
                .channel_cards(revived)
                .into_iter()
                .find(|card| !before.contains(card))
            else {
                if !had_user_title {
                    self.chrome_ui.user_titles.remove(&closed);
                    self.chrome_ui.published_titles.remove(&closed);
                }
                continue;
            };
            if let Some(title) = user_title
                && !self.chrome_ui.user_titles.contains_key(&reopened)
            {
                self.chrome_ui.user_titles.insert(reopened, title.clone());
                let _ = self.workspace.rename_card(reopened, title);
                tasks.push(self.save_settings_task(false));
            }
            self.chrome_ui.user_titles.remove(&closed);
            self.chrome_ui.published_titles.remove(&closed);
            // A chat reopened by itself opens at the width of a new pane.
            if let Some(state) = self.card_state_mut(reopened) {
                state.width_fraction = width;
            }
            if let Ok(update) = self
                .workspace
                .set_card_width(reopened, CardWidth::Fraction(width))
            {
                tasks.push(self.apply_viewport(update, true, DurableChange::None));
            }
            if focused == Some(closed) {
                front = Some(reopened);
            }
        }
        if self.channel_cards(revived).is_empty() {
            tasks.push(self.show_channel_with_default(
                revived,
                true,
                TerminalStartIntent::Background,
                DurableChange::Content,
            ));
        } else if let Some(front) = front {
            tasks.push(self.choose_workspace_card(front));
        }
        self.refresh_sidebar_channels();
        if let Some(followed_by) = followed_by {
            tasks.push(self.restore_sidebar_place(revived, &followed_by));
        }
        self.persist();
        tasks.push(
            sidebar::reveal(sidebar::selection_row_focus_id(
                sidebar::SelectionRow::Channel(revived),
            ))
            .map(cosmic::Action::App),
        );
        Task::batch(tasks)
    }

    /// Whether what `pane` held has come back some other way since its channel
    /// was deleted: a chat that never began only counts as reopened when its
    /// deletion kept unsent work that was already claimed separately.
    fn reopened_since_deletion(&self, pane: &DeletedPane) -> bool {
        match &pane.card.kind {
            CardKind::Chat(session) if session.is_unstarted() => {
                pane.had_kept_draft && self.kept_chat_entry(pane.card.id).is_none()
            }
            CardKind::Chat(session) => {
                // One still joining its channel is open already.
                self.durable.cards.iter().any(|open| {
                    open.existence.is_open()
                        && matches!(&open.kind, CardKind::Chat(held)
                            if super::super::chat_ui::shares_conversation(held, session))
                }) || self.conversation_open_elsewhere(&pane.card).is_some()
            }
            _ => false,
        }
    }

    fn channel_cards(&self, id: ChannelId) -> Vec<CardId> {
        self.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| channel.cards.clone())
            .unwrap_or_default()
    }

    /// Moves channel `id`, which a list the person arranged shows first as it
    /// does any new channel, to before the first of `followed_by` still there.
    fn restore_sidebar_place(
        &mut self,
        id: ChannelId,
        followed_by: &[NavigationItem],
    ) -> Task<Message> {
        use crate::sidebar::{RowDeletion, SelectionRow};
        let Some(project) = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.channels.iter().any(|row| row.id == id))
        else {
            return Task::none();
        };
        let project_id = project.id;
        let before = followed_by.iter().find_map(|item| match item {
            NavigationItem::Channel(next) => project
                .channels
                .iter()
                .any(|row| row.id == *next && row.deletion != Some(RowDeletion::Deleting))
                .then_some(SelectionRow::Channel(*next)),
            NavigationItem::Worktree(path) => project
                .worktrees
                .iter()
                .find(|row| row.path == *path && row.deletion != Some(RowDeletion::Deleting))
                .map(|row| SelectionRow::Worktree(project_id, row.id)),
        });
        self.reorder_sidebar_member(project_id, SelectionRow::Channel(id), before)
    }
}

#[cfg(test)]
mod tests;
