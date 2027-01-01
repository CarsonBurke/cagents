//! What an applied edit did beyond what the edit says, and the subscriber's
//! copy of the views that it keeps current from those edges.
//!
//! A watcher used to answer every view edge by reading the whole model. An
//! edge now carries, for each scope the edit changed, the revision before and
//! after it. Revisions come from one model-wide clock, so they are not
//! consecutive per scope: a subscriber may apply an edit to its copy of a view
//! only when the revision it holds is the edit's pre-edit revision. Otherwise
//! it reads that one scope.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::{
    ModelChannel, ModelEdit, ModelProject, NavigationOrder,
    views::{self, Change, Scope, View},
};
use crate::model::{AgentId, CardId, ChannelId};

/// One scope's revision before and after an edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewRevision {
    pub scope: Scope,
    /// `None` when the edit created the scope.
    pub before: Option<u64>,
    /// `None` when the edit deleted the scope, with a channel or a project.
    pub after: Option<u64>,
}

/// Canonical rows and view revisions changed by one committed edit.
/// Metadata that the request cannot determine (assigned ranks, conditional
/// titles, merged navigation and execution state) travels with the edit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EditEffects {
    /// Every scope whose revision the edit changed, created or deleted. A
    /// transfer names its source and its destination.
    pub views: Vec<ViewRevision>,
    /// Panes the edit closed: removed from their view rather than moved to
    /// another one, including every pane of a deleted channel or closed
    /// project. A transferred pane is not closed.
    pub closed: Vec<CardId>,
    /// Channel rows as the edit left them, when it changed one in a way the
    /// edit does not say: a new primary conversation resets an automatic
    /// title, and a conversation title suggestion is conditional on the
    /// stored title.
    pub channels: Vec<ModelChannel>,
    pub projects: Vec<ModelProject>,
    pub removed_projects: Vec<std::path::PathBuf>,
    pub removed_channels: Vec<ChannelId>,
    /// The complete changed order; an empty list restores automatic ordering.
    pub navigation_orders: Vec<NavigationOrder>,
    /// Agent records as the edit left them: transferring an agent's pane moves
    /// the agent's placement with it.
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub agents: Vec<crate::agent_execution::Agent>,
    pub removed_agents: Vec<AgentId>,
    /// The complete shared project order an order edit left, empty when
    /// nothing is arranged; `None` when the edit did not order projects.
    /// Closing a project drops it from the order without saying so here.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_project_order"
    )]
    pub project_order: Option<Vec<std::path::PathBuf>>,
    /// The daemon admitted a new allocation of the same conversation on this
    /// card, during a resume or its first send.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_resumed_pane_moves",
        serialize_with = "crate::agent::absent_where_unknown"
    )]
    pub chat_transfer_source: Option<Box<ChatTransferSource>>,
    /// Every agent browser pane, as [`WorkspaceModel::browser_agents`], when
    /// the edit opened, closed or handed over one. The list replaces the
    /// window's. A client from before
    /// [`BROWSER_AGENTS`](crate::terminal_ipc::BROWSER_AGENTS) is not sent it.
    ///
    /// [`WorkspaceModel::browser_agents`]: crate::workspace_model::WorkspaceModel::browser_agents
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_browser_agents"
    )]
    pub browser_agents: Option<Vec<crate::browser_agent::BrowserAgent>>,
}

/// The allocation the host replaced and the exact session that superseded it
/// on the same card. Window drafts belong to that conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatTransferSource {
    pub previous: crate::model::TerminalId,
    pub current: crate::chat::Session,
}

impl EditEffects {
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
            && self.closed.is_empty()
            && self.channels.is_empty()
            && self.projects.is_empty()
            && self.removed_projects.is_empty()
            && self.removed_channels.is_empty()
            && self.navigation_orders.is_empty()
            && self.removed_agents.is_empty()
            && self.agents.is_empty()
            && self.project_order.is_none()
            && self.chat_transfer_source.is_none()
            && self.browser_agents.is_none()
    }
}

/// A write acknowledgment containing only the state that edit changed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EditReceipt {
    pub identity: uuid::Uuid,
    pub sequence: u64,
    pub effects: EditEffects,
}

/// The views of one edge, as complete views rather than as an edit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewChanges {
    /// Highest model snapshot sequence read while resolving these scopes.
    /// The observer also sets this to the edge sequence for derived views.
    pub sequence: u64,
    /// Exact query sequences for views resolved by individual scoped reads.
    pub observed: HashMap<Scope, u64>,
    /// Each changed scope's complete view after the edge. A view a subscriber
    /// already holds at a later revision is newer than this one.
    pub views: Vec<View>,
    /// Scopes the edge deleted, with the revision they had. A view held at a
    /// later revision is a later incarnation of the scope and stays.
    pub removed: Vec<(Scope, u64)>,
    /// A scope read found no row at this exact model sequence.
    pub absent: Vec<(Scope, u64)>,
}

impl ViewChanges {
    pub fn is_empty(&self) -> bool {
        self.views.is_empty() && self.removed.is_empty() && self.absent.is_empty()
    }
}

