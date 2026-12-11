//! A window's copy of a registry it does not write for itself: another
//! device's, which a window that shows several devices keeps beside its own
//! (#5592).
//!
//! The copy follows the registry as the window's own model does, from a
//! complete read and then from the edges the daemon reports, and orders them
//! the same way. A complete read can be older than an edge already installed,
//! as a reconnect's baseline can race a newer edge or a publisher's receipt,
//! so every row and view remembers the sequence it was last observed at, and
//! a read never puts back what something newer has already replaced.
//!
//! Unlike the window's own model, the copy holds nothing of the window's: no
//! unshared channels, seeds or pending closes. It is what the registry holds,
//! and nothing else.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use uuid::Uuid;

use super::{
    WorkspaceModel,
    delta::{EditEffects, ViewChanges},
    views::{Scope, View},
};
use crate::model::{AgentId, ChannelId};

/// A row of the registry, by what identifies it across reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Row {
    Project(PathBuf),
    Channel(ChannelId),
    Navigation(PathBuf),
    ProjectOrder,
    Agent(AgentId),
    BrowserAgents,
}

/// When each view was last observed, and which scopes were last observed
/// absent, past the latest complete read.
#[derive(Debug, Default)]
struct ViewFences {
    /// The sequence of the latest complete read. Only what is newer than it
    /// is fenced.
    snapshot_sequence: u64,
    view_sequences: HashMap<Scope, u64>,
    scope_absences: HashMap<Scope, u64>,
}

/// Where a scope's view was last observed: the newest sequence each scope's
/// view was observed at, and the newest each scope was observed not to
/// exist at, past `floor`, the sequence of the latest complete read.
pub struct ScopeFences<'a> {
    pub floor: u64,
    pub view_sequences: &'a mut HashMap<Scope, u64>,
    pub scope_absences: &'a mut HashMap<Scope, u64>,
}

/// Installs `changes` over `views`, keeping each view only where it is
/// newer than the one held and each removal only where nothing newer
/// recreated the scope. `current` says whether the changes are newer than
/// the latest complete read, so a scope the views lack may be added.
/// `installed` sees each view as it replaces or adds one. Returns whether
/// `views` changed.
pub fn install_view_changes(
    views: &mut Vec<View>,
    fences: ScopeFences<'_>,
    changes: ViewChanges,
    current: bool,
    mut installed: impl FnMut(&View),
) -> bool {
    let floor = fences.floor;
    let mut changed = false;
    for view in changes.views {
        let read = changes.observed.get(&view.scope).copied();
        let sequence = read.unwrap_or(changes.sequence);
        if fences
            .scope_absences
            .get(&view.scope)
            .is_some_and(|absence| *absence >= sequence)
        {
            continue;
        }
        if sequence > floor {
            fences
                .view_sequences
                .entry(view.scope.clone())
                .and_modify(|held| *held = (*held).max(sequence))
                .or_insert(sequence);
        }
        match views.iter_mut().find(|held| held.scope == view.scope) {
            Some(held) if held.revision < view.revision => {
                installed(&view);
                *held = view;
                changed = true;
            }
            Some(_) => {}
            None if read.map_or(current, |sequence| sequence > floor) => {
                installed(&view);
                views.push(view);
                changed = true;
            }
            None => {}
        }
    }
    if !changes.removed.is_empty() {
        // Registry maintenance can retire a batch of empty views at once.
        // Compact the views in order, using the newest removal per scope as
        // its revision fence.
        let mut removed = HashMap::with_capacity(changes.removed.len());
        for (scope, revision) in changes.removed {
            removed
                .entry(scope)
                .and_modify(|(held, _)| *held = u64::max(*held, revision))
                .or_insert((revision, false));
        }
        let held = views.len();
        views.retain(|view| {
            let Some((revision, recreated)) = removed.get_mut(&view.scope) else {
                return true;
            };
            if view.revision <= *revision {
                return false;
            }
            *recreated = true;
            true
        });
        changed |= views.len() != held;
        if changes.sequence > floor {
            for (scope, (_, recreated)) in removed {
                fences
                    .view_sequences
                    .entry(scope.clone())
                    .and_modify(|held| *held = (*held).max(changes.sequence))
                    .or_insert(changes.sequence);
                if !recreated {
                    fences
                        .scope_absences
                        .entry(scope)
                        .and_modify(|held| *held = (*held).max(changes.sequence))
                        .or_insert(changes.sequence);
                }
            }
        }
    }
    for (scope, sequence) in changes.absent {
        if sequence <= floor {
            continue;
        }
        fences
            .scope_absences
            .entry(scope.clone())
            .and_modify(|held| *held = (*held).max(sequence))
            .or_insert(sequence);
        if fences
            .view_sequences
            .get(&scope)
            .is_some_and(|held| *held > sequence)
        {
            continue;
        }
        let count = views.len();
        views.retain(|view| view.scope != scope);
        changed |= count != views.len();
        fences.view_sequences.insert(scope, sequence);
    }
    changed
}

