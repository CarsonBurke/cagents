//! Proof that repeating a complete, settled publication would send no edits.
//!
//! The full pass checks for transfers across all baselines before taking this
//! shortcut. Reuse requires the same projection inputs and may not introduce
//! a scope that the last pass never saw. Selected reconciliations still use
//! their existing publication path.

use super::*;
use crate::model::ChannelId;

#[derive(PartialEq, Eq)]
struct Revisions {
    topology: u64,
    cards: u64,
    filing: u64,
    owners: u64,
    model: u64,
    initialized: u64,
    baseline: u64,
    attached: u64,
    retained: u64,
    refused_creations: u64,
    defaults: u64,
    terminal_save: u64,
    reopening: u64,
    user_titles: u64,
}

impl Revisions {
    fn read(app: &Cagents, topology: u64) -> Self {
        let shared = &app.shared_views;
        Self {
            topology,
            cards: app.durable.cards.revision(),
            filing: Revisioned::revision(&app.durable.card_scopes),
            owners: Revisioned::revision(&app.worktree_owners),
            model: app.workspace_model.revision(),
            initialized: shared.initialized.revision(),
            baseline: shared.baseline.revision(),
            attached: Revisioned::revision(&shared.attached),
            retained: Revisioned::revision(&shared.retained),
            refused_creations: Revisioned::revision(&shared.refused_creations),
            defaults: Revisioned::revision(&shared.defaults),
            terminal_save: app.terminal_save.revision(),
            reopening: Revisioned::revision(&app.resume_ui.reopening),
            user_titles: Revisioned::revision(&app.chrome_ui.user_titles),
        }
    }
}

pub(super) struct Inputs {
    revisions: Revisions,
    channels: Vec<(ChannelId, Vec<CardId>)>,
    active_workspace: Option<PathBuf>,
    unused_default_chats: HashSet<CardId>,
    reported_titles: HashSet<CardId>,
    pending_creations: HashSet<CardId>,
    sent_pending_creations: HashSet<CardId>,
}

impl Inputs {
    pub(super) fn capture(app: &Cagents, topology: u64) -> Self {
        Self {
            revisions: Revisions::read(app, topology),
            channels: app
                .durable
                .channels
                .iter()
                .map(|channel| (channel.id, channel.cards.clone()))
                .collect(),
            active_workspace: app.active_workspace.clone(),
            unused_default_chats: app.unused_default_chats().collect(),
            reported_titles: app.reported_title_save.cards.clone(),
            pending_creations: app.durable.pending_terminal_creations.clone(),
            sent_pending_creations: app
                .durable
                .pending_terminal_creations
                .iter()
                .copied()
                .filter(|id| app.shared_views.sent_creations.contains(id))
                .collect(),
        }
    }

    fn still_holds(&self, app: &Cagents, topology: u64) -> bool {
        self.revisions == Revisions::read(app, topology)
            && self.channels.len() == app.durable.channels.len()
            && self
                .channels
                .iter()
                .zip(&app.durable.channels)
                .all(|((id, cards), channel)| *id == channel.id && *cards == channel.cards)
            && (self.active_workspace == app.active_workspace
                || app.discovery_covers_active_workspace())
            && self.reported_titles == app.reported_title_save.cards
            && self.pending_creations == app.durable.pending_terminal_creations
            && self.pending_creations.iter().all(|id| {
                self.sent_pending_creations.contains(id)
                    == app.shared_views.sent_creations.contains(id)
            })
            && {
                let mut unused = app.unused_default_chats();
                unused.all(|id| self.unused_default_chats.contains(&id))
                    && self
                        .unused_default_chats
                        .iter()
                        .all(|&id| app.chat_is_unused_default(id))
            }
    }
}

impl Cagents {
    pub(super) fn publication_has_no_outstanding_default_or_close(&self) -> bool {
        let shared = &self.shared_views;
        shared.detached_closes.is_empty()
            && shared
                .defaults
                .keys()
                .all(|id| shared.default_requests.contains(id))
    }

    pub(super) fn settled_publication_still_holds(&self, topology: u64) -> bool {
        self.publication_has_no_outstanding_default_or_close()
            && self
                .shared_views
                .settled_publication
                .as_ref()
                .is_some_and(|inputs| inputs.still_holds(self, topology))
    }
}