/// How one edge applied to a [`Mirror`].
#[derive(Debug, Default, PartialEq)]
pub struct Applied {
    pub changes: ViewChanges,
    /// Scopes whose new content the edge does not determine for this copy;
    /// read each with `ReadWorkspaceView` and [`Mirror::install`] it.
    pub unresolved: Vec<Scope>,
}

/// A subscriber's copy of every view, kept current by applying edges.
///
/// It holds exactly what the registry held after the last edge it applied, so
/// a revision mismatch means an edge is missing or the daemon changed a view
/// without one, and the scope is read rather than guessed.
#[derive(Debug, Default)]
pub struct Mirror {
    identity: Option<uuid::Uuid>,
    views: HashMap<Scope, View>,
}

impl Mirror {
    pub fn new(views: &[View]) -> Self {
        Self {
            identity: None,
            views: views
                .iter()
                .map(|view| (view.scope.clone(), view.clone()))
                .collect(),
        }
    }

    pub fn for_model(model: &super::WorkspaceModel) -> Self {
        let mut mirror = Self::new(&model.views);
        mirror.identity = Some(model.identity);
        mirror
    }

    pub fn identity(&self) -> Option<uuid::Uuid> {
        self.identity
    }

    pub fn revision(&self, scope: &Scope) -> Option<u64> {
        self.views.get(scope).map(|view| view.revision)
    }

    /// Every view this copy holds, in no particular order.
    pub fn views(&self) -> impl Iterator<Item = &View> {
        self.views.values()
    }

    /// Applies one edge's view effects.
    ///
    /// Every scope the edge names is reported with the newest view this copy
    /// holds, even one a read already brought past the edge: the subscriber
    /// may have installed an older snapshot since, and the edge is its only
    /// prompt to take the newer view.
    pub fn apply(&mut self, edit: &ModelEdit, effects: &EditEffects) -> Applied {
        let mut applied = Applied::default();
        let mut changed = Vec::new();
        for revision in &effects.views {
            let held = self.revision(&revision.scope);
            match (revision.before, revision.after) {
                (Some(before), None) => {
                    applied
                        .changes
                        .removed
                        .push((revision.scope.clone(), before));
                    // A later incarnation of a recreated worktree scope stays.
                    match held {
                        Some(held) if held <= before => {
                            self.views.remove(&revision.scope);
                        }
                        Some(_) => applied
                            .changes
                            .views
                            .push(self.views[&revision.scope].clone()),
                        None => {}
                    }
                }
                (_, Some(after)) if held.is_some_and(|held| held >= after) => {
                    applied
                        .changes
                        .views
                        .push(self.views[&revision.scope].clone());
                }
                (_, Some(after)) => changed.push((revision, after)),
                (None, None) => {}
            }
        }
        if changed.is_empty() {
            return applied;
        }
        let derived = match edit {
            ModelEdit::ChangeView { scope, change, .. } => {
                self.derive(scope, change, &changed, effects)
            }
            _ => None,
        };
        match derived {
            Some(views) => {
                for view in views {
                    self.views.insert(view.scope.clone(), view.clone());
                    applied.changes.views.push(view);
                }
            }
            None => {
                applied.unresolved = changed
                    .into_iter()
                    .map(|(revision, _)| revision.scope.clone())
                    .collect();
            }
        }
        applied
    }