impl ViewFences {
    fn scoped(&mut self) -> ScopeFences<'_> {
        ScopeFences {
            floor: self.snapshot_sequence,
            view_sequences: &mut self.view_sequences,
            scope_absences: &mut self.scope_absences,
        }
    }
}

/// A copy of one registry, kept current from its reads and edges.
#[derive(Debug, Default)]
pub struct RegistryCopy {
    /// `None` until the first complete read, and again once the daemon says
    /// it has no registry to give.
    model: Option<WorkspaceModel>,
    fences: ViewFences,
    /// The newest sequence each row was observed at, past the latest
    /// complete read.
    rows: HashMap<Row, u64>,
}

impl RegistryCopy {
    /// The registry as last observed, once it has been read.
    pub fn model(&self) -> Option<&WorkspaceModel> {
        self.model.as_ref()
    }

    /// The registry's identity, once it has been read.
    pub fn identity(&self) -> Option<Uuid> {
        self.model.as_ref().map(|model| model.identity)
    }

    /// The daemon answered without a registry: nothing held is current.
    pub fn forget(&mut self) -> bool {
        self.fences = ViewFences::default();
        self.rows.clear();
        self.model.take().is_some()
    }

    /// Installs a complete read. One of another registry replaces the copy
    /// outright. One of the same registry that is older than something
    /// already installed keeps each newer row and view. A read older than
    /// the latest complete read changes nothing. Returns whether the copy
    /// changed.
    pub fn install_read(&mut self, mut model: WorkspaceModel) -> bool {
        let read_sequence = model.sequence;
        match &self.model {
            Some(held) if held.identity == model.identity => {
                if read_sequence < self.fences.snapshot_sequence {
                    return false;
                }
                if read_sequence < held.sequence
                    || self
                        .fences
                        .view_sequences
                        .values()
                        .any(|s| *s > read_sequence)
                    || self
                        .fences
                        .scope_absences
                        .values()
                        .any(|s| *s > read_sequence)
                    || self.rows.values().any(|s| *s > read_sequence)
                {
                    self.keep_newer(held, &mut model, read_sequence);
                }
            }
            _ => {
                self.fences = ViewFences::default();
                self.rows.clear();
            }
        }
        // `model.sequence` may keep a newer edge's watermark; the read's own
        // sequence is the floor of what it covers.
        let floor = self.fences.snapshot_sequence.max(read_sequence);
        self.fences.snapshot_sequence = floor;
        self.rows.retain(|_, sequence| *sequence > floor);
        self.fences
            .view_sequences
            .retain(|_, sequence| *sequence > floor);
        self.fences
            .scope_absences
            .retain(|_, sequence| *sequence > floor);
        let changed = self.model.as_ref() != Some(&model);
        self.model = Some(model);
        changed
    }

