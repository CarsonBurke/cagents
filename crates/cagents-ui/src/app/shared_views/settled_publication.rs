//! Proof that repeating a complete, settled publication would send no edits.
//!
//! The full pass checks for transfers across all baselines before taking this
//! shortcut. Reconciliation also needs its canonical baselines settled.
//! A complete reconciliation can reuse a proof from a previous complete
//! reconciliation while the same views and admissions would supply those
//! baselines.

use super::*;
use crate::model::ChannelId;

#[derive(PartialEq, Eq)]
struct Revisions {
    topology: u64,
    cards: u64,
    filing: u64,
    owners: u64,
    views: u64,
    initialized: u64,
    baseline: u64,
    attached: u64,
    retained: u64,
    refused_creations: u64,
    defaults: u64,
    terminal_save: u64,
    reopening: u64,
    user_titles: u64,
    agent_names: u64,
}

impl Revisions {
    fn read(app: &Cagents, topology: u64) -> Self {
        let shared = &app.shared_views;
        Self {
            topology,
            cards: app.durable.cards.revision(),
            filing: Revisioned::revision(&app.durable.card_scopes),
            owners: Revisioned::revision(&app.worktree_owners),
            views: app.workspace_model.views_revision(),
            initialized: shared.initialized.revision(),
            baseline: shared.baseline.revision(),
            attached: Revisioned::revision(&shared.attached),
            retained: Revisioned::revision(&shared.retained),
            refused_creations: Revisioned::revision(&shared.refused_creations),
            defaults: Revisioned::revision(&shared.defaults),
            terminal_save: app.terminal_save.revision(),
            reopening: Revisioned::revision(&app.resume_ui.reopening),
            user_titles: Revisioned::revision(&app.chrome_ui.user_titles),
            agent_names: Revisioned::revision(&app.chrome_ui.agent_names),
        }
    }
}

pub(super) struct Inputs {
    revisions: Revisions,
    channels: Vec<(ChannelId, bool, Vec<CardId>)>,
    active_workspace: Option<PathBuf>,
    unused_default_chats: HashSet<CardId>,
    reported_titles: HashSet<CardId>,
    resizing_card: Option<CardId>,
    pending_creations: HashSet<CardId>,
    sent_pending_creations: HashSet<CardId>,
    reconciled: bool,
}

impl Inputs {
    pub(super) fn capture(app: &Cagents, topology: u64) -> Self {
        Self {
            revisions: Revisions::read(app, topology),
            channels: app
                .durable
                .channels
                .iter()
                .map(|channel| {
                    (
                        channel.id,
                        app.project_ui.channel_is_parked(channel),
                        channel.cards.clone(),
                    )
                })
                .collect(),
            active_workspace: app.active_workspace.clone(),
            unused_default_chats: app.unused_default_chats().collect(),
            reported_titles: app.reported_title_save.cards.clone(),
            resizing_card: app.resizing_shared_card(),
            pending_creations: app.durable.pending_terminal_creations.clone(),
            sent_pending_creations: app
                .durable
                .pending_terminal_creations
                .iter()
                .copied()
                .filter(|id| app.shared_views.sent_creations.contains(id))
                .collect(),
            reconciled: false,
        }
    }

    pub(super) fn reconciled(mut self) -> Self {
        self.reconciled = true;
        self
    }

    fn still_holds(&self, app: &Cagents, topology: u64) -> bool {
        self.revisions == Revisions::read(app, topology)
            && self.channels.len() == app.durable.channels.len()
            && self.channels.iter().zip(&app.durable.channels).all(
                |((id, parked, cards), channel)| {
                    *id == channel.id
                        && *parked == app.project_ui.channel_is_parked(channel)
                        && *cards == channel.cards
                },
            )
            && (self.active_workspace == app.active_workspace
                || app.discovery_covers_active_workspace())
            && self.reported_titles == app.reported_title_save.cards
            && self.resizing_card == app.resizing_shared_card()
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
        // A removal held until its terminal is released, which can take
        // hours, has nothing to publish yet: it doesn't keep every save
        // projecting the views. Its release completing or settling it
        // clears the settled publication.
        shared
            .detached_closes
            .iter()
            .all(|(card, close)| self.close_awaits_release(*card, close))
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

    /// While every canonical scope is projected solely from listed views and
    /// initialized scopes, the previous complete pass settled those same
    /// baselines. An outstanding request may make even an otherwise identical
    /// pass publish or establish a different baseline.
    pub(super) fn can_reuse_reconciled_publication(&self) -> bool {
        let shared = &self.shared_views;
        shared.blocked.is_empty()
            && shared.seeding.is_empty()
            && shared.seeded_alias_layouts.is_empty()
            && shared.seed_failures.is_empty()
            && shared.pending.is_empty()
            && shared.requested_transfers.is_empty()
            && shared.unqueued_creations.is_empty()
            && self.publication_has_no_outstanding_default_or_close()
    }

    pub(super) fn reconciled_publication_still_holds(&self, topology: u64) -> bool {
        self.can_reuse_reconciled_publication()
            && self
                .shared_views
                .settled_publication
                .as_ref()
                .is_some_and(|inputs| inputs.reconciled && inputs.still_holds(self, topology))
    }
}