    /// The views `change` leaves, if this copy holds exactly what the registry
    /// changed: every scope at its pre-edit revision. A scope the edit created
    /// is not derived, except as a transfer's destination: an insert into it
    /// may have been refused for a resource another view holds.
    fn derive(
        &self,
        scope: &Scope,
        change: &Change,
        changed: &[(&ViewRevision, u64)],
        effects: &EditEffects,
    ) -> Option<Vec<View>> {
        let held = |revision: &ViewRevision| -> Option<View> {
            match (revision.before, self.views.get(&revision.scope)) {
                (Some(before), Some(view)) if view.revision == before => Some(view.clone()),
                _ => None,
            }
        };
        let transfer_pane = |view: &mut View, id: CardId| {
            let pane = view.panes.iter_mut().find(|pane| pane.id == id)?;
            if let Some(source) = &effects.chat_transfer_source {
                if !matches!(&pane.kind, crate::model::CardKind::Chat(chat) if chat.id == source.previous)
                {
                    return None;
                }
                pane.kind = crate::model::CardKind::Chat(source.current.clone());
                view.record_chat_pane_succession(views::ChatPaneSuccession {
                    pane: id,
                    previous: source.previous,
                    current: source.current.id,
                });
            }
            Some(())
        };
        let views = match change {
            Change::Transfer {
                id, destination, ..
            } if destination == scope => {
                let [(revision, after)] = changed else {
                    return None;
                };
                if &revision.scope != scope || effects.chat_transfer_source.is_none() {
                    return None;
                }
                let mut view = held(revision)?;
                transfer_pane(&mut view, *id)?;
                view.revision = *after;
                vec![view]
            }
            Change::Transfer {
                id,
                destination,
                before,
            } => {
                let [first, second] = changed else {
                    return None;
                };
                let (source, target) = if &first.0.scope == scope {
                    (first, second)
                } else {
                    (second, first)
                };
                if &source.0.scope != scope || &target.0.scope != destination {
                    return None;
                }
                let target_view = match target.0.before {
                    None if !self.views.contains_key(destination) => {
                        View::empty(destination.clone())
                    }
                    _ => held(target.0)?,
                };
                let mut views = vec![held(source.0)?, target_view];
                transfer_pane(&mut views[0], *id)?;
                views::transfer(&mut views, scope, *id, destination, *before).ok()?;
                views[0].revision = source.1;
                views[1].revision = target.1;
                views
            }
            _ => {
                let [(revision, after)] = changed else {
                    return None;
                };
                if &revision.scope != scope {
                    return None;
                }
                let mut view = held(revision)?;
                if let Some(source) = &effects.chat_transfer_source {
                    let Change::Update { before, pane } = change else {
                        return None;
                    };
                    let crate::model::CardKind::Chat(previous) = &before.kind else {
                        return None;
                    };
                    if previous.id != source.previous || !view.panes.iter().any(|held| {
                        held.id == pane.id && matches!(&held.kind, crate::model::CardKind::Chat(chat) if chat.id == previous.id)
                    }) {
                        return None;
                    }
                    if previous.is_unstarted() {
                        // A first send proves only the draft it directly replaced.
                        view.chat_pane_successions
                            .retain(|proof| proof.pane != pane.id);
                    }
                    // Apply custody after the kind changes, which removes all
                    // proofs for the previous kind. Preserve only ancestors
                    // whose last proven allocation is this resume's source.
                    let custody = std::mem::take(&mut view.chat_pane_successions);
                    view.apply(change).ok()?;
                    if !view.panes.iter().any(|held| {
                        held.id == pane.id && matches!(&held.kind, crate::model::CardKind::Chat(chat) if chat == &source.current)
                    }) {
                        return None;
                    }
                    view.chat_pane_successions = custody;
                    view.record_chat_pane_succession(views::ChatPaneSuccession {
                        pane: pane.id,
                        previous: source.previous,
                        current: source.current.id,
                    });
                } else {
                    view.apply(change).ok()?;
                    // The daemon can learn a first identity from its managed
                    // agent even if the pane still starts out unnamed here.
                    if matches!(
                        change,
                        Change::Insert { .. }
                            | Change::InsertIfEmpty { .. }
                            | Change::Update { .. }
                    ) && view.panes.iter().any(|pane| {
                        pane.id == change.pane_id()
                            && matches!(&pane.kind, crate::model::CardKind::Chat(chat)
                                if chat.launch.session_id.is_none()
                                    && chat.proof.is_some()
                                    && matches!(chat.launch.provider,
                                        crate::agent::Provider::Codex
                                            | crate::agent::Provider::Antigravity
                                            | crate::agent::Provider::Muse
                                            | crate::agent::Provider::OpenCode
                                            | crate::agent::Provider::Vibe))
                    }) {
                        return None;
                    }
                }
                view.revision = *after;
                vec![view]
            }
        };
        // The registry closed exactly these; a copy that disagrees is read.
        let retired = |id: &CardId| {
            views
                .iter()
                .all(|view| view.panes.iter().all(|pane| pane.id != *id))
                && views.iter().any(|view| view.retired.contains(id))
        };
        if !effects.closed.iter().all(retired) {
            return None;
        }
        Some(views)
    }

    /// Installs a scoped query's result with its exact consistency sequence.
    /// Absence uses that sequence rather than this mirror's old view revision:
    /// another connection may already have delivered a newer view to the UI.
    pub fn install_at(&mut self, scope: Scope, view: Option<View>, sequence: u64) -> ViewChanges {
        if view.is_none() {
            self.views.remove(&scope);
            return ViewChanges {
                sequence,
                absent: vec![(scope, sequence)],
                ..Default::default()
            };
        }
        let mut changes = self.install(scope.clone(), view);
        changes.sequence = sequence;
        changes.observed.insert(scope, sequence);
        changes
    }

    /// Records a scope as read, unless this copy already holds it at a later
    /// revision. Returns what the subscriber should install: the newest view
    /// this copy holds, or the removal of the one it held.
    pub fn install(&mut self, scope: Scope, view: Option<View>) -> ViewChanges {
        match view {
            Some(view) => {
                if self
                    .revision(&scope)
                    .is_none_or(|held| held < view.revision)
                {
                    self.views.insert(scope.clone(), view);
                }
                ViewChanges {
                    sequence: 0,
                    observed: HashMap::new(),
                    views: vec![self.views[&scope].clone()],
                    removed: Vec::new(),
                    absent: Vec::new(),
                }
            }
            None => ViewChanges {
                sequence: 0,
                observed: HashMap::new(),
                views: Vec::new(),
                absent: Vec::new(),
                removed: self
                    .views
                    .remove(&scope)
                    .map(|view| (scope, view.revision))
                    .into_iter()
                    .collect(),
            },
        }
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests;