    /// Puts back into `model`, a read at `sequence`, each row and view that
    /// `held` observed later.
    fn keep_newer(&self, held: &WorkspaceModel, model: &mut WorkspaceModel, sequence: u64) {
        let newer = |row: &Row| self.rows.get(row).is_some_and(|held| *held > sequence);
        let (protected_channels, protected_projects) = self.newer_live_ancestors(held, sequence);
        for project in &held.projects {
            let row = Row::Project(project.repository.clone());
            if newer(&row)
                || (protected_projects.contains(&project.repository)
                    && model.project(&project.repository).is_none())
            {
                model
                    .projects
                    .retain(|read| read.repository != project.repository);
                model.projects.push(project.clone());
            }
        }
        model.projects.retain(|project| {
            !newer(&Row::Project(project.repository.clone()))
                || held.project(&project.repository).is_some()
        });
        for path in &held.closed_projects {
            if newer(&Row::Project(path.clone())) && !model.closed_projects.contains(path) {
                model.closed_projects.push(path.clone());
            }
        }
        model.closed_projects.retain(|path| {
            !protected_projects.contains(path)
                && (!newer(&Row::Project(path.clone())) || held.closed_projects.contains(path))
        });
        for channel in &held.channels {
            if newer(&Row::Channel(channel.id))
                || (protected_channels.contains(&channel.id) && model.channel(channel.id).is_none())
            {
                model.channels.retain(|read| read.id != channel.id);
                model.channels.push(channel.clone());
            }
        }
        model.channels.retain(|channel| {
            !newer(&Row::Channel(channel.id)) || held.channel(channel.id).is_some()
        });
        for agent in &held.agents {
            if newer(&Row::Agent(agent.id)) {
                model.agents.retain(|read| read.id != agent.id);
                model.agents.push(agent.clone());
            }
        }
        model.agents.retain(|agent| {
            !newer(&Row::Agent(agent.id)) || held.agents.iter().any(|held| held.id == agent.id)
        });
        for order in &held.navigation_orders {
            if newer(&Row::Navigation(order.repository.clone())) {
                model
                    .navigation_orders
                    .retain(|read| read.repository != order.repository);
                model.navigation_orders.push(order.clone());
            }
        }
        model.navigation_orders.retain(|order| {
            !newer(&Row::Navigation(order.repository.clone()))
                || held
                    .navigation_orders
                    .iter()
                    .any(|held| held.repository == order.repository)
        });
        if newer(&Row::ProjectOrder) {
            model.project_order = held.project_order.clone();
        }
        if newer(&Row::BrowserAgents) {
            model.browser_agents = held.browser_agents.clone();
        }
        model.views.retain(|view| {
            self.fences
                .scope_absences
                .get(&view.scope)
                .is_none_or(|absence| *absence <= sequence)
        });
        for view in &held.views {
            let read = model.views.iter().find(|read| read.scope == view.scope);
            let keep = read.is_some_and(|read| read.revision < view.revision)
                || (read.is_none()
                    && self
                        .fences
                        .view_sequences
                        .get(&view.scope)
                        .is_some_and(|held| *held > sequence));
            if keep {
                model.views.retain(|read| read.scope != view.scope);
                model.views.push(view.clone());
            }
        }
        model.sequence = model.sequence.max(held.sequence);
    }

    /// The channels and projects that something observed after `sequence`
    /// shows still exist: a read at `sequence` that lacks them is older,
    /// not a removal.
    fn newer_live_ancestors(
        &self,
        held: &WorkspaceModel,
        sequence: u64,
    ) -> (HashSet<ChannelId>, HashSet<PathBuf>) {
        let mut channels = HashSet::new();
        let mut projects = HashSet::new();
        for (scope, observed) in &self.fences.view_sequences {
            if *observed <= sequence || !held.views.iter().any(|view| &view.scope == scope) {
                continue;
            }
            match scope {
                Scope::Channel(id) => {
                    channels.insert(*id);
                    if let Some(channel) = held.channel(*id) {
                        projects.insert(channel.repository.clone());
                    }
                }
                Scope::Worktree { repository, .. } => {
                    projects.insert(repository.clone());
                }
            }
        }
        for (row, observed) in &self.rows {
            if *observed <= sequence {
                continue;
            }
            match row {
                Row::Channel(id) => {
                    if let Some(channel) = held.channel(*id) {
                        projects.insert(channel.repository.clone());
                    }
                }
                Row::Navigation(repository)
                    if held
                        .navigation_orders
                        .iter()
                        .any(|order| &order.repository == repository) =>
                {
                    projects.insert(repository.clone());
                }
                _ => {}
            }
        }
        (channels, projects)
    }

    /// Installs complete views a reply carried, such as a publisher's
    /// receipt. Changes nothing for another registry, or before the first
    /// read. Returns whether the copy changed.
    pub fn install_views(&mut self, identity: Option<Uuid>, changes: ViewChanges) -> bool {
        let Some(model) = self.model.as_mut() else {
            return false;
        };
        if identity.is_some_and(|identity| identity != model.identity) {
            return false;
        }
        let current = changes.sequence > self.fences.snapshot_sequence;
        install_view_changes(
            &mut model.views,
            self.fences.scoped(),
            changes,
            current,
            |_| {},
        )
    }

    /// Installs one observed edge at `sequence`: its complete views and the
    /// rows it changed. Changes nothing for another registry, or before the
    /// first read. Returns whether the copy changed.
    pub fn install_edge(
        &mut self,
        sequence: u64,
        identity: Option<Uuid>,
        views: ViewChanges,
        effects: EditEffects,
    ) -> bool {
        let Some(held) = self.model.as_ref() else {
            return false;
        };
        if identity.is_some_and(|identity| identity != held.identity) {
            return false;
        }
        let floor = self.fences.snapshot_sequence;
        let current = sequence > floor;
        let Some(model) = self.model.as_mut() else {
            return false;
        };
        let mut changed = install_view_changes(
            &mut model.views,
            self.fences.scoped(),
            views,
            current,
            |_| {},
        );
        if sequence < floor {
            // The latest read already covers this edge's rows.
            return changed;
        }
        // After the edge's own views, as the window's model does: a view the
        // observer read past this edge, such as a revived channel's, keeps
        // its rows.
        let (protected_channels, protected_projects) = match &self.model {
            Some(held)
                if !effects.removed_projects.is_empty() || !effects.removed_channels.is_empty() =>
            {
                self.newer_live_ancestors(held, sequence)
            }
            _ => Default::default(),
        };
        let Some(model) = self.model.as_mut() else {
            return changed;
        };
        let rows = &mut self.rows;
        let mut accepts = |row: Row| {
            let held = rows.entry(row).or_insert(floor);
            if sequence < *held {
                false
            } else {
                *held = sequence;
                true
            }
        };
        for project in effects.projects {
            if !accepts(Row::Project(project.repository.clone())) {
                continue;
            }
            let reopened = model.closed_projects.len();
            model
                .closed_projects
                .retain(|path| path != &project.repository);
            changed |= model.closed_projects.len() != reopened;
            match model
                .projects
                .iter_mut()
                .find(|held| held.repository == project.repository)
            {
                Some(held) if *held == project => {}
                Some(held) => {
                    *held = project;
                    changed = true;
                }
                None => {
                    model.projects.push(project);
                    changed = true;
                }
            }
        }
        for repository in effects.removed_projects {
            // Closing a project also deletes its order, and drops it from
            // the project order.
            if accepts(Row::Navigation(repository.clone())) {
                let held = model.navigation_orders.len();
                model
                    .navigation_orders
                    .retain(|held| held.repository != repository);
                changed |= model.navigation_orders.len() != held;
            }
            if model.project_order.contains(&repository) && accepts(Row::ProjectOrder) {
                model.project_order.retain(|held| *held != repository);
                changed = true;
            }
            if protected_projects.contains(&repository)
                || !accepts(Row::Project(repository.clone()))
            {
                continue;
            }
            model.projects.retain(|held| held.repository != repository);
            if !model.closed_projects.contains(&repository) {
                model.closed_projects.push(repository);
            }
            changed = true;
        }
        for channel in effects.channels {
            if !accepts(Row::Channel(channel.id)) {
                continue;
            }
            match model.channels.iter_mut().find(|held| held.id == channel.id) {
                Some(held) if *held == channel => {}
                Some(held) => {
                    *held = channel;
                    changed = true;
                }
                None => {
                    model.channels.push(channel);
                    changed = true;
                }
            }
        }
        for id in effects.removed_channels {
            if protected_channels.contains(&id) || !accepts(Row::Channel(id)) {
                continue;
            }
            let held = model.channels.len();
            model.channels.retain(|held| held.id != id);
            changed |= model.channels.len() != held;
        }
        for order in effects.navigation_orders {
            if !accepts(Row::Navigation(order.repository.clone())) {
                continue;
            }
            let held = model
                .navigation_orders
                .iter()
                .find(|held| held.repository == order.repository);
            if held.map_or(order.items.is_empty(), |held| *held == order) {
                continue;
            }
            model
                .navigation_orders
                .retain(|held| held.repository != order.repository);
            if !order.items.is_empty() {
                model.navigation_orders.push(order);
            }
            changed = true;
        }
        if let Some(order) = effects.project_order
            && accepts(Row::ProjectOrder)
            && model.project_order != order
        {
            model.project_order = order;
            changed = true;
        }
        if let Some(browsers) = effects.browser_agents
            && accepts(Row::BrowserAgents)
            && model.browser_agents != browsers
        {
            model.browser_agents = browsers;
            changed = true;
        }
        for agent in effects.agents {
            if !accepts(Row::Agent(agent.id)) {
                continue;
            }
            match model.agents.iter_mut().find(|held| held.id == agent.id) {
                Some(held) if *held == agent => {}
                Some(held) => {
                    *held = agent;
                    changed = true;
                }
                None => {
                    model.agents.push(agent);
                    changed = true;
                }
            }
        }
        for id in effects.removed_agents {
            if !accepts(Row::Agent(id)) {
                continue;
            }
            let held = model.agents.len();
            model.agents.retain(|agent| agent.id != id);
            changed |= model.agents.len() != held;
        }
        model.sequence = model.sequence.max(sequence);
        changed
    }
}

#[cfg(test)]
mod tests;
