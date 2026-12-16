//! Project/worktree navigation and the active worktree's Git panel.
//!
//! This module deliberately keeps the sidebar's presentation state separate
//! from repository discovery. Slow Git and GitHub work belongs outside the UI
//! thread; the view consumes small, immutable snapshots assembled from those
//! services.
//!
//! `view` runs on every terminal wake rather than on every interaction, so it
//! derives nothing that an entity already determines: folded filter keys,
//! widget identities, and accessible names are built once per entity.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
};

use cosmic::{
    Element,
    iced::{Alignment, Length, Padding, id::Id},
    theme,
    widget::{self, button, icon},
};
use unicode_casefold::UnicodeCaseFold;
use url::Url;

use crate::{
    design::{self, NavigationLayout, STATUS_ICON_SIZE, space},
    github::{PullRequest, PullRequestCheck},
    model::{CardId, ChannelId, ProjectId, ProjectKind, ProjectState, WorktreeId},
    repository::{
        BranchComparison, ChangeArea, ChangeKind, ChangedPath, CommitIdentity, CommitSummary,
        ConflictKind, DiffBasis, DirtyState, DiscardRequest, HISTORY_PAGE_SIZE, HeadState,
        InProgressOperation, Oid, OperationKind, PathSelection, PushTarget, RemoteRecord, RepoPath,
        RepositoryId, RepositoryInfo, RepositorySnapshot, SnapshotDigest, StatusSnapshot,
        TrackingState, ValidatedBranchName, ValidatedRefName, WorktreeRecord, build_file_tree,
        build_file_tree_with_directories,
    },
    splitter::{Edge as SplitterEdge, Splitter},
    ui_controls::Icon,
};
use row_interaction::RowInteraction;

mod attention;
mod digest;
pub use attention::{
    Concern as UpdateConcern, State as AttentionState, Summary as AttentionSummary,
};
pub use digest::{
    ChangesDigest, ChatShare, NextStep, SummaryActions, changes_digest, changes_digest_for,
    changes_summary,
};

mod attention_inputs;

mod members;
pub use members::{
    Ground as MembersGround, Member as ChannelMember, MemberState as ChannelMemberState,
    Members as ChannelMembers, view as members_mark,
};

pub mod navigation;

mod rail;

pub use crate::revision::{Revisioned, SharedRevisioned};

mod selection;
pub use selection::{Intent as SelectionIntent, Row as SelectionRow};

pub fn selection_row_focus_id(row: SelectionRow) -> Id {
    match row {
        SelectionRow::Project(id) => entity_id("project.open", id),
        SelectionRow::Worktree(_, id) => entity_id("worktree.open", id),
        SelectionRow::Channel(id) => entity_id("channel.open", id),
        SelectionRow::Card(id) => card_open_id(id),
    }
}

fn card_open_id(card: CardId) -> Id {
    entity_id("card.open", card)
}

/// The rendered bounds of the expanded pane, and the only bounds it has:
/// `crate::settings` validates persisted widths against these, so a width can
/// no longer pass validation and then silently render clamped.
pub const EXPANDED_WIDTH_MIN: f32 = design::NAVIGATION_MIN_WIDTH;
pub const EXPANDED_WIDTH_MAX: f32 = design::NAVIGATION_MAX_WIDTH;
/// Rendered when a persisted width is not a finite number. Mirrors
/// `settings::AppSettings::default`, so a corrupt file looks like a fresh one.
const DEFAULT_EXPANDED_WIDTH: f32 = design::NAVIGATION_DEFAULT_WIDTH;
const COMPACT_WIDTH: f32 = design::NAVIGATION_RAIL_WIDTH;
const HEADER_HEIGHT: f32 = design::HEADER_CONTENT_HEIGHT;
const PROJECT_HEADER_HEIGHT: f32 = design::ROW_HEIGHT;
const WORKTREE_ROW_HEIGHT: f32 = design::ROW_HEIGHT;
const ICON_CONTROL_SIZE: f32 = design::PRIMARY_CONTROL_SIZE;
const ROW_ICON_WIDTH: f32 = 20.0;
// Sidebar identities lead their rows' labels, so they take the leading glyph
// size rather than the panel rows' while retaining the shared row grid.
const ROW_ICON_SIZE: u16 = design::LEADING_ICON_SIZE;
const CHILD_ROW_ICON_SIZE: u16 = ROW_ICON_SIZE;
const CHILD_ROW_TEXT_SIZE: f32 = design::TEXT_BODY;
/// The line box a navigation row's label is centred in: libcosmic's body
/// preset's, which the rows' heights were chosen around, so a label lands on
/// whole pixels whether or not a search highlights it.
const ROW_TEXT_LINE: f32 = 21.0;
// Controls and status indicators retain the shared workspace chrome sizes.

/// Horizontal step between one row slot and the next, and the unit the rest of
/// the grid is built from. A compile-time number rather than a theme's
/// spacing, because `row_interaction`'s pointer regions and the rail's
/// row width are derived from it and neither of those can ask a theme.
const ROW_GUTTER: f32 = space::XS;
const _: () = assert!(ROW_ICON_WIDTH + ROW_GUTTER == design::list::TEXT_INDENT);
/// The column a live indicator takes at a row's end while it has one. A
/// spinner, a state's mark, and a one-figure unread or chat count all fit
/// in it, so indicators line up down the list; a count of ten or more, or
/// an unread count beside a more urgent mark, widens it towards the title.
/// A row with no indicator keeps no room for one: its title runs to the
/// row's end, and an indicator that arrives ends the title's visible text
/// earlier without moving anything else in the row.
const ROW_STATUS_WIDTH: f32 = design::ROW_ICON_SIZE as f32;
const _: () = assert!(ROW_STATUS_WIDTH >= crate::ui_controls::COUNT_BADGE_HEIGHT);
/// The project header's hover-revealed commands: disclose, new channel, new
/// worktree. Reserved inside the header row so a long project name fades
/// instead of running under them, and read by `row_interaction::header_at` so
/// the same three controls stay out of the group's drag region.
const HEADER_ACTION_WIDTH: f32 = 3.0 * ICON_CONTROL_SIZE;

/// The glyph for "a worktree on a branch": [`Icon::Worktree`], wherever a
/// worktree is shown, so the same idea is not drawn two ways.
pub fn worktree_icon() -> widget::icon::Handle {
    Icon::Worktree.handle()
}
const RESIZE_HANDLE_NAME: &str = "Resize sidebar";
/// Height of one source-control panel row. Denser than the navigation rows
/// above it because the panel lists paths rather than entities.
const PANEL_ROW_HEIGHT: f32 = design::DENSE_ROW_HEIGHT;
/// How many file-tree rows the `Files` section renders at once.
///
/// `git ls-files` on a large repository returns six-figure path counts, and
/// this list is built eagerly like the project navigation above it. The bound
/// is explicit - the section says how many rows it withheld and the quick
/// filter narrows to them - rather than a silent truncation.
pub(crate) const MAX_VISIBLE_FILE_ROWS: usize = 400;
/// How many change rows one `Changes` group renders at once, bounded for the
/// same reason as the file tree. "Stage all" and "Unstage all" act on exactly
/// the rows that are visible, so the bound is never a hidden side effect.
const MAX_VISIBLE_CHANGE_ROWS: usize = 200;
/// How many open pull requests one listing asks `gh` for.
///
/// Defined here, beside the only surfaces that render a number out of the
/// result, because they are the only things that can be wrong about it: a page
/// that comes back full is a floor on the repository, not a count of it, and
/// nothing downstream can tell the difference from the [`Vec`] alone.
/// `app.rs`'s `ListPullRequestsRequest` reads this rather than repeating the
/// number, so the page size and the surfaces that qualify it cannot drift.
pub const PULL_REQUEST_LIST_LIMIT: u16 = crate::github::SIDEBAR_PULL_REQUEST_LIMIT;

/// The responsive density selected by the application from its available
/// width. Compact mode is the `COMPACT_WIDTH` rail: it keeps every command it
/// renders as a named, focusable icon, and applies no state it cannot render a
/// control for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarMode {
    Compact,
    #[default]
    Expanded,
}

impl SidebarMode {
    /// Selects the compact rail for narrow application windows.
    pub fn for_width(window_width: f32) -> Self {
        match design::ShellLayout::for_width(window_width).navigation {
            NavigationLayout::Rail => Self::Compact,
            NavigationLayout::Expanded => Self::Expanded,
        }
    }
}

/// Coarse filters which can be combined with the free-text query. A view
/// saved by a build that had a pull request filter restores as `All`; its
/// list now lives in the Worktrees pane (see `known_or_default`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SidebarFilter {
    #[default]
    All,
    Attention,
}

/// Where a card's attention shows, as only the application knows it. The
/// Attention filter keeps the rows a card was listed in when it is dealt
/// with, and needs both halves to find them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttentionPlacement<'a> {
    /// The channels holding the card.
    pub channels: Vec<ChannelId>,
    /// The rows the list draws now. Only these are kept: a row hidden by a
    /// search or a collapsed project was never under the pointer. Shared, so
    /// a batch of reads gathers them once.
    pub listed: &'a [SelectionRow],
}

/// Loading is explicit so an empty repository list is never mistaken for an
/// in-flight refresh.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SidebarDataState {
    #[default]
    Loading,
    Ready,
    Error(String),
}

/// Immutable data presented by the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarModel {
    pub mode: SidebarMode,
    pub data_state: SidebarDataState,
    pub external_editors: SharedRevisioned<Vec<SidebarEditor>>,
    /// Enables standalone editor file actions; other hosts keep editor-only menus.
    pub file_management: bool,
    /// The device whose projects this window shows, or `None` for this
    /// computer. Its menus offer only what runs there.
    pub device: Option<String>,
    /// Revisioned and `Arc`-backed so the navigation list can snapshot and
    /// recognize an unchanged project list in O(1) on every frame.
    pub projects: SharedRevisioned<Vec<SidebarProject>>,
    /// Model projects waiting for their first successful local checkout read.
    /// Each is drawn where its project will sort once it loads; see
    /// [`Self::project_ranks`].
    pub unavailable_projects: SharedRevisioned<Vec<UnavailableProject>>,
    /// Each arranged project's place in the order the sidebar was last sorted
    /// by, by repository. Projects without one follow, by path. It is kept
    /// apart from `projects` because an unavailable project has no row there
    /// yet, but must still be drawn where it will land once it loads, rather
    /// than jump when it does.
    project_ranks: SharedRevisioned<HashMap<PathBuf, usize>>,
    /// Source-control data for the active worktree, and only for it. The panel
    /// shows exactly one worktree, so loading a snapshot per project would read
    /// Git for surfaces nobody is looking at.
    pub source_control: Option<SourceControlModel>,
}

impl SidebarModel {
    pub fn has_project_rows(&self) -> bool {
        !self.projects.is_empty() || !self.unavailable_projects.is_empty()
    }

    /// Apply timestamps from successful, persisted worktree creation journals.
    /// Never substitute a commit time or a discovery time for creation.
    pub fn apply_worktree_creation_times<P: AsRef<Path>>(
        &mut self,
        times: impl IntoIterator<Item = (P, i64)>,
    ) {
        for (path, created) in times {
            for project in &mut self.projects {
                if let Some(worktree) = project
                    .worktrees
                    .iter_mut()
                    .find(|row| row.path == path.as_ref())
                {
                    worktree.created_at_unix_ms = Some(
                        worktree
                            .created_at_unix_ms
                            .map_or(created, |known| known.max(created)),
                    );
                }
            }
        }
    }

    /// Known projects follow the durable order; unknown projects use a stable
    /// path/identity fallback, independent of asynchronous load completion.
    pub fn apply_project_order(&mut self, order: &[ProjectId]) {
        self.projects.sort_by_key(|project| {
            (
                order
                    .iter()
                    .position(|id| *id == project.id)
                    .unwrap_or(usize::MAX),
                project.repository.clone(),
                project.id,
            )
        });
        let mut ranks = HashMap::with_capacity(order.len());
        for (rank, id) in order.iter().enumerate() {
            if let Some(project) = self.project(*id) {
                ranks.entry(project.repository.clone()).or_insert(rank);
            }
        }
        self.set_project_ranks(ranks);
    }

    /// Lists projects in the shared order every window uses, by repository,
    /// with a project it does not hold after every one it does, by path (see
    /// [`crate::workspace_model::project_rank`]). Whether anything moved; an
    /// order already in place leaves the list, and its revision, untouched.
    pub fn apply_shared_project_order(&mut self, ranks: &HashMap<&Path, usize>) -> bool {
        if self.project_ranks.len() != ranks.len()
            || ranks
                .iter()
                .any(|(repository, rank)| self.project_ranks.get(*repository) != Some(rank))
        {
            SharedRevisioned::set(
                &mut self.project_ranks,
                ranks
                    .iter()
                    .map(|(repository, rank)| (repository.to_path_buf(), *rank))
                    .collect(),
            );
        }
        fn key<'a>(
            ranks: &HashMap<&Path, usize>,
            project: &'a SidebarProject,
        ) -> (usize, &'a Path, ProjectId) {
            (
                ranks
                    .get(project.repository.as_path())
                    .copied()
                    .unwrap_or(usize::MAX),
                &project.repository,
                project.id,
            )
        }
        if self
            .projects
            .iter()
            .map(|project| key(ranks, project))
            .is_sorted()
        {
            return false;
        }
        self.projects
            .sort_by(|left, right| key(ranks, left).cmp(&key(ranks, right)));
        true
    }

    /// Replaces the ranks only when they differ, so an order that is already
    /// in place leaves the navigation cache valid.
    fn set_project_ranks(&mut self, ranks: HashMap<PathBuf, usize>) {
        if *self.project_ranks != ranks {
            SharedRevisioned::set(&mut self.project_ranks, ranks);
        }
    }

    /// Places each unavailable row among `projects`, already in list order,
    /// where its project will sort once it loads, so that it does not jump
    /// when it does. Rows of equal key go before the project, as an
    /// unranked one sorts by path.
    fn interleave_unavailable<'a, P>(
        &self,
        projects: impl IntoIterator<Item = P>,
        repository: impl Fn(&P) -> &Path,
        unavailable: Vec<&'a UnavailableProject>,
    ) -> Vec<ListedRow<'a, P>> {
        interleave_unavailable(&self.project_ranks, projects, repository, unavailable)
    }

    /// Every project's repository in the order the list draws them,
    /// unavailable ones included: the order a first reorder arranges, so a
    /// project that cannot be read yet keeps the place it is drawn in.
    pub fn listed_repositories(&self) -> Vec<PathBuf> {
        self.interleave_unavailable(
            &self.projects,
            |project| &project.repository,
            self.unavailable_projects.iter().collect(),
        )
        .into_iter()
        .map(|row| match row {
            ListedRow::Project(project) => project.repository.clone(),
            ListedRow::Unavailable(row) => row.repository.clone(),
        })
        .collect()
    }

    pub fn reorder_project(&mut self, project: ProjectId, before: Option<ProjectId>) -> bool {
        let Some(from) = self.projects.iter().position(|entry| entry.id == project) else {
            return false;
        };
        let target = match before {
            Some(id) => match self.projects.iter().position(|entry| entry.id == id) {
                Some(index) => index,
                None => return false,
            },
            None => self.projects.len(),
        };
        let to = target.saturating_sub(usize::from(from < target));
        if from == to {
            return false;
        }
        let project = self.projects.remove(from);
        self.projects.insert(to, project);
        true
    }

    pub fn ready(mode: SidebarMode, projects: Vec<SidebarProject>) -> Self {
        Self {
            mode,
            data_state: SidebarDataState::Ready,
            projects: projects.into(),
            unavailable_projects: SharedRevisioned::default(),
            project_ranks: SharedRevisioned::default(),
            source_control: None,
            external_editors: SharedRevisioned::default(),
            file_management: false,
            device: None,
        }
    }

    /// The model for a window showing `device`'s projects, or this
    /// computer's.
    pub fn on_device(self, device: Option<String>) -> Self {
        Self { device, ..self }
    }

    pub fn loading(mode: SidebarMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    pub fn error(mode: SidebarMode, message: impl Into<String>) -> Self {
        Self {
            mode,
            data_state: SidebarDataState::Error(message.into()),
            projects: SharedRevisioned::default(),
            unavailable_projects: SharedRevisioned::default(),
            project_ranks: SharedRevisioned::default(),
            source_control: None,
            external_editors: SharedRevisioned::default(),
            file_management: false,
            device: None,
        }
    }

    fn project_menus(&self) -> ProjectMenus<'_> {
        ProjectMenus {
            editors: &self.external_editors,
            device: self.device.as_deref(),
        }
    }

    pub fn with_source_control(mut self, source_control: Option<SourceControlModel>) -> Self {
        self.source_control = source_control;
        self
    }

    pub fn project(&self, project_id: ProjectId) -> Option<&SidebarProject> {
        self.projects
            .iter()
            .find(|project| project.id == project_id)
    }

    /// The worktree whose path is exactly `path`.
    ///
    /// Equality is exact rather than a prefix or a canonicalizing comparison:
    /// a terminal running in a subdirectory of a worktree is not the worktree,
    /// and resolving symlinks here would be filesystem I/O inside the view.
    pub fn worktree_at(&self, path: &Path) -> Option<ActiveWorktreeKey> {
        self.projects.iter().find_map(|project| {
            if project.repository == path
                && let Some(key) = project.folder_key()
            {
                return Some(key);
            }
            project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .map(|worktree| ActiveWorktreeKey {
                    project_id: project.id,
                    worktree_id: worktree.id,
                    canonical_path: worktree.path.clone(),
                })
        })
    }

    /// True while `key` still names a worktree this model knows about.
    pub fn contains_worktree(&self, key: &ActiveWorktreeKey) -> bool {
        self.project(key.project_id).is_some_and(|project| {
            project.folder_key().as_ref() == Some(key)
                || project.worktrees.iter().any(|worktree| {
                    worktree.id == key.worktree_id && worktree.path == key.canonical_path
                })
        })
    }

    /// The projects whose [`SidebarProject::panes`] no longer match the
    /// state's last attention projection, or name a pane other than `title`
    /// does now. A title report usually changes no row, so this compares in
    /// place and allocates nothing per row; only the projects it returns
    /// need [`Self::set_panes`].
    pub fn stale_panes<'t>(
        &self,
        state: &SidebarState,
        mut title: impl FnMut(CardId) -> Option<&'t str>,
    ) -> Vec<ProjectId> {
        // Each project's rows, and how many of them the projection matched.
        let mut matched: HashMap<ProjectId, (&[SidebarCard], usize)> = self
            .projects
            .iter()
            .map(|project| (project.id, (project.panes.as_slice(), 0)))
            .collect();
        let mut stale = BTreeSet::new();
        for card in state.projected_cards() {
            let Some(title) = title(card.card) else {
                continue;
            };
            let Some((rows, index)) = matched.get_mut(&card.project) else {
                continue;
            };
            if !rows.get(*index).is_some_and(|row| row.shows(card, title)) {
                stale.insert(card.project);
            }
            *index += 1;
        }
        stale.extend(
            matched
                .into_iter()
                .filter(|(_, (rows, index))| rows.len() != *index)
                .map(|(project, _)| project),
        );
        stale.into_iter().collect()
    }

    /// Rebuilds the [`SidebarProject::panes`] of `projects` from the state's
    /// last attention projection; see [`Self::stale_panes`]. `title` names a
    /// card as its pane does; a card it cannot name gets no row. Unchanged
    /// rows are kept.
    pub fn set_panes(
        &mut self,
        state: &SidebarState,
        projects: &[ProjectId],
        mut title: impl FnMut(CardId) -> Option<String>,
    ) {
        // Every open pane has a row, so gather each project's once rather
        // than scanning them all for every project.
        let mut projected: HashMap<ProjectId, Vec<&ProjectedCard>> = HashMap::new();
        for card in state
            .projected_cards()
            .iter()
            .filter(|card| projects.contains(&card.project))
        {
            projected.entry(card.project).or_default().push(card);
        }
        for project in self
            .projects
            .iter_mut()
            .filter(|project| projects.contains(&project.id))
        {
            let mut previous: HashMap<_, _> = std::mem::take(&mut project.panes)
                .into_iter()
                .map(|row| (row.id, row))
                .collect();
            project.panes = projected
                .remove(&project.id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|card| {
                    let title = title(card.card)?;
                    Some(match previous.remove(&card.card) {
                        Some(row) if row.shows(card, &title) => row,
                        _ => SidebarCard::new(
                            card.card,
                            title,
                            card.terminal,
                            card.worktree,
                            card.summary,
                        ),
                    })
                })
                .collect();
        }
    }

    /// The source-control panel's key when it is bound to exactly `worktree`.
    ///
    /// This is a question about the binding, not about any watcher's health:
    /// it says which worktree the panel is reading Git for, and nothing about
    /// whether anything is watching that worktree or how completely.
    ///
    /// It exists because the panel is subscribed to nothing. It reloads when
    /// the user asks, when it rebinds, and when one of its own mutations
    /// completes, while the periodic freshness poll that keeps a repository
    /// card current belongs to the card. `app.rs` routes each of the card's
    /// observations through here to decide whether the panel is reading the
    /// tree that moved.
    pub fn source_control_bound_to(&self, worktree: &Path) -> Option<&ActiveWorktreeKey> {
        self.source_control
            .as_ref()
            .map(|panel| &panel.key)
            .filter(|key| key.canonical_path == worktree)
    }
}

/// Where a project of this repository sorts: by its rank, if it has one,
/// then by path, as both orders list the projects they do not rank.
fn project_sort_key<'a>(
    ranks: &HashMap<PathBuf, usize>,
    repository: &'a Path,
) -> (usize, &'a Path) {
    (
        ranks.get(repository).copied().unwrap_or(usize::MAX),
        repository,
    )
}

/// Places each unavailable row among `projects`, already in list order,
/// where its project will sort once it loads, so that it does not jump
/// when it does. Rows of equal key go before the project, as an
/// unranked one sorts by path.
fn interleave_unavailable<'a, P>(
    ranks: &HashMap<PathBuf, usize>,
    projects: impl IntoIterator<Item = P>,
    repository: impl Fn(&P) -> &Path,
    mut unavailable: Vec<&'a UnavailableProject>,
) -> Vec<ListedRow<'a, P>> {
    unavailable.sort_by(|left, right| {
        project_sort_key(ranks, &left.repository).cmp(&project_sort_key(ranks, &right.repository))
    });
    let mut unavailable = unavailable.into_iter().peekable();
    let mut rows = Vec::new();
    for project in projects {
        let key = project_sort_key(ranks, repository(&project));
        while let Some(row) =
            unavailable.next_if(|row| project_sort_key(ranks, &row.repository) < key)
        {
            rows.push(ListedRow::Unavailable(row));
        }
        rows.push(ListedRow::Project(project));
    }
    rows.extend(unavailable.map(ListedRow::Unavailable));
    rows
}

/// A row of the project list: a listed project, or an unavailable one
/// standing where it will sort.
enum ListedRow<'a, P> {
    Project(P),
    Unavailable(&'a UnavailableProject),
}

/// A project the shared model names whose checkout this computer cannot read
/// yet. It has no [`SidebarProject`] until a read succeeds, but its row looks
/// and recovers as an unreadable project's does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnavailableProject {
    pub name: String,
    pub repository: PathBuf,
    pub reason: String,
    /// Whether a read of the checkout is in flight.
    pub reloading: bool,
}

/// A worktree that is being created, or whose creation ended without one.
///
/// The row stands where the worktree will: the same grid, the same name, with
/// the creation's progress in the reserved status slot. What the creation is
/// doing goes in the tooltip and the accessible name; the label never carries
/// a journal identifier, a stage name, or an elapsed time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeOperationRow {
    pub id: crate::model::OperationId,
    /// The worktree's display name, as its row will read once it exists.
    pub label: String,
    /// What the creation is doing, or why it stopped.
    pub detail: String,
    pub phase: WorktreeOperationPhase,
    pub cancellable: bool,
    /// A failure whose input the create dialog can take back, to edit or to
    /// run again.
    pub reopenable: bool,
}

/// A deletion the user has confirmed, as the row being deleted shows it.
///
/// Deleting closes every session inside and waits on Git, so it runs behind
/// the row rather than behind a dialog: the row goes quiet with a spinner
/// until it disappears, or says why it could not and offers to try again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowDeletion {
    Deleting,
    Failed {
        reason: Box<str>,
        /// The user may keep this row only while its parent remains open.
        can_keep: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeOperationPhase {
    /// Still running, or created and waiting for the checkout to list it.
    Working,
    /// Ended without a worktree. The row stays until it is dismissed.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedDisplay {
    pub rows: Vec<SidebarPullRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarProject {
    pub id: ProjectId,
    pub repository_id: RepositoryId,
    pub name: String,
    pub repository: PathBuf,
    pub kind: ProjectKind,
    pub navigation_order: Vec<crate::workspace_model::NavigationItem>,
    pub worktrees: Vec<SidebarWorktree>,
    /// The device's resolved main row, or the project key when it could
    /// only list linked worktrees. Saved checkout rows have no Git order.
    pub device_primary: Option<PathBuf>,
    pub channels: Vec<SidebarChannel>,
    /// The open panes outside every channel, one per conversation, in
    /// workspace order: the rows the Attention list names, and the rows that
    /// stand in for checkouts while they are hidden. The application fills
    /// these with [`SidebarModel::set_panes`] after each attention projection.
    pub panes: Vec<SidebarCard>,
    pub pull_requests: Vec<SidebarPullRequest>,
    pub github_status: String,
    pub github_ready: bool,
    pub cached_display: Option<CachedDisplay>,
    pub operations: Vec<WorktreeOperationRow>,
    pub avatar: Option<cosmic::iced::advanced::image::Handle>,
    /// Why this project's checkout could not be read, set only by a failed
    /// load. A checkout that cannot be read is one unreadable project rather
    /// than an unreadable pane, so the reason travels on the project's own row
    /// and every other project stays listed beside it.
    pub unreachable: Option<String>,
    /// What this project's read waits for, by the name the window's banner
    /// gives it, while that banner says it cannot be reached. Set by the
    /// application only for a read that lost its connection during such an
    /// outage: the failure is the outage's rather than the project's, so the
    /// row keeps what it last listed, or says it loads once the device is
    /// back, and offers no Try again that could only fail the same way.
    pub awaiting: Option<String>,
    /// Whether a read of this project is in flight. An unreadable project's
    /// retry is the one control whose effect is invisible until it finishes,
    /// and the reads that fail are the slow ones, so the row has to say that
    /// it is trying rather than look untouched for several seconds.
    pub reloading: bool,
    /// Identifies the pull requests this project displays, so an index built
    /// from them can tell it is current without comparing them. See
    /// [`Self::pull_requests_revision`].
    pull_requests_revision: Revision,
    /// What the project's last read of GitHub still vouches for, stamped on
    /// every pull request it shows. See [`Self::hold_pull_requests`].
    pull_request_holds: crate::ui_controls::Holds,
    chrome: ProjectChrome,
}

/// What a project row says in place of the contents it cannot list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandIn<'a> {
    /// The project's own read failed, for this reason, and Try again may
    /// read it.
    Unreadable(&'a str),
    /// The window cannot reach this device, named so, and the row lists the
    /// project by itself once it answers.
    Waiting(&'a str),
}

/// One project-level channel row.
///
/// A channel is a container: `chats` counts the conversations open inside it,
/// which is what keeps the row distinguishable from a single conversation.
/// `has_panes` is wider: any open card counts, a plain shell included, because
/// what it decides is whether the row is somewhere the user has work open.
/// [`ChannelId`] names the container, while each chat inside it is a card with
/// its own `CardId`, so the two levels cannot be mistaken for one another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarChannel {
    pub id: ChannelId,
    pub title: String,
    pub selected: bool,
    pub activity: Option<crate::agent::ActivityState>,
    pub unread: bool,
    pub attention: AttentionSummary,
    /// Bounded derived context from the shared notification journal.
    pub notification_preview: Option<String>,
    /// What the channel's idle chats will run by themselves, in the words
    /// the row's loop mark says it, such as "Every 10 minutes · next 01:30".
    /// `None` when none of them will.
    pub scheduled: Option<String>,
    /// The live agents and plain terminals in the channel, which its glyph
    /// column draws as the lead's mark and a count. A fixed-size tally, so comparing rows stays
    /// as cheap as comparing their other fields.
    pub members: ChannelMembers,
    pub chats: usize,
    pub has_panes: bool,
    /// Whether this is the main checkout's own channel: the one opening the
    /// project's checkout enters, still under the name it was given, the
    /// checkout's branch. That name alone read as an unlabelled channel
    /// (#5542), so the row leads with the glyph the primary worktree is marked
    /// with and says which checkout it is.
    pub main_checkout: bool,
    /// The creation rank the shared registry assigned. Carried on the row
    /// because the row is what gets ordered, and the registry's rank is the
    /// only order two windows can agree on.
    pub ordinal: u32,
    pub deletion: Option<RowDeletion>,
    navigation_binding: Option<navigation::ChannelBinding>,
    folded_title: Box<str>,
    open_id: Id,
    delete_id: Id,
    delete_name: Box<str>,
    accessible_name: Box<str>,
    tooltip: Box<str>,
}

impl SidebarChannel {
    pub fn with_navigation_binding(mut self, binding: navigation::ChannelBinding) -> Self {
        self.navigation_binding = Some(binding);
        self
    }

    pub fn navigation_binding(&self) -> Option<&navigation::ChannelBinding> {
        self.navigation_binding.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn tooltip_for_test(&self) -> Cow<'_, str> {
        self.tooltip(false)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn accessible_name_for_test(&self) -> &str {
        &self.accessible_name
    }

    pub fn with_attention(mut self, attention: AttentionSummary) -> Self {
        self.attention = attention;
        self.describe();
        self
    }

    pub fn with_notification_preview(mut self, preview: Option<String>) -> Self {
        self.notification_preview = preview;
        self.describe();
        self
    }

    /// What the channel's idle chats will run by themselves; see
    /// [`Self::scheduled`].
    pub fn with_scheduled(mut self, scheduled: Option<String>) -> Self {
        self.scheduled = scheduled;
        self.describe();
        self
    }

    /// The live agents and plain terminals the row's glyph column shows.
    pub fn with_members(mut self, members: ChannelMembers) -> Self {
        self.members = members;
        self.describe();
        self
    }

    pub fn with_main_checkout(mut self, main_checkout: bool) -> Self {
        self.main_checkout = main_checkout;
        self.describe();
        self
    }

    /// The glyph the row leads with when no member stands in for it.
    fn glyph(&self) -> WorkspaceGlyph<'static> {
        if self.main_checkout {
            WorkspaceGlyph::MainCheckout
        } else {
            WorkspaceGlyph::Channel
        }
    }

    fn tooltip(&self, compact: bool) -> Cow<'_, str> {
        // The rail has no text label, and a custom branch can be truncated
        // even in the expanded sidebar.
        if self.main_checkout && (compact || self.title != "main") {
            Cow::Owned(format!("{} · {}", self.title, self.tooltip))
        } else {
            Cow::Borrowed(&self.tooltip)
        }
    }

    /// What the row's tooltip and accessible name say, rebuilt from the row's
    /// own fields whenever one of them is set, so no builder's text depends
    /// on which ran first.
    ///
    /// A channel with someone in it is described by who is there, the
    /// members its mark's badge counts, followed by any other chats (#3593).
    /// A channel with nobody in it says how many chats it holds.
    fn describe(&mut self) {
        let chats = |count: usize| match count {
            1 => "1 chat".to_owned(),
            other => format!("{other} chats"),
        };
        let mut tooltip = if self.main_checkout {
            "Main checkout".to_owned()
        } else {
            self.title.clone()
        };
        let mut name = format!("Open channel {}", self.title);
        if self.main_checkout {
            name.push_str(", main checkout");
        }
        let members = if self.members.is_empty() {
            let contents = chats(self.chats);
            tooltip.push_str(" · ");
            tooltip.push_str(&contents);
            name.push_str(", ");
            name.push_str(&contents);
            String::new()
        } else {
            let mut members = self.members.description();
            // A chat can have no known activity while its provider reconnects.
            match self.chats.saturating_sub(self.members.agents()) {
                0 => {}
                1 => members.push_str("; 1 other chat"),
                count => members.push_str(&format!("; {count} other chats")),
            }
            members
        };
        if !self.has_panes {
            name.push_str(", no open panes");
        }
        // The members already say who is working, waiting or stopped by a
        // usage limit, so the attention line adds only what they don't:
        // unread news, a failure, or an agent the members leave out.
        let described = AttentionSummary {
            working: self.members.agents_in(ChannelMemberState::Working),
            waiting: [
                ChannelMemberState::Approval,
                ChannelMemberState::Plan,
                ChannelMemberState::Question,
                ChannelMemberState::Waiting,
            ]
            .map(|state| self.members.agents_in(state))
            .iter()
            .sum(),
            approval: self.members.agents_in(ChannelMemberState::Approval),
            plan: self.members.agents_in(ChannelMemberState::Plan),
            question: self.members.agents_in(ChannelMemberState::Question),
            limited: self.members.agents_in(ChannelMemberState::Limited),
            ..AttentionSummary::default()
        };
        let attention = self.attention.without(described).description();
        let scheduled = self.scheduled.as_deref().map(scheduled_line);
        for part in [Some(members.as_str()), Some(attention.as_str())]
            .into_iter()
            .chain([scheduled.as_deref(), self.notification_preview.as_deref()])
            .flatten()
            .filter(|part| !part.is_empty())
        {
            tooltip.push('\n');
            tooltip.push_str(part);
            name.push_str(", ");
            name.push_str(part);
        }
        self.tooltip = tooltip.into_boxed_str();
        self.accessible_name = name.into_boxed_str();
    }

    /// What the Attention filter lists a channel for: an unread update, an
    /// agent waiting for input, a failure or a usage limit.
    fn needs_attention(&self) -> bool {
        self.unread || self.attention.needs_attention()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ChannelId,
        title: String,
        selected: bool,
        activity: Option<crate::agent::ActivityState>,
        unread: bool,
        chats: usize,
        has_panes: bool,
        ordinal: u32,
    ) -> Self {
        let mut row = Self {
            id,
            selected,
            activity,
            unread,
            attention: AttentionSummary::card(activity, unread, None),
            notification_preview: None,
            scheduled: None,
            members: ChannelMembers::default(),
            chats,
            has_panes,
            main_checkout: false,
            ordinal,
            deletion: None,
            navigation_binding: None,
            folded_title: fold(&title),
            open_id: entity_id("channel.open", id),
            delete_id: entity_id("channel.delete", id),
            delete_name: format!("Delete channel {title}").into_boxed_str(),
            accessible_name: Box::default(),
            tooltip: Box::default(),
            title,
        };
        row.describe();
        row
    }
}

/// One conversation or terminal the Attention list names on its own row.
///
/// Only a pane outside every channel gets one: a channel's panes are reached,
/// read and cleared through the channel's row. The worktree is where the
/// pane's agent runs, which the row names after its title so two panes with
/// the same title in different checkouts read apart. `attention` is the whole
/// conversation's, counted once however many cards show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarCard {
    pub id: CardId,
    pub title: String,
    pub terminal: bool,
    pub worktree: Option<WorktreeId>,
    pub attention: AttentionSummary,
    folded_title: Box<str>,
    open_id: Id,
}

impl SidebarCard {
    pub fn new(
        id: CardId,
        title: String,
        terminal: bool,
        worktree: Option<WorktreeId>,
        attention: AttentionSummary,
    ) -> Self {
        Self {
            id,
            terminal,
            worktree,
            attention,
            folded_title: fold(&title),
            open_id: card_open_id(id),
            title,
        }
    }

    fn icon(&self) -> Icon {
        if self.terminal {
            Icon::Terminal
        } else {
            Icon::Chat
        }
    }

    /// Whether the row already draws `card` as titled `title`.
    fn shows(&self, card: &ProjectedCard, title: &str) -> bool {
        self.id == card.card
            && self.title == title
            && self.terminal == card.terminal
            && self.worktree == card.worktree
            && self.attention == card.summary
    }

    /// How well the row matches a search: by its title, or by the checkout
    /// it runs in, as that checkout's own row would.
    fn search_rank(&self, project: &SidebarProject, query: &str) -> Option<usize> {
        search_score(&self.folded_title, query)
            .into_iter()
            .chain(
                self.checkout_row(project)
                    .and_then(|checkout| checkout.search_rank(query)),
            )
            .min()
    }

    /// The checkout the pane runs in, as that checkout's own row names it. A
    /// Folder project's root is the project itself, whose header is the row
    /// above, so it adds nothing.
    fn checkout<'a>(&self, project: &'a SidebarProject) -> Option<&'a str> {
        self.checkout_row(project).map(SidebarWorktree::label)
    }

    fn checkout_row<'a>(&self, project: &'a SidebarProject) -> Option<&'a SidebarWorktree> {
        let worktree = self.worktree?;
        project.worktrees.iter().find(|row| row.id == worktree)
    }
}

impl SidebarProject {
    /// What the row says in place of the project's contents, if anything.
    ///
    /// A project waiting on an outage that still has what it last listed
    /// shows that, as any other project does: the window's banner names the
    /// outage once, and the listing comes up to date by itself once the
    /// device answers. Only one with nothing to show says it waits.
    pub fn stand_in(&self) -> Option<StandIn<'_>> {
        if let Some(device) = self.awaiting.as_deref() {
            let listed =
                !self.worktrees.is_empty() || !self.channels.is_empty() || !self.panes.is_empty();
            return (!listed).then_some(StandIn::Waiting(device));
        }
        self.unreachable.as_deref().map(StandIn::Unreadable)
    }

    pub fn new(
        id: ProjectId,
        repository_id: RepositoryId,
        name: String,
        repository: PathBuf,
        mut worktrees: Vec<SidebarWorktree>,
        pull_requests: Vec<SidebarPullRequest>,
    ) -> Self {
        let chrome = ProjectChrome::new(id, &name, &repository);
        for worktree in &mut worktrees {
            if let Some(pull_request) = matching_pull_request(worktree, &pull_requests) {
                worktree.set_pull_request(pull_request.clone());
            } else {
                worktree.clear_pull_request();
            }
        }
        Self {
            id,
            repository_id,
            name,
            repository,
            kind: ProjectKind::Git,
            navigation_order: Vec::new(),
            worktrees,
            device_primary: None,
            channels: Vec::new(),
            panes: Vec::new(),
            pull_requests,
            github_status: "GitHub has not been refreshed.".into(),
            github_ready: false,
            cached_display: None,
            operations: Vec::new(),
            avatar: None,
            unreachable: None,
            awaiting: None,
            reloading: false,
            pull_requests_revision: Revision::next(),
            pull_request_holds: crate::ui_controls::Holds::default(),
            chrome,
        }
    }

    pub fn from_repository(
        project: &ProjectState,
        repository: &RepositoryInfo,
        worktrees: Vec<SidebarWorktree>,
        pull_requests: Vec<SidebarPullRequest>,
    ) -> Self {
        Self::new(
            project.id,
            repository.id,
            project.name.clone(),
            project.repository.clone(),
            worktrees,
            pull_requests,
        )
    }

    pub fn with_kind(mut self, kind: ProjectKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn set_name(&mut self, name: String) {
        if self.name != name {
            self.chrome = ProjectChrome::new(self.id, &name, &self.repository);
            self.name = name;
        }
    }

    pub fn primary_worktree(&self) -> &Path {
        self.device_primary
            .as_deref()
            .unwrap_or_else(|| crate::workspace_model::primary_checkout(&self.repository))
    }

    pub fn is_primary_worktree(&self, path: &Path) -> bool {
        self.primary_worktree() == path
    }

    /// The folder a person knows this project by, to show and copy in place
    /// of its key, which for a Git project is its common Git directory.
    ///
    /// An ordinary checkout's key ends in `.git` and names its folder; see
    /// [`crate::workspace_model::primary_checkout`]. A submodule's or a
    /// `--separate-git-dir` checkout's key is a Git directory kept elsewhere,
    /// which names none of its rows, so the main checkout is the first row,
    /// as `git worktree list` names it first. A bare repository lists itself
    /// there, and a folder, or a project whose rows aren't read yet, is its
    /// own key.
    pub fn folder(&self) -> &Path {
        let checkout = self.primary_worktree();
        if self.device_primary.is_some()
            || self.kind == ProjectKind::Folder
            || checkout != self.repository
        {
            return checkout;
        }
        self.worktrees
            .first()
            .map_or(checkout, |worktree| worktree.path.as_path())
    }

    /// The folder browser reuses the existing directory binding key without
    /// manufacturing a Git worktree row or durable WorktreeState.
    pub fn folder_key(&self) -> Option<ActiveWorktreeKey> {
        (self.kind == ProjectKind::Folder).then(|| ActiveWorktreeKey {
            project_id: self.id,
            worktree_id: WorktreeId::from_uuid(self.id.as_uuid()),
            canonical_path: self.repository.clone(),
        })
    }

    /// Whether one of this project's worktrees has a pull request still
    /// open, whose checks and review can change without anything here
    /// noticing.
    pub fn has_open_pull_request(&self) -> bool {
        self.worktrees.iter().any(|worktree| {
            matches!(
                worktree.pull_request_state,
                Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
            )
        })
    }

    pub fn apply_review_requests(
        &mut self,
        snapshot: Option<(
            &crate::github::GitHubRepoKey,
            &crate::pull_request_review::request_ui::Snapshot,
        )>,
    ) {
        let flags = |row: &SidebarPullRequest| {
            // A replacement watch can report while this row still shows the
            // previous repository. PR numbers only identify rows within a repo.
            let request = snapshot.and_then(|(repository, snapshot)| {
                snapshot.requested.get(&row.number).filter(|_| {
                    crate::github::pull_request_number(&row.url, repository)
                        .is_ok_and(|number| number == row.number)
                })
            });
            (
                request.is_some(),
                request.is_some_and(|request| {
                    request.history == crate::github::review_requests::scan::History::ReRequested
                }),
            )
        };
        for row in &mut self.pull_requests {
            (row.needs_review, row.review_requested_again) = flags(row);
        }
        if let Some(cached) = &mut self.cached_display {
            for row in &mut cached.rows {
                (row.needs_review, row.review_requested_again) = flags(row);
            }
        }
        // Discovery reapplies the same requests on nearly every pass, and a
        // worktree's row can only be replaced whole, so it is cloned only
        // when its flags actually differ.
        for worktree in &mut self.worktrees {
            let Some(row) = worktree.pull_request() else {
                continue;
            };
            let flags = flags(row);
            if flags != (row.needs_review, row.review_requested_again) {
                let mut row = row.clone();
                (row.needs_review, row.review_requested_again) = flags;
                worktree.set_worktree_pull_request(row, worktree.archived_pull_request);
            }
        }
    }

    /// Replace the listing. Worktree associations are reconciled with local Git separately.
    pub fn replace_pull_requests(&mut self, mut pull_requests: Vec<SidebarPullRequest>) {
        for row in &mut pull_requests {
            row.holds = self.pull_request_holds;
        }
        if self.display_pull_requests() != pull_requests.as_slice() {
            self.pull_requests_revision = Revision::next();
        }
        self.pull_requests = pull_requests;
        self.cached_display = None;
    }

    /// Changes when [`Self::replace_pull_requests`] changes which pull
    /// requests, or what of them, the project displays. Revisions come from
    /// one count for the whole process, so a project rebuilt from a fresh
    /// load never repeats the revision of the one it replaces. Review
    /// request flags, which no index reads, leave it alone.
    pub fn pull_requests_revision(&self) -> u64 {
        self.pull_requests_revision.0
    }

    /// Shows each pull request, in the list and on worktrees, as the newest
    /// read of it has it, whichever reader made it.
    pub fn show_newest_pull_requests(
        &mut self,
        seen: &crate::pull_request_observations::Observations,
    ) {
        let cached = self.cached_display.as_mut().map(|cached| &mut cached.rows);
        let rows = cached.unwrap_or(&mut self.pull_requests);
        let changed = rows
            .iter_mut()
            .fold(false, |changed, row| seen.show_sidebar(row) | changed);
        if changed {
            self.pull_requests_revision = Revision::next();
        }
        for worktree in &mut self.worktrees {
            if let Some(mut row) = worktree.pull_request().cloned()
                && seen.show_sidebar(&mut row)
            {
                worktree.set_worktree_pull_request(row, worktree.archived_pull_request);
            }
        }
    }

    /// Whether every pull request the project shows, in its list and on its
    /// worktrees, is stamped with `holds`.
    pub fn pull_requests_held_as(&self, holds: crate::ui_controls::Holds) -> bool {
        self.pull_request_holds == holds
            && self
                .display_pull_requests()
                .iter()
                .all(|row| row.holds == holds)
            && self
                .worktrees
                .iter()
                .filter_map(SidebarWorktree::pull_request)
                .all(|row| row.holds == holds)
    }

    /// Stamps every pull request the project shows, in its list and on its
    /// worktrees, with what its last read of GitHub still vouches for, so a
    /// state shows only while the chat's links to the same pull request show
    /// it. A worktree's row is replaced only where its stamp differs.
    pub fn hold_pull_requests(&mut self, holds: crate::ui_controls::Holds) {
        self.pull_request_holds = holds;
        let cached = self.cached_display.as_mut().map(|cached| &mut cached.rows);
        let rows = cached.unwrap_or(&mut self.pull_requests);
        let mut changed = false;
        for row in rows.iter_mut().filter(|row| row.holds != holds) {
            row.holds = holds;
            changed = true;
        }
        if changed {
            self.pull_requests_revision = Revision::next();
        }
        for worktree in &mut self.worktrees {
            if let Some(row) = worktree.pull_request().filter(|row| row.holds != holds) {
                let mut row = row.clone();
                row.holds = holds;
                worktree.set_worktree_pull_request(row, worktree.archived_pull_request);
            }
        }
    }

    /// Whether the project offers its pull requests as a list: a Git project
    /// connected to GitHub whose folder can be read.
    pub fn lists_pull_requests(&self) -> bool {
        self.kind == ProjectKind::Git && self.github_ready && self.unreachable.is_none()
    }

    /// How many of the pull requests it lists wait for the user's review;
    /// none when it lists none, since nothing would lead the user to them.
    pub fn reviews_requested(&self) -> usize {
        if !self.lists_pull_requests() {
            return 0;
        }
        self.display_pull_requests()
            .iter()
            .filter(|pr| pr.review_requested())
            .count()
    }

    pub fn display_pull_requests(&self) -> &[SidebarPullRequest] {
        self.cached_display
            .as_ref()
            .map_or(&self.pull_requests, |cached| &cached.rows)
    }

    /// Only a completed refresh that reports the repository unusable revokes
    /// authority. The rows it had already listed survive as presentation so a
    /// revoked project still shows what it last knew.
    pub fn revoke_github(&mut self) {
        if !self.pull_requests.is_empty() {
            self.cached_display = Some(CachedDisplay {
                rows: std::mem::take(&mut self.pull_requests),
            });
        }
        self.github_ready = false;
    }

    /// Whether a query, folded by [`fold_query`], finds this row as the
    /// sidebar search does.
    pub(crate) fn matches(&self, folded_query: &str) -> bool {
        self.search_rank(folded_query).is_some()
    }

    fn search_rank(&self, query: &str) -> Option<usize> {
        search_score(&self.chrome.folded_name, query).or_else(|| {
            query
                .contains('/')
                .then(|| self.chrome.folded_repository.find(query))
                .flatten()
                .map(|position| 10_000 + position)
        })
    }
}

/// A revision of a project's displayed pull requests, unique in the process.
///
/// It is bookkeeping for indexes built from the project, not part of what the
/// project is: two projects that show the same thing are equal whatever their
/// revisions.
#[derive(Debug, Clone, Copy)]
struct Revision(u64);

impl Revision {
    fn next() -> Self {
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1)
    }
}

impl PartialEq for Revision {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Revision {}

/// Presentation strings and widget identities a project determines. Building
/// them per frame would allocate once per project per terminal wake, so they
/// are derived when a project is created or renamed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectChrome {
    folded_name: Box<str>,
    folded_repository: Box<str>,
    open_id: Id,
    toggle_id: Id,
    new_worktree_id: Id,
    new_channel_id: Id,
    retry_id: Id,
    open_name: Box<str>,
    compact_open_name: Box<str>,
    collapse_name: Box<str>,
    expand_name: Box<str>,
    new_worktree_name: Box<str>,
    new_channel_name: Box<str>,
}

impl ProjectChrome {
    fn new(id: ProjectId, name: &str, repository: &Path) -> Self {
        Self {
            folded_name: fold(name),
            folded_repository: fold(&repository.to_string_lossy()),
            open_id: entity_id("project.open", id),
            toggle_id: entity_id("project.toggle", id),
            new_worktree_id: entity_id("project.new_worktree", id),
            new_channel_id: entity_id("project.new_channel", id),
            retry_id: entity_id("project.retry", id),
            open_name: format!("Open project {name}").into_boxed_str(),
            compact_open_name: format!("Open {name}").into_boxed_str(),
            collapse_name: format!("Collapse {name} project").into_boxed_str(),
            expand_name: format!("Expand {name} project").into_boxed_str(),
            new_worktree_name: format!("New worktree for {name}").into_boxed_str(),
            new_channel_name: format!("New channel for {name}").into_boxed_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarEditor {
    pub id: String,
    pub name: String,
    pub icon: String,
}

/// Worktree presentation data derived from a worktree record and its optional
/// status snapshot. A missing status is represented rather than guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarWorktree {
    pub id: WorktreeId,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head_repository: Option<crate::github::GitHubRepoKey>,
    pub detached: bool,
    pub locked: bool,
    pub dirty: Option<DirtyState>,
    pub untracked_omitted: bool,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub created_at_unix_ms: Option<i64>,
    /// Actual filesystem evidence, independent of report timestamps used for ordering.
    checkout_birth_time: Option<i64>,
    pub pull_request_state: Option<WorktreePullRequestState>,
    archived_pull_request: bool,
    /// Held by the application rather than read from the checkout, and
    /// reapplied whenever a read replaces the row.
    pub deletion: Option<RowDeletion>,
    chrome: WorktreeChrome,
}

impl SidebarWorktree {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: WorktreeId,
        path: PathBuf,
        branch: Option<String>,
        detached: bool,
        locked: bool,
        dirty: Option<DirtyState>,
        ahead: Option<u64>,
        behind: Option<u64>,
    ) -> Self {
        let label = worktree_display_name(&path, branch.as_deref(), detached);
        let path_label = path.display().to_string();
        let status = status_summary(detached, locked, dirty.as_ref(), false, ahead, behind);
        let accessible_name = format!(
            "Open worktree {label}, {}, {status}",
            branch.as_deref().unwrap_or(&path_label)
        );
        let chrome = WorktreeChrome {
            folded_label: fold(&label),
            folded_branch: branch.as_deref().map(fold),
            folded_path: fold(&path.to_string_lossy()),
            folded_pr_title: None,
            open_id: entity_id("worktree.open", id),
            delete_id: entity_id("worktree.delete", id),
            delete_name: format!("Delete merged worktree {label}").into_boxed_str(),
            paneless_accessible_name: paneless_name(&accessible_name),
            accessible_name: accessible_name.into_boxed_str(),
            tooltip: format!(
                "{label}\nBranch: {}\n{path_label}\n{status}",
                branch.as_deref().unwrap_or("Detached HEAD")
            )
            .into_boxed_str(),
            dirty_badge: dirty
                .as_ref()
                .filter(|dirty| dirty.is_dirty())
                .map(|dirty| dirty_label(dirty, false).into_boxed_str()),
            label: label.into_boxed_str(),
            pull_request: None,
        };

        Self {
            id,
            path,
            branch,
            detached,
            locked,
            dirty,
            untracked_omitted: false,
            ahead,
            behind,
            created_at_unix_ms: None,
            checkout_birth_time: None,
            head_repository: None,
            pull_request_state: None,
            archived_pull_request: false,
            deletion: None,
            chrome,
        }
    }

    pub fn checkout_birth_time(&self) -> Option<i64> {
        self.checkout_birth_time
    }

    /// The literal branch name, or the directory for a detached worktree.
    pub fn label(&self) -> &str {
        &self.chrome.label
    }

    /// Builds the row for a worktree known only from durable session state,
    /// before repository discovery has produced a status snapshot.
    pub fn from_durable(id: WorktreeId, path: PathBuf, branch: Option<String>) -> Self {
        let detached = branch.is_none();
        Self::new(id, path, branch, detached, false, None, None, None)
    }

    pub fn from_repository(record: &WorktreeRecord, status: Option<&StatusSnapshot>) -> Self {
        let (ahead, behind) = match status.map(|status| &status.tracking) {
            Some(TrackingState::Compared { ahead, behind, .. }) => (Some(*ahead), Some(*behind)),
            _ => (None, None),
        };

        let mut row = Self::new(
            record.id,
            record.path.clone(),
            record.branch.as_deref().map(|branch| {
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_owned()
            }),
            record.detached,
            record.lock.locked,
            status.map(|status| status.dirty.clone()),
            ahead,
            behind,
        );
        row.untracked_omitted = status.is_some_and(|status| status.untracked_omitted);
        row.refresh_status_chrome();
        row.created_at_unix_ms = record.created_at_unix_ms;
        row.checkout_birth_time = record.created_at_unix_ms;
        row
    }

    /// Apply the repository read. The inspected checkout can supply a full
    /// change count while the repository read supplies tracking information.
    pub fn apply_repository(
        &mut self,
        record: &WorktreeRecord,
        status: Option<&StatusSnapshot>,
        inspected: Option<&StatusSnapshot>,
    ) {
        let branch = record.branch.as_deref().map(|branch| {
            branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch)
                .to_owned()
        });
        if self.branch != branch || self.detached != record.detached {
            self.clear_pull_request();
            self.branch = branch;
            self.detached = record.detached;
            self.chrome.folded_branch = self.branch.as_deref().map(fold);
        }
        self.locked = record.lock.locked;
        self.created_at_unix_ms = record.created_at_unix_ms;
        self.checkout_birth_time = record.created_at_unix_ms;
        if let Some(status) = status {
            let changes = inspected
                .filter(|inspected| status.untracked_omitted && !inspected.untracked_omitted)
                .unwrap_or(status);
            self.apply_status_parts(status, changes);
        }
        self.refresh_status_chrome();
    }

    /// Apply each authoritative read, including the transition back to clean.
    pub fn apply_status(&mut self, status: &StatusSnapshot) {
        self.apply_status_parts(status, status);
    }

    fn apply_status_parts(&mut self, status: &StatusSnapshot, changes: &StatusSnapshot) {
        let (ahead, behind) = match &status.tracking {
            TrackingState::Compared { ahead, behind, .. } => (Some(*ahead), Some(*behind)),
            _ => (None, None),
        };
        if self.untracked_omitted == changes.untracked_omitted
            && self.dirty.as_ref() == Some(&changes.dirty)
            && self.ahead == ahead
            && self.behind == behind
        {
            return;
        }
        self.dirty = Some(changes.dirty.clone());
        self.untracked_omitted = changes.untracked_omitted;
        self.ahead = ahead;
        self.behind = behind;
        self.refresh_status_chrome();
    }

    /// Whether a query, folded by [`fold_query`], finds this row as the
    /// sidebar search does.
    pub(crate) fn matches(&self, folded_query: &str) -> bool {
        self.search_rank(folded_query).is_some()
    }

    /// How well a folded query finds this row, lower first; `None` when it
    /// does not.
    pub(crate) fn search_rank(&self, query: &str) -> Option<usize> {
        search_score(&self.chrome.folded_label, query)
            .into_iter()
            .chain(
                self.chrome
                    .folded_branch
                    .as_deref()
                    .and_then(|branch| search_score(branch, query)),
            )
            .chain(
                self.chrome
                    .folded_pr_title
                    .as_deref()
                    .and_then(|title| search_score(title, query)),
            )
            .min()
            .or_else(|| {
                query
                    .contains('/')
                    .then(|| self.chrome.folded_path.find(query))
                    .flatten()
                    .map(|position| 10_000 + position)
            })
    }

    pub fn set_pull_request(&mut self, pull_request: SidebarPullRequest) {
        self.set_worktree_pull_request(pull_request, false);
    }

    pub fn set_archived_pull_request(&mut self, pull_request: SidebarPullRequest) {
        self.set_worktree_pull_request(pull_request, true);
    }

    pub fn archived_pull_request(&self) -> Option<&SidebarPullRequest> {
        self.pull_request().filter(|_| self.archived_pull_request)
    }

    fn set_worktree_pull_request(&mut self, pull_request: SidebarPullRequest, archived: bool) {
        self.archived_pull_request = archived;
        self.chrome.folded_pr_title = Some(fold(&pull_request.title));
        self.pull_request_state = pull_request.state;
        self.chrome.pull_request = Some(pull_request);
        self.refresh_status_chrome();
    }

    pub fn pull_request(&self) -> Option<&SidebarPullRequest> {
        self.chrome.pull_request.as_ref()
    }

    pub fn clear_pull_request(&mut self) {
        let changed =
            self.pull_request_state.take().is_some() || self.chrome.pull_request.is_some();
        self.chrome.pull_request = None;
        self.archived_pull_request = false;
        self.chrome.folded_pr_title = None;
        if changed {
            self.refresh_status_chrome();
        }
    }

    fn refresh_status_chrome(&mut self) {
        let label = worktree_display_name(&self.path, self.branch.as_deref(), self.detached);
        if label != self.chrome.label.as_ref() {
            self.chrome.folded_label = fold(&label);
            self.chrome.delete_name = format!("Delete merged worktree {label}").into_boxed_str();
            self.chrome.label = label.into();
        }
        self.chrome.dirty_badge = self
            .dirty
            .as_ref()
            .filter(|dirty| dirty.is_dirty())
            .map(|dirty| dirty_label(dirty, self.untracked_omitted).into_boxed_str());
        let mut status = status_summary(
            self.detached,
            self.locked,
            self.dirty.as_ref(),
            self.untracked_omitted,
            self.ahead,
            self.behind,
        );
        if let Some(pr) = &self.chrome.pull_request {
            use std::fmt::Write as _;
            let _ = match pr.shown_state() {
                Some(state) => write!(
                    status,
                    ", pull request #{} {}",
                    pr.number,
                    state.label().to_lowercase()
                ),
                None if pr.state_lapsed() => write!(
                    status,
                    ", pull request #{}, {}",
                    pr.number,
                    pr.state_words()
                ),
                None => write!(status, ", pull request #{} unknown state", pr.number),
            };
            if let Some(checks) = pr.active_checks() {
                let _ = write!(status, ", checks {}", check_description(checks));
            }
            if pr.review_requested() {
                status.push_str(if pr.review_requested_again {
                    ", review re-requested from you"
                } else {
                    ", needs your review"
                });
            }
        }
        let branch = self.branch.as_deref().unwrap_or("Detached HEAD");
        let accessible_name = format!("Open worktree {}, {branch}, {status}", self.chrome.label);
        self.chrome.paneless_accessible_name = paneless_name(&accessible_name);
        self.chrome.accessible_name = accessible_name.into_boxed_str();
        let mut tooltip = format!(
            "{}\nBranch: {branch}\n{}\n{status}",
            self.chrome.label,
            self.path.display()
        );
        if let Some(pr) = &self.chrome.pull_request {
            use std::fmt::Write as _;
            let _ = write!(tooltip, "\nPull request #{}: {}", pr.number, pr.title);
        }
        self.chrome.tooltip = tooltip.into_boxed_str();
    }
}

fn paneless_name(accessible_name: &str) -> Box<str> {
    format!("{accessible_name}, no open panes").into_boxed_str()
}

pub fn worktree_display_name(path: &Path, branch: Option<&str>, detached: bool) -> String {
    branch
        .filter(|_| !detached)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.file_name()
                .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy())
                .into_owned()
        })
}

/// Branch names are case-sensitive and only attached worktrees can own a PR.
/// A project's PR list includes other forks. Match source repository as well
/// as branch, and refuse ambiguous associations instead of using list order.
pub fn matching_pull_request<'a>(
    worktree: &SidebarWorktree,
    pull_requests: &'a [SidebarPullRequest],
) -> Option<&'a SidebarPullRequest> {
    let matching = || {
        pull_requests
            .iter()
            .filter(|pr| pr.matches_worktree(worktree))
    };
    let is_open = |pr: &SidebarPullRequest| {
        matches!(
            pr.state,
            Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
        )
    };
    let has_open = matching().any(is_open);
    let mut matching = matching().filter(|pr| !has_open || is_open(pr));
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

/// Presentation strings and widget identities a worktree determines, built
/// once in `SidebarWorktree::new`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeChrome {
    folded_label: Box<str>,
    folded_branch: Option<Box<str>>,
    folded_path: Box<str>,
    folded_pr_title: Option<Box<str>>,
    open_id: Id,
    delete_id: Id,
    delete_name: Box<str>,
    label: Box<str>,
    accessible_name: Box<str>,
    /// `accessible_name` for the row with nothing open, which is most rows in
    /// a long list, built once so naming them allocates nothing per frame.
    paneless_accessible_name: Box<str>,
    tooltip: Box<str>,
    dirty_badge: Option<Box<str>>,
    pull_request: Option<SidebarPullRequest>,
}

/// Aggregate check state for a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Passing,
    Pending,
    Failing,
    Unknown,
}

impl CheckStatus {
    pub fn from_checks(checks: &[PullRequestCheck]) -> Self {
        if checks.is_empty() {
            return Self::Unknown;
        }

        let mut pending = false;
        let mut unknown = false;
        for check in checks {
            let bucket = check.bucket.0.to_ascii_lowercase();
            let state = check.state.0.to_ascii_lowercase();
            if is_check_failure(&bucket) || is_check_failure(&state) {
                return Self::Failing;
            }
            if is_check_pending(&bucket) || is_check_pending(&state) {
                pending = true;
            } else if !is_check_success(&bucket) && !is_check_success(&state) {
                unknown = true;
            }
        }

        if pending {
            Self::Pending
        } else if unknown {
            Self::Unknown
        } else {
            Self::Passing
        }
    }
}

pub use crate::ui_controls::WorktreePullRequestState;

impl WorktreePullRequestState {
    pub fn from_github(pull_request: &PullRequest) -> Option<Self> {
        match pull_request.state.0.as_str() {
            "OPEN" if pull_request.is_draft => Some(Self::Draft),
            "OPEN" => Some(Self::Open),
            "CLOSED" => Some(Self::Closed),
            "MERGED" => Some(Self::Merged),
            _ => None,
        }
    }
}

/// Pull-request presentation data derived from `gh` JSON DTOs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarPullRequest {
    pub number: u64,
    pub title: String,
    pub url: Url,
    pub head_ref: String,
    pub head_repository: Option<crate::github::GitHubRepoKey>,
    pub author: Option<String>,
    pub draft: bool,
    pub checks: CheckStatus,
    pub state: Option<WorktreePullRequestState>,
    pub needs_review: bool,
    pub review_requested_again: bool,
    pub head_oid: Option<String>,
    /// Whose credentials read it, when known.
    pub reader: Option<u64>,
    /// The branch it merges into; empty where the listing did not say.
    pub base_ref: String,
    /// When GitHub last saw it change, as Unix milliseconds.
    pub updated_at_unix_ms: Option<u64>,
    /// What its reviewers decided, where the listing asked.
    pub review: Option<crate::work::Review>,
    /// Whether it merges without conflicts; `None` while GitHub has not
    /// worked that out, or the listing did not ask.
    pub merges_cleanly: Option<bool>,
    /// The lines it adds and removes, and the files it changes.
    pub size: Option<PullRequestSize>,
    /// What its project's last read of GitHub still vouches for, so the
    /// sidebar shows its state only while the chat's links to it do. See
    /// [`SidebarProject::hold_pull_requests`].
    pub holds: crate::ui_controls::Holds,
}

/// How much a pull request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullRequestSize {
    pub additions: u64,
    pub deletions: u64,
    pub files: Option<u64>,
}

impl SidebarPullRequest {
    /// Read with the credentials of `read`.
    pub fn read_by(self, read: Option<crate::work::Read>) -> Self {
        Self {
            reader: read.map(|read| read.reader),
            ..self
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        _project_id: ProjectId,
        number: u64,
        title: String,
        url: Url,
        head_ref: String,
        author: Option<String>,
        draft: bool,
        checks: CheckStatus,
    ) -> Self {
        Self {
            number,
            title,
            url,
            head_ref,
            head_repository: None,
            author,
            draft,
            checks,
            state: None,
            needs_review: false,
            review_requested_again: false,
            head_oid: None,
            reader: None,
            base_ref: String::new(),
            updated_at_unix_ms: None,
            review: None,
            merges_cleanly: None,
            size: None,
            holds: crate::ui_controls::Holds::default(),
        }
    }

    pub fn from_github(
        project_id: ProjectId,
        pull_request: &PullRequest,
        checks: &[PullRequestCheck],
    ) -> Self {
        let mut row = Self::new(
            project_id,
            pull_request.number,
            pull_request.title.clone(),
            pull_request.url.clone(),
            pull_request.head_ref_name.clone(),
            pull_request
                .author
                .as_ref()
                .map(|author| author.login.clone()),
            pull_request.is_draft,
            if checks.is_empty() {
                CheckStatus::from_checks(&pull_request.check_summaries())
            } else {
                CheckStatus::from_checks(checks)
            },
        );
        row.state = WorktreePullRequestState::from_github(pull_request);
        row.head_repository = pull_request.head_repository_key();
        row.head_oid = Some(pull_request.head_ref_oid.clone());
        row.base_ref = pull_request.base_ref_name.clone();
        row.updated_at_unix_ms = pull_request
            .updated_at
            .parse::<jiff::Timestamp>()
            .ok()
            .and_then(|at| u64::try_from(at.as_millisecond()).ok());
        row.review = pull_request.work_review();
        row.merges_cleanly = pull_request.merges_cleanly();
        row.size = pull_request.work_diff().map(|diff| PullRequestSize {
            additions: diff.additions,
            deletions: diff.deletions,
            files: pull_request.changed_files,
        });
        // REVIEW_REQUIRED is branch policy, not a request for the current viewer.
        // The authenticated request scanner supplies viewer-specific authority.
        row
    }

    pub fn matches_worktree(&self, worktree: &SidebarWorktree) -> bool {
        !worktree.detached
            && worktree.branch.as_deref() == Some(self.head_ref.as_str())
            && self.head_repository.as_ref().is_some_and(|head| {
                worktree
                    .head_repository
                    .as_ref()
                    .is_some_and(|repository| head.same_repository(repository))
            })
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            Some(WorktreePullRequestState::Merged | WorktreePullRequestState::Closed)
        )
    }

    /// Its state while a recent read of GitHub still confirms it.
    pub fn shown_state(&self) -> Option<WorktreePullRequestState> {
        self.holds.shown(self.state)
    }

    /// Whether it has a state that no recent read confirms.
    pub fn state_lapsed(&self) -> bool {
        self.state.is_some() && self.shown_state().is_none()
    }

    /// What its glyph says on hover: its state, or once that has lapsed,
    /// what it was and when GitHub last said so.
    pub fn state_words(&self) -> String {
        match self.shown_state() {
            Some(state) => format!("{} pull request", state.label()),
            None if self.state_lapsed() => self.holds.lapsed_words(self.state),
            None => "Pull request status".to_owned(),
        }
    }

    // Keep the last remote facts for a later refresh or reopening, but do not
    // present them as outstanding work after the pull request has finished,
    // or as current once no recent read confirms them.
    pub(crate) fn review_requested(&self) -> bool {
        self.needs_review && !self.is_terminal() && !self.state_lapsed()
    }

    pub(crate) fn active_checks(&self) -> Option<CheckStatus> {
        (!self.is_terminal() && !self.state_lapsed()).then_some(self.checks)
    }

    fn has_pending_checks(&self) -> bool {
        self.active_checks() == Some(CheckStatus::Pending)
    }
}

/// One semantic mapping for navigation, the inspector and its tab.
///
/// This resolves the tone against the active theme, which locks the
/// process-global theme and clones it. A per-row builder must use
/// [`pull_request_icon`] with [`pull_request_tone`] instead and let the row's
/// own style closure resolve the color from the theme it is handed.
pub fn pull_request_visual(pr: &SidebarPullRequest) -> (widget::icon::Handle, cosmic::iced::Color) {
    let theme = cosmic::theme::active();
    (pull_request_icon(pr), pull_request_tone(pr).color(&theme))
}

/// The glyph a pull request draws. No theme decides it.
fn pull_request_icon(pr: &SidebarPullRequest) -> widget::icon::Handle {
    pr.shown_state()
        .map_or(Icon::PullRequest, WorktreePullRequestState::icon)
        .handle()
}

/// The semantic role that decides a pull request's tone.
///
/// Small and `Copy` so a row's style closure can carry it and resolve the color
/// itself, which is the only way to keep the lookup off the global theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullRequestTone {
    Review,
    Merged,
    Danger,
    Draft,
    Neutral,
}

fn pull_request_tone(pr: &SidebarPullRequest) -> PullRequestTone {
    match pr.shown_state() {
        Some(WorktreePullRequestState::Merged) => PullRequestTone::Merged,
        Some(WorktreePullRequestState::Closed) => PullRequestTone::Danger,
        _ if pr.review_requested() => PullRequestTone::Review,
        _ if pr.draft && !pr.state_lapsed() => PullRequestTone::Draft,
        _ => PullRequestTone::Neutral,
    }
}

impl PullRequestTone {
    fn color(self, theme: &cosmic::Theme) -> cosmic::iced::Color {
        match self {
            Self::Merged => WorktreePullRequestState::Merged.color(theme),
            Self::Review => design::accent_color(theme),
            Self::Danger => WorktreePullRequestState::Closed.color(theme),
            Self::Draft | Self::Neutral => design::muted_icon_color(theme),
        }
    }
}

/// Exact number of rows in a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowCount {
    value: usize,
}

impl RowCount {
    /// A count of rows this application holds all of.
    const fn exact(value: usize) -> Self {
        Self { value }
    }
}

impl From<usize> for RowCount {
    fn from(value: usize) -> Self {
        Self::exact(value)
    }
}

impl std::fmt::Display for RowCount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.value)
    }
}

/// Identifies the worktree the source-control panel is bound to.
///
/// All three parts travel together because none of them identifies a worktree
/// on its own: an id is unique only within a project, and a path can be reused
/// by a worktree that was removed and recreated.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ActiveWorktreeKey {
    pub project_id: ProjectId,
    pub worktree_id: WorktreeId,
    pub canonical_path: PathBuf,
}

/// The application's focused card, reduced to what selecting a worktree needs.
///
/// `app.rs` maps its `CardKind` onto this; the sidebar deliberately cannot see
/// card state, so focus arrives as data rather than as a reach into the
/// application.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SidebarFocus {
    /// Nothing is focused, or the focused card names no directory at all.
    #[default]
    None,
    /// A repository card, identified by the worktree it is open on, or a
    /// pull request card, by its repository.
    Repository { worktree: PathBuf },
    /// A terminal card, identified by its working directory.
    Terminal { working_directory: PathBuf },
    /// A card in a channel whose worktree was removed. Its panes run in
    /// another checkout, so the panel shows no worktree rather than that one
    /// or the one shown before.
    Removed,
}

impl SidebarFocus {
    /// The directory this focus names, if any.
    fn path(&self) -> Option<&Path> {
        match self {
            Self::None | Self::Removed => None,
            Self::Repository { worktree } => Some(worktree),
            Self::Terminal { working_directory } => Some(working_directory),
        }
    }
}

/// The collapsible sections of the Changes tab: one per working-tree change
/// area, so every group discloses the same way rather than `Untracked` alone.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum PanelSection {
    Conflicts,
    Staged,
    Unstaged,
    Untracked,
}

impl PanelSection {
    pub const ALL: [Self; 4] = [
        Self::Conflicts,
        Self::Staged,
        Self::Unstaged,
        Self::Untracked,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Conflicts => "Conflicts",
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }

    fn for_area(area: ChangeArea) -> Self {
        match area {
            ChangeArea::Conflict => Self::Conflicts,
            ChangeArea::Staged => Self::Staged,
            ChangeArea::Unstaged => Self::Unstaged,
            ChangeArea::Untracked => Self::Untracked,
        }
    }

    /// Show all nonignored working changes immediately, including new files.
    fn expanded_by_default(self) -> bool {
        true
    }
}

/// Which view of the worktree's Git state the Git panel is showing.
///
/// Three peers, not a boolean: working-tree changes, this branch's commits,
/// and the diff against the branch's base are separate questions, and the
/// panel used to answer the third by stacking it under the first. They are
/// ordered from nearest to farthest: what is not committed yet, what this
/// branch changes, then every commit behind it.
///
/// Local to the surface and restored with its window; see [`SidebarState`].
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum ChangesTab {
    #[default]
    Changes,
    Branch,
    History,
}

impl ChangesTab {
    pub const ALL: [Self; 3] = [Self::Changes, Self::Branch, Self::History];

    fn label(self) -> &'static str {
        match self {
            Self::Changes => "Uncommitted",
            Self::Branch => "Branch",
            Self::History => "History",
        }
    }

    /// The accessible name and tooltip, which say what the short tab label
    /// cannot fit.
    fn description(self) -> &'static str {
        match self {
            Self::Changes => "Uncommitted changes in this worktree",
            Self::Branch => "Everything this branch changed since it left its base",
            Self::History => "Commit history",
        }
    }
}

/// Which source-control mutation is currently running.
///
/// Exactly one runs at a time per worktree - the application serializes them
/// per canonical worktree - so this is an option, not a set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Stage,
    Unstage,
    Discard,
    Commit,
    Push,
    /// Abandoning a merge, rebase, cherry-pick or revert.
    Abort,
    /// Resuming a rebase, cherry-pick or revert sequence.
    Continue,
    /// Dropping a cherry-pick, revert or rebase step with nothing to commit.
    Skip,
}

impl MutationKind {
    fn progress_label(self) -> &'static str {
        match self {
            Self::Stage => "Staging…",
            Self::Unstage => "Unstaging…",
            Self::Discard => "Discarding…",
            Self::Commit => "Committing…",
            Self::Push => "Pushing…",
            Self::Abort => "Aborting…",
            Self::Continue => "Continuing…",
            Self::Skip => "Skipping…",
        }
    }
}

/// A Git command in the Changes panel the user has been asked to confirm.
///
/// Built once, when the intent is raised, so what the dialog describes is
/// exactly what its confirmation runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitConfirmation {
    /// Marking conflicted paths resolved although their files still hold
    /// conflict markers, which a commit would then record.
    StageConflictMarkers {
        key: ActiveWorktreeKey,
        selection: Vec<PathSelection>,
        paths: Vec<RepoPath>,
    },
    /// Abandoning the operation and every resolution made in it.
    AbortOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
}

impl GitConfirmation {
    pub fn key(&self) -> &ActiveWorktreeKey {
        match self {
            Self::StageConflictMarkers { key, .. } | Self::AbortOperation { key, .. } => key,
        }
    }

    /// The one action that runs the confirmed command.
    pub fn confirm_action(&self) -> SidebarAction {
        match self {
            Self::StageConflictMarkers { key, selection, .. } => {
                SidebarAction::ConfirmStageConflictMarkers {
                    key: key.clone(),
                    selection: selection.clone(),
                }
            }
            Self::AbortOperation { key, kind } => SidebarAction::ConfirmAbortOperation {
                key: key.clone(),
                kind: *kind,
            },
        }
    }
}

/// A discard the user has been asked to confirm.
///
/// The request is built once, when the intent is raised, so the paths the
/// dialog counts are exactly the paths the confirmed request destroys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardConfirmation {
    pub key: ActiveWorktreeKey,
    /// The request with `confirmed` still false. Only
    /// [`SidebarAction::ConfirmDiscard`] carries the confirmed copy.
    pub request: DiscardRequest,
}

impl DiscardConfirmation {
    /// The one action that may actually destroy work: the same request with
    /// the user's confirmation recorded. Building it here keeps the confirmed
    /// paths identical to the paths the dialog counted.
    pub fn confirm_action(&self) -> SidebarAction {
        SidebarAction::ConfirmDiscard {
            key: self.key.clone(),
            request: DiscardRequest {
                confirmed: true,
                ..self.request.clone()
            },
        }
    }

    fn tracked_count(&self) -> usize {
        self.request.tracked.len()
    }

    fn untracked_count(&self) -> usize {
        self.request.untracked.len()
    }
}

/// The publish picker shown for a branch that has no upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishDraft {
    pub key: ActiveWorktreeKey,
    pub branch: ValidatedBranchName,
    /// The remote to publish to, chosen by [`Self::new`] wherever choosing one
    /// is not a guess. Empty only for a repository with several remotes and no
    /// `origin` among them.
    pub remote: String,
    /// Free text, defaulted to the local branch name. Git's own
    /// `check-ref-format` remains the authority; this surface only refuses to
    /// send a name it can already see is not a branch name.
    pub remote_branch: String,
}

impl PublishDraft {
    /// Opens the picker for `branch`, with a remote already selected wherever
    /// selecting one is not a guess.
    ///
    /// With one remote there is nothing to choose. With several, `origin` is
    /// the remote `git push` itself uses for a branch that has no upstream, so
    /// selecting it is this repository's own default rather than this panel's
    /// invention - and it is a selection the picker shows, the user can change,
    /// and a separate press confirms. Several remotes and no `origin` is the
    /// one genuinely ambiguous case; nothing is selected there and
    /// [`Self::blocked_reason`] says so.
    pub fn new(key: ActiveWorktreeKey, branch: ValidatedBranchName, remotes: &[String]) -> Self {
        let remote = match remotes {
            [only] => only.clone(),
            _ => remotes
                .iter()
                .find(|remote| *remote == "origin")
                .cloned()
                .unwrap_or_default(),
        };
        Self {
            remote_branch: branch.as_str().to_owned(),
            key,
            branch,
            remote,
        }
    }

    /// The push this draft describes, once a remote is chosen and the remote
    /// branch text is a branch name. `None` means the picker is incomplete,
    /// never that the push is silently defaulted.
    pub fn push_action(&self) -> Option<SidebarAction> {
        if self.remote.is_empty() {
            return None;
        }
        Some(SidebarAction::Push {
            key: self.key.clone(),
            branch: self.branch.clone(),
            target: PushTarget::SetUpstream {
                remote: self.remote.clone(),
                remote_branch: ValidatedBranchName::parse(self.remote_branch.trim()).ok()?,
            },
        })
    }

    /// Why `Publish` is refused, or `None` when it is not.
    ///
    /// A disabled button that reports nothing is indistinguishable from a
    /// broken one. `None` exactly when [`Self::push_action`] is `Some` and no
    /// mutation is running, so the sentence and the button cannot disagree.
    pub fn blocked_reason(&self, busy: bool) -> Option<&'static str> {
        if busy {
            return Some("A Git command is already running.");
        }
        if self.remote.is_empty() {
            return Some("Choose a remote to publish to.");
        }
        if ValidatedBranchName::parse(self.remote_branch.trim()).is_err() {
            return Some("Enter a branch name Git will accept.");
        }
        None
    }
}

/// The highest-priority Git change among a folder's descendants.
/// Variants are ordered from lowest to highest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FolderGitStatus {
    Untracked,
    /// A staged or unstaged change.
    Modified,
    Conflicted,
}

/// One row of the `Files` tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: RepoPath,
    pub depth: usize,
    pub directory: bool,
    pub ignored: bool,
    /// Present for folder rows with a changed descendant in the snapshot.
    pub folder_git_status: Option<FolderGitStatus>,
    chrome: FileRowChrome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileRowChrome {
    label: Box<str>,
    folded: Box<str>,
    accessible_name: Box<str>,
}

/// One row of a `Changes` group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    pub entry: ChangedPath,
    chrome: ChangeRowChrome,
}

impl ChangeRow {
    fn new(worktree_id: WorktreeId, entry: &ChangedPath) -> Self {
        let key = format!("{worktree_id}.{:?}.{}", entry.area, path_key(&entry.path));
        let label = match &entry.old_path {
            Some(old_path) => format!("{} → {}", old_path.display(), entry.path.display()),
            None => entry.path.display().into_owned(),
        };
        let counts = crate::repository::line_change_counts(entry.added_lines, entry.removed_lines);
        let status = entry
            .conflict
            .map(conflict_label)
            .unwrap_or_else(|| change_kind_label(entry.kind));
        let chrome = ChangeRowChrome {
            accessible_name: if counts.is_empty() {
                format!("{status} {label}")
            } else {
                format!("{status} {label}, {counts}")
            }
            .into_boxed_str(),
            // Staging a conflicted path is how Git is told it is resolved.
            stage_name: if entry.area == ChangeArea::Conflict {
                format!("Mark {label} resolved")
            } else {
                format!("Stage {label}")
            }
            .into_boxed_str(),
            unstage_name: format!("Unstage {label}").into_boxed_str(),
            discard_name: format!("Discard {label}").into_boxed_str(),
            label: label.into_boxed_str(),
            status: status.into_boxed_str(),
            counts_split: counts.find(' '),
            counts: counts.into_boxed_str(),
            stage_id: stable_id(format!("panel.change.stage.{key}")),
            unstage_id: stable_id(format!("panel.change.unstage.{key}")),
            discard_id: stable_id(format!("panel.change.discard.{key}")),
        };
        Self {
            entry: entry.clone(),
            chrome,
        }
    }

    pub fn selection(&self) -> PathSelection {
        PathSelection::from_changed_path(&self.entry)
    }

    /// The added/removed summary. Unmeasured counts are omitted, not invented.
    pub fn counts_label(&self) -> &str {
        &self.chrome.counts
    }

    pub fn status_label(&self) -> &str {
        &self.chrome.status
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangeRowChrome {
    label: Box<str>,
    status: Box<str>,
    counts: Box<str>,
    counts_split: Option<usize>,
    stage_id: Id,
    unstage_id: Id,
    discard_id: Id,
    accessible_name: Box<str>,
    /// Each command names itself and the path it acts on: three icons sharing
    /// the row's own name would reach a screen reader as one control repeated.
    stage_name: Box<str>,
    unstage_name: Box<str>,
    discard_name: Box<str>,
}

/// One `Changes` group: conflicts, staged, unstaged, or untracked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeGroup {
    pub area: ChangeArea,
    rows: Vec<ChangeRow>,
    tree: Vec<FileRow>,
    path_order: Vec<usize>,
    chrome: ChangeGroupChrome,
}

impl ChangeGroup {
    fn visible_path(&self, path: &RepoPath) -> Option<&ChangeRow> {
        self.path_order
            .binary_search_by(|index| self.rows[*index].entry.path.cmp(path))
            .ok()
            .map(|index| &self.rows[self.path_order[index]])
    }

    fn new(worktree_id: WorktreeId, area: ChangeArea, rows: Vec<ChangeRow>) -> Self {
        let title = match area {
            ChangeArea::Conflict => "Conflicts",
            ChangeArea::Staged => "Staged",
            ChangeArea::Unstaged => "Unstaged",
            ChangeArea::Untracked => "Untracked",
        };
        let key = format!("{worktree_id}.{area:?}");
        let chrome = ChangeGroupChrome {
            stage_all_id: stable_id(format!("panel.group.stage.{key}")),
            unstage_all_id: stable_id(format!("panel.group.unstage.{key}")),
            discard_all_id: stable_id(format!("panel.group.discard.{key}")),
            // Staging a conflicted path is marking it resolved, as each
            // row says.
            stage_all_name: if area == ChangeArea::Conflict {
                "Mark all conflicts resolved".into()
            } else {
                format!("Stage all {title}").into_boxed_str()
            },
            unstage_all_name: format!("Unstage all {title}").into_boxed_str(),
            discard_all_name: format!("Discard all {title}").into_boxed_str(),
        };
        let paths = rows
            .iter()
            .map(|row| row.entry.path.clone())
            .collect::<Vec<_>>();
        let tree = file_rows(&paths);
        let mut path_order: Vec<usize> = (0..paths.len()).collect();
        path_order.sort_unstable_by(|left, right| paths[*left].cmp(&paths[*right]));
        Self {
            area,
            rows,
            tree,
            path_order,
            chrome,
        }
    }

    pub fn rows(&self) -> &[ChangeRow] {
        &self.rows
    }

    /// The group's changes in the order the panel lists them, in a list as
    /// in a tree: each folder's files where the tree draws them.
    pub fn listed(&self) -> impl Iterator<Item = &ChangeRow> {
        self.tree
            .iter()
            .filter(|row| !row.directory)
            .filter_map(|row| self.visible_path(&row.path))
    }

    /// Complete group rows; the view mounts a bounded page of this model.
    pub fn visible(&self) -> &[ChangeRow] {
        &self.rows
    }

    pub fn hidden(&self) -> usize {
        0
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The path selection covering the entire group, rename halves included.
    pub fn visible_selection(&self) -> Vec<PathSelection> {
        self.visible().iter().map(ChangeRow::selection).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangeGroupChrome {
    stage_all_id: Id,
    unstage_all_id: Id,
    discard_all_id: Id,
    stage_all_name: Box<str>,
    unstage_all_name: Box<str>,
    discard_all_name: Box<str>,
}

/// One `History` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub oid: Oid,
    pub parent: Option<Oid>,
    chrome: CommitRowChrome,
}

impl CommitRow {
    fn new(commit: &CommitSummary, calendar: &crate::ui_controls::Calendar) -> Self {
        let merge = commit.parents.len() > 1;
        let written = format_commit_time(&commit.author);
        let mut metadata = format!(
            "{} · {} · {written}",
            commit.oid.short(),
            commit.author.name,
        );
        if merge {
            metadata.push_str(" · merge");
        }
        let authored = jiff::Timestamp::from_second(commit.author.timestamp).ok();
        // A reader on another clock than the author's also sees their own.
        let offset =
            jiff::tz::Offset::from_seconds(commit.author.offset_minutes.saturating_mul(60))
                .unwrap_or(jiff::tz::Offset::UTC);
        let here = authored
            .filter(|at| calendar.differs(&jiff::tz::TimeZone::fixed(offset), *at))
            .map(|at| format!("{} here", calendar.full(at)).into_boxed_str());
        let mut row = Self {
            oid: commit.oid.clone(),
            parent: commit.parents.first().cloned(),
            chrome: CommitRowChrome {
                accessible_name: format!(
                    "Commit {} {}, {metadata}",
                    commit.oid.short(),
                    commit.subject
                )
                .into_boxed_str(),
                subject: commit.subject.clone().into_boxed_str(),
                byline: format!("{} · {}", commit.oid.short(), commit.author.name).into_boxed_str(),
                merge,
                authored,
                written: format!("Written {written}").into_boxed_str(),
                here,
                line: Box::default(),
                changes: None,
            },
        };
        row.chrome.read(calendar);
        row
    }

    /// Reads when the commit was written again once that reads differently,
    /// as `3 hours ago` becoming `4 hours ago`.
    pub fn relabel(&mut self, calendar: &crate::ui_controls::Calendar) {
        if self
            .chrome
            .changes
            .is_some_and(|changes| calendar.at() >= changes)
        {
            self.chrome.read(calendar);
        }
    }
}

impl CommitRowChrome {
    /// Words the line under the commit's subject against `calendar`.
    fn read(&mut self, calendar: &crate::ui_controls::Calendar) {
        let merge = if self.merge { " · merge" } else { "" };
        let (when, changes) = match self.authored {
            Some(at) => {
                let recent = calendar.recent(at);
                (recent.text, recent.changes)
            }
            None => (self.written.to_string(), None),
        };
        self.line = format!("{} · {when}{merge}", self.byline).into_boxed_str();
        self.changes = changes;
    }

    /// The line under a commit's subject: its short hash, its author and
    /// how long ago it was written, as `a1b2c3d · Ada · 3 hours ago`, with
    /// the time on the author's clock, and the reader's, on hover.
    fn byline<'a, Message: 'a>(&'a self) -> Element<'a, Message> {
        let mut tip = crate::interaction::RichTip::new(&*self.written);
        if let Some(here) = &self.here {
            tip = tip.note(&**here);
        }
        crate::interaction::tooltip(
            crate::ui_controls::FadeText::caption(&*self.line).width(Length::Fill),
            tip,
        )
    }
}

/// A [`CommitRow`]'s words, prepared when the row is made and, for its time,
/// when that next reads differently, so drawing the history formats nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitRowChrome {
    subject: Box<str>,
    /// The short hash and author, which the line follows with when the
    /// commit was written.
    byline: Box<str>,
    merge: bool,
    authored: Option<jiff::Timestamp>,
    /// `Written` and the time on the author's clock.
    written: Box<str>,
    /// The time on the reader's clock, when that differs from the author's.
    here: Option<Box<str>>,
    /// The byline as it reads now: `a1b2c3d · Ada · 3 hours ago`.
    line: Box<str>,
    /// When `line` next reads differently.
    changes: Option<jiff::Timestamp>,
    accessible_name: Box<str>,
}

/// The list of files a diff pane steps through: one Changes group, the
/// branch's changes, or one commit's files, each as the panel lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewScope {
    Changes(ChangeArea),
    Branch,
    Commit(Oid),
}

/// A file a diff pane can step to, with the name it had on the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFile {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
}

/// Where a pane's file sits in its [`ReviewScope`], in the panel's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPosition {
    pub files: Vec<ReviewFile>,
    /// `Ok` with the file's index while the list holds it; once it has left,
    /// as a staged file leaves Unstaged, `Err` with where it would be, so
    /// the files on either side of it are still its neighbours.
    pub at: Result<usize, usize>,
}

impl ReviewPosition {
    /// The file before or after this one. Neither end wraps around: the
    /// last file is where a review of the list ends.
    pub fn neighbor(&self, forward: bool) -> Option<&ReviewFile> {
        let index = match (self.at, forward) {
            (Ok(index), true) => index.checked_add(1)?,
            (Ok(index) | Err(index), false) => index.checked_sub(1)?,
            (Err(index), true) => index,
        };
        self.files.get(index)
    }
}

/// Where `path` is, or would be, among `listed`: files in the order a tree
/// built from them lists them.
fn tree_position(listed: &[&RepoPath], path: &RepoPath) -> Result<usize, usize> {
    if let Some(index) = listed.iter().position(|listed| *listed == path) {
        return Ok(index);
    }
    let mut paths: Vec<RepoPath> = listed.iter().map(|path| (*path).clone()).collect();
    paths.push(path.clone());
    Err(file_rows(&paths)
        .iter()
        .filter(|row| !row.directory)
        .position(|row| row.path == *path)
        .unwrap_or(listed.len()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitChanges {
    pub commit: CommitRow,
    pub visible_files: usize,
    pub result: Option<Result<Vec<crate::repository::DiffEntry>, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChangeRow {
    pub entry: crate::repository::DiffEntry,
    label: Box<str>,
    status: Box<str>,
    counts: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChangesModel {
    pub base_ref: ValidatedRefName,
    pub head: Oid,
    pub merge_base: Oid,
    pub rows: Vec<BranchChangeRow>,
    tree: Vec<FileRow>,
    /// The row count the Branch tab states beside its name.
    count_label: Box<str>,
    base_label: Box<str>,
}

impl BranchChangesModel {
    /// The branch's changed files in the order the Branch view lists them,
    /// in a list as in a tree.
    pub fn listed(&self) -> impl Iterator<Item = &BranchChangeRow> {
        self.tree
            .iter()
            .filter(|row| !row.directory)
            .filter_map(|file| {
                self.rows
                    .binary_search_by(|row| row.entry.path.cmp(&file.path))
                    .ok()
                    .map(|index| &self.rows[index])
            })
    }

    pub fn new(comparison: BranchComparison) -> Self {
        let mut rows: Vec<_> = comparison
            .entries
            .into_iter()
            .map(|entry| {
                let label = match &entry.old_path {
                    Some(old) => format!("{} → {}", old.display(), entry.path.display()),
                    None => entry.path.display().into_owned(),
                }
                .into_boxed_str();
                let status = change_kind_label(entry.kind).into_boxed_str();
                let counts =
                    crate::repository::line_change_counts(entry.added_lines, entry.removed_lines)
                        .into_boxed_str();
                BranchChangeRow {
                    entry,
                    label,
                    status,
                    counts,
                }
            })
            .collect();
        rows.sort_unstable_by(|left, right| left.entry.path.cmp(&right.entry.path));
        let paths: Vec<_> = rows.iter().map(|row| row.entry.path.clone()).collect();
        Self {
            count_label: tab_count_label(rows.len()),
            base_label: format!("Since branching from {}", comparison.base_ref.short_name())
                .into_boxed_str(),
            base_ref: comparison.base_ref,
            head: comparison.head,
            merge_base: comparison.merge_base,
            rows,
            tree: file_rows(&paths),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchChanges {
    Unavailable(&'static str),
    /// The checked-out branch is the base the comparison would measure from,
    /// or tracks it: there is no branch of its own to show, so no Branch view
    /// is offered. What it hasn't pushed, the push control counts.
    OnBase,
    Loading(ValidatedRefName),
    Ready(Arc<BranchChangesModel>),
    Error {
        base_ref: ValidatedRefName,
        message: String,
    },
}

/// What one read of a folder project found: its folders' entries or, for a
/// filter, the files it matched, how many more there were, and whether the
/// search stopped before reaching every folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderListing {
    pub query: String,
    pub files: Vec<crate::repository_widget::RepositoryFile>,
    pub hidden: usize,
    pub coverage: crate::repository_widget::SearchCoverage,
}

/// Immutable source-control data for one worktree.
///
/// Everything a frame needs is derived once, here: filter keys, widget
/// identities, accessible names, and the status and count strings. The view
/// reads them and allocates nothing per row.
/// On-demand file-name search for a plain folder. Git worktrees keep
/// `Inactive` and filter the already-loaded `git ls-files` list in memory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FileSearch {
    #[default]
    Inactive,
    Pending {
        query: String,
    },
    Ready {
        query: String,
        files: Vec<FileRow>,
        /// Matches found beyond `files`.
        hidden: usize,
        coverage: crate::repository_widget::SearchCoverage,
    },
    Failed {
        query: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlModel {
    pub key: ActiveWorktreeKey,
    pub data_state: SidebarDataState,
    /// The checked-out branch as Git named it, and therefore the branch every
    /// mutation this panel offers targets.
    ///
    /// `None` for a detached or unborn `HEAD`, for a `HEAD` that could not be
    /// read, and for a branch whose ref name Git reported in bytes this cannot
    /// hand back to it - which is a branch that exists and still cannot be
    /// pushed. The label the header shows is separate and may be lossy.
    pub branch: Option<ValidatedBranchName>,
    pub detached: bool,
    /// The commit `HEAD` names, or `None` when `HEAD` is unborn or could not be
    /// read. History is a walk from `HEAD`, so a `HEAD` that moved invalidates
    /// every page already loaded.
    pub head_oid: Option<Box<str>>,
    /// True only for an unborn `HEAD`. That is the one state in which "no
    /// commits yet" is a true statement about a repository; a `HEAD` this
    /// surface could not read is not that state and must not be reported as it.
    pub unborn: bool,
    /// The push target when the branch already has an upstream.
    pub upstream: Option<PushTarget>,
    /// True when the branch has an upstream and is not ahead of it.
    pub up_to_date: bool,
    /// What `git status` measured the branch against, retained so an
    /// ahead/behind pair is only ever reported beside the ref it was measured
    /// against.
    pub tracking: TrackingState,
    /// Configured remote names, in the order Git reported them.
    pub remotes: Vec<String>,
    /// The mutation currently in flight, which disables every command.
    pub mutation: Option<MutationKind>,
    /// The most recent mutation failure, retained until the next attempt.
    pub error: Option<String>,
    pub staged_count: usize,
    /// The merge, rebase, cherry-pick or revert the worktree stopped in.
    pub operation: Option<InProgressOperation>,
    pub files: Vec<FileRow>,
    ignored_directory_errors: BTreeMap<RepoPath, String>,
    groups: Vec<ChangeGroup>,
    /// How many distinct paths the change groups hold, as the Changes tab
    /// states it; `None` for a clean worktree. A path both staged and
    /// unstaged is one changed file, not two.
    change_count_label: Option<Box<str>>,
    /// The changes' size, for the inspector's summary.
    totals: digest::Totals,
    /// Each changed path's size, built the first time a summary asks which
    /// of them a chat made.
    changed: digest::ChangedIndex,
    pub branch_changes: BranchChanges,
    pub history: Vec<CommitRow>,
    pub commit_changes: Option<CommitChanges>,
    /// False until a page has landed. Without it an empty `history` is
    /// indistinguishable from a branch that has no commits.
    pub history_loaded: bool,
    /// True once a page has been asked for and landed, and then for as long as
    /// the panel stays bound to this worktree. Separate from `history_loaded`,
    /// which a moved `HEAD` clears; see [`Self::history_requested`].
    history_requested: bool,
    pub history_loading: bool,
    pub history_error: Option<String>,
    /// False while another [`HISTORY_PAGE_SIZE`] page may exist.
    pub history_complete: bool,
    /// The next zero-based page `History` should request.
    pub next_history_page: u32,
    /// True while these rows are a snapshot older than the reload in flight
    /// for them. Set only by [`Self::carry_mutation_into`], which is what keeps
    /// a reload from blanking the panel.
    reloading: bool,
    chrome: SourceControlChrome,
    pub file_search: FileSearch,
    /// False when the snapshot's Files tree was left unbuilt because only
    /// Changes was showing; see [`FileTree`].
    files_built: bool,
    /// True for a folder project, which has no Git checkout: no branch to
    /// push and no worktree to name. Known before its first listing lands,
    /// so loading and a failed listing are a folder's too.
    folder: bool,
    /// The folder listing a folder project's rows were built from.
    listing: Option<Arc<FolderListing>>,
    /// The snapshot these rows were built from, while they still show
    /// exactly what it builds. A reload that reads an equal snapshot then
    /// keeps the model instead of rebuilding it; anything that edits
    /// snapshot-derived state afterwards must drop it, so the next read is
    /// applied rather than skipped.
    source_snapshot: Option<Arc<RepositorySnapshot>>,
    /// What Git's reads of [`Self::source_snapshot`] hashed to, which lets
    /// the next read stop before its expensive part when nothing changed.
    /// Dropped with the snapshot.
    source_digest: Option<SnapshotDigest>,
}

/// Whether [`SourceControlModel::build`] builds the Files tree.
///
/// The tree holds a row for every file in the worktree, which in a large
/// repository costs more than everything else in the model together, and
/// only the Files view reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTree {
    Built,
    /// Left empty until a read made while Files is shown builds it.
    Deferred,
}

fn file_rows(paths: &[RepoPath]) -> Vec<FileRow> {
    file_rows_from_tree(build_file_tree(paths))
}

fn file_rows_from_listing(files: &[crate::repository_widget::RepositoryFile]) -> Vec<FileRow> {
    let mut file_paths = Vec::new();
    let mut directories = Vec::new();
    for file in files {
        let Ok(path) = RepoPath::parse(&file.path) else {
            continue;
        };
        if file.directory {
            directories.push(path);
        } else {
            file_paths.push(path);
        }
    }
    file_rows_from_tree(build_file_tree_with_directories(&file_paths, &directories))
}

fn file_rows_from_tree(entries: Vec<crate::repository::FileTreeEntry>) -> Vec<FileRow> {
    entries
        .into_iter()
        .map(|entry| {
            let kind = if entry.directory { "folder" } else { "file" };
            let chrome = FileRowChrome {
                folded: fold(&entry.path.display()),
                accessible_name: format!("Open {kind} {}", entry.path.display()).into_boxed_str(),
                label: entry.path.file_name().into_owned().into_boxed_str(),
            };
            FileRow {
                path: entry.path,
                depth: entry.depth,
                directory: entry.directory,
                ignored: false,
                folder_git_status: None,
                chrome,
            }
        })
        .collect()
}

fn folder_git_statuses(status: &StatusSnapshot) -> HashMap<&Path, FolderGitStatus> {
    let mut folders = HashMap::new();
    for entry in &status.entries {
        let status = match entry.area {
            ChangeArea::Untracked => FolderGitStatus::Untracked,
            ChangeArea::Staged | ChangeArea::Unstaged => FolderGitStatus::Modified,
            ChangeArea::Conflict => FolderGitStatus::Conflicted,
        };
        // A rename changes the source folder as well as the destination.
        let rename_source = entry
            .old_path
            .as_ref()
            .filter(|_| entry.kind == ChangeKind::Renamed);
        for path in std::iter::once(&entry.path).chain(rename_source) {
            for folder in path
                .as_path()
                .ancestors()
                .skip(1)
                .take_while(|folder| !folder.as_os_str().is_empty())
            {
                match folders.entry(folder) {
                    Entry::Vacant(slot) => {
                        slot.insert(status);
                    }
                    Entry::Occupied(mut slot) if *slot.get() < status => {
                        slot.insert(status);
                    }
                    // A previous change already propagated at least this far
                    // and gave every higher ancestor at least this status.
                    Entry::Occupied(_) => break,
                }
            }
        }
    }
    folders
}

/// The Files tree's rows and folder statuses built together from one snapshot.
fn snapshot_file_rows(snapshot: &RepositorySnapshot) -> Vec<FileRow> {
    let mut paths;
    let paths = if snapshot.files.ignored.is_empty() {
        &snapshot.files.paths
    } else {
        paths = snapshot.files.paths.clone();
        paths.extend(snapshot.files.ignored.iter().cloned());
        &paths
    };
    let mut files = file_rows_from_tree(build_file_tree_with_directories(
        paths,
        &snapshot.files.ignored_directories,
    ));
    let ignored: BTreeSet<_> = snapshot.files.ignored.iter().collect();
    let ignored_directories: BTreeSet<_> = snapshot
        .files
        .ignored_directories
        .iter()
        .map(|path| path.as_path())
        .collect();
    let folder_statuses = folder_git_statuses(&snapshot.status);
    for row in &mut files {
        row.ignored = ignored.contains(&row.path)
            || row
                .path
                .as_path()
                .ancestors()
                .any(|path| ignored_directories.contains(path));
        // A force-added file inside an ignored folder is still tracked.
        if row.ignored && !row.directory && snapshot.files.paths.binary_search(&row.path).is_ok() {
            row.ignored = false;
        }
        if row.directory {
            row.folder_git_status = folder_statuses.get(row.path.as_path()).copied();
        }
    }

    files
}

impl SourceControlModel {
    /// File navigation for a plain folder, without invented Git data.
    pub fn directory(key: ActiveWorktreeKey, paths: &[RepoPath]) -> Self {
        Self::directory_listing(
            key,
            Arc::new(FolderListing {
                files: paths
                    .iter()
                    .map(|path| crate::repository_widget::RepositoryFile {
                        path: path.as_path().to_path_buf(),
                        ..crate::repository_widget::RepositoryFile::default()
                    })
                    .collect(),
                ..FolderListing::default()
            }),
        )
    }

    /// A folder project's panel: the folders `listing` read, or the files
    /// its filter found.
    pub fn directory_listing(key: ActiveWorktreeKey, listing: Arc<FolderListing>) -> Self {
        let mut model = Self::empty(key, SidebarDataState::Ready, true);
        model.files = file_rows_from_listing(&listing.files);
        if !listing.query.is_empty() {
            model.file_search = FileSearch::Ready {
                query: listing.query.clone(),
                files: model.files.clone(),
                hidden: listing.hidden,
                coverage: listing.coverage,
            };
        }
        model.listing = Some(listing);
        model
    }

    pub fn set_file_search(&mut self, search: FileSearch) {
        self.file_search = search;
    }

    pub fn file_search_results(
        query: String,
        found: &crate::repository_widget::FileMatches,
    ) -> FileSearch {
        FileSearch::Ready {
            query,
            files: file_rows_from_listing(&found.files),
            hidden: found.hidden,
            coverage: found.coverage,
        }
    }

    /// The listing a folder project's panel was built from; see
    /// [`Self::directory_listing`].
    pub fn folder_listing(&self) -> Option<&Arc<FolderListing>> {
        self.listing.as_ref()
    }

    /// The panel before its first snapshot has arrived.
    pub fn loading(key: ActiveWorktreeKey) -> Self {
        Self::empty(key, SidebarDataState::Loading, false)
    }

    /// A folder project's panel before its first listing has arrived.
    pub fn loading_folder(key: ActiveWorktreeKey) -> Self {
        Self::empty(key, SidebarDataState::Loading, true)
    }

    /// The panel after its Git load failed. The reason is shown with a retry;
    /// the panel is never silently blank.
    pub fn failed(key: ActiveWorktreeKey, reason: impl Into<String>) -> Self {
        Self::empty(key, SidebarDataState::Error(reason.into()), false)
    }

    /// A folder project's panel after its listing failed, which names the
    /// folder rather than a worktree.
    pub fn failed_folder(key: ActiveWorktreeKey, reason: impl Into<String>) -> Self {
        Self::empty(key, SidebarDataState::Error(reason.into()), true)
    }

    /// Whether this panel shows a folder that is not a Git checkout: it has
    /// files and nothing else, so it draws no branch, `HEAD` or push.
    pub fn is_folder(&self) -> bool {
        self.folder
    }

    /// What the panel's header calls the worktree or folder when no
    /// worktree row names it.
    pub fn heading(&self) -> &str {
        &self.chrome.subheading
    }

    /// Names the folder something other than its directory, for a folder
    /// whose directory name is an implementation detail, such as where an
    /// editor keeps its untitled notes. A Git worktree keeps its branch.
    pub fn with_folder_title(mut self, title: impl Into<Box<str>>) -> Self {
        if self.folder {
            self.chrome.subheading = title.into();
        }
        self
    }

    fn empty(key: ActiveWorktreeKey, data_state: SidebarDataState, folder: bool) -> Self {
        let chrome = SourceControlChrome::new(&key, folder_name(&key).into(), &[]);
        Self {
            key,
            data_state,
            folder,
            branch: None,
            detached: false,
            head_oid: None,
            unborn: false,
            upstream: None,
            up_to_date: false,
            tracking: TrackingState::NoUpstream,
            remotes: Vec::new(),
            mutation: None,
            error: None,
            staged_count: 0,
            operation: None,
            files: Vec::new(),
            ignored_directory_errors: BTreeMap::new(),
            groups: Vec::new(),
            change_count_label: None,
            totals: digest::Totals::default(),
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            history_loaded: false,
            history_requested: false,
            history_loading: false,
            history_error: None,
            history_complete: false,
            next_history_page: 0,
            reloading: false,
            chrome,
            file_search: FileSearch::Inactive,
            files_built: true,
            listing: None,
            source_snapshot: None,
            source_digest: None,
        }
    }

    /// Builds the panel, Files tree included, from a loaded snapshot.
    pub fn ready(key: ActiveWorktreeKey, snapshot: &RepositorySnapshot) -> Self {
        Self::build(key, snapshot, FileTree::Built)
    }

    /// Builds the panel from a loaded snapshot, with or without the Files
    /// tree.
    pub fn build(key: ActiveWorktreeKey, snapshot: &RepositorySnapshot, tree: FileTree) -> Self {
        let worktree_id = key.worktree_id;
        // The header's label and the branch a push names come from the same
        // `HEAD` and are not the same value: the label is a lossy decoding of
        // the bytes `git status` reported, while the branch is the ref
        // `for-each-ref` was able to name. Deriving both from the label offered
        // a push for a branch Git would then refuse to be given.
        let branch = head_branch(snapshot);
        let remotes: Vec<String> = snapshot
            .remotes
            .iter()
            .map(|remote| remote.name.clone())
            .collect();
        // Only a detached `HEAD` is called detached: an unborn branch Git
        // did not name and a `HEAD` this could not read are neither.
        let subheading = match (&snapshot.status.head, snapshot.status.branch()) {
            (_, Some(label)) => label.into(),
            (HeadState::Detached { .. }, None) => {
                format!("{} (detached)", folder_name(&key)).into()
            }
            (_, None) => folder_name(&key).into(),
        };
        let chrome = SourceControlChrome::new(&key, subheading, &remotes);
        let groups = [
            ChangeArea::Conflict,
            ChangeArea::Staged,
            ChangeArea::Unstaged,
            ChangeArea::Untracked,
        ]
        .into_iter()
        .map(|area| {
            let rows = snapshot
                .status
                .area(area)
                .map(|entry| ChangeRow::new(worktree_id, entry))
                .collect();
            ChangeGroup::new(worktree_id, area, rows)
        })
        .collect::<Vec<_>>();
        let staged_count = groups
            .iter()
            .find(|group| group.area == ChangeArea::Staged)
            .map_or(0, |group| group.rows.len());
        let changed_paths = groups
            .iter()
            .flat_map(|group| group.rows.iter().map(|row| &row.entry.path))
            .collect::<BTreeSet<_>>()
            .len();
        let change_count_label = (changed_paths > 0).then(|| tab_count_label(changed_paths));
        let totals = digest::Totals::of(&groups, snapshot.status.untracked_omitted);
        let files = match tree {
            FileTree::Built => snapshot_file_rows(snapshot),
            FileTree::Deferred => Vec::new(),
        };

        // An unborn `HEAD` has no commit and no history to walk; an unreadable
        // one has neither either, but it is not an empty repository.
        let (head_oid, unborn): (Option<Box<str>>, bool) = match &snapshot.status.head {
            HeadState::Branch { oid, .. } | HeadState::Detached { oid } => {
                (Some(oid.as_str().into()), false)
            }
            HeadState::Unborn { .. } => (None, true),
            HeadState::Unknown => (None, false),
        };

        Self {
            data_state: SidebarDataState::Ready,
            detached: matches!(snapshot.status.head, HeadState::Detached { .. }),
            head_oid,
            unborn,
            upstream: upstream_push_target(snapshot),
            up_to_date: matches!(
                snapshot.status.tracking,
                TrackingState::Compared { ahead: 0, .. }
            ),
            tracking: snapshot.status.tracking.clone(),
            remotes,
            mutation: None,
            error: None,
            staged_count,
            operation: snapshot.operation.clone(),
            files,
            ignored_directory_errors: snapshot.files.ignored_directory_errors.clone(),
            groups,
            change_count_label,
            totals,
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            history_loaded: false,
            history_requested: false,
            history_loading: false,
            history_error: None,
            history_complete: false,
            next_history_page: 0,
            reloading: false,
            branch,
            key,
            chrome,
            file_search: FileSearch::Inactive,
            files_built: tree == FileTree::Built,
            folder: false,
            listing: None,
            source_snapshot: None,
            source_digest: None,
        }
    }

    /// Records that this model is exactly what [`Self::build`] builds from
    /// `snapshot`, so an identical read can leave it in place.
    pub fn built_from(
        mut self,
        snapshot: Arc<RepositorySnapshot>,
        digest: Option<SnapshotDigest>,
    ) -> Self {
        self.source_snapshot = Some(snapshot);
        self.source_digest = digest;
        self
    }

    /// The snapshot these rows still match, if any; see
    /// [`Self::built_from`].
    pub fn source_snapshot(&self) -> Option<&Arc<RepositorySnapshot>> {
        self.source_snapshot.as_ref()
    }

    /// The digest of the reads behind [`Self::source_snapshot`], if any.
    pub fn source_digest(&self) -> Option<&SnapshotDigest> {
        self.source_digest.as_ref()
    }

    /// Whether these rows can stand for a read that builds `tree`, so an
    /// equal read may keep them. A model whose Files tree was left unbuilt
    /// cannot stand for one that builds it, however equal Git's answers are.
    pub fn stands_for(&self, tree: FileTree) -> bool {
        self.files_built || tree == FileTree::Deferred
    }

    /// Records that a read whose snapshot equalled this model's hashed to
    /// `digest`, as a touched but unedited file does.
    pub fn set_source_digest(&mut self, digest: Option<SnapshotDigest>) {
        if self.source_snapshot.is_some() {
            self.source_digest = digest;
        }
    }

    /// False while the Files tree was deliberately left unbuilt.
    pub fn files_built(&self) -> bool {
        self.files_built
    }

    /// The expanded ignored folders whose listing failed, with the reason.
    pub fn ignored_directory_errors(&self) -> &BTreeMap<RepoPath, String> {
        &self.ignored_directory_errors
    }

    /// Forgets the failed read of one expanded ignored folder so the next
    /// reload lists it again. The error came from the snapshot, so the
    /// model no longer matches it, and that reload must be applied even if
    /// it fails the same way.
    pub fn retry_ignored_directory(&mut self, path: &RepoPath) {
        self.ignored_directory_errors.remove(path);
        self.source_snapshot = None;
        self.source_digest = None;
    }

    /// Forgets every failed ignored-folder read; see
    /// [`Self::retry_ignored_directory`].
    pub fn retry_ignored_directories(&mut self) {
        self.ignored_directory_errors.clear();
        self.source_snapshot = None;
        self.source_digest = None;
    }

    /// Reads the history's times again where they are due to read
    /// differently, as `5 min ago` becoming `6 min ago`.
    pub fn relabel_history(&mut self, calendar: &crate::ui_controls::Calendar) {
        for row in &mut self.history {
            row.relabel(calendar);
        }
        if let Some(changes) = &mut self.commit_changes {
            changes.commit.relabel(calendar);
        }
    }

    /// Appends one loaded history page. A short page is the last one.
    ///
    /// An empty page counts as loaded: the answer "this walk produced nothing"
    /// is a fact the section is allowed to state, while "nobody asked" is not.
    pub fn append_history(&mut self, page: &[CommitSummary]) {
        self.history.reserve(page.len());
        let calendar = crate::ui_controls::Calendar::now();
        for commit in page {
            self.history.push(CommitRow::new(commit, &calendar));
        }
        self.history_loading = false;
        self.history_loaded = true;
        self.history_requested = true;
        self.history_complete = page.len() < HISTORY_PAGE_SIZE as usize;
        self.next_history_page = self.next_history_page.saturating_add(1);
    }

    /// True once a page has been asked for and landed for this binding, and
    /// then for as long as the panel stays bound to this worktree.
    ///
    /// Expanding `History` is the only thing that ever asks for a page, and the
    /// count is a walk from `HEAD` that a commit invalidates. So a section the
    /// user opened and closed again would lose its count at the next commit and
    /// never get it back - and a closed section's count is the only thing
    /// saying what is behind it.
    pub fn history_requested(&self) -> bool {
        self.history_requested
    }

    /// The count the `History` header shows, or `None` while no page has been
    /// asked for.
    ///
    /// `History (0)` beside a repository full of commits is a false claim. An
    /// unborn `HEAD` really does have zero commits, so there the count is the
    /// truth.
    pub fn history_count(&self) -> Option<usize> {
        (self.history_loaded || self.unborn).then_some(self.history.len())
    }

    /// True when the application should ask for the first history page.
    pub fn wants_history(&self) -> bool {
        matches!(self.data_state, SidebarDataState::Ready)
            && !self.history_loaded
            && self.head_oid.is_some()
    }

    /// True while a further page can exist. An unborn `HEAD` has no walk to
    /// page through, so it is offered no pager.
    fn can_load_history(&self) -> bool {
        !self.history_loading && !self.history_complete && !self.unborn
    }

    /// Records that the first page has been asked for, so expanding, closing,
    /// and reopening `History` cannot queue a second walk.
    pub fn history_failed(&mut self, error: String) {
        self.history_loading = false;
        self.history_error = Some(error);
    }

    pub fn mark_history_requested(&mut self) {
        self.history_error = None;
        self.history_loading = true;
        self.history_requested = true;
    }

    /// Marks the panel as re-reading Git. The rows already on screen stay:
    /// a refresh replaces them when it lands rather than blanking the surface
    /// while it runs.
    pub fn is_reloading(&self) -> bool {
        self.reloading
    }

    pub fn set_reloading(&mut self, reloading: bool) {
        self.reloading = reloading;
    }

    pub fn set_mutation(&mut self, mutation: Option<MutationKind>) {
        self.mutation = mutation;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// Moves everything the replacing model does not have onto it: the rows a
    /// reload has not read yet, the in-flight mutation, its last failure, and
    /// the history already loaded while `HEAD` still names the same commit.
    ///
    /// A reload of the same worktree keeps the panel it is replacing on
    /// screen. `next` is the empty placeholder installed before Git has run,
    /// and rendering it would blank the whole panel on every refresh - bearable
    /// for a refresh the user asked for, and not for one the filesystem asked
    /// for. Rebinding to another worktree is a first load and keeps the
    /// placeholder, because the rows on screen belong to a worktree nobody is
    /// looking at any more.
    ///
    /// Neither the mutation nor the failure belongs to a snapshot, so a reload
    /// must not drop them. A push can easily outlive the refresh it triggered,
    /// and a panel rebuilt without its mutation re-enables every command.
    ///
    /// History is carried on a narrower condition, because it is a walk from
    /// `HEAD` and only survives as long as `HEAD` does not move. That a page
    /// was asked for at all outlives the walk, and is carried whatever `HEAD`
    /// did.
    pub fn carry_mutation_into(&self, next: &mut Self) {
        if self.key != next.key {
            return;
        }
        if matches!(self.data_state, SidebarDataState::Ready)
            && matches!(next.data_state, SidebarDataState::Loading)
        {
            // The placeholder holds nothing this does not, so taking the whole
            // panel over is also how the mutation, the failure and the history
            // below are carried.
            *next = self.clone();
            next.reloading = true;
            return;
        }
        next.mutation = self.mutation;
        next.error = self.error.clone();
        next.commit_changes = self.commit_changes.clone();
        // The loading placeholder between two snapshots has not read `HEAD`
        // yet, and that gap must not look like a `HEAD` that moved.
        if next.head_oid.is_none() && !next.unborn {
            next.head_oid = self.head_oid.clone();
        }
        if next.head_oid == self.head_oid && next.history.is_empty() {
            next.history_requested = self.history_requested;
            next.history_loading = self.history_loading;
            next.history_error = self.history_error.clone();
            next.history = self.history.clone();
            next.history_loaded = self.history_loaded;
            next.history_complete = self.history_complete;
            next.next_history_page = self.next_history_page;
        }
    }

    /// What the panel says is happening, beside a spinner: the mutation it is
    /// running, or the reload it is waiting on.
    pub fn progress_label(&self) -> Option<&'static str> {
        self.mutation
            .map(MutationKind::progress_label)
            .or_else(|| self.reloading.then_some("Refreshing…"))
    }

    pub fn groups(&self) -> &[ChangeGroup] {
        &self.groups
    }

    pub fn has_changes(&self) -> bool {
        self.groups.iter().any(|group| !group.is_empty())
            || matches!(&self.branch_changes, BranchChanges::Ready(branch) if !branch.rows.is_empty())
    }

    /// Whether the working tree has anything uncommitted: what the Changes
    /// view lists and a commit could take. Unlike [`Self::has_changes`], the
    /// branch's committed changes do not count.
    pub fn has_uncommitted_changes(&self) -> bool {
        self.groups.iter().any(|group| !group.is_empty())
    }

    /// Whether this panel is bound to a Git worktree, so Changes can load.
    pub fn offers_changes(&self) -> bool {
        self.branch.is_some() || self.unborn || self.detached || self.head_oid.is_some()
    }

    pub fn group(&self, area: ChangeArea) -> Option<&ChangeGroup> {
        self.groups.iter().find(|group| group.area == area)
    }

    /// Where `path` sits among the files `scope` lists, in the panel's own
    /// order; `None` when that list isn't loaded.
    pub fn review_position(&self, scope: &ReviewScope, path: &RepoPath) -> Option<ReviewPosition> {
        let file = |entry: &crate::repository::DiffEntry| ReviewFile {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
        };
        let (files, at): (Vec<ReviewFile>, _) = match scope {
            ReviewScope::Changes(area) => {
                let listed: Vec<&ChangeRow> = self.group(*area)?.listed().collect();
                let paths: Vec<&RepoPath> = listed.iter().map(|row| &row.entry.path).collect();
                let at = tree_position(&paths, path);
                (
                    listed
                        .iter()
                        .map(|row| ReviewFile {
                            path: row.entry.path.clone(),
                            old_path: row.entry.old_path.clone(),
                        })
                        .collect(),
                    at,
                )
            }
            ReviewScope::Branch => {
                let BranchChanges::Ready(branch) = &self.branch_changes else {
                    return None;
                };
                let listed: Vec<&BranchChangeRow> = branch.listed().collect();
                let paths: Vec<&RepoPath> = listed.iter().map(|row| &row.entry.path).collect();
                let at = tree_position(&paths, path);
                (listed.iter().map(|row| file(&row.entry)).collect(), at)
            }
            ReviewScope::Commit(oid) => {
                let changes = self
                    .commit_changes
                    .as_ref()
                    .filter(|changes| changes.commit.oid == *oid)?;
                let entries = changes.result.as_ref()?.as_ref().ok()?;
                // A commit's files are listed as Git gave them, and a
                // commit never loses one.
                let at = entries
                    .iter()
                    .position(|entry| entry.path == *path)
                    .ok_or(0);
                (entries.iter().map(file).collect(), at)
            }
        };
        Some(ReviewPosition { files, at })
    }

    /// True while a mutation is running, which disables every command so two
    /// index-touching operations can never be launched from one surface.
    pub fn busy(&self) -> bool {
        self.mutation.is_some()
    }

    /// Commit needs a message, something to commit, and no mutation in
    /// flight.
    pub fn can_commit(&self, message: &str) -> bool {
        !message.trim().is_empty() && self.has_commit_content() && !self.busy()
    }

    /// Whether a commit would record anything Git accepts: staged changes,
    /// or a merge whose conflicts are all resolved. Resolving every conflict
    /// in favour of ours leaves nothing staged, and the commit that
    /// concludes the merge is still required; Git creates it. Git refuses
    /// any commit while a path is still conflicted.
    pub fn has_commit_content(&self) -> bool {
        self.conflict_count() == 0 && (self.staged_count > 0 || self.concludes_operation())
    }

    /// Whether a commit with nothing staged concludes the operation's
    /// current step, which only a merge allows: Git calls such a cherry-pick
    /// or revert empty and refuses it, and [`Self::can_skip`] offers to drop
    /// it instead.
    pub fn concludes_operation(&self) -> bool {
        self.operation.as_ref().is_some_and(|operation| {
            operation.pending_commit && operation.kind == OperationKind::Merge
        }) && self.conflict_count() == 0
    }

    /// Whether the stopped cherry-pick, revert or rebase step has left
    /// nothing to commit, so the way on is to skip it: every conflict is
    /// resolved, nothing is staged, and a single pick is still pending or a
    /// rebase is between steps.
    pub fn can_skip(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| match operation.kind {
                OperationKind::Merge => false,
                // `git rebase --skip` resets the working tree, which would
                // take unstaged edits with it.
                OperationKind::Rebase => !self.has_unstaged_changes(),
                OperationKind::CherryPick | OperationKind::Revert => operation.pending_commit,
            })
            && self.conflict_count() == 0
            && self.staged_count == 0
    }

    /// Whether the commit box commits through `--continue` rather than
    /// `git commit`. A rebase step is committed by the rebase, which keeps
    /// the replayed commit's author, and then goes on to the next step; so
    /// the box offers that, and there is one control for the step.
    pub fn commits_by_continuing(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| operation.kind == OperationKind::Rebase)
    }

    /// Whether a tracked file has changes that are not staged. Git will not
    /// continue a rebase over them, and skipping a step resets them away.
    pub fn has_unstaged_changes(&self) -> bool {
        self.group(ChangeArea::Unstaged)
            .is_some_and(|group| !group.rows.is_empty())
    }

    /// How many paths are still conflicted.
    pub fn conflict_count(&self) -> usize {
        self.group(ChangeArea::Conflict)
            .map_or(0, |group| group.rows.len())
    }

    /// Push needs a non-detached branch that is actually ahead of an upstream.
    /// A branch with no upstream is published instead; see
    /// [`Self::can_publish`].
    pub fn can_push(&self) -> bool {
        self.branch.is_some()
            && !self.detached
            && !self.busy()
            && self.upstream.is_some()
            && !self.up_to_date
    }

    /// Publishing needs a branch Git could name, a remote to publish to, no
    /// upstream from either source, and no mutation in flight.
    ///
    /// Both sources are consulted because they fail apart. [`Self::upstream`]
    /// is built from the ref listing and is `None` both when the branch has no
    /// upstream and when this panel could not name the one it has, while
    /// `tracking` is what `git status` reported and knows the difference.
    pub fn can_publish(&self) -> bool {
        self.branch.is_some()
            && !self.detached
            && !self.busy()
            && self.upstream.is_none()
            && !self.upstream_reported()
            && !self.remotes.is_empty()
    }

    /// Why a branch that has commits cannot be pushed from here, which the
    /// disabled push control says in its tooltip, when the
    /// reason is not already plain: a detached `HEAD` says so beside the
    /// worktree, and an unborn branch has nothing to send. A branch whose
    /// name Git reported in bytes this cannot represent has both and still
    /// cannot be named back to Git; a `HEAD` that could not be read is
    /// neither; an upstream `git status` reported but this could not name
    /// cannot be pushed to without re-pointing the branch.
    pub fn unpushable_reason(&self) -> Option<&'static str> {
        // With no remote and no upstream there is nowhere a push could go,
        // so there is nothing to explain either.
        let nowhere = self.remotes.is_empty() && !self.upstream_reported();
        if self.folder || self.detached || self.unborn || nowhere {
            None
        } else if self.branch.is_none() {
            Some(if self.head_oid.is_some() {
                "This branch’s name has characters that can’t be passed back to Git."
            } else {
                "Couldn’t tell which branch is checked out."
            })
        } else if self.upstream.is_none() && self.upstream_reported() {
            Some("This branch’s upstream couldn’t be read.")
        } else {
            None
        }
    }

    /// Whether `git status` reported an upstream for the checked-out branch,
    /// whether or not it could be compared against or named.
    pub fn upstream_reported(&self) -> bool {
        match &self.tracking {
            TrackingState::NoUpstream => false,
            TrackingState::Compared { .. } => true,
            TrackingState::Unknown { upstream } => upstream.is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceControlChrome {
    subheading: Box<str>,
    /// The worktree's or folder's full path, which a folder's header shows
    /// as its tooltip.
    path_label: Box<str>,
    files_filter_id: Id,
    retry_id: Id,
    files_query_id: Id,
    commit_input_id: Id,
    commit_description_id: Id,
    commit_id: Id,
    push_id: Id,
    /// One entry per configured remote, parallel to
    /// [`SourceControlModel::remotes`], so the publish picker builds no
    /// identity while rendering.
    publish_remote_ids: Vec<Id>,
    publish_remote_names: Vec<Box<str>>,
    publish_id: Id,
    publish_cancel_id: Id,
    publish_branch_id: Id,
    more_history_id: Id,
    section_ids: [Id; 4],
    changes_tab_ids: [Id; 3],
    panel_tab_ids: [Id; 3],
    list_mode_id: Id,
}

impl SourceControlChrome {
    /// `subheading` is what the header calls the worktree: for a branch, the
    /// lossy decoding of what `git status` reported, because a name this panel
    /// cannot hand back to Git is still the name on screen.
    fn new(key: &ActiveWorktreeKey, subheading: Box<str>, remotes: &[String]) -> Self {
        let worktree_id = key.worktree_id;
        Self {
            subheading,
            path_label: key.canonical_path.display().to_string().into_boxed_str(),
            files_filter_id: entity_id("panel.files.filter", worktree_id),
            retry_id: entity_id("panel.retry", worktree_id),
            files_query_id: entity_id("panel.files.query", worktree_id),
            commit_input_id: entity_id("panel.commit.message", worktree_id),
            commit_description_id: entity_id("panel.commit.description", worktree_id),
            commit_id: entity_id("panel.commit", worktree_id),
            push_id: entity_id("panel.push", worktree_id),
            publish_remote_ids: remotes
                .iter()
                .map(|remote| stable_id(format!("panel.publish.remote.{worktree_id}.{remote}")))
                .collect(),
            publish_remote_names: remotes
                .iter()
                .map(|remote| format!("Publish to {remote}").into_boxed_str())
                .collect(),
            publish_id: entity_id("panel.publish", worktree_id),
            publish_cancel_id: entity_id("panel.publish.cancel", worktree_id),
            publish_branch_id: entity_id("panel.publish.branch", worktree_id),
            more_history_id: entity_id("panel.history.more", worktree_id),
            section_ids: PanelSection::ALL
                .map(|section| entity_id("panel.section", format!("{worktree_id}.{section:?}"))),
            changes_tab_ids: ChangesTab::ALL
                .map(|tab| entity_id("panel.tab", format!("{worktree_id}.{tab:?}"))),
            panel_tab_ids: WorktreePanel::ALL
                .map(|panel| entity_id("panel.view", format!("{worktree_id}.{panel:?}"))),
            list_mode_id: entity_id("panel.list-mode", worktree_id),
        }
    }

    fn section_id(&self, section: PanelSection) -> &Id {
        &self.section_ids[section as usize]
    }

    fn changes_tab_id(&self, tab: ChangesTab) -> &Id {
        &self.changes_tab_ids[tab as usize]
    }

    fn panel_tab_id(&self, panel: WorktreePanel) -> &Id {
        &self.panel_tab_ids[panel as usize]
    }
}

/// The branch `HEAD` is on, as Git itself named it.
///
/// Read from the ref listing rather than from the status label: `git status`
/// reports a branch name as bytes and the label is a lossy decoding of them,
/// while `for-each-ref` leaves out a ref whose name cannot be handed back to
/// Git at all. A branch this returns `None` for is one no push, publish, or
/// other branch mutation can name - as is an unborn branch, which has no ref
/// yet.
fn head_branch(snapshot: &RepositorySnapshot) -> Option<ValidatedBranchName> {
    let name = snapshot
        .local_refs
        .iter()
        .find(|record| record.head)?
        .name
        .as_str()
        .strip_prefix("refs/heads/")?;
    ValidatedBranchName::parse(name).ok()
}

/// The push target for a branch that already has an upstream.
fn upstream_push_target(snapshot: &RepositorySnapshot) -> Option<PushTarget> {
    let upstream = snapshot
        .local_refs
        .iter()
        .find(|record| record.head)?
        .upstream
        .clone()?;
    let remote = remote_of_ref(&snapshot.remotes, &upstream)?;
    Some(PushTarget::Upstream {
        remote,
        remote_ref: upstream,
    })
}

/// The remote naming `refs/remotes/<remote>/<branch>`, taken from the
/// configured remote names.
///
/// A remote name may itself contain a slash, so the split has to come from the
/// configured names and the longest match wins; splitting on the first slash
/// would mis-attribute `refs/remotes/team/fork/main`.
fn remote_of_ref(remotes: &[RemoteRecord], reference: &ValidatedRefName) -> Option<String> {
    let rest = reference.as_str().strip_prefix("refs/remotes/")?;
    remotes
        .iter()
        .filter(|remote| {
            rest.strip_prefix(&remote.name)
                .is_some_and(|branch| branch.starts_with('/'))
        })
        .max_by_key(|remote| remote.name.len())
        .map(|remote| remote.name.clone())
}

fn change_kind_label(kind: ChangeKind) -> String {
    match kind {
        ChangeKind::Added => "A".to_owned(),
        ChangeKind::Modified => "M".to_owned(),
        ChangeKind::Deleted => "D".to_owned(),
        ChangeKind::Renamed => "R".to_owned(),
        ChangeKind::Copied => "C".to_owned(),
        ChangeKind::TypeChanged => "T".to_owned(),
        ChangeKind::Untracked => "Untracked file".to_owned(),
        ChangeKind::Ignored => "!".to_owned(),
        ChangeKind::Unmerged => "U".to_owned(),
        ChangeKind::Unknown(_) => "Unknown change".to_owned(),
    }
}

fn conflict_label(conflict: ConflictKind) -> String {
    match conflict {
        ConflictKind::BothDeleted => "both deleted",
        ConflictKind::AddedByUs => "added by us",
        ConflictKind::DeletedByThem => "deleted by them",
        ConflictKind::AddedByThem => "added by them",
        ConflictKind::DeletedByUs => "deleted by us",
        ConflictKind::BothAdded => "both added",
        ConflictKind::BothModified => "both modified",
    }
    .to_owned()
}

/// A widget-identity fragment for a repository path.
///
/// The lossy display alone could collide between two paths that differ only in
/// undecodable bytes, so the byte length disambiguates them.
fn path_key(path: &RepoPath) -> String {
    format!("{}#{}", path.display(), path.as_bytes().len())
}

/// A commit's time in full, on the clock the commit itself recorded, so a
/// commit reads in the timezone it was made in rather than the reader's:
/// `Monday, December 7, 2026 at 23:42 (UTC+01:00)`.
fn format_commit_time(identity: &CommitIdentity) -> String {
    let offset = jiff::tz::Offset::from_seconds(identity.offset_minutes.saturating_mul(60))
        .unwrap_or(jiff::tz::Offset::UTC);
    jiff::Timestamp::from_second(identity.timestamp).map_or_else(
        |_| format!("{} seconds after 1970", identity.timestamp),
        |at| {
            at.to_zoned(jiff::tz::TimeZone::fixed(offset))
                .strftime("%A, %B %-d, %Y at %H:%M (UTC%:z)")
                .to_string()
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SidebarSelection {
    Project(ProjectId),
    Worktree {
        project_id: ProjectId,
        worktree_id: WorktreeId,
    },
    PullRequest {
        project_id: ProjectId,
        number: u64,
    },
}

/// What the source-control panel currently highlights.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PanelSelection {
    path: RepoPath,
    basis: Option<DiffBasis>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileListMode {
    #[default]
    Tree,
    Flat,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ChangeTreeScope {
    Branch,
    Area(ChangeArea),
}

/// A saved presentation value, or its default when this build does not know
/// it: a variant renamed later, or one a newer build saved, must not cost
/// the rest of the window's view.
pub fn known_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged, bound = "T: serde::Deserialize<'de>")]
    enum Saved<T> {
        Known(T),
        Unknown(serde::de::IgnoredAny),
    }
    Ok(
        match <Saved<T> as serde::Deserialize>::deserialize(deserializer)? {
            Saved::Known(value) => value,
            Saved::Unknown(_) => T::default(),
        },
    )
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SidebarView {
    query: String,
    controls_expanded: bool,
    collapsed_projects: BTreeSet<ProjectId>,
    #[serde(default)]
    expanded_worktree_groups: BTreeSet<ProjectId>,
    selection: Option<SidebarSelection>,
    #[serde(default)]
    expanded_directories: BTreeSet<RepoPath>,
    #[serde(default)]
    collapsed_change_directories: Vec<(ChangeTreeScope, Vec<RepoPath>)>,
    #[serde(default)]
    in_progress_collapsed: bool,
    #[serde(default, deserialize_with = "known_or_default")]
    filter: SidebarFilter,
    #[serde(default, deserialize_with = "known_or_default")]
    toggled_sections: BTreeSet<PanelSection>,
    #[serde(default)]
    panel_open: bool,
    #[serde(default)]
    files_query: String,
    #[serde(default)]
    files_filter_open: bool,
    #[serde(default, deserialize_with = "known_or_default")]
    change_list_mode: FileListMode,
    /// Whether the user chose `change_list_mode`. Until they do, changed
    /// files list flat; see [`SidebarState::change_list_mode`]. `None` in a
    /// view saved before the choice was recorded.
    #[serde(default)]
    change_list_mode_chosen: Option<bool>,
    #[serde(default, deserialize_with = "known_or_default")]
    changes_tab: ChangesTab,
    /// Whether the user chose `changes_tab` for the worktree it was saved
    /// on. A tab picked from a read is not saved, so the next start picks
    /// again from what the worktree holds then; see
    /// [`SidebarState::settle_changes_tab`].
    #[serde(default)]
    changes_tab_chosen: bool,
}

impl SidebarView {
    /// This view without the panel state that belonged to the worktree it
    /// was saved on, as binding another worktree would clear it.
    pub fn without_worktree_panel(self) -> Self {
        Self {
            files_query: String::new(),
            files_filter_open: false,
            expanded_directories: BTreeSet::new(),
            collapsed_change_directories: Vec::new(),
            toggled_sections: BTreeSet::new(),
            changes_tab: ChangesTab::default(),
            changes_tab_chosen: false,
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneActivity {
    owner: Option<(ProjectId, WorktreeId)>,
    activity: crate::agent::Activity,
    /// A provider usage limit stops the pane's agent. It outlives activity
    /// reports, which say nothing of it, until the conversation says the
    /// limit no longer holds or the pane stops reporting.
    limited: bool,
}

/// Persistent interaction state owned by the application.
///
/// Everything here is local to the surface: what is typed, what is open, and
/// what is selected. Nothing that a Git or GitHub call produced lives here -
/// those are immutable snapshots on [`SidebarModel`].
#[derive(Debug, Default)]
struct CommitComposer(cosmic::iced::widget::text_editor::Content<cosmic::Renderer>);

impl Clone for CommitComposer {
    fn clone(&self) -> Self {
        Self(cosmic::iced::widget::text_editor::Content::with_text(
            &self.0.text(),
        ))
    }
}
impl PartialEq for CommitComposer {
    fn eq(&self, other: &Self) -> bool {
        self.0.text() == other.0.text()
    }
}
impl Eq for CommitComposer {}

/// The complete composer travels with its canonical worktree, including
/// cursor and editor history. Revisions distinguish later edits from a commit
/// that was submitted before navigation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CommitDraft {
    message: String,
    subject: String,
    subject_composer: CommitComposer,
    composer: CommitComposer,
    amend: bool,
    revision: u64,
    /// The message Git prepared for the operation in progress, once this
    /// draft adopted it, with the revision it was adopted at. A draft still
    /// at that revision is Git's text rather than the user's.
    adopted: Option<(String, u64)>,
}

/// The exact ordered roots the projection owns, borrowed on a cache hit.
fn attention_roots(project: &SidebarProject) -> impl Iterator<Item = (WorktreeId, &Path)> {
    project
        .worktrees
        .iter()
        .map(|row| (row.id, row.path.as_path()))
        .chain(
            (project.kind == ProjectKind::Folder)
                .then_some((folder_root(project), project.repository.as_path())),
        )
}

/// The pane rows the Attention list keeps after their read.
fn retained_cards(retained: &BTreeMap<SelectionRow, Listing>) -> impl Iterator<Item = CardId> + '_ {
    retained.keys().filter_map(|row| match row {
        SelectionRow::Card(card) => Some(*card),
        _ => None,
    })
}

/// A pane with a row of its own: the first open chat or terminal card of one
/// conversation that no channel holds. The Attention list names those with
/// something to show; hidden checkouts give way to every one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectedCard {
    card: CardId,
    project: ProjectId,
    worktree: Option<WorktreeId>,
    terminal: bool,
    summary: AttentionSummary,
}

/// The display-only maps produced by [`AttentionProjection`] and read while
/// drawing the navigation list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ProjectedAttention {
    projects: BTreeMap<ProjectId, AttentionSummary>,
    worktrees: BTreeMap<(ProjectId, WorktreeId), AttentionSummary>,
    /// Each channel's part of its project's attention: the conversations in
    /// it that [`Self::projects`] counts for that project, with what each
    /// counts. A conversation whose cards are also open in another project
    /// counts for neither, yet still shows on the channel's row; one open in
    /// two of the project's channels shows on both, yet counts once.
    channels: BTreeMap<ChannelId, Vec<(attention_inputs::Conversation, AttentionSummary)>>,
}

#[derive(Debug, Clone)]
struct AttentionProjection {
    dirty: bool,
    owners: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    /// Panes with a row of their own, in workspace order.
    cards: Vec<ProjectedCard>,
    /// The row each card's attention shows on, for every card of a
    /// conversation in [`Self::cards`]: aliases of one conversation share
    /// their first card's row.
    card_rows: BTreeMap<CardId, CardId>,
    /// The workspace last found to hold [`Self::inputs`]: while it is the
    /// current one, nothing need be compared.
    source: std::sync::Weak<crate::model::WorkspaceState>,
    /// What the fold read of the workspace. Any other edit keeps the fold.
    inputs: attention_inputs::Inputs,
    /// The pane rows kept after their read when the fold ran. A kept pane
    /// with nothing to show is still placed where it was listed.
    retained_cards: Vec<CardId>,
    inventory: Vec<(ProjectId, Vec<(WorktreeId, PathBuf)>)>,
    folders: BTreeSet<ProjectId>,
}
impl PartialEq for AttentionProjection {
    fn eq(&self, other: &Self) -> bool {
        self.dirty == other.dirty
            && self.owners == other.owners
            && self.cards == other.cards
            && self.card_rows == other.card_rows
            && self.inventory == other.inventory
            && self.folders == other.folders
    }
}
impl Eq for AttentionProjection {}

impl AttentionProjection {
    fn reuse_workspace_inputs(&mut self, durable: &Arc<crate::model::WorkspaceState>) -> bool {
        if self.source.as_ptr() == Arc::as_ptr(durable) {
            return true;
        }
        if !self.inputs.describes(durable) {
            return false;
        }
        self.source = Arc::downgrade(durable);
        true
    }

    /// Whether the fold ran over exactly these projects' roots, in order,
    /// with the same projects being folders.
    fn lists(&self, projects: &[SidebarProject]) -> bool {
        self.inventory.len() == projects.len()
            && self
                .inventory
                .iter()
                .zip(projects)
                .all(|((id, roots), project)| {
                    *id == project.id
                        && self.folders.contains(id) == (project.kind == ProjectKind::Folder)
                        && roots
                            .iter()
                            .map(|(id, path)| (*id, path.as_path()))
                            .eq(attention_roots(project))
                })
    }
}

/// Display-only state read by the retained project navigation list.
///
/// Stored inside [`SidebarState::nav`] behind [`SharedRevisioned`] so the
/// retained navigation subtree snapshots it in O(1) without touching
/// source-control panel state or incremental projection bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct NavigationListState {
    rows: selection::Selection,
    query: String,
    filter: SidebarFilter,
    controls_expanded: bool,
    collapsed_projects: BTreeSet<ProjectId>,
    sidebar_worktrees: crate::settings::SidebarWorktrees,
    worktree_display_overrides: BTreeMap<ProjectId, crate::settings::SidebarWorktrees>,
    /// Whether the sidebar's checkouts are withheld, as they are while their
    /// experiment is off: every project lists its panes, whatever mode the
    /// settings hold, and nothing offers to show checkouts.
    checkouts_withheld: bool,
    expanded_worktree_groups: BTreeSet<ProjectId>,
    /// Whether the Attention list's "In progress" section is folded. It
    /// starts open.
    in_progress_collapsed: bool,
    /// Whether the window shows its workspace of slots, so a row can be
    /// opened in a new one.
    workspace_slots: bool,
    selection: Option<SidebarSelection>,
    /// The worktree focus names, which the list draws as current. It is the
    /// panel's worktree unless [`SidebarState::pin_panel_worktree`] binds the
    /// panel to another one.
    followed_worktree: Option<ActiveWorktreeKey>,
    channel_selected: bool,
    worktree_sort: crate::settings::WorktreeSort,
    hide_worktree_changes_icons: bool,
    worktree_attention: BTreeMap<(ProjectId, WorktreeId), AttentionSummary>,
    raw_project_attention: BTreeMap<ProjectId, AttentionSummary>,
    /// Clean display maps from the latest [`AttentionProjection`]; `None`
    /// while no clean projection is available.
    projected_attention: Option<ProjectedAttention>,
    /// Rows read, or whose waiting agent carried on, while the Attention
    /// filter listed them, with how each was dealt with. They stay listed,
    /// dimmed, until the user hides them or changes the filter, so dealing
    /// with a row does not pull it, and often its whole project, out from
    /// under the pointer. Never holds [`Listing::Live`].
    retained_attention: BTreeMap<SelectionRow, Listing>,
    /// What the list showed when the pointer came over it, kept while the
    /// pointer stays; see [`ListHold`].
    list_hold: crate::interaction::hover_hold::Hold<ListHold>,
    /// What each row outside the channels says its idle chats will run by
    /// themselves, as the application words it from
    /// [`SidebarState::scheduled_rows`]. A row reads it with one lookup.
    row_schedules: BTreeMap<ScheduledRow, Arc<str>>,
    /// Worktrees holding at least one open pane. Derived by the application
    /// after its updates, never while drawing, so each row's read is one
    /// lookup however many cards are open.
    worktrees_with_panes: BTreeSet<(ProjectId, WorktreeId)>,
}

impl NavigationListState {
    /// How checkouts show by default: Hidden while they are withheld.
    fn default_worktree_display(&self) -> crate::settings::SidebarWorktrees {
        if self.checkouts_withheld {
            crate::settings::SidebarWorktrees::Hidden
        } else {
            self.sidebar_worktrees
        }
    }

    /// The default display and `project`'s own mode, for the project menu
    /// to offer the checkout choices from; none while checkouts are
    /// withheld.
    fn checkout_choices(
        &self,
        project: ProjectId,
    ) -> Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )> {
        (!self.checkouts_withheld).then(|| {
            (
                self.sidebar_worktrees,
                self.worktree_display_overrides.get(&project).copied(),
            )
        })
    }

    /// How `project` shows its checkouts. Hiding them by default hides them
    /// in every project: the default is what the header's checkouts toggle
    /// flips, and a project's own mode applies again once they show.
    fn worktree_display(&self, project: ProjectId) -> crate::settings::SidebarWorktrees {
        let default = self.default_worktree_display();
        if !default.shows_checkouts() {
            return default;
        }
        self.worktree_display_overrides
            .get(&project)
            .copied()
            .unwrap_or(self.sidebar_worktrees)
    }

    /// Whether the list draws a row for `card`, a pane of `project`: every
    /// pane while the project's checkouts are hidden, and in the Attention
    /// list one needing the user, kept there, or working under In progress.
    fn draws_pane(&self, project: &SidebarProject, card: &SidebarCard) -> bool {
        self.lists_panes(project)
            || (self.filter == SidebarFilter::Attention
                && (self.lists_card(card)
                    || card.attention.only_working()
                    || self.held_in_progress(SelectionRow::Card(card.id))))
    }

    /// Whether the list gives `project`'s open panes rows of their own in
    /// place of its checkouts: the unfiltered list, with its checkouts hidden.
    /// The Attention list names its panes in any case. A folder has no
    /// checkouts to hide: its header is its root.
    fn lists_panes(&self, project: &SidebarProject) -> bool {
        self.filter == SidebarFilter::All
            && project.kind == ProjectKind::Git
            && !self.worktree_display(project.id).shows_checkouts()
    }

    /// Whether `project`'s checkout rows are drawn.
    fn shows_checkouts(&self, project: ProjectId) -> bool {
        self.worktree_display(project).shows_checkouts()
    }

    /// Whether any project's pane rows may be drawn, and so which of them
    /// is current matters to the list.
    fn draws_pane_rows(&self) -> bool {
        match self.filter {
            SidebarFilter::Attention => true,
            SidebarFilter::All => {
                !self.default_worktree_display().shows_checkouts()
                    || self
                        .worktree_display_overrides
                        .values()
                        .any(|mode| !mode.shows_checkouts())
            }
        }
    }

    fn selected_worktree(&self, project: &SidebarProject) -> Option<WorktreeId> {
        if self.channel_selected {
            return None;
        }
        match self.drawn_selection() {
            Some(SidebarSelection::Worktree {
                project_id,
                worktree_id,
            }) if project_id == project.id => Some(worktree_id),
            _ => None,
        }
    }

    fn worktree_group_expanded(&self, project: &SidebarProject) -> bool {
        self.expanded_worktree_groups.contains(&project.id) || !self.query.trim().is_empty()
    }

    /// Whether `worktree`'s row is drawn. Hidden checkouts stay hidden even
    /// when selected: the row of the pane in focus, or else the project's,
    /// says where the user is.
    fn shows_worktree(&self, project: &SidebarProject, worktree: &SidebarWorktree) -> bool {
        match self.worktree_display(project.id) {
            crate::settings::SidebarWorktrees::Hidden => self.shows_checkouts(project.id),
            crate::settings::SidebarWorktrees::Expanded => true,
            crate::settings::SidebarWorktrees::Grouped => {
                project.is_primary_worktree(&worktree.path)
                    || self.selected_worktree(project) == Some(worktree.id)
                    || self.worktree_group_expanded(project)
            }
        }
    }

    /// Whether the list draws `worktree`'s row, scrolled into view or not:
    /// its project is expanded and the project's checkout display shows it.
    fn draws_worktree_row(&self, project: &SidebarProject, worktree: &SidebarWorktree) -> bool {
        self.project_expanded(project.id) && self.shows_worktree(project, worktree)
    }

    /// The checkout row marked as the one in use, if any.
    fn selected_checkout(&self) -> Option<(ProjectId, WorktreeId)> {
        match self.drawn_selection() {
            Some(SidebarSelection::Worktree {
                project_id,
                worktree_id,
            }) => Some((project_id, worktree_id)),
            _ => None,
        }
    }

    fn grouped_attention(&self, project: &SidebarProject) -> AttentionSummary {
        let mut summary = AttentionSummary::default();
        for worktree in &project.worktrees {
            if !project.is_primary_worktree(&worktree.path) {
                summary.add(self.worktree_attention(project.id, worktree.id));
            }
        }
        summary
    }

    /// Whether a search query narrows the list. Attention is not counted;
    /// its toggle stays in the header whether or not the search shows.
    fn has_search_query(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Whether the pointer holds the list still.
    fn list_held(&self) -> bool {
        self.list_hold.is_held()
    }

    /// Whether the held list kept `row` in its In progress section.
    fn held_in_progress(&self, row: SelectionRow) -> bool {
        self.list_hold
            .get()
            .is_some_and(|hold| hold.in_progress.contains(&row))
    }

    /// How the Attention filter keeps `row` listed because it was dealt with
    /// there, whether or not it also needs attention again since.
    fn kept_in_attention(&self, row: SelectionRow) -> Option<Listing> {
        if self.filter != SidebarFilter::Attention {
            return None;
        }
        self.retained_attention.get(&row).copied()
    }

    fn retained_in_attention(&self, row: SelectionRow) -> bool {
        self.kept_in_attention(row).is_some()
    }

    /// Everything a worktree row draws about the agents and panes in it.
    fn worktree_row_state(&self, project: ProjectId, worktree: WorktreeId) -> WorktreeRowState {
        WorktreeRowState {
            attention: self.worktree_attention(project, worktree),
            unread: self.has_agent_update(project, worktree),
            activity: self.worktree_row_activity(project, worktree),
            has_panes: self.worktree_has_panes(project, worktree),
            scheduled: self
                .row_schedules
                .get(&ScheduledRow::Worktree(project, worktree))
                .cloned(),
        }
    }

    /// Rows and collapsed project headers describe the same outstanding wait.
    fn worktree_row_activity(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<crate::agent::ActivityState> {
        self.agent_activity(project, worktree)
    }

    /// How the Attention filter lists a channel row.
    fn channel_listing(&self, channel: &SidebarChannel) -> Listing {
        match self.kept_in_attention(SelectionRow::Channel(channel.id)) {
            Some(kept) if !channel.needs_attention() => kept,
            _ => Listing::Live,
        }
    }

    /// How the Attention filter lists a pane row.
    fn card_listing(&self, card: &SidebarCard) -> Listing {
        match self.kept_in_attention(SelectionRow::Card(card.id)) {
            Some(kept) if !card.attention.needs_attention() => kept,
            _ => Listing::Live,
        }
    }

    /// The news a row draws. The Attention list's main section lists a row
    /// for what needs the user, and its indicator says which; the work
    /// spinner there would claim the row is listed for its work, which In
    /// progress is for. A row kept there after the user dealt with it has no
    /// news to show, so its work still shows: it never moves to In progress.
    /// Rows elsewhere draw everything.
    fn shown_attention(&self, attention: AttentionSummary) -> AttentionSummary {
        if self.filter == SidebarFilter::Attention && attention.needs_attention() {
            attention.without_work()
        } else {
            attention
        }
    }

    /// Whether the Attention list's main section lists `card`: it needs the
    /// user, or was dealt with there and is kept until hidden.
    fn lists_card(&self, card: &SidebarCard) -> bool {
        let row = SelectionRow::Card(card.id);
        self.held_in_list(
            row,
            card.attention.needs_attention() || self.retained_in_attention(row),
            card.attention.waits_on_user(),
        )
    }

    /// Whether the Attention list's main section lists `channel`.
    fn lists_channel(&self, channel: &SidebarChannel) -> bool {
        let row = SelectionRow::Channel(channel.id);
        self.held_in_list(
            row,
            channel.needs_attention() || self.retained_in_attention(row),
            channel.attention.waits_on_user(),
        )
    }

    /// Whether the Attention list's main section lists `row`, which `live`
    /// says it would now. While the pointer holds the list, a row it listed
    /// stays, and one held in In progress keeps its slot there, whatever its
    /// agent has done since. A row whose agent `asks` the user for something
    /// joins at once: a new approval or question must not wait for the
    /// pointer. Other news, such as an unread reply, waits for the pointer to
    /// leave, since the list is ordered by place rather than arrival and it
    /// would otherwise land above the row under the pointer and push it down
    /// (#4770); the header's attention control counts it meanwhile.
    fn held_in_list(&self, row: SelectionRow, live: bool, asks: bool) -> bool {
        match self.list_hold.get() {
            // A folded In progress section shows no slot to keep.
            Some(hold) => {
                hold.listed.contains(&row)
                    || (live
                        && asks
                        && (self.in_progress_collapsed || !hold.in_progress.contains(&row)))
            }
            None => live,
        }
    }

    fn has_agent_update(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.worktree_attention(project, worktree).unread != 0
    }

    fn worktree_has_panes(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.worktrees_with_panes.contains(&(project, worktree))
    }

    fn agent_activity(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<crate::agent::ActivityState> {
        self.worktree_attention(project, worktree).activity()
    }

    fn row_schedule(&self, row: ScheduledRow) -> Option<&str> {
        self.row_schedules.get(&row).map(AsRef::as_ref)
    }

    /// Whether `row` can be opened in a new slot now: a channel or pane,
    /// each of which names the pane the slot would show, while the
    /// workspace shows.
    fn opens_in_new_slot(&self, row: SelectionRow) -> bool {
        self.workspace_slots && matches!(row, SelectionRow::Channel(_) | SelectionRow::Card(_))
    }

    fn worktree_attention_map(&self) -> &BTreeMap<(ProjectId, WorktreeId), AttentionSummary> {
        self.projected_attention
            .as_ref()
            .map(|projection| &projection.worktrees)
            .unwrap_or(&self.worktree_attention)
    }

    fn worktree_attention(&self, project: ProjectId, worktree: WorktreeId) -> AttentionSummary {
        self.worktree_attention_map()
            .get(&(project, worktree))
            .copied()
            .unwrap_or_default()
    }

    fn project_attention_map(&self) -> &BTreeMap<ProjectId, AttentionSummary> {
        self.projected_attention
            .as_ref()
            .map(|projection| &projection.projects)
            .unwrap_or(&self.raw_project_attention)
    }

    fn project_attention(&self, project: ProjectId) -> AttentionSummary {
        self.project_attention_map()
            .get(&project)
            .copied()
            .unwrap_or_default()
    }

    /// How much of their project's attention the rows of `channels` speak
    /// for: what [`Self::project_attention`] counts of the conversations in
    /// them, each once however many of them show it. Before attention has
    /// been folded, all of the channels' own.
    fn channels_share_of_project<'a>(
        &self,
        channels: impl Iterator<Item = &'a SidebarChannel>,
    ) -> AttentionSummary {
        let mut share = AttentionSummary::default();
        match self.projected_attention.as_ref() {
            Some(projection) => {
                let mut counted = BTreeSet::new();
                for (conversation, summary) in channels
                    .filter_map(|channel| projection.channels.get(&channel.id))
                    .flatten()
                {
                    if counted.insert(*conversation) {
                        share.add(*summary);
                    }
                }
            }
            None => channels.for_each(|channel| share.add(channel.attention)),
        }
        share
    }

    /// The row the list draws as current: the worktree focus names,
    /// otherwise the user's selection.
    fn drawn_selection(&self) -> Option<SidebarSelection> {
        self.followed_worktree
            .as_ref()
            .map(|key| SidebarSelection::Worktree {
                project_id: key.project_id,
                worktree_id: key.worktree_id,
            })
            .or(self.selection)
    }

    fn project_expanded(&self, project: ProjectId) -> bool {
        !self.collapsed_projects.contains(&project)
    }

    /// Keeps the rows a card's attention showed in: its own pane row and the
    /// channels holding it, of those the list draws now. A read outranks a
    /// handled wait: the user has seen the row.
    fn retain_attention_rows(
        &mut self,
        card_row: Option<CardId>,
        placement: &AttentionPlacement<'_>,
        listing: Listing,
    ) {
        if self.filter != SidebarFilter::Attention {
            return;
        }
        let rows = card_row
            .map(SelectionRow::Card)
            .into_iter()
            .chain(
                placement
                    .channels
                    .iter()
                    .copied()
                    .map(SelectionRow::Channel),
            )
            .filter(|row| placement.listed.contains(row));
        for row in rows {
            self.retained_attention
                .entry(row)
                .and_modify(|kept| {
                    if listing == Listing::Read {
                        *kept = listing;
                    }
                })
                .or_insert(listing);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarState {
    nav: SharedRevisioned<NavigationListState>,
    /// Card-level attention inputs folded into `nav.worktree_attention`,
    /// `nav.raw_project_attention`, and `nav.projected_attention`. Kept outside
    /// `nav` because [`build_project_list`] never reads them directly, so
    /// no-op or unprojected card updates avoid copy-on-write clones of `nav`.
    agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    /// What each card's unread updates say about how its runs ended, where
    /// they say more than that there is news.
    update_concerns: BTreeMap<CardId, UpdateConcern>,
    /// Cards whose agent asked for scheduled work the user has not decided.
    approval_requests: BTreeSet<CardId>,
    agent_activity: BTreeMap<CardId, PaneActivity>,
    /// How many automations the system paused until the user acts on them,
    /// such as when their project closed or a precheck stopped them.
    /// Automations counts them, since no channel row can, and its list says
    /// which: each reads Paused.
    automation_attention: usize,
    /// A press asked to fold In progress, and the fold waits on a probe of
    /// where keyboard focus is; see [`Self::toggle_in_progress`].
    in_progress_fold_pending: bool,
    /// The pane workspace focus names, as the application last reported it.
    focused_card: Option<CardId>,
    /// The pane row the Attention list draws as current: the row of the
    /// focused pane's conversation, when the last projection gave it one.
    followed_card: Option<CardId>,
    active_worktree: Option<ActiveWorktreeKey>,
    /// A worktree the panel shows in place of the one focus names, such as
    /// the one chosen in the context inspector.
    panel_pin: Option<PathBuf>,
    /// Sections toggled away from their default. Storing the toggles rather
    /// than the open set keeps `default()` meaningful: `Changes` starts open
    /// and the rest start closed.
    toggled_sections: BTreeSet<PanelSection>,
    /// Compact mode only: whether the source-control popover is showing.
    panel_open: bool,
    files_query: String,
    files_filter_open: bool,
    /// The tree/flat arrangement the user chose for changed files; read
    /// through [`Self::change_list_mode`], which is flat until they choose.
    change_list_mode: FileListMode,
    change_list_mode_chosen: bool,
    /// Which view of the Git panel is showing. Local to the surface, like
    /// every other draft here, so a worktree switch resets it.
    changes_tab: ChangesTab,
    /// Whether `changes_tab` is settled for the bound worktree: chosen by
    /// the user, or picked once from its first read. Until then the first
    /// read picks it; see [`Self::settle_changes_tab`].
    changes_tab_settled: bool,
    /// Whether the user chose `changes_tab`, which is the only pick a saved
    /// view keeps.
    changes_tab_chosen: bool,
    attention_projection: Option<AttentionProjection>,
    #[cfg(any(test, feature = "test-support"))]
    attention_projection_rebuilds: usize,
    /// What each pane's provider will run by itself, as its outline; see
    /// [`Self::set_card_schedule`]. Never holds an empty schedule.
    card_schedules: BTreeMap<CardId, crate::chat::Schedule>,
    /// Counts changes to [`Self::card_schedules`], so a caller can tell
    /// whether any changed without comparing them.
    schedules_revision: u64,
    /// The checkout row the workspace files each open pane outside every
    /// channel under: its recorded scope, or else the checkout holding its
    /// launch directory. Derived by the application after its updates, it
    /// places a pane with nothing to show and no recorded scope, such as a
    /// plain terminal, while checkouts are hidden.
    pane_checkouts: BTreeMap<CardId, (ProjectId, WorktreeId)>,
    commit_draft: CommitDraft,
    /// Immutable empty draft returned for secondary worktrees without a parked draft.
    empty_commit_draft: CommitDraft,
    parked_commit_drafts: BTreeMap<PathBuf, CommitDraft>,
    commit_generation: u64,
    /// Worktrees currently displayed in secondary open inspectors so git
    /// confirmations (conflict markers, abort) are accepted for them too.
    secondary_worktrees: HashSet<ActiveWorktreeKey>,
    /// File-tree folders the user opened. Everything else renders collapsed,
    /// so a fresh worktree shows its top level and loading a whole project
    /// tree stays cheap.
    expanded_directories: BTreeSet<RepoPath>,
    /// Change review starts open; only folders the user folded are stored.
    collapsed_change_directories: BTreeMap<ChangeTreeScope, BTreeSet<RepoPath>>,
    change_pages: BTreeMap<ChangeTreeScope, usize>,
    files_page: usize,
    publish: Option<PublishDraft>,
    discard: Option<DiscardConfirmation>,
    git_confirmation: Option<GitConfirmation>,
    panel_selection: Option<PanelSelection>,
}

impl SidebarState {
    /// Clears the count of attention rebuilds, so two states compare by
    /// what they hold rather than by how often they were rebuilt.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_attention_rebuilds(&mut self) {
        self.attention_projection_rebuilds = 0;
    }

    /// The pane the Attention list draws as current.
    #[cfg(any(test, feature = "test-support"))]
    pub fn focused_card(&self) -> Option<CardId> {
        self.focused_card
    }

    pub fn reveal_worktree(
        &mut self,
        project: &SidebarProject,
        worktree: WorktreeId,
        navigation: bool,
    ) {
        let selection = Some(SidebarSelection::Worktree {
            project_id: project.id,
            worktree_id: worktree,
        });
        if navigation || self.nav.channel_selected || self.nav.selection != selection {
            let expand_group = project
                .worktrees
                .iter()
                .any(|row| row.id == worktree && !project.is_primary_worktree(&row.path))
                && !self.nav.expanded_worktree_groups.contains(&project.id);
            let uncollapse = self.nav.collapsed_projects.contains(&project.id);
            if uncollapse || expand_group {
                let nav = &mut *self.nav;
                if uncollapse {
                    nav.collapsed_projects.remove(&project.id);
                }
                if expand_group {
                    nav.expanded_worktree_groups.insert(project.id);
                }
            }
        }
    }

    pub fn set_channel_selected(&mut self, selected: bool) {
        if self.nav.channel_selected != selected {
            self.nav.channel_selected = selected;
        }
    }
    pub fn set_sidebar_worktrees(&mut self, mode: crate::settings::SidebarWorktrees) {
        if self.nav.sidebar_worktrees != mode {
            self.nav.sidebar_worktrees = mode;
        }
    }

    /// Withholds the sidebar's checkouts, or offers them again. The modes
    /// the settings hold are kept, and apply again once they are offered.
    pub fn withhold_checkouts(&mut self, withheld: bool) {
        if self.nav.checkouts_withheld != withheld {
            self.nav.checkouts_withheld = withheld;
        }
    }

    /// The default display and `project`'s own mode, for the project menu
    /// to offer the checkout choices from; none while checkouts are
    /// withheld.
    #[cfg(test)]
    fn checkout_choices(
        &self,
        project: ProjectId,
    ) -> Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )> {
        self.nav.checkout_choices(project)
    }

    pub fn set_worktree_overrides(
        &mut self,
        overrides: BTreeMap<ProjectId, crate::settings::SidebarWorktrees>,
    ) {
        if self.nav.worktree_display_overrides != overrides {
            self.nav.worktree_display_overrides = overrides;
        }
    }

    /// How `project` shows its checkouts. Hiding them by default hides them
    /// in every project: the default is what the header's checkouts toggle
    /// flips, and a project's own mode applies again once they show.
    pub fn worktree_display(&self, project: ProjectId) -> crate::settings::SidebarWorktrees {
        self.nav.worktree_display(project)
    }

    /// Whether the list gives `project`'s open panes rows of their own in
    /// place of its checkouts: the unfiltered list, with its checkouts hidden.
    /// The Attention list names its panes in any case. A folder has no
    /// checkouts to hide: its header is its root.
    pub fn lists_panes(&self, project: &SidebarProject) -> bool {
        self.nav.lists_panes(project)
    }

    /// Whether any project's pane rows may be drawn, and so which of them
    /// is current matters to the list.
    fn draws_pane_rows(&self) -> bool {
        self.nav.draws_pane_rows()
    }

    /// Whether the list draws `worktree`'s row, scrolled into view or not:
    /// its project is expanded and the project's checkout display shows it.
    pub fn draws_worktree_row(&self, project: &SidebarProject, worktree: &SidebarWorktree) -> bool {
        self.nav.draws_worktree_row(project, worktree)
    }

    /// The checkout row marked as the one in use, if any.
    pub fn selected_checkout(&self) -> Option<(ProjectId, WorktreeId)> {
        self.nav.selected_checkout()
    }

    pub fn set_show_worktree_changes_icons(&mut self, show: bool) {
        if self.nav.hide_worktree_changes_icons != !show {
            self.nav.hide_worktree_changes_icons = !show;
        }
    }

    pub fn select_rows(
        &mut self,
        row: SelectionRow,
        intent: SelectionIntent,
        visible: &[SelectionRow],
    ) {
        self.nav.rows.select(row, intent, visible);
    }

    pub fn selected_rows(&self, visible: &[SelectionRow]) -> Vec<SelectionRow> {
        self.nav.rows.ordered(visible)
    }

    pub fn prune_row_selection(&mut self, visible: &[SelectionRow]) {
        if self.nav.rows.has_hidden(visible) {
            self.nav.rows.retain_visible(visible);
        }
    }

    pub fn clear_row_selection(&mut self) {
        if self.nav.rows != selection::Selection::default() {
            self.nav.rows.clear();
        }
    }
    pub fn has_row_selection(&self) -> bool {
        !self.nav.rows.is_empty()
    }
    /// Whether a search query narrows the list. Attention is not counted;
    /// its toggle stays in the header whether or not the search shows.
    pub fn has_search_query(&self) -> bool {
        self.nav.has_search_query()
    }

    /// Choosing a filter starts a fresh list, so rows kept only because they
    /// were dealt with under Attention go.
    fn set_filter(&mut self, filter: SidebarFilter) {
        if self.nav.filter == filter
            && self.nav.retained_attention.is_empty()
            && !self.nav.list_hold.is_held()
        {
            return;
        }
        let nav = &mut *self.nav;
        nav.retained_attention.clear();
        nav.list_hold.release();
        nav.filter = filter;
    }

    /// Answers the list's [`crate::interaction::hover_region`]: the pointer
    /// coming over the list holds which rows it shows, and where, and its
    /// leaving lets the list settle.
    pub fn hover_list(&mut self, model: &SidebarModel, compact: bool, over: bool) {
        if !over {
            if self.nav.list_hold.is_held() {
                self.nav.list_hold.release();
            }
        } else if !self.nav.list_hold.is_held() && !model.projects.is_empty() {
            // A list still loading holds nothing worth keeping; the pointer's
            // next move over the loaded list takes the hold.
            let hold = ListHold::capture(model, self, compact);
            self.nav.list_hold.take(hold);
        }
    }

    /// Grows the hold with the In progress rows that arrived since it was
    /// taken, in the order they arrived, so each keeps its slot as later
    /// ones come and go. The application runs this at the tail of every
    /// update.
    pub fn follow_list(&mut self, model: &SidebarModel, compact: bool) {
        if !self.nav.list_hold.is_held() {
            return;
        }
        let rows: Vec<_> = self
            .held_progress_rows(model, compact)
            .map(InProgressRow::row)
            .collect();
        // What the rail drew since stays drawn as well.
        let rail: Vec<_> = if compact {
            ListHold::rail_rows(&model.projects, &self.nav).collect()
        } else {
            Vec::new()
        };
        if let Some(hold) = self.nav.list_hold.get()
            && rows.iter().all(|row| hold.in_progress.contains(row))
            && rail.iter().all(|row| hold.rail.contains(row))
        {
            return;
        }
        if let Some(hold) = self.nav.list_hold.get_mut() {
            hold.in_progress.extend(rows);
            hold.rail.extend(rail);
        }
    }

    /// Whether the pointer holds the list still.
    pub fn list_held(&self) -> bool {
        self.nav.list_held()
    }

    /// Lets the list settle without the pointer leaving it, as when it is
    /// hidden or replaced: a list no longer drawn hears no pointer leave.
    pub fn release_list_hold(&mut self) {
        if self.nav.list_hold.is_held() {
            self.nav.list_hold.release();
        }
    }

    /// Only the expanded section has visible child positions to hold.
    fn held_progress_rows<'a>(
        &self,
        model: &'a SidebarModel,
        compact: bool,
    ) -> impl Iterator<Item = InProgressRow<'a>> {
        (!self.nav.in_progress_collapsed)
            .then(|| in_progress_rows(&model.projects, &self.nav, compact))
            .into_iter()
            .flatten()
    }

    pub fn saved_view(&self) -> SidebarView {
        SidebarView {
            // A hidden query is not applied, so there is nothing to restore.
            query: if self.nav.controls_expanded {
                self.nav.query.clone()
            } else {
                String::new()
            },
            controls_expanded: self.nav.controls_expanded,
            collapsed_projects: self.nav.collapsed_projects.clone(),
            expanded_worktree_groups: self.nav.expanded_worktree_groups.clone(),
            selection: self.nav.selection,
            expanded_directories: self.expanded_directories.clone(),
            collapsed_change_directories: self
                .collapsed_change_directories
                .iter()
                .map(|(scope, paths)| (*scope, paths.iter().cloned().collect()))
                .collect(),
            in_progress_collapsed: self.nav.in_progress_collapsed,
            filter: self.nav.filter,
            toggled_sections: self.toggled_sections.clone(),
            panel_open: self.panel_open,
            files_query: self.files_query.clone(),
            files_filter_open: self.files_filter_open,
            change_list_mode: self.change_list_mode,
            change_list_mode_chosen: Some(self.change_list_mode_chosen),
            changes_tab: if self.changes_tab_chosen {
                self.changes_tab
            } else {
                ChangesTab::default()
            },
            changes_tab_chosen: self.changes_tab_chosen,
        }
    }

    /// How changed files are arranged: the user's choice, or flat until they
    /// make one. A flat list reads each file as its name with its folder
    /// beside it, which a short list of changes needs more than a tree.
    pub fn change_list_mode(&self) -> FileListMode {
        if self.change_list_mode_chosen {
            self.change_list_mode
        } else {
            FileListMode::Flat
        }
    }

    pub fn restore_view(&mut self, view: SidebarView) {
        {
            let nav = &mut *self.nav;
            // Views saved before hidden queries were dropped may still hold one.
            nav.query = if view.controls_expanded {
                view.query
            } else {
                String::new()
            };
            nav.controls_expanded = view.controls_expanded;
            nav.filter = view.filter;
            nav.collapsed_projects = view.collapsed_projects;
            nav.expanded_worktree_groups = view.expanded_worktree_groups;
            nav.selection = view.selection;
            nav.in_progress_collapsed = view.in_progress_collapsed;
        }
        self.toggled_sections = view.toggled_sections;
        self.panel_open = view.panel_open;
        self.files_query = view.files_query;
        self.files_filter_open = view.files_filter_open;
        self.change_list_mode = view.change_list_mode;
        // A view saved before the choice was recorded wrote tree, the old
        // default, whether or not anyone chose it; flat was always chosen.
        self.change_list_mode_chosen = view
            .change_list_mode_chosen
            .unwrap_or(view.change_list_mode == FileListMode::Flat);
        self.changes_tab = view.changes_tab;
        // A view saved before this was recorded kept any tab but Changes
        // only because someone chose it.
        self.changes_tab_chosen =
            view.changes_tab_chosen || view.changes_tab != ChangesTab::default();
        self.changes_tab_settled = self.changes_tab_chosen;
        self.expanded_directories = view.expanded_directories;
        self.collapsed_change_directories = view
            .collapsed_change_directories
            .into_iter()
            .map(|(scope, paths)| (scope, paths.into_iter().collect()))
            .collect();
        self.in_progress_fold_pending = false;
    }

    /// Folders the user opened, as display paths, for session persistence.
    pub fn expanded_display_paths(&self) -> Vec<String> {
        self.expanded_directories
            .iter()
            .map(|path| path.display().into_owned())
            .collect()
    }

    /// Restores folders opened in a previous session. Unknown or invalid
    /// paths are skipped: the tree still renders, just collapsed.
    pub fn restore_expanded_display_paths(&mut self, paths: &[String]) {
        use std::ffi::OsStr;
        self.expanded_directories = paths
            .iter()
            .filter_map(|path| crate::repository::RepoPath::parse(OsStr::new(path)).ok())
            .collect();
    }
    pub fn set_worktree_sort(&mut self, order: crate::settings::WorktreeSort) {
        if self.nav.worktree_sort != order {
            self.nav.worktree_sort = order;
        }
    }

    pub fn files_filter_open(&self) -> bool {
        self.files_filter_open
    }

    /// Unfolds `project`, leaving the search and filter as they are.
    pub fn expand_project(&mut self, project: ProjectId) {
        if self.nav.collapsed_projects.contains(&project) {
            self.nav.collapsed_projects.remove(&project);
        }
    }

    pub fn reveal_project(&mut self, project: ProjectId) {
        if self.nav.collapsed_projects.contains(&project) {
            self.nav.collapsed_projects.remove(&project);
        }
        if !self.nav.query.is_empty() {
            self.nav.query.clear();
        }
        self.set_filter(SidebarFilter::All);
    }

    /// Records unread attention without requiring a repository-owned pane.
    /// Ordinary terminal output and activity alone never call this.
    pub fn observe_card_update(&mut self, card: CardId) {
        if self.agent_updates.contains_key(&card) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_updates.entry(card).or_insert(None);
        });
    }

    pub fn observe_agent_update(&mut self, card: CardId, project: ProjectId, worktree: WorktreeId) {
        if self.agent_updates.get(&card) == Some(&Some((project, worktree))) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_updates.insert(card, Some((project, worktree)));
        });
    }

    /// The user has read `card`'s update. While the Attention filter is
    /// showing, the rows that update kept listed stay listed, dimmed, until
    /// the user hides read rows or changes the filter. Closing or removing a
    /// surface is not reading it; use [`Self::forget_card_attention`].
    pub fn acknowledge_agent_update(&mut self, card: CardId, placement: &AttentionPlacement<'_>) {
        if !self.agent_updates.contains_key(&card) && !self.update_concerns.contains_key(&card) {
            return;
        }
        let row = self.listed_attention_card(card);
        let mut removed_unread = false;
        self.change_attention(card, |state| {
            removed_unread = state.agent_updates.remove(&card).is_some();
            state.update_concerns.remove(&card);
        });
        if removed_unread && self.nav.filter == SidebarFilter::Attention {
            self.nav
                .retain_attention_rows(row, placement, Listing::Read);
        }
    }

    /// Call before recording that `card`'s agent, waiting for input, carries
    /// on. Its rows were listed for that wait, so, as with a read, the
    /// Attention filter keeps them listed, dimmed. The wait may have been
    /// answered here, elsewhere, or by a policy, so they are kept as handled
    /// rather than read. An agent that stops, disconnects or closes while
    /// waiting did not carry on and must not be settled.
    pub fn settle_waiting_agent(&mut self, card: CardId, placement: &AttentionPlacement<'_>) {
        if self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.activity.state.waits_on_user())
        {
            let row = self.listed_attention_card(card);
            if self.nav.filter == SidebarFilter::Attention {
                self.nav
                    .retain_attention_rows(row, placement, Listing::Handled);
            }
        }
    }

    /// Drops kept rows whose channel or pane no longer has one. A pane that
    /// closed, or joined a channel, is not listed again as though it had
    /// been read.
    pub fn prune_retained_attention(&mut self, model: &SidebarModel) {
        if self.nav.retained_attention.is_empty() {
            return;
        }
        // Projection can run on every terminal wake. Index live identities
        // once, rather than searching the entire model for every kept row.
        let live: HashSet<SelectionRow> = model
            .projects
            .iter()
            .flat_map(|project| {
                project
                    .channels
                    .iter()
                    .map(|channel| SelectionRow::Channel(channel.id))
                    .chain(project.panes.iter().map(|card| SelectionRow::Card(card.id)))
            })
            .collect();
        if self
            .nav
            .retained_attention
            .keys()
            .any(|row| !live.contains(row))
        {
            self.nav
                .retained_attention
                .retain(|row, _| live.contains(row));
        }
    }

    /// How the Attention filter lists a channel row.
    #[cfg(test)]
    fn channel_listing(&self, channel: &SidebarChannel) -> Listing {
        self.nav.channel_listing(channel)
    }

    /// How the Attention filter lists a pane row.
    #[cfg(test)]
    fn card_listing(&self, card: &SidebarCard) -> Listing {
        self.nav.card_listing(card)
    }

    pub fn unread_updates(&self) -> &BTreeMap<CardId, Option<(ProjectId, WorktreeId)>> {
        &self.agent_updates
    }

    pub fn restore_unread_updates(
        &mut self,
        updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    ) {
        let cards: BTreeSet<_> = self
            .agent_updates
            .keys()
            .chain(updates.keys())
            .copied()
            .collect();
        for card in cards {
            self.change_attention(card, |state| {
                if let Some(owner) = updates.get(&card) {
                    state.agent_updates.insert(card, *owner);
                } else {
                    state.agent_updates.remove(&card);
                    state.update_concerns.remove(&card);
                }
            });
        }
    }

    /// A removed surface is no longer an attention target. This is not a
    /// read acknowledgement: the Attention filter does not keep its rows
    /// listed, and no journal notice is acknowledged.
    pub fn forget_card_attention(&mut self, card: CardId) {
        if self.agent_updates.contains_key(&card)
            || self.update_concerns.contains_key(&card)
            || self.approval_requests.contains(&card)
            || self.agent_activity.contains_key(&card)
        {
            self.change_attention(card, |state| {
                state.agent_updates.remove(&card);
                state.update_concerns.remove(&card);
                state.approval_requests.remove(&card);
                state.agent_activity.remove(&card);
            });
        }
        if self.card_schedules.remove(&card).is_some() {
            self.schedules_revision += 1;
        }
    }

    /// The caller has proved alias and canonical are the same conversation.
    /// Keep existing canonical attribution; otherwise await its current filing
    /// instead of carrying the alias's historical worktree into another view.
    pub fn transfer_card_update(&mut self, alias: CardId, canonical: CardId) {
        if alias != canonical && self.has_card_update(alias) {
            let concern = self.update_concerns.get(&alias).copied();
            self.change_attention(alias, |state| {
                state.agent_updates.remove(&alias);
                state.update_concerns.remove(&alias);
            });
            self.change_attention(canonical, |state| {
                state.agent_updates.entry(canonical).or_insert(None);
                if let Some(concern) = concern {
                    let kept = state.update_concerns.entry(canonical).or_insert(concern);
                    *kept = (*kept).max(concern);
                }
            });
        }
    }

    pub fn has_card_update(&self, card: CardId) -> bool {
        self.agent_updates.contains_key(&card)
    }

    pub fn has_agent_update(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.nav.has_agent_update(project, worktree)
    }

    /// Replaces the worktrees that hold an open pane.
    pub fn set_worktrees_with_panes(&mut self, worktrees: BTreeSet<(ProjectId, WorktreeId)>) {
        if self.nav.worktrees_with_panes != worktrees {
            self.nav.worktrees_with_panes = worktrees;
        }
    }

    /// Replace where open panes are filed. A change rebuilds the pane rows
    /// at the next projection; an unchanged map costs one comparison.
    pub fn set_pane_checkouts(&mut self, checkouts: BTreeMap<CardId, (ProjectId, WorktreeId)>) {
        if self.pane_checkouts == checkouts {
            return;
        }
        self.pane_checkouts = checkouts;
        self.mark_attention_projection_dirty();
    }

    pub fn worktree_has_panes(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.nav.worktree_has_panes(project, worktree)
    }

    /// Existing attention owners, for rebinding after workspace topology changes.
    /// Ordinary grid output does not need to rediscover these owners.
    pub fn attention_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.agent_activity
            .keys()
            .chain(self.agent_updates.keys())
            .copied()
    }

    /// Move cached activity and unread attention without synthesizing a new turn.
    pub fn reattribute_card_attention(
        &mut self,
        card: CardId,
        owner: Option<(ProjectId, WorktreeId)>,
    ) {
        let activity_changes = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.owner != owner);
        let update_changes = self
            .agent_updates
            .get(&card)
            .is_some_and(|unread| *unread != owner);
        if !activity_changes && !update_changes {
            return;
        }
        self.change_attention(card, |state| {
            if let Some(activity) = state.agent_activity.get_mut(&card) {
                activity.owner = owner;
            }
            if let Some(unread) = state.agent_updates.get_mut(&card) {
                *unread = owner;
            }
        });
    }

    pub fn card_activity(&self, card: CardId) -> Option<crate::agent::Activity> {
        self.agent_activity.get(&card).map(|entry| entry.activity)
    }

    pub fn clear_agent_activity(&mut self, card: CardId) {
        if !self.agent_activity.contains_key(&card) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.remove(&card);
        });
    }

    pub fn set_card_activity(&mut self, card: CardId, activity: crate::agent::Activity) {
        let limited = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.limited);
        let next = PaneActivity {
            owner: None,
            activity,
            limited,
        };
        if self.agent_activity.get(&card) == Some(&next)
            && self
                .agent_updates
                .get(&card)
                .is_none_or(|owner| owner.is_none())
        {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.insert(card, next);
            if let Some(owner) = state.agent_updates.get_mut(&card) {
                *owner = None;
            }
        });
    }

    pub fn set_agent_activity(
        &mut self,
        card: CardId,
        project: ProjectId,
        worktree: WorktreeId,
        activity: crate::agent::Activity,
    ) {
        let owner = Some((project, worktree));
        let limited = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.limited);
        let next = PaneActivity {
            owner,
            activity,
            limited,
        };
        if self.agent_activity.get(&card) == Some(&next)
            && self
                .agent_updates
                .get(&card)
                .is_none_or(|attribution| *attribution == owner)
        {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.insert(card, next);
            if let Some(attribution) = state.agent_updates.get_mut(&card) {
                *attribution = owner;
            }
        });
    }

    pub fn agent_activity(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<crate::agent::ActivityState> {
        self.nav.agent_activity(project, worktree)
    }

    pub fn card_attention(&self, card: CardId) -> AttentionSummary {
        let activity = self.agent_activity.get(&card);
        AttentionSummary::card(
            activity.map(|entry| entry.activity.state),
            self.has_card_update(card),
            self.update_concerns.get(&card).copied(),
        )
        .limited(activity.is_some_and(|entry| entry.limited))
        .requesting(self.approval_requests.contains(&card))
    }

    fn attention_owner(&self, card: CardId) -> Option<(ProjectId, WorktreeId)> {
        self.agent_activity
            .get(&card)
            .and_then(|entry| entry.owner)
            .or_else(|| self.agent_updates.get(&card).copied().flatten())
    }

    /// Replaces the cards whose agent waits on the user to review a request
    /// outside its provider's prompts, such as scheduled work. Returns
    /// whether any card's attention changed.
    pub fn set_approval_requests(&mut self, cards: BTreeSet<CardId>) -> bool {
        let changed: Vec<_> = self
            .approval_requests
            .symmetric_difference(&cards)
            .copied()
            .collect();
        for card in &changed {
            let card = *card;
            self.change_attention(card, |state| {
                if cards.contains(&card) {
                    state.approval_requests.insert(card);
                } else {
                    state.approval_requests.remove(&card);
                }
            });
        }
        !changed.is_empty()
    }

    /// Whether a usage limit stops `card`'s agent. A pane reporting no
    /// activity has no agent for a limit to stop.
    pub fn set_card_limited(&mut self, card: CardId, limited: bool) {
        if self
            .agent_activity
            .get(&card)
            .is_none_or(|entry| entry.limited == limited)
        {
            return;
        }
        self.change_attention(card, |state| {
            if let Some(entry) = state.agent_activity.get_mut(&card) {
                entry.limited = limited;
            }
        });
    }

    /// Replaces what `card`'s provider will run by itself, as its outline.
    /// It is no attention: it changes no count, and a row reads it with
    /// [`Self::card_schedule`]. It is kept apart from the pane's activity,
    /// which reports replace or clear while the schedule still holds.
    /// Returns whether it changed.
    pub fn set_card_schedule(&mut self, card: CardId, schedule: crate::chat::Schedule) -> bool {
        let changed = if schedule.is_empty() {
            self.card_schedules.remove(&card).is_some()
        } else if self.card_schedules.get(&card) == Some(&schedule) {
            false
        } else {
            self.card_schedules.insert(card, schedule);
            true
        };
        self.schedules_revision += u64::from(changed);
        changed
    }

    /// Changes each time any pane's schedule does.
    pub fn schedules_revision(&self) -> u64 {
        self.schedules_revision
    }

    /// What `card`'s idle agent will run by itself, if anything: an agent at
    /// work or waiting on the user shows that instead, and one whose
    /// provider has gone runs nothing.
    pub fn card_schedule(&self, card: CardId) -> Option<&crate::chat::Schedule> {
        self.agent_activity
            .get(&card)
            .is_some_and(|entry| entry.activity.state == crate::agent::ActivityState::Idle)
            .then(|| self.card_schedules.get(&card))
            .flatten()
    }

    /// The schedules of the idle chats each row outside the channels speaks
    /// for: a chat's worktree or checkout row, the folded Worktrees row over
    /// a linked worktree's, its pane's own row, and its project's header,
    /// which also speaks for its channels' chats. A chat is placed where its
    /// activity shows: its recorded checkout, or else the one its agent
    /// reported from, or else the one the workspace files its pane under.
    pub fn scheduled_rows(
        &self,
        durable: &crate::model::WorkspaceState,
        projects: &[SidebarProject],
    ) -> BTreeMap<ScheduledRow, Vec<&crate::chat::Schedule>> {
        let mut rows = BTreeMap::<_, Vec<_>>::new();
        for &card in self.card_schedules.keys() {
            let Some(schedule) = self.card_schedule(card) else {
                continue;
            };
            // Only a chat's connection reports a schedule, so one left from
            // a chat since handed to a terminal is stale.
            if !durable.cards.iter().any(|open| {
                open.id == card
                    && open.existence.is_open()
                    && matches!(open.kind, crate::model::CardKind::Chat(_))
            }) {
                continue;
            }
            // As the attention fold counts a conversation once, a chat whose
            // conversation any channel holds, through this card or another,
            // shows on that channel's row, which words its own schedule; no
            // worktree row shows it. Channels of two projects place it
            // nowhere, as the fold refuses to.
            let session = durable
                .cards
                .iter()
                .find(|open| open.id == card)
                .and_then(|open| match &open.kind {
                    crate::model::CardKind::Chat(session) => Some(session.id.as_uuid()),
                    _ => None,
                });
            let conversation = durable
                .cards
                .iter()
                .filter(|open| {
                    open.id == card
                        || open.existence.is_open()
                            && match &open.kind {
                                crate::model::CardKind::Chat(other) => {
                                    Some(other.id.as_uuid()) == session
                                }
                                crate::model::CardKind::Terminal(other) => {
                                    Some(other.id.as_uuid()) == session
                                }
                                _ => false,
                            }
                })
                .map(|open| open.id)
                .collect::<BTreeSet<_>>();
            let channels = durable
                .channels
                .iter()
                .filter(|channel| channel.cards.iter().any(|id| conversation.contains(id)))
                .map(|channel| channel.project_id)
                .collect::<BTreeSet<_>>();
            match channels.len() {
                0 => {}
                1 => {
                    rows.entry(ScheduledRow::Project(*channels.first().unwrap()))
                        .or_default()
                        .push(schedule);
                    continue;
                }
                _ => continue,
            }
            let placed = match durable.card_scopes.get(&card) {
                Some(scope) => {
                    let mut owners = projects.iter().flat_map(|project| {
                        attention_roots(project)
                            .filter(|(_, root)| *root == scope.as_path())
                            .map(|(worktree, _)| (project.id, worktree))
                    });
                    // A path two rows share places nothing, as in the fold.
                    owners.next().filter(|_| owners.next().is_none())
                }
                None => self
                    .attention_owner(card)
                    .or_else(|| self.pane_checkouts.get(&card).copied()),
            };
            let Some((project, worktree)) = placed else {
                continue;
            };
            let Some(entity) = projects.iter().find(|entity| entity.id == project) else {
                continue;
            };
            // A Folder's root has no row; its header shows the root's chats
            // as it shows their activity.
            let Some((_, root)) = attention_roots(entity).find(|(id, _)| *id == worktree) else {
                continue;
            };
            rows.entry(ScheduledRow::Worktree(project, worktree))
                .or_default()
                .push(schedule);
            if entity.kind == ProjectKind::Git && !entity.is_primary_worktree(root) {
                rows.entry(ScheduledRow::Worktrees(project))
                    .or_default()
                    .push(schedule);
            }
            rows.entry(ScheduledRow::Project(project))
                .or_default()
                .push(schedule);
            if let Some(row) = self.attention_card_row(card) {
                rows.entry(ScheduledRow::Card(row))
                    .or_default()
                    .push(schedule);
            }
        }
        rows
    }

    /// Replaces what each row says of its scheduled chats, worded from
    /// [`Self::scheduled_rows`]. Returns whether any row's changed.
    pub fn set_row_schedules(&mut self, schedules: BTreeMap<ScheduledRow, Arc<str>>) -> bool {
        if self.nav.row_schedules == schedules {
            return false;
        }
        self.nav.row_schedules = schedules;
        true
    }

    /// What `row`'s idle chats will run by themselves, if anything, as its
    /// tooltip names it after "Scheduled: ".
    pub fn row_schedule(&self, row: ScheduledRow) -> Option<&str> {
        self.nav.row_schedule(row)
    }

    /// Replaces what explicit unacknowledged journal news says about how
    /// each card's runs ended: Failed, or ended without an outcome. This
    /// never changes live activity, and never treats cancellation or an
    /// unknown outcome as failure.
    /// Sets how many paused automations Automations counts; see
    /// [`Self::automation_attention`]. Whether it changed.
    pub fn set_automation_attention(&mut self, count: usize) -> bool {
        std::mem::replace(&mut self.automation_attention, count) != count
    }

    pub fn automation_attention(&self) -> usize {
        self.automation_attention
    }

    pub fn set_update_concerns(&mut self, concerns: BTreeMap<CardId, UpdateConcern>) -> bool {
        let changed: Vec<_> = self
            .update_concerns
            .keys()
            .chain(concerns.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|card| self.update_concerns.get(card) != concerns.get(card))
            .collect();
        let did_change = !changed.is_empty();
        for card in changed {
            self.change_attention(card, |state| match concerns.get(&card) {
                Some(concern) => {
                    state.update_concerns.insert(card, *concern);
                }
                None => {
                    state.update_concerns.remove(&card);
                }
            });
        }
        did_change
    }

    // The projection describes the rows the user saw. Preserve its rows
    // through a batch of reads even while the summary counters are changing.
    fn listed_attention_card(&self, card: CardId) -> Option<CardId> {
        match &self.attention_projection {
            Some(projection) => projection.card_rows.get(&card).copied(),
            None => Some(card),
        }
    }

    /// The panes the last attention projection gave rows of their own.
    fn projected_cards(&self) -> &[ProjectedCard] {
        self.attention_projection
            .as_ref()
            .map_or(&[], |projection| projection.cards.as_slice())
    }

    /// The pane row `card`'s attention shows on, if the last projection gave
    /// its conversation one.
    pub fn attention_card_row(&self, card: CardId) -> Option<CardId> {
        self.attention_projection
            .as_ref()?
            .card_rows
            .get(&card)
            .copied()
    }

    /// Notes whether the window shows its workspace of slots. Cheap and
    /// idempotent, as [`Self::follow_card`] is.
    pub fn show_workspace_slots(&mut self, shown: bool) {
        if self.nav.workspace_slots != shown {
            self.nav.workspace_slots = shown;
        }
    }

    /// Whether `row` can be opened in a new slot now: a channel or pane,
    /// each of which names the pane the slot would show, while the
    /// workspace shows.
    pub fn opens_in_new_slot(&self, row: SelectionRow) -> bool {
        self.nav.opens_in_new_slot(row)
    }

    /// Follows workspace focus to the pane `card`, so the Attention list
    /// draws its row as current. Cheap and idempotent: the application calls
    /// it after every update, and only a change of row redraws the list.
    pub fn follow_card(&mut self, card: Option<CardId>) {
        self.focused_card = card;
        self.follow_projected_card();
    }

    fn follow_projected_card(&mut self) {
        let followed = self
            .focused_card
            .and_then(|card| self.attention_card_row(card));
        if self.followed_card != followed {
            self.followed_card = followed;
        }
    }

    /// The current pane row, while the list may draw one: a list without
    /// pane rows redraws nothing when focus moves between panes.
    fn drawn_followed_card(&self) -> Option<CardId> {
        self.followed_card.filter(|_| self.draws_pane_rows())
    }

    /// Whether the list draws `card`'s row as the current one.
    #[cfg(test)]
    fn follows_card(&self, card: &SidebarCard) -> bool {
        self.followed_card == Some(card.id)
    }

    /// Every card whose attention the pane row of `row` shows: the cards of
    /// one conversation, which opening that row reads together.
    pub fn attention_cards_shown_on(&self, row: CardId) -> Vec<CardId> {
        self.attention_projection
            .as_ref()
            .map(|projection| {
                projection
                    .card_rows
                    .iter()
                    .filter(|(_, shown_on)| **shown_on == row)
                    .map(|(card, _)| *card)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The cards [`SidebarModel::set_panes`] will ask to name.
    pub fn pane_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.projected_cards().iter().map(|card| card.card)
    }

    fn mark_attention_projection_dirty(&mut self) {
        if let Some(projection) = &mut self.attention_projection {
            projection.dirty = true;
        }
        if self.nav.projected_attention.is_some() {
            self.nav.projected_attention = None;
        }
    }

    fn change_attention(&mut self, card: CardId, change: impl FnOnce(&mut Self)) {
        let before = (self.attention_owner(card), self.card_attention(card));
        change(self);
        let after = (self.attention_owner(card), self.card_attention(card));
        if before == after {
            return;
        }
        let next_owner = after.0.filter(|_| after.1 != AttentionSummary::default());
        if before.0.is_some() || next_owner.is_some() {
            let nav = &mut *self.nav;
            if let Some(owner) = before.0 {
                nav.worktree_attention
                    .entry(owner)
                    .or_default()
                    .remove(before.1);
                nav.raw_project_attention
                    .entry(owner.0)
                    .or_default()
                    .remove(before.1);
                if nav.worktree_attention.get(&owner) == Some(&AttentionSummary::default()) {
                    nav.worktree_attention.remove(&owner);
                }
                if nav.raw_project_attention.get(&owner.0) == Some(&AttentionSummary::default()) {
                    nav.raw_project_attention.remove(&owner.0);
                }
            }
            if let Some(owner) = next_owner {
                nav.worktree_attention
                    .entry(owner)
                    .or_default()
                    .add(after.1);
                nav.raw_project_attention
                    .entry(owner.0)
                    .or_default()
                    .add(after.1);
            }
        }
        self.mark_attention_projection_dirty();
    }

    /// Whether an attention change since the last projection moved a count
    /// between rows, so the listed rows await a refresh.
    pub fn attention_projection_stale(&self) -> bool {
        self.attention_projection
            .as_ref()
            .is_some_and(|projection| projection.dirty)
    }

    pub fn worktree_attention(&self, project: ProjectId, worktree: WorktreeId) -> AttentionSummary {
        self.nav.worktree_attention(project, worktree)
    }

    pub fn project_attention(&self, project: ProjectId) -> AttentionSummary {
        self.nav.project_attention(project)
    }

    /// Fold open conversation metadata when attention or filing changes.
    /// Drawing reads counters; it never scans transcripts or saved history.
    ///
    /// The fold is kept until attention changes, the projects' roots change,
    /// the kept pane rows change, or the workspace's open cards, their
    /// conversations and scopes, or channel membership change. An edit to
    /// anything else in the workspace, such as focus, a title or a draft,
    /// gives it a new address but costs only a comparison of those inputs.
    pub fn refresh_attention_projection(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        projects: &[SidebarProject],
    ) {
        if let Some(cache) = &mut self.attention_projection
            && !cache.dirty
            && cache.lists(projects)
            && cache
                .retained_cards
                .iter()
                .copied()
                .eq(retained_cards(&self.nav.retained_attention))
            && cache.reuse_workspace_inputs(durable)
        {
            #[cfg(all(test, debug_assertions))]
            self.assert_attention_projection_current(durable, projects);
            return;
        }
        self.fold_attention(durable, attention_inputs::Inputs::read(durable), projects);
    }

    /// Fails unless folding attention again would give what the cache holds:
    /// its key leaves out nothing the fold reads.
    #[cfg(all(test, debug_assertions))]
    fn assert_attention_projection_current(
        &self,
        durable: &Arc<crate::model::WorkspaceState>,
        projects: &[SidebarProject],
    ) {
        let mut fresh = self.clone();
        fresh.fold_attention(durable, attention_inputs::Inputs::read(durable), projects);
        assert_eq!(
            fresh.attention_projection, self.attention_projection,
            "the attention cache kept a fold its inputs no longer give"
        );
        assert_eq!(
            fresh.nav.projected_attention, self.nav.projected_attention,
            "the navigation projected attention diverged from the fold"
        );
    }

    fn fold_attention(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        inputs: attention_inputs::Inputs,
        projects: &[SidebarProject],
    ) {
        let inventory: Vec<_> = projects
            .iter()
            .map(|project| {
                (
                    project.id,
                    attention_roots(project)
                        .map(|(id, path)| (id, path.to_path_buf()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        #[cfg(any(test, feature = "test-support"))]
        {
            self.attention_projection_rebuilds += 1;
        }
        let loaded: BTreeSet<_> = projects.iter().map(|project| project.id).collect();
        let loaded_worktrees: BTreeSet<_> = inventory
            .iter()
            .flat_map(|(project, paths)| paths.iter().map(move |(id, _)| (*project, *id)))
            .collect();
        let mut roots = BTreeMap::new();
        for (project, paths) in &inventory {
            for (worktree, path) in paths {
                let owner = (*project, *worktree);
                roots
                    .entry(path.as_path())
                    .and_modify(|old| {
                        if *old != Some(owner) {
                            *old = None;
                        }
                    })
                    .or_insert(Some(owner));
            }
        }
        // A pane row kept after its read has no attention left to say where
        // it is, and a pane with no recorded scope has nothing else; it stays
        // where it was listed.
        let kept: BTreeMap<CardId, (ProjectId, Option<WorktreeId>)> = self
            .projected_cards()
            .iter()
            .filter(|card| {
                self.nav
                    .retained_attention
                    .contains_key(&SelectionRow::Card(card.card))
            })
            .map(|card| (card.card, (card.project, card.worktree)))
            .collect();
        let mut channels = BTreeMap::new();
        for &(card, project, channel) in &inputs.members {
            let owner = (project, channel);
            channels
                .entry(card)
                .and_modify(|old| {
                    if *old != Some(owner) {
                        *old = None;
                    }
                })
                .or_insert(Some(owner));
        }
        // Shared native/console recipes can have one logical Session UUID.
        // Count it once, and refuse conflicting project attribution.
        let mut conversations: BTreeMap<
            _,
            Option<(ProjectId, Option<WorktreeId>, AttentionSummary)>,
        > = BTreeMap::new();
        let mut card_resources = BTreeMap::new();
        // Each conversation's first open chat or terminal card outside every
        // channel, by workspace position, with whether any of its cards is in
        // a channel: the channel's row speaks for those.
        let mut panes: Vec<(usize, _, CardId, bool)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut channeled = BTreeSet::new();
        // Which conversation each channel holds, with the channel's project.
        let mut channel_conversations = BTreeSet::new();
        // Cards with nothing to show, which still lead to their
        // conversation's row when it has one: focusing one draws that row
        // as current.
        let mut quiet = Vec::new();
        // Conversations with news that no loaded project could own. A quiet
        // card of one must not give it a row the news could not.
        let mut unowned = BTreeSet::new();
        for (position, card) in inputs.cards.iter().enumerate() {
            let resource = card.conversation;
            let summary = self.card_attention(card.id);
            // Inventory-only draft aliases carry no attention evidence. They
            // cannot veto the canonical card selected by journal attribution.
            // A pane row kept after its read has none either, and stays.
            if summary == AttentionSummary::default()
                && !self
                    .nav
                    .retained_attention
                    .contains_key(&SelectionRow::Card(card.id))
            {
                quiet.push((position, card, resource));
                continue;
            }
            let owner = if let Some(channel) = channels.get(&card.id) {
                channel.map(|owner| owner.0)
            } else if let Some(scope) = &card.scope {
                roots
                    .get(scope.as_path())
                    .copied()
                    .flatten()
                    .map(|owner| owner.0)
            } else {
                self.attention_owner(card.id)
                    .map(|owner| owner.0)
                    .or_else(|| kept.get(&card.id).map(|(project, _)| *project))
            };
            let Some(owner) = owner.filter(|owner| loaded.contains(owner)) else {
                unowned.insert(resource);
                continue;
            };
            // A channel's pane is opened, read and cleared from its channel
            // row; no worktree row shows it, even though it keeps the scope of
            // the checkout its agent runs in. Counting it on that worktree
            // left a bell there that nothing under it could clear.
            let worktree = if channels.contains_key(&card.id) {
                None
            } else if let Some(scope) = &card.scope {
                roots.get(scope.as_path()).copied().flatten()
            } else {
                self.attention_owner(card.id).or_else(|| {
                    kept.get(&card.id)
                        .and_then(|(project, worktree)| Some((*project, (*worktree)?)))
                })
            }
            .filter(|(project, _)| *project == owner)
            .filter(|owner| loaded_worktrees.contains(owner))
            .map(|(_, worktree)| worktree);
            card_resources.insert(card.id, resource);
            if let Some(&Some((project, channel))) = channels.get(&card.id) {
                channel_conversations.insert((channel, resource, project));
            }
            if channels.contains_key(&card.id) {
                channeled.insert(resource);
            } else if card.pane.is_pane() && seen.insert(resource) {
                panes.push((position, resource, card.id, card.pane.is_terminal()));
            }
            conversations
                .entry(resource)
                .and_modify(|old| {
                    if let Some((project, current_worktree, current)) = old {
                        if *project != owner {
                            *old = None;
                        } else {
                            if *current_worktree != worktree {
                                *current_worktree = None;
                            }
                            current.union(summary);
                        }
                    }
                })
                .or_insert(Some((owner, worktree, summary)));
        }
        // A conversation none of whose cards has anything to show still has
        // a pane, which the list names while its checkout is hidden. Only
        // the checkout its cards are open in can place it: the recorded
        // scope, or else the one the workspace files the launch directory
        // under, as for a plain terminal opened in a checkout.
        let mut idle: BTreeMap<_, Option<(ProjectId, Option<WorktreeId>)>> = BTreeMap::new();
        for &(position, card, resource) in &quiet {
            if conversations.contains_key(&resource) || unowned.contains(&resource) {
                continue;
            }
            if channels.contains_key(&card.id) {
                channeled.insert(resource);
                continue;
            }
            if !card.pane.is_pane() {
                continue;
            }
            let placed = match &card.scope {
                Some(scope) => roots.get(scope.as_path()).copied().flatten(),
                None => self.pane_checkouts.get(&card.id).copied(),
            };
            let Some((owner, worktree)) = placed.filter(|owner| loaded_worktrees.contains(owner))
            else {
                continue;
            };
            idle.entry(resource)
                .and_modify(|old| {
                    if let Some((project, current)) = old {
                        if *project != owner {
                            *old = None;
                        } else if *current != Some(worktree) {
                            *current = None;
                        }
                    }
                })
                .or_insert(Some((owner, Some(worktree))));
            if seen.insert(resource) {
                panes.push((position, resource, card.id, card.pane.is_terminal()));
            }
        }
        panes.sort_by_key(|(position, ..)| *position);
        let mut cards = Vec::new();
        let mut rows = BTreeMap::new();
        for (_, resource, card, terminal) in panes {
            if channeled.contains(&resource) {
                continue;
            }
            let Some((project, worktree, summary)) =
                conversations.get(&resource).copied().flatten().or_else(|| {
                    let (project, worktree) = idle.get(&resource).copied().flatten()?;
                    Some((project, worktree, AttentionSummary::default()))
                })
            else {
                continue;
            };
            rows.insert(resource, card);
            cards.push(ProjectedCard {
                card,
                project,
                worktree,
                terminal,
                summary,
            });
        }
        let card_rows = card_resources
            .iter()
            .map(|(card, resource)| (*card, *resource))
            .chain(quiet.iter().map(|(_, card, resource)| (card.id, *resource)))
            .filter_map(|(card, resource)| Some((card, *rows.get(&resource)?)))
            .collect();
        let owners = card_resources
            .into_iter()
            .map(|(card, resource)| {
                let owner = conversations.get(&resource).copied().flatten().and_then(
                    |(project, worktree, _)| worktree.map(|worktree| (project, worktree)),
                );
                (card, owner)
            })
            .collect();
        let mut channel_shares: BTreeMap<ChannelId, Vec<_>> = BTreeMap::new();
        for (channel, resource, project) in channel_conversations {
            if let Some(Some((owner, _, summary))) = conversations.get(&resource)
                && *owner == project
            {
                channel_shares
                    .entry(channel)
                    .or_default()
                    .push((resource, *summary));
            }
        }
        let mut summaries: BTreeMap<ProjectId, AttentionSummary> = BTreeMap::new();
        let mut worktrees: BTreeMap<(ProjectId, WorktreeId), AttentionSummary> = BTreeMap::new();
        for (owner, worktree, summary) in conversations.into_values().flatten() {
            summaries.entry(owner).or_default().add(summary);
            if let Some(worktree) = worktree {
                worktrees.entry((owner, worktree)).or_default().add(summary);
            }
        }
        self.attention_projection = Some(AttentionProjection {
            dirty: false,
            owners,
            cards,
            card_rows,
            source: Arc::downgrade(durable),
            inputs,
            retained_cards: retained_cards(&self.nav.retained_attention).collect(),
            inventory,
            folders: projects
                .iter()
                .filter_map(|project| (project.kind == ProjectKind::Folder).then_some(project.id))
                .collect(),
        });
        let projected = ProjectedAttention {
            projects: summaries,
            worktrees,
            channels: channel_shares,
        };
        if self.nav.projected_attention.as_ref() != Some(&projected) {
            self.nav.projected_attention = Some(projected);
        }
        self.follow_projected_card();
    }

    /// Follow the focused repository pane's file and comparison.
    pub fn select_file(
        &mut self,
        key: &ActiveWorktreeKey,
        selected: Option<(&Path, Option<&DiffBasis>)>,
    ) {
        if self.active_worktree.as_ref() != Some(key) {
            return;
        }
        let current = self
            .panel_selection
            .as_ref()
            .map(|selection| (selection.path.as_path(), selection.basis.as_ref()));
        if current != selected {
            self.panel_selection = selected.and_then(|(path, basis)| {
                Some(PanelSelection {
                    path: RepoPath::parse(path).ok()?,
                    basis: basis.cloned(),
                })
            });
        }
    }

    pub fn directory_is_expanded(&self, path: &RepoPath) -> bool {
        self.expanded_directories.contains(path)
    }

    pub fn expanded_directory_paths(&self) -> impl Iterator<Item = &RepoPath> {
        self.expanded_directories.iter()
    }

    pub fn query(&self) -> &str {
        &self.nav.query
    }

    pub fn filter(&self) -> SidebarFilter {
        self.nav.filter
    }

    pub fn controls_expanded(&self) -> bool {
        self.nav.controls_expanded
    }

    pub fn in_progress_collapsed(&self) -> bool {
        self.nav.in_progress_collapsed
    }

    /// Toggles In progress for a press the application handles, and says
    /// whether that press asks to fold it.
    ///
    /// Folding takes the rows out of the tree, so the fold waits until a
    /// probe of the tree drawn now says whether one of them has keyboard
    /// focus; [`Self::fold_in_progress`] then lands it. Unfolding is
    /// immediate. Each press toggles what the section will be, a fold still
    /// waiting included, so two quick presses leave it as it was however
    /// their probes interleave.
    pub fn toggle_in_progress(&mut self) -> bool {
        if self.nav.in_progress_collapsed {
            self.unfold_in_progress();
        } else {
            self.in_progress_fold_pending = !self.in_progress_fold_pending;
        }
        self.in_progress_fold_pending
    }

    /// Lands the fold [`Self::toggle_in_progress`] asked for, and says
    /// whether there was one: a later press may have taken it back.
    pub fn fold_in_progress(&mut self) -> bool {
        let pending = std::mem::take(&mut self.in_progress_fold_pending);
        if pending {
            let nav = &mut *self.nav;
            nav.in_progress_collapsed = true;
            if let Some(hold) = nav.list_hold.get_mut() {
                hold.in_progress = Default::default();
            }
        }
        pending
    }

    /// Unfolds In progress, so a row in it can be shown, and drops any fold
    /// still waiting on its probe.
    pub fn unfold_in_progress(&mut self) {
        if self.nav.in_progress_collapsed {
            self.nav.in_progress_collapsed = false;
        }
        self.in_progress_fold_pending = false;
    }

    /// The worktree the source-control panel is bound to.
    pub fn active_worktree(&self) -> Option<&ActiveWorktreeKey> {
        self.active_worktree.as_ref()
    }

    /// Binds the source-control and file panels to the worktree at `path`
    /// rather than the one focus names, or follows focus again with `None`.
    /// The list's selection keeps following focus either way. Takes effect at
    /// the next [`Self::sync_active_worktree`].
    pub fn pin_panel_worktree(&mut self, path: Option<PathBuf>) {
        self.panel_pin = path;
    }

    /// The row the list draws as current: the worktree focus names,
    /// otherwise the user's selection.
    #[cfg(test)]
    fn drawn_selection(&self) -> Option<SidebarSelection> {
        self.nav.drawn_selection()
    }

    pub fn files_query(&self) -> &str {
        &self.files_query
    }

    pub fn commit_message(&self) -> &str {
        &self.commit_draft.message
    }

    pub fn commit_message_for(&self, key: &ActiveWorktreeKey) -> &str {
        &self.commit_draft_for(key).message
    }

    /// Updates the set of worktrees displayed in secondary open inspectors so
    /// git confirmations (abort, conflict markers) apply to them too.
    pub fn set_secondary_worktrees(&mut self, keys: HashSet<ActiveWorktreeKey>) {
        self.secondary_worktrees = keys;
    }

    fn is_primary_worktree(&self, key: &ActiveWorktreeKey) -> bool {
        match self.active_worktree.as_ref() {
            Some(active) => active.canonical_path == key.canonical_path,
            None => !self
                .secondary_worktrees
                .iter()
                .any(|secondary| secondary.canonical_path == key.canonical_path),
        }
    }

    fn is_active_worktree(&self, key: &ActiveWorktreeKey) -> bool {
        self.active_worktree.as_ref() == Some(key) || self.secondary_worktrees.contains(key)
    }

    fn commit_draft_for(&self, key: &ActiveWorktreeKey) -> &CommitDraft {
        if self.is_primary_worktree(key) {
            &self.commit_draft
        } else {
            self.parked_commit_drafts
                .get(&key.canonical_path)
                .unwrap_or(&self.empty_commit_draft)
        }
    }

    fn commit_draft_mut_for(&mut self, key: &ActiveWorktreeKey) -> &mut CommitDraft {
        if self.is_primary_worktree(key) {
            &mut self.commit_draft
        } else {
            self.parked_commit_drafts
                .entry(key.canonical_path.clone())
                .or_default()
        }
    }

    /// The discard awaiting confirmation, which the application mounts with
    /// [`discard_confirmation_dialog`].
    pub fn pending_discard(&self) -> Option<&DiscardConfirmation> {
        self.discard.as_ref()
    }

    /// The Git command awaiting confirmation, which the application mounts
    /// with [`git_confirmation_dialog`].
    pub fn pending_git_confirmation(&self) -> Option<&GitConfirmation> {
        self.git_confirmation.as_ref()
    }

    pub fn publish_draft(&self) -> Option<&PublishDraft> {
        self.publish.as_ref()
    }

    /// Clears the commit input. A successful commit calls this; a failed one
    /// must not, because the message is the user's work.
    pub fn clear_commit_message(&mut self) {
        self.commit_draft = CommitDraft::default();
    }

    pub fn submitted_commit_revision(
        &self,
        key: &ActiveWorktreeKey,
        message: &str,
        amend: bool,
    ) -> Option<u64> {
        let draft = if self.is_primary_worktree(key) {
            Some(&self.commit_draft)
        } else {
            self.parked_commit_drafts.get(&key.canonical_path)
        }?;
        (draft.message == message && draft.amend == amend).then_some(draft.revision)
    }

    /// Settle only the submitted draft, including while another tree is bound.
    pub fn clear_submitted_commit(&mut self, key: &ActiveWorktreeKey, revision: u64) {
        let draft = if self.is_primary_worktree(key) {
            Some(&mut self.commit_draft)
        } else {
            self.parked_commit_drafts.get_mut(&key.canonical_path)
        };
        if let Some(draft) = draft
            && draft.revision == revision
        {
            *draft = CommitDraft::default();
        }
    }

    fn revise_commit_draft(&mut self) {
        self.commit_generation = self.commit_generation.wrapping_add(1);
        self.commit_draft.revision = self.commit_generation;
    }

    fn revise_commit_draft_for(&mut self, key: &ActiveWorktreeKey) {
        self.commit_generation = self.commit_generation.wrapping_add(1);
        let revision = self.commit_generation;
        self.commit_draft_mut_for(key).revision = revision;
    }

    /// Replaces the draft with `message`: its first line the subject, the
    /// rest the description.
    fn fill_commit_draft(&mut self, message: &str) {
        self.revise_commit_draft();
        fill_commit_draft_entry(&mut self.commit_draft, message);
    }

    fn fill_commit_draft_for(&mut self, key: &ActiveWorktreeKey, message: &str) {
        self.revise_commit_draft_for(key);
        fill_commit_draft_entry(self.commit_draft_mut_for(key), message);
    }

    /// Fills an empty commit draft with the message Git prepared for the
    /// merge, cherry-pick or revert in progress, which is the message
    /// `git commit` would have opened its editor on. Called once a read of
    /// the bound worktree is in.
    ///
    /// The message is adopted once per operation: a draft the user emptied
    /// stays empty. A draft still holding exactly the adopted text is
    /// cleared when the operation ends without it, by an abort or outside
    /// this application, so a finished merge's message is not left behind
    /// for an unrelated commit.
    pub fn adopt_operation_message(&mut self, source: &SourceControlModel) {
        if !matches!(source.data_state, SidebarDataState::Ready)
            || self.active_worktree.as_ref() != Some(&source.key)
        {
            return;
        }
        let prepared = source
            .operation
            .as_ref()
            .and_then(|operation| operation.message.as_deref());
        let draft = &self.commit_draft;
        let adopted = draft.adopted.as_ref();
        let untouched = adopted.is_some_and(|(_, revision)| *revision == draft.revision);
        if untouched && adopted.map(|(message, _)| message.as_str()) != prepared {
            self.commit_draft = CommitDraft::default();
        }
        let draft = &self.commit_draft;
        let Some(prepared) = prepared else {
            return;
        };
        // Amend is hidden while an operation is stopped, so a tick left
        // from before does not keep the prepared message out.
        if draft.message.is_empty()
            && draft.adopted.as_ref().map(|(message, _)| message.as_str()) != Some(prepared)
        {
            self.fill_commit_draft(prepared);
            self.commit_draft.adopted = Some((prepared.to_owned(), self.commit_draft.revision));
        }
    }

    /// Rebinds the source-control panel after a focus or model change.
    ///
    /// A card that names a known worktree always takes over. A card that names
    /// none - a browser, a pull-request card, or a terminal outside every
    /// worktree - preserves the last valid key, but only while that worktree
    /// still exists: once it is closed or removed, the panel falls back to
    /// whatever the currently focused card names, and to nothing if it names
    /// no worktree either.
    ///
    /// Returns true when the bound worktree changed, which is the application's
    /// signal to load a snapshot for the new one.
    ///
    /// A pinned worktree binds the panel instead while it still exists; the
    /// list's selection and disclosure follow focus regardless, so choosing a
    /// worktree for the panel never moves the list.
    pub fn sync_active_worktree(&mut self, model: &SidebarModel, focus: &SidebarFocus) -> bool {
        let followed = match focus.path().and_then(|path| model.worktree_at(path)) {
            Some(key) => Some(key),
            None if *focus == SidebarFocus::Removed => None,
            None => self
                .nav
                .followed_worktree
                .clone()
                .filter(|key| model.contains_worktree(key)),
        };
        let next_selection = followed.as_ref().map(|key| {
            if model
                .project(key.project_id)
                .is_some_and(|project| project.kind == ProjectKind::Folder)
            {
                SidebarSelection::Project(key.project_id)
            } else {
                SidebarSelection::Worktree {
                    project_id: key.project_id,
                    worktree_id: key.worktree_id,
                }
            }
        });
        let reveal_non_primary = !self.nav.channel_selected
            && self.nav.followed_worktree != followed
            && followed.as_ref().is_some_and(|key| {
                model.project(key.project_id).is_some_and(|project| {
                    project.worktrees.iter().any(|worktree| {
                        worktree.id == key.worktree_id
                            && !project.is_primary_worktree(&worktree.path)
                    })
                })
            });
        let pinned = self
            .panel_pin
            .as_deref()
            .and_then(|path| model.worktree_at(path));
        let next = pinned.or_else(|| followed.clone());
        if self.nav.selection != next_selection
            || self.nav.followed_worktree != followed
            || reveal_non_primary
        {
            let nav = &mut *self.nav;
            nav.selection = next_selection;
            if reveal_non_primary && let Some(key) = &followed {
                nav.expanded_worktree_groups.insert(key.project_id);
                nav.collapsed_projects.remove(&key.project_id);
            }
            nav.followed_worktree = followed;
        }
        if self.active_worktree == next {
            return false;
        }
        if let Some(previous) = &self.active_worktree {
            let draft = std::mem::take(&mut self.commit_draft);
            if draft.revision != 0 || !draft.message.is_empty() || draft.amend {
                self.parked_commit_drafts
                    .insert(previous.canonical_path.clone(), draft);
            }
        }
        self.commit_draft = next
            .as_ref()
            .and_then(|key| self.parked_commit_drafts.remove(&key.canonical_path))
            .unwrap_or_default();
        self.active_worktree = next;
        // Every panel-local draft belongs to the worktree it was typed for.
        self.files_query.clear();
        self.files_filter_open = false;
        self.expanded_directories.clear();
        self.collapsed_change_directories.clear();
        self.change_pages.clear();
        self.files_page = 0;
        // Every section is one worktree's change area now, not a view of the
        // panel, so none of their disclosures carry to the next worktree.
        self.toggled_sections.clear();
        self.changes_tab = ChangesTab::default();
        self.changes_tab_settled = false;
        self.changes_tab_chosen = false;
        self.publish = None;
        self.discard = None;
        // A confirmation names the worktree it was raised for, so it never
        // carries to another one, where it would act on what is not shown.
        self.git_confirmation = None;
        self.panel_selection = None;
        true
    }

    /// Which Git view the panel is showing.
    ///
    /// Public because opening `History` is the only request that view makes:
    /// the application asks for the first page when this becomes
    /// [`ChangesTab::History`], and nothing else in the panel asks for one.
    pub fn changes_tab(&self) -> ChangesTab {
        self.changes_tab
    }

    /// Picks the Git view for a worktree the panel has just bound, once its
    /// first read is in: Changes when it has uncommitted changes, otherwise
    /// Branch, since an empty Changes view has nothing to show. It picks
    /// once per binding and never over the user's choice, so a view does
    /// not switch under the reader as files change.
    pub fn settle_changes_tab(&mut self, source: &SourceControlModel) {
        if self.changes_tab_settled
            || !matches!(source.data_state, SidebarDataState::Ready)
            || self.active_worktree.as_ref() != Some(&source.key)
        {
            return;
        }
        self.changes_tab_settled = true;
        // An operation in progress is shown in Changes, even one whose
        // resolution left nothing to list.
        self.changes_tab = if source.has_uncommitted_changes() || source.operation.is_some() {
            ChangesTab::Changes
        } else {
            ChangesTab::Branch
        };
    }

    /// Whether one change group is disclosed.
    ///
    /// Public because `Untracked` gates what the snapshot reads: a collapsed
    /// group is not worth the untracked walk, so the application reloads when
    /// this changes.
    pub fn section_expanded(&self, section: PanelSection) -> bool {
        self.toggled_sections.contains(&section) != section.expanded_by_default()
    }

    pub fn select_checkout_row(&mut self, row: SelectionRow) {
        let selection = match row {
            SelectionRow::Project(id) => Some(SidebarSelection::Project(id)),
            SelectionRow::Worktree(project_id, worktree_id) => Some(SidebarSelection::Worktree {
                project_id,
                worktree_id,
            }),
            _ => return,
        };
        if self.nav.selection != selection {
            self.nav.selection = selection;
        }
    }

    pub fn project_expanded(&self, project: ProjectId) -> bool {
        self.nav.project_expanded(project)
    }

    /// Applies only local, pure presentation transitions. Commands such as
    /// opening a worktree, staging, or pushing remain for the application.
    pub fn apply(&mut self, action: &SidebarAction) {
        match action {
            SidebarAction::SearchChanged(query) => {
                // A search lists its matches as they are, not as they were.
                if self.nav.list_hold.is_held() || self.nav.query != *query {
                    let nav = &mut *self.nav;
                    nav.list_hold.release();
                    nav.query.clone_from(query);
                }
            }
            SidebarAction::SetFilter(filter) => self.set_filter(*filter),
            SidebarAction::HideReadAttention => {
                // Asked for by the pointer resting on the list: the rows
                // it hides go now.
                if self.nav.list_hold.is_held() || !self.nav.retained_attention.is_empty() {
                    let nav = &mut *self.nav;
                    nav.list_hold.release();
                    nav.retained_attention.clear();
                }
            }
            // Taking a hold needs the model; see `hover_list`.
            SidebarAction::ListHover(over) => {
                if !over && self.nav.list_hold.is_held() {
                    self.nav.list_hold.release();
                }
            }
            SidebarAction::ToggleInProgress => {
                if self.nav.in_progress_collapsed {
                    self.unfold_in_progress();
                } else {
                    self.in_progress_fold_pending = true;
                    self.fold_in_progress();
                }
            }
            SidebarAction::ToggleControls => {
                let nav = &mut *self.nav;
                nav.list_hold.release();
                nav.controls_expanded = !nav.controls_expanded;
                // Hiding the search controls ends the search: a query nobody
                // can see would keep hiding rows.
                if !nav.controls_expanded {
                    nav.query.clear();
                }
            }
            SidebarAction::CloseControls => {
                if self.nav.list_hold.is_held()
                    || self.nav.controls_expanded
                    || !self.nav.query.is_empty()
                {
                    let nav = &mut *self.nav;
                    nav.list_hold.release();
                    nav.controls_expanded = false;
                    nav.query.clear();
                }
            }
            SidebarAction::ToggleWorktrees(project_id) => {
                toggle_membership(&mut self.nav.expanded_worktree_groups, *project_id);
            }
            SidebarAction::SetWorktreeDisplay { project_id, mode } => {
                if let Some(mode) = mode {
                    if self.nav.worktree_display_overrides.get(project_id) != Some(mode) {
                        self.nav
                            .worktree_display_overrides
                            .insert(*project_id, *mode);
                    }
                } else if self.nav.worktree_display_overrides.contains_key(project_id) {
                    self.nav.worktree_display_overrides.remove(project_id);
                }
            }
            SidebarAction::ToggleProject(project_id) => {
                toggle_membership(&mut self.nav.collapsed_projects, *project_id);
            }
            SidebarAction::OpenRepository { project_id, .. }
            | SidebarAction::BrowsePullRequests { project_id } => {
                self.select_checkout_row(SelectionRow::Project(*project_id));
            }
            SidebarAction::OpenWorktree {
                project_id,
                worktree_id,
                ..
            } => {
                self.select_checkout_row(SelectionRow::Worktree(*project_id, *worktree_id));
            }
            SidebarAction::OpenPullRequest {
                project_id, number, ..
            } => {
                let selection = Some(SidebarSelection::PullRequest {
                    project_id: *project_id,
                    number: *number,
                });
                if self.nav.selection != selection {
                    self.nav.selection = selection;
                }
            }
            SidebarAction::ToggleSection { section, .. } => {
                toggle_membership(&mut self.toggled_sections, *section);
            }
            SidebarAction::ToggleSourceControlPanel { .. } => self.panel_open = !self.panel_open,
            SidebarAction::FilesPage { page, .. } => self.files_page = *page,
            SidebarAction::FilesQueryChanged { query, .. } => {
                self.files_page = 0;
                self.files_query.clone_from(query);
                self.files_filter_open = true;
            }
            SidebarAction::ToggleFilesFilter { .. } => {
                self.files_page = 0;
                self.files_filter_open = !self.files_filter_open;
                if !self.files_filter_open {
                    self.files_query.clear();
                }
            }
            SidebarAction::SetChangeListMode { mode, .. } => {
                self.change_list_mode = *mode;
                self.change_list_mode_chosen = true;
            }
            SidebarAction::SetChangesTab { tab, .. } => {
                self.changes_tab = *tab;
                self.changes_tab_settled = true;
                self.changes_tab_chosen = true;
            }
            SidebarAction::SetWorktreePanel { .. } => {}
            SidebarAction::ToggleDirectory { path, .. } => {
                if !self.expanded_directories.remove(path) {
                    self.expanded_directories.insert(path.clone());
                }
            }
            SidebarAction::ToggleChangeDirectory { scope, path, .. } => {
                self.change_pages.remove(scope);
                let collapsed = self.collapsed_change_directories.entry(*scope).or_default();
                if !collapsed.remove(path) {
                    collapsed.insert(path.clone());
                }
            }
            SidebarAction::OpenFile { path, .. } => {
                self.panel_selection = Some(PanelSelection {
                    path: path.clone(),
                    basis: None,
                });
            }
            SidebarAction::OpenChange { path, area, .. } => {
                self.panel_selection = Some(PanelSelection {
                    path: path.clone(),
                    basis: Some(if *area == ChangeArea::Staged {
                        DiffBasis::HeadToIndex
                    } else {
                        DiffBasis::IndexToWorktree
                    }),
                });
            }
            SidebarAction::OpenBranchFile {
                path,
                base_ref,
                head,
                merge_base,
                ..
            } => {
                self.panel_selection = Some(PanelSelection {
                    path: path.clone(),
                    basis: Some(DiffBasis::MergeBaseToHead {
                        base_ref: base_ref.clone(),
                        head: head.clone(),
                        merge_base: merge_base.clone(),
                    }),
                });
            }
            SidebarAction::OpenCommitFile { oid, path, .. } => {
                self.panel_selection = Some(PanelSelection {
                    path: path.clone(),
                    basis: Some(DiffBasis::CommitToParent {
                        oid: oid.clone(),
                        parent: None,
                    }),
                });
            }
            SidebarAction::CommitMessageChanged { key, message } => {
                self.fill_commit_draft_for(key, message);
            }
            SidebarAction::CommitSubjectEditorCursor { key, cursor } => {
                self.commit_draft_mut_for(key)
                    .subject_composer
                    .0
                    .move_to(*cursor);
            }
            SidebarAction::CommitEditorCursor { key, cursor } => {
                self.commit_draft_mut_for(key).composer.0.move_to(*cursor);
            }
            SidebarAction::CommitSubjectEditorAction { key, action } => {
                self.commit_draft_mut_for(key)
                    .subject_composer
                    .0
                    .perform(action.clone());
                if action.is_edit() {
                    self.revise_commit_draft_for(key);
                    let draft = self.commit_draft_mut_for(key);
                    let text = draft.subject_composer.0.text();
                    draft.subject = text.lines().collect::<Vec<_>>().join(" ");
                    if text.trim_end_matches('\n').contains('\n') {
                        // A pasted message stays a single subject line.
                        draft.subject_composer = CommitComposer(
                            cosmic::iced::widget::text_editor::Content::with_text(&draft.subject),
                        );
                    }
                    draft.message =
                        compose_commit_message(&draft.subject, &draft.composer.0.text());
                }
            }
            SidebarAction::CommitEditorAction { key, action } => {
                self.commit_draft_mut_for(key)
                    .composer
                    .0
                    .perform(action.clone());
                if action.is_edit() {
                    self.revise_commit_draft_for(key);
                    let draft = self.commit_draft_mut_for(key);
                    draft.message =
                        compose_commit_message(&draft.subject, &draft.composer.0.text());
                }
            }
            SidebarAction::AmendChanged { key, amend } => {
                if self.commit_draft_for(key).amend != *amend {
                    self.revise_commit_draft_for(key);
                    self.commit_draft_mut_for(key).amend = *amend;
                }
            }
            SidebarAction::ChangePage { scope, page, .. } => {
                self.change_pages.insert(*scope, *page);
            }
            SidebarAction::RequestDiscard { key, request } => {
                self.discard = Some(DiscardConfirmation {
                    key: key.clone(),
                    request: request.clone(),
                });
            }
            SidebarAction::ConfirmDiscard { .. } | SidebarAction::CancelDiscard => {
                self.discard = None;
            }
            SidebarAction::RequestStageConflictMarkers {
                key,
                selection,
                paths,
            } => {
                // Raised after a task finishes, which may be after the panel
                // moved to another worktree; there it would ask about one
                // the user is not looking at.
                if !self.is_active_worktree(key) {
                    return;
                }
                self.git_confirmation = Some(GitConfirmation::StageConflictMarkers {
                    key: key.clone(),
                    selection: selection.clone(),
                    paths: paths.clone(),
                });
            }
            SidebarAction::RequestAbortOperation { key, kind } => {
                if !self.is_active_worktree(key) {
                    return;
                }
                self.git_confirmation = Some(GitConfirmation::AbortOperation {
                    key: key.clone(),
                    kind: *kind,
                });
            }
            SidebarAction::ConfirmStageConflictMarkers { .. }
            | SidebarAction::ConfirmAbortOperation { .. }
            | SidebarAction::CancelGitConfirmation => {
                self.git_confirmation = None;
            }
            SidebarAction::OpenPublish {
                key,
                branch,
                remotes,
            } => {
                self.publish = Some(PublishDraft::new(key.clone(), branch.clone(), remotes));
            }
            SidebarAction::PublishRemoteChanged { remote, .. } => {
                if let Some(publish) = self.publish.as_mut() {
                    publish.remote.clone_from(remote);
                }
            }
            SidebarAction::PublishBranchChanged { remote_branch, .. } => {
                if let Some(publish) = self.publish.as_mut() {
                    publish.remote_branch.clone_from(remote_branch);
                }
            }
            SidebarAction::CancelPublish | SidebarAction::Push { .. } => self.publish = None,
            SidebarAction::ToggleCheckouts
            | SidebarAction::OpenRepositoryPicker
            | SidebarAction::ActivateRow(_)
            | SidebarAction::ActivatePaletteWorkspace(_)
            | SidebarAction::CancelWorktreeOperation(_)
            | SidebarAction::DismissWorktreeOperation(_)
            | SidebarAction::EditWorktreeOperation(_)
            | SidebarAction::RetryWorktreeOperation(_)
            | SidebarAction::RetryWorktreeDeletion { .. }
            | SidebarAction::RetryChannelDeletion { .. }
            | SidebarAction::DismissWorktreeDeletion { .. }
            | SidebarAction::DismissChannelDeletion { .. }
            | SidebarAction::ProjectCommand { .. }
            | SidebarAction::OpenFileInEditor { .. }
            | SidebarAction::FileCommand { .. }
            | SidebarAction::NewWorktree { .. }
            | SidebarAction::NewChannel { .. }
            | SidebarAction::OpenChannel { .. }
            | SidebarAction::OpenCard { .. }
            | SidebarAction::OpenInNewSlot(_)
            | SidebarAction::OpenPaletteResultInNewSlot(_)
            | SidebarAction::DeleteChannel { .. }
            | SidebarAction::ReorderMember { .. }
            | SidebarAction::ReorderProject { .. }
            | SidebarAction::DragWindow
            | SidebarAction::MaximizeWindow
            | SidebarAction::WindowMenu
            | SidebarAction::Refresh
            | SidebarAction::RefreshProject { .. }
            | SidebarAction::RetryUnavailableProject(_)
            | SidebarAction::RemoveUnavailableProject(_)
            | SidebarAction::RefreshWorktree { .. }
            | SidebarAction::CreatePullRequest { .. }
            | SidebarAction::OpenSettings
            | SidebarAction::OpenAutomations
            | SidebarAction::OpenWork
            | SidebarAction::Stage { .. }
            | SidebarAction::ContinueOperation { .. }
            | SidebarAction::SkipOperation { .. }
            | SidebarAction::ChangeGroup { .. }
            | SidebarAction::Unstage { .. }
            | SidebarAction::Commit { .. }
            | SidebarAction::OpenCommit { .. }
            | SidebarAction::CloseCommit { .. }
            | SidebarAction::ShowMoreCommitFiles { .. }
            | SidebarAction::LoadMoreHistory { .. }
            | SidebarAction::Resize { .. }
            | SidebarAction::ResizeFinished
            | SidebarAction::SelectRows { .. }
            | SidebarAction::NavigateRow { .. }
            | SidebarAction::OpenFirstSearchResult
            | SidebarAction::FocusFirstSearchResult
            | SidebarAction::ScrollProjects(_)
            | SidebarAction::ToggleProjects
            | SidebarAction::RenameChannel(_)
            | SidebarAction::MarkChannelRead(_)
            | SidebarAction::DeleteRow(_)
            | SidebarAction::DeleteSelectedRows
            | SidebarAction::ClearRowSelection => {}
        }
    }
}

/// File operations offered by hosts that enable file management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCommand {
    Rename,
    CopyFile,
    CopyPath,
    CopyRelativePath,
    RevealInFileManager,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeGroupCommand {
    Stage,
    Unstage,
    Discard,
}

/// All sidebar intents. Payloads are self-contained so `app.rs` does not need
/// to recover a path or URL from ephemeral row indexes, and every
/// source-control intent carries the whole [`ActiveWorktreeKey`] so a result
/// arriving after the panel rebound is recognisably stale.
///
/// Not `Eq`: the resize request carries a width, and widths are measurements.
#[derive(Debug, Clone, PartialEq)]
pub enum SidebarAction {
    ChangeGroup {
        key: ActiveWorktreeKey,
        area: ChangeArea,
        command: ChangeGroupCommand,
    },
    ChangePage {
        key: ActiveWorktreeKey,
        scope: ChangeTreeScope,
        page: usize,
    },
    ActivateRow(navigation::Activation),
    ActivatePaletteWorkspace(navigation::Activation),
    NavigateRow {
        row: SelectionRow,
        key: cosmic::iced::keyboard::key::Named,
    },
    OpenFirstSearchResult,
    FocusFirstSearchResult,
    ScrollProjects(f32),
    ToggleProjects,
    RenameChannel(ChannelId),
    MarkChannelRead(ChannelId),
    SelectRows {
        row: SelectionRow,
        intent: SelectionIntent,
    },
    /// Delete or remove one row, confirmed exactly as its context menu is.
    DeleteRow(SelectionRow),
    DeleteSelectedRows,
    ClearRowSelection,
    DragWindow,
    MaximizeWindow,
    WindowMenu,
    ReorderMember {
        project: ProjectId,
        source: SelectionRow,
        before: Option<SelectionRow>,
    },
    ReorderProject {
        project: ProjectId,
        before: Option<ProjectId>,
    },
    ProjectCommand {
        project_id: ProjectId,
        worktree_id: Option<WorktreeId>,
        command: ProjectCommand,
    },
    CancelWorktreeOperation(crate::model::OperationId),
    /// Removes the row of a creation that ended without a worktree.
    DismissWorktreeOperation(crate::model::OperationId),
    /// Reopens a failed creation's input in the create dialog.
    EditWorktreeOperation(crate::model::OperationId),
    /// Runs a failed creation's input again.
    RetryWorktreeOperation(crate::model::OperationId),
    /// Runs a confirmed worktree deletion again after it failed.
    RetryWorktreeDeletion {
        project_id: ProjectId,
        worktree_id: WorktreeId,
    },
    /// Runs a confirmed channel deletion again after it failed.
    RetryChannelDeletion {
        channel_id: ChannelId,
    },
    /// Keeps a worktree whose deletion failed and clears the failure from its
    /// row.
    DismissWorktreeDeletion {
        project_id: ProjectId,
        worktree_id: WorktreeId,
    },
    /// Keeps a channel whose deletion failed and clears the failure from its
    /// row.
    DismissChannelDeletion {
        channel_id: ChannelId,
    },
    SearchChanged(String),
    SetFilter(SidebarFilter),
    /// Drops the rows the Attention list keeps only because they were dealt
    /// with there.
    HideReadAttention,
    /// The pointer came over the project list, or left it. See
    /// [`SidebarState::hover_list`].
    ListHover(bool),
    /// Folds or unfolds the Attention list's "In progress" section.
    ToggleInProgress,
    /// Shows or hides the search controls. Hiding them returns the keyboard
    /// to the search toggle.
    ToggleControls,
    /// A press outside the compact search popover hid it, leaving the
    /// keyboard wherever the press put it.
    CloseControls,
    ToggleProject(ProjectId),
    ToggleWorktrees(ProjectId),
    SetWorktreeDisplay {
        project_id: ProjectId,
        mode: Option<crate::settings::SidebarWorktrees>,
    },
    /// Shows or hides every project's checkouts: switches the default
    /// checkout display between Hidden and the visible mode it last had. The
    /// application owns that setting, so the state applies nothing.
    ToggleCheckouts,
    OpenRepositoryPicker,
    NewChannel {
        project_id: ProjectId,
    },
    OpenChannel {
        channel_id: ChannelId,
    },
    /// Opens the checkout or channel holding a pane, focuses the pane and
    /// reads its update.
    OpenCard {
        card: CardId,
    },
    /// Opens a channel or pane row in a new slot of the workspace,
    /// leaving the slots it shows as they are.
    OpenInNewSlot(SelectionRow),
    /// [`Self::OpenInNewSlot`] for a channel or pane chosen in the command
    /// palette, which stays open with the reason when the slot is refused.
    OpenPaletteResultInNewSlot(SelectionRow),
    /// Asks to delete a channel. The application confirms before removing
    /// anything, because a channel's conversations live nowhere else.
    DeleteChannel {
        channel_id: ChannelId,
    },
    OpenRepository {
        project_id: ProjectId,
        repository: PathBuf,
    },
    OpenWorktree {
        project_id: ProjectId,
        worktree_id: WorktreeId,
        path: PathBuf,
    },
    NewWorktree {
        project_id: ProjectId,
        repository: PathBuf,
    },
    /// Opens the project's PR browser, including PRs without local worktrees.
    BrowsePullRequests {
        project_id: ProjectId,
    },
    /// Opens the pull request using the configured link destination.
    OpenPullRequest {
        project_id: ProjectId,
        number: u64,
        url: Url,
    },
    Refresh,
    /// Reads one project's repository again, leaving every other project's
    /// data alone. `Refresh` re-reads all of them, and `OpenRepository` only
    /// moves the workspace into a project, so neither is what a project that
    /// could not be read has to offer.
    RefreshProject {
        project_id: ProjectId,
        repository: PathBuf,
    },
    /// Reads an unavailable project's checkout again now, rather than when
    /// its backoff next allows. See [`UnavailableProject`].
    RetryUnavailableProject(PathBuf),
    /// Asks to remove an unavailable project from cagents, as a listed
    /// project's Remove does.
    RemoveUnavailableProject(PathBuf),
    CreatePullRequest {
        project_id: ProjectId,
        worktree: Option<PathBuf>,
    },
    OpenSettings,
    OpenAutomations,
    /// Opens the window's Work board.
    OpenWork,

    OpenCommit {
        key: ActiveWorktreeKey,
        oid: Oid,
    },
    CloseCommit {
        key: ActiveWorktreeKey,
    },
    ShowMoreCommitFiles {
        key: ActiveWorktreeKey,
        oid: Oid,
    },
    OpenCommitFile {
        key: ActiveWorktreeKey,
        oid: Oid,
        path: RepoPath,
    },

    // Source-control panel.
    ToggleSection {
        key: ActiveWorktreeKey,
        section: PanelSection,
    },
    /// Compact mode: shows or hides the source-control popover.
    ToggleSourceControlPanel {
        key: ActiveWorktreeKey,
    },
    /// Reloads the bound worktree's snapshot, leaving every other surface
    /// alone.
    RefreshWorktree {
        key: ActiveWorktreeKey,
    },
    ToggleFilesFilter {
        key: ActiveWorktreeKey,
    },
    FilesPage {
        key: ActiveWorktreeKey,
        page: usize,
    },
    FilesQueryChanged {
        key: ActiveWorktreeKey,
        query: String,
    },
    SetChangeListMode {
        key: ActiveWorktreeKey,
        mode: FileListMode,
    },
    SetChangesTab {
        key: ActiveWorktreeKey,
        tab: ChangesTab,
    },
    SetWorktreePanel {
        panel: WorktreePanel,
    },
    OpenFileInEditor {
        key: ActiveWorktreeKey,
        path: RepoPath,
        editor_id: String,
    },
    FileCommand {
        key: ActiveWorktreeKey,
        path: RepoPath,
        command: FileCommand,
    },
    ToggleDirectory {
        key: ActiveWorktreeKey,
        path: RepoPath,
    },
    ToggleChangeDirectory {
        key: ActiveWorktreeKey,
        scope: ChangeTreeScope,
        path: RepoPath,
    },
    /// Opens one tracked file in the worktree's repository card.
    OpenFile {
        key: ActiveWorktreeKey,
        path: RepoPath,
    },
    /// Opens one changed path in the repository card's diff surface, on the
    /// basis the area names.
    OpenChange {
        key: ActiveWorktreeKey,
        path: RepoPath,
        area: ChangeArea,
    },
    /// Opens exactly the committed comparison, including paths absent from disk.
    OpenBranchFile {
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        base_ref: ValidatedRefName,
        head: Oid,
        merge_base: Oid,
    },
    Stage {
        key: ActiveWorktreeKey,
        selection: Vec<PathSelection>,
    },
    Unstage {
        key: ActiveWorktreeKey,
        selection: Vec<PathSelection>,
    },
    /// Raises the confirmation dialog. `request.confirmed` is false here, and
    /// the service rejects an unconfirmed discard, so this can never destroy
    /// anything on its own.
    RequestDiscard {
        key: ActiveWorktreeKey,
        request: DiscardRequest,
    },
    /// The confirmed discard, carrying exactly the request the dialog counted.
    ConfirmDiscard {
        key: ActiveWorktreeKey,
        request: DiscardRequest,
    },
    CancelDiscard,
    /// Raises the confirmation for staging conflicted paths whose files still
    /// hold conflict markers. The application raises it when Git's stage was
    /// refused for exactly that reason.
    RequestStageConflictMarkers {
        key: ActiveWorktreeKey,
        selection: Vec<PathSelection>,
        paths: Vec<RepoPath>,
    },
    /// Stages the confirmed selection, conflict markers and all.
    ConfirmStageConflictMarkers {
        key: ActiveWorktreeKey,
        selection: Vec<PathSelection>,
    },
    /// Raises the confirmation for abandoning the operation in progress.
    RequestAbortOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
    ConfirmAbortOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
    /// Dismisses whichever [`GitConfirmation`] is showing.
    CancelGitConfirmation,
    /// Resumes the rebase, cherry-pick or revert sequence in progress. A
    /// rebase step commits with the panel's commit draft as its message.
    ContinueOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
    /// Drops the cherry-pick, revert or rebase step that left nothing to
    /// commit, and goes on with the rest.
    SkipOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
    CommitMessageChanged {
        key: ActiveWorktreeKey,
        message: String,
    },
    CommitSubjectEditorCursor {
        key: ActiveWorktreeKey,
        cursor: cosmic::iced::widget::text_editor::Cursor,
    },
    CommitEditorCursor {
        key: ActiveWorktreeKey,
        cursor: cosmic::iced::widget::text_editor::Cursor,
    },
    CommitSubjectEditorAction {
        key: ActiveWorktreeKey,
        action: cosmic::iced::widget::text_editor::Action,
    },
    CommitEditorAction {
        key: ActiveWorktreeKey,
        action: cosmic::iced::widget::text_editor::Action,
    },
    AmendChanged {
        key: ActiveWorktreeKey,
        amend: bool,
    },
    Commit {
        key: ActiveWorktreeKey,
        message: String,
        amend: bool,
    },
    Push {
        key: ActiveWorktreeKey,
        branch: ValidatedBranchName,
        target: PushTarget,
    },
    /// Opens the remote picker for a branch with no upstream.
    ///
    /// The configured remotes travel with the intent so the draft can choose
    /// between them itself; see [`PublishDraft::new`].
    OpenPublish {
        key: ActiveWorktreeKey,
        branch: ValidatedBranchName,
        remotes: Vec<String>,
    },
    PublishRemoteChanged {
        key: ActiveWorktreeKey,
        remote: String,
    },
    PublishBranchChanged {
        key: ActiveWorktreeKey,
        remote_branch: String,
    },
    CancelPublish,
    LoadMoreHistory {
        key: ActiveWorktreeKey,
        page: u32,
    },
    /// A width requested by the pane's resize handle, already clamped to the
    /// rendered bounds. Published on every pointer move of a drag, so the
    /// application should apply it and nothing more.
    Resize {
        width: f32,
    },
    /// The end of a resize gesture: the last `Resize` is the one worth
    /// persisting. Keeping the write off the drag spares the settings file one
    /// atomic rewrite per pointer sample.
    ResizeFinished,
}

/// Whether opening search can reveal a focusable input. Compact navigation
/// uses a popover so the rail never squeezes a text input into its icon width.
pub fn search_is_reachable(model: &SidebarModel, _mode: SidebarMode) -> bool {
    model.has_project_rows()
}

pub fn search_focus_id() -> Id {
    stable_id("search")
}

/// Closing search returns to the control that opens it in both densities.
pub fn search_toggle_focus_id() -> Id {
    stable_id("toggle-controls")
}

/// Hiding read Attention rows removes the control that did it, so focus
/// returns to the filter those rows were kept for, in both densities.
pub fn attention_filter_focus_id() -> Id {
    stable_id("filter.attention")
}

/// The focus target of the pane's resize handle.
pub fn resize_handle_id() -> Id {
    stable_id("resize-handle")
}

/// Returns the rendered pane width. Persisted expanded widths are constrained
/// to the workbench range even when an older settings file contains a broader
/// backend-valid value.
pub fn effective_width(mode: SidebarMode, persisted_width: f32) -> f32 {
    if mode == SidebarMode::Compact {
        COMPACT_WIDTH
    } else {
        clamp_expanded_width(persisted_width)
    }
}

/// Constrains a requested expanded width to the pane's rendered bounds.
pub fn clamp_expanded_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(EXPANDED_WIDTH_MIN, EXPANDED_WIDTH_MAX)
    } else {
        DEFAULT_EXPANDED_WIDTH
    }
}

fn sidebar_scroll_direction() -> cosmic::iced::widget::scrollable::Direction {
    cosmic::iced::widget::scrollable::Direction::Vertical(design::scrollbar())
}

/// The left project/worktree navigation.
///
/// `modal_open` says a dialog is on screen. The dialog is an overlay, so a
/// keystroke it does not consume still reaches this pane, and the pane still
/// holds whatever focus it had when the dialog opened - libcosmic's modal
/// popover declines to deliver a focus operation to the content beneath it, so
/// that focus cannot be moved away while the dialog is up. Every surface below
/// is handed the bit, and every command any of them mounts is withheld by
/// [`gated`] while it is set: the application refuses a pane action for as long
/// as a modal is up, so a control that still published one would report itself
/// enabled, take the press, and do nothing.
pub fn view<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    view_inner(
        model,
        state,
        mode,
        persisted_width,
        modal_open,
        &crate::settings::KeyboardShortcuts::default(),
        WindowCorner::default(),
    )
}

#[cfg(test)]
thread_local! {
    /// How many times the navigation list props compared every project.
    static PROJECT_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Wrapper around `SharedRevisioned<Vec<SidebarProject>>` that checks revision
/// or pointer identity in O(1) and counts fallback content comparisons in
/// tests.
#[derive(Debug, Clone)]
struct ProjectsProp(SharedRevisioned<Vec<SidebarProject>>);

impl PartialEq for ProjectsProp {
    fn eq(&self, other: &Self) -> bool {
        SharedRevisioned::same_revision_or_ptr(&self.0, &other.0) || {
            #[cfg(test)]
            PROJECT_COMPARISONS.with(|count| count.set(count.get() + 1));
            *self.0 == *other.0
        }
    }
}

impl Eq for ProjectsProp {}

/// Wrapper around [`SharedRevisioned<T>`] whose [`PartialEq`] checks revision
/// or pointer identity in O(1) before falling back to content equality.
/// Enables `#[derive(PartialEq, Eq)]` on [`SidebarProjectsProps`] so any future
/// field is automatically included in cache invalidation by the compiler.
#[derive(Debug, Clone)]
struct FastEq<T>(SharedRevisioned<T>);

impl<T: Eq> PartialEq for FastEq<T> {
    fn eq(&self, other: &Self) -> bool {
        SharedRevisioned::same_revision_or_eq(&self.0, &other.0)
    }
}

impl<T: Eq> Eq for FastEq<T> {}

impl<T> std::ops::Deref for FastEq<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// Every input read by [`build_project_list`].
///
/// File trees, history and commit composers belong to the source-control panel,
/// which is rendered separately. Passing only this owned value to
/// [`crate::retained_subtree::view_pure`] ensures the compiler enforces that
/// [`build_project_list`] cannot read any field of [`SidebarModel`] or
/// [`SidebarState`] outside what participates in invalidation.
///
/// Fields are ordered cheapest-first so derived [`PartialEq`] short-circuits
/// before inspecting `projects`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SidebarProjectsProps {
    compact: bool,
    modal_open: bool,
    drawn_followed_card: Option<CardId>,
    device: Option<String>,
    nav: FastEq<NavigationListState>,
    unavailable_projects: FastEq<Vec<UnavailableProject>>,
    project_ranks: FastEq<HashMap<PathBuf, usize>>,
    external_editors: FastEq<Vec<SidebarEditor>>,
    projects: ProjectsProp,
}

impl SidebarProjectsProps {
    fn capture(
        model: &SidebarModel,
        state: &SidebarState,
        compact: bool,
        modal_open: bool,
    ) -> Self {
        Self {
            compact,
            modal_open,
            drawn_followed_card: state.drawn_followed_card(),
            device: model.device.clone(),
            nav: FastEq(state.nav.clone()),
            unavailable_projects: FastEq(model.unavailable_projects.clone()),
            project_ranks: FastEq(model.project_ranks.clone()),
            external_editors: FastEq(model.external_editors.clone()),
            projects: ProjectsProp(model.projects.clone()),
        }
    }

    fn project_menus(&self) -> ProjectMenus<'_> {
        ProjectMenus {
            editors: &self.external_editors,
            device: self.device.as_deref(),
        }
    }

    fn interleave_unavailable<'a, P>(
        &self,
        projects: impl IntoIterator<Item = P>,
        repository: impl Fn(&P) -> &Path,
        unavailable: Vec<&'a UnavailableProject>,
    ) -> Vec<ListedRow<'a, P>> {
        interleave_unavailable(&self.project_ranks, projects, repository, unavailable)
    }
}

/// The pane's top-left corner is the window's, so the pane draws it as the
/// window does and leaves room for anything the system draws over it.
pub fn view_in_window<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
    corner: WindowCorner,
) -> Element<'a, SidebarAction> {
    view_inner(
        model,
        state,
        mode,
        persisted_width,
        modal_open,
        shortcuts,
        corner,
    )
}

/// How the window draws the corner the pane shares with it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WindowCorner {
    /// The window draws rounded corners, as a floating window does and a
    /// maximized or tiled one does not.
    pub rounded: bool,
    /// The system's window controls over the corner, as macOS's traffic
    /// lights are.
    pub controls: Option<WindowControls>,
}

/// The region the system's window controls take in a top corner of the
/// window, measured from that corner and including their margin to whatever
/// follows them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowControls {
    pub width: f32,
    pub height: f32,
    pub edge: WindowControlsEdge,
}

/// The top corner holding the window controls: the leading one, beside this
/// pane, unless a right-to-left system puts them at the trailing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowControlsEdge {
    Leading,
    Trailing,
}

fn view_inner<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
    corner: WindowCorner,
) -> Element<'a, SidebarAction> {
    let compact = mode == SidebarMode::Compact;
    let width = effective_width(mode, persisted_width);
    let loading = matches!(&model.data_state, SidebarDataState::Loading);
    let header_loading = loading && model.has_project_rows();
    let mut content = widget::column::with_capacity(7)
        .push(
            widget::container(utilities(
                compact,
                modal_open,
                state.automation_attention,
                shortcuts,
                corner
                    .controls
                    .filter(|controls| controls.edge == WindowControlsEdge::Leading),
            ))
            .padding([0.0, space::XS]),
        )
        // The rule beneath the header runs on from the window's, across
        // the pane's own layer.
        .push(design::window_horizontal_rule())
        .push(
            widget::container(header(
                model,
                state,
                compact,
                header_loading,
                modal_open,
                shortcuts,
            ))
            .padding([0.0, space::XS]),
        );

    if !compact && state.nav.controls_expanded && search_is_reachable(model, mode) {
        content = content.push(
            widget::container(search(state, modal_open))
                .class(theme::Container::Primary)
                // The field's edges are the rows' highlight edges below
                // it, which keep the scrollbar's rail at their end.
                .padding(design::with_vertical_rail(Padding::from([
                    space::S,
                    ROW_GUTTER,
                ]))),
        );
    }

    // Rows hold still while the pointer rests on the list; see `ListHold`.
    content = content.push(crate::interaction::hover_region(
        widget::container(
            if model.has_project_rows() && !matches!(model.data_state, SidebarDataState::Error(_)) {
                crate::retained_subtree::view_pure(
                    SidebarProjectsProps::capture(model, state, compact, modal_open),
                    build_project_list,
                )
            } else {
                body(model, state, compact, modal_open)
            },
        )
        .width(Length::Fill)
        .height(Length::Fill),
        state.list_held(),
        SidebarAction::ListHover,
    ));
    content = content.width(Length::Fill).height(Length::Fill);

    design::docked_primary_layer(
        crate::interaction::layer(
            widget::container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            // The pane's fill sets it apart from the content, as the
            // inspector's does, so its edge draws no rule at rest. The compact
            // rail has one width, so its edge has no handle either: a drag
            // there would silently retune a width the rail does not render.
            widget::container(if compact {
                Element::from(cosmic::iced::widget::Space::new())
            } else {
                resize_handle(width, modal_open).into()
            })
            .align_x(Alignment::End)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        ),
        corner.rounded,
    )
    .width(Length::Fixed(width))
    .height(Length::Fill)
    .into()
}

fn header<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
    loading: bool,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> Element<'a, SidebarAction> {
    let mut actions: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(5);
    if !model.projects.is_empty() {
        let attention = state.nav.filter == SidebarFilter::Attention;
        actions.push(
            crate::ui_controls::icon_button(
                Icon::Attention,
                // One chord turns the filter on and off, so it shows with
                // either name.
                crate::workspace_widget::shortcut_tooltip_named(
                    crate::workspace_widget::GlobalShortcut::FilterAttention,
                    shortcuts,
                    if attention {
                        "Show all projects"
                    } else {
                        "Show projects needing attention"
                    },
                ),
            )
            .name("Show projects needing attention")
            .pressed(attention)
            .id(attention_filter_focus_id())
            .on_press_maybe(gated(
                SidebarAction::SetFilter(if attention {
                    SidebarFilter::All
                } else {
                    SidebarFilter::Attention
                }),
                modal_open,
            ))
            .into(),
        );
        if !state.nav.checkouts_withheld {
            actions.push(checkouts_toggle(state, modal_open, shortcuts));
        }
    }
    if model.has_project_rows() {
        let selected = search_toggle_lit(state);
        let search_button: Element<'a, SidebarAction> = crate::ui_controls::icon_button(
            Icon::Search,
            // Closing the controls also ends the search, so say so.
            if state.nav.controls_expanded && state.has_search_query() {
                crate::interaction::TipBody::from("Close and clear search")
            } else {
                crate::workspace_widget::shortcut_tooltip(
                    crate::workspace_widget::GlobalShortcut::FocusProjectSearch,
                    shortcuts,
                )
                .into()
            },
        )
        .name("Search projects")
        .pressed(selected)
        .id(search_toggle_focus_id())
        .on_press_maybe(gated(SidebarAction::ToggleControls, modal_open))
        .into();
        if compact {
            actions.push(crate::ui_controls::popover(
                search_button,
                (state.nav.controls_expanded && !modal_open).then(|| {
                    widget::container(search(state, false))
                        .width(DEFAULT_EXPANDED_WIDTH)
                        .into()
                }),
                widget::popover::Position::Point(cosmic::iced::Point::new(COMPACT_WIDTH, 0.0)),
                // Escape hides it as the toggle does, back on the toggle.
                crate::ui_controls::Close::new(
                    SidebarAction::CloseControls,
                    search_toggle_focus_id(),
                    |_| SidebarAction::ToggleControls,
                ),
            ));
        } else {
            actions.push(search_button);
        }
    }
    actions.push(icon_action(
        Icon::Plus,
        crate::workspace_widget::shortcut_tooltip(
            crate::workspace_widget::GlobalShortcut::OpenProject,
            shortcuts,
        ),
        gated(SidebarAction::OpenRepositoryPicker, modal_open),
        stable_id("open-repository"),
    ));
    if compact {
        return window_gestures(
            widget::column::with_children(actions)
                .align_x(Alignment::Center)
                .padding([space::XS, 0.0])
                .spacing(space::XS)
                .width(Length::Fill),
        );
    }

    let mut children: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(7);
    children.push(design::heading("Projects").into());
    children.push(
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .into(),
    );
    if loading {
        children.push(crate::ui_controls::activity_spinner(
            f32::from(ROW_ICON_SIZE),
            design::muted_icon_color,
        ));
    }
    children.extend(actions);

    let header = widget::row::with_children(children)
        .align_y(Alignment::Center)
        .spacing(space::XXS)
        .padding([0.0, space::XS])
        .height(Length::Fixed(HEADER_HEIGHT))
        .width(Length::Fill);
    window_gestures(header)
}

pub fn checkouts_toggle_focus_id() -> Id {
    stable_id("sidebar.checkouts")
}

/// The checkouts toggle's accessible name, whatever its state.
const CHECKOUTS_TOGGLE_NAME: &str = "Show checkouts";

/// Shows or hides every project's checkouts, which start hidden. It is lit
/// and pressed while they show, like any toggle that turns something on;
/// its name stays fixed and the tooltip says what a press does. Hiding them
/// by default overrides each project's own mode, so showing them is said to
/// apply in every project, as the project menu says it.
///
/// Only the All view lists checkouts: Attention names panes instead. The
/// setting persists, so the toggle stays live elsewhere and its tooltip
/// names the view it changes.
fn checkouts_toggle(
    state: &SidebarState,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> Element<'static, SidebarAction> {
    let shown = state.nav.sidebar_worktrees.shows_checkouts();
    crate::ui_controls::icon_button(
        worktree_icon(),
        crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ToggleCheckouts,
            shortcuts,
            checkouts_toggle_tooltip(state),
        ),
    )
    .name(CHECKOUTS_TOGGLE_NAME)
    .pressed(shown)
    .id(checkouts_toggle_focus_id())
    .on_press_maybe(gated(SidebarAction::ToggleCheckouts, modal_open))
    .into()
}

/// What pressing the checkouts toggle does, in the view it changes.
fn checkouts_toggle_tooltip(state: &SidebarState) -> &'static str {
    let shown = state.nav.sidebar_worktrees.shows_checkouts();
    match (shown, state.nav.filter == SidebarFilter::All) {
        (false, true) => "Show checkouts in every project",
        (true, true) => "Hide checkouts",
        (false, false) => "Show checkouts in the All view",
        (true, false) => "Hide checkouts in the All view",
    }
}

/// The search toggle is lit whenever the controls narrow the list, not only
/// while they show, so an active search can never pass for the full list.
fn search_toggle_lit(state: &SidebarState) -> bool {
    state.nav.controls_expanded || state.has_search_query()
}

/// The pane's top strip is part of the titlebar.
///
/// The window is undecorated, so every strip of chrome along the top edge owes
/// the user drag, double-click-maximize and the window menu - `native_header`
/// attaches all three beside this pane, and the compact rail is as much of a
/// titlebar as the expanded header is. These stay live while a dialog is up:
/// moving or maximizing the window is not a pane command, and [`gated`]'s
/// reasoning - that a command the application refuses must not report itself
/// enabled - does not reach them.
fn window_gestures<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    widget::mouse_area(content)
        .on_drag(SidebarAction::DragWindow)
        .on_double_press(SidebarAction::MaximizeWindow)
        .on_right_press(SidebarAction::WindowMenu)
        .into()
}

pub fn selected_project<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
) -> Option<&'a SidebarProject> {
    let project_id = state
        .nav
        .followed_worktree
        .as_ref()
        .map(|key| key.project_id)
        .or_else(|| {
            state.nav.selection.map(|selection| match selection {
                SidebarSelection::Project(project_id)
                | SidebarSelection::Worktree { project_id, .. }
                | SidebarSelection::PullRequest { project_id, .. } => project_id,
            })
        })?;
    model
        .projects
        .iter()
        .find(|project| project.id == project_id)
}

/// Identifies which surface mounts a source-control panel so multiple open
/// inspectors showing the same worktree never claim the same `widget::Id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelScope {
    /// Standalone or rail panel, using canonical `sidebar.*` widget IDs.
    #[default]
    Standalone,
    /// A specific pane's inspector, scoping every widget ID to that pane.
    Pane(CardId),
}

impl PanelScope {
    fn id(self, canonical: &Id, kind: &str, suffix: impl std::fmt::Display) -> Id {
        match self {
            Self::Standalone => canonical.clone(),
            Self::Pane(card) => Id::new(format!("card.{card}.sidebar.{kind}.{suffix}")),
        }
    }

    fn entity(self, kind: &str, suffix: impl std::fmt::Display) -> Id {
        match self {
            Self::Standalone => entity_id(kind, suffix),
            Self::Pane(card) => Id::new(format!("card.{card}.sidebar.{kind}.{suffix}")),
        }
    }
}

pub fn files_scroll_id(key: &ActiveWorktreeKey) -> Id {
    files_scroll_id_for(PanelScope::Standalone, key)
}

pub fn files_scroll_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.scroll", key.worktree_id)
}

/// The Files view at its natural height in the inspector's card, from its
/// filter down to its last row, which the card scrolls as a whole.
pub fn files_block_id(key: &ActiveWorktreeKey) -> Id {
    files_block_id_for(PanelScope::Standalone, key)
}

pub fn files_block_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.block", key.worktree_id)
}

pub fn files_filter_focus_id(key: &ActiveWorktreeKey) -> Id {
    files_filter_focus_id_for(PanelScope::Standalone, key)
}

pub fn files_filter_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.query", key.worktree_id)
}

/// The publish form's remote branch field, which takes focus as the form
/// opens.
pub fn publish_branch_focus_id(key: &ActiveWorktreeKey) -> Id {
    publish_branch_focus_id_for(PanelScope::Standalone, key)
}

pub fn publish_branch_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.publish.branch", key.worktree_id)
}

/// The pane's first row, which on macOS shares the window's top-left corner
/// with the traffic lights: the expanded row starts after them, and the
/// rail, too narrow for them, starts below them.
fn utilities<'a>(
    compact: bool,
    modal_open: bool,
    automation_attention: usize,
    shortcuts: &crate::settings::KeyboardShortcuts,
    controls: Option<WindowControls>,
) -> Element<'a, SidebarAction> {
    // The container around this row and the row itself each pad by XS.
    let inset = |extent: f32, padding: f32| (extent - padding).max(0.0);
    let toggle = crate::ui_controls::icon_button(
        Icon::Sidebar,
        crate::workspace_widget::shortcut_tooltip(
            crate::workspace_widget::GlobalShortcut::ToggleProjects,
            shortcuts,
        ),
    )
    .on_press_maybe(gated(SidebarAction::ToggleProjects, modal_open))
    .id(Id::new("command.toggle-projects"))
    .into();
    let [settings, automations, work] =
        utility_controls(modal_open, automation_attention, Some(shortcuts));
    if compact {
        let children: Vec<Element<'a, SidebarAction>> = vec![toggle, settings, automations, work];
        let rail = widget::column::with_children(children)
            .align_x(Alignment::Center)
            .spacing(space::XS)
            .padding(space::XS)
            .width(Length::Fill);
        return match controls {
            Some(controls) => widget::column::with_children(vec![
                window_gestures(
                    cosmic::iced::widget::Space::new()
                        .width(Length::Fill)
                        .height(inset(controls.height, space::XS)),
                ),
                rail.into(),
            ])
            .into(),
            None => rail.into(),
        };
    }
    // The row's spacing also follows the space kept for the controls.
    let leading = controls.map(|controls| {
        cosmic::iced::widget::Space::new()
            .width(inset(controls.width, 2.0 * space::XS + space::XXS))
            .into()
    });
    window_gestures(
        widget::row::with_children(
            leading
                .into_iter()
                .chain([
                    settings,
                    automations,
                    work,
                    cosmic::iced::widget::Space::new()
                        .width(Length::Fill)
                        .into(),
                    toggle,
                ])
                .collect::<Vec<_>>(),
        )
        .align_y(Alignment::Center)
        .spacing(space::XXS)
        .padding([0.0, space::XS])
        .height(Length::Fixed(HEADER_HEIGHT))
        .width(Length::Fill),
    )
}

fn utility_controls<'a>(
    modal_open: bool,
    automation_attention: usize,
    shortcuts: Option<&crate::settings::KeyboardShortcuts>,
) -> [Element<'a, SidebarAction>; 3] {
    let label = shortcuts.map_or_else(
        || crate::interaction::TipBody::from("Settings"),
        |shortcuts| {
            crate::workspace_widget::shortcut_tooltip(
                crate::workspace_widget::GlobalShortcut::OpenSettings,
                shortcuts,
            )
            .into()
        },
    );
    let settings: Element<'a, SidebarAction> =
        crate::ui_controls::icon_button(Icon::Settings, label)
            .on_press_maybe(gated(SidebarAction::OpenSettings, modal_open))
            .id(stable_id("settings"))
            .into();
    let automations = crate::ui_controls::counted(
        crate::ui_controls::icon_button(Icon::Alarm, automations_label(automation_attention))
            .on_press_maybe(gated(SidebarAction::OpenAutomations, modal_open))
            .id(stable_id("automations")),
        automation_attention,
    );
    let work = crate::ui_controls::icon_button(Icon::Board, "Work board")
        .on_press_maybe(gated(SidebarAction::OpenWork, modal_open))
        .id(stable_id("work"))
        .into();
    [settings, automations, work]
}

/// The Automations control's name, with the count its badge shows.
fn automations_label(paused: usize) -> String {
    match paused {
        0 => "Automations".to_owned(),
        count => format!("Automations, {count} paused until you act"),
    }
}

// The standalone editor still mounts its utility controls below its file pane.
fn footer<'a>(compact: bool, modal_open: bool) -> Element<'a, SidebarAction> {
    let [settings, automations, work] = utility_controls(modal_open, 0, None);
    if compact {
        widget::column::with_children(vec![work, automations, settings])
            .align_x(Alignment::Center)
            .spacing(space::XS)
            .padding(space::XS)
            .width(Length::Fill)
            .into()
    } else {
        widget::row::with_children(vec![work, automations, settings])
            .align_y(Alignment::Center)
            .padding(space::XS)
            .width(Length::Fill)
            .into()
    }
}

/// The project filter input.
///
/// A text input with no `on_input` is disabled, which is what standing it down
/// means here: the pane keeps the focus it held when the dialog opened, so a
/// keystroke the overlay does not consume would otherwise still be typed into
/// this box.
fn search<'a>(state: &'a SidebarState, modal_open: bool) -> Element<'a, SidebarAction> {
    let width = Length::Fill;
    let mut input =
        crate::ui_controls::field::search("Search projects, branches, channels", &state.nav.query)
            // The rows' inset rather than the list grid's, so the field's
            // placeholder starts on the rows' label column. COSMIC keeps 8px
            // between a field's glyph and its text, where the rows keep 4px
            // after a wider icon column, so the glyph's centre sits 2px
            // before the row icons' centres; the text lines up exactly.
            .padding([crate::ui_controls::field::INSET_Y, ROW_GUTTER])
            .width(width);
    if !modal_open {
        input = input
            .on_input(SidebarAction::SearchChanged)
            .on_submit(|_| SidebarAction::OpenFirstSearchResult);
        if !state.nav.query.is_empty() {
            input = input.trailing_icon(crate::ui_controls::field::clear(
                SidebarAction::SearchChanged(String::new()),
            ));
        }
    }
    RowInteraction::search(input.id(search_focus_id()).into(), !modal_open)
}

fn body<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    match &model.data_state {
        SidebarDataState::Loading => loading(),
        SidebarDataState::Error(message) => error(message, compact, modal_open),
        SidebarDataState::Ready => build_project_list(&SidebarProjectsProps::capture(
            model, state, compact, modal_open,
        )),
    }
}

/// The scrollable project list. `responsive` is avoided here because it does
/// not forward child accessibility nodes, and every row in this list is a
/// named a11y target.
///
/// Pure function taking only [`SidebarProjectsProps`] so
/// [`crate::retained_subtree::view_pure`] enforces at compile time that every
/// state read here participates in cache invalidation.
fn build_project_list(props: &SidebarProjectsProps) -> Element<'static, SidebarAction> {
    let nav = &props.nav;
    let compact = props.compact;
    let modal_open = props.modal_open;
    let projects = filtered_projects(
        &props.projects.0,
        props.project_menus(),
        nav,
        props.drawn_followed_card,
        compact,
    );
    let query = project_filter_query(nav, compact);
    let unavailable = props
        .unavailable_projects
        .iter()
        .filter(|project| {
            query.is_empty()
                || search_score(&fold(&project.name), query.as_ref()).is_some()
                || search_score(&fold(&project.repository.to_string_lossy()), query.as_ref())
                    .is_some()
        })
        .collect::<Vec<_>>();
    let in_progress = in_progress_rows(&props.projects.0, nav, compact);
    let in_progress = (!in_progress.is_empty()).then(|| {
        in_progress_section(
            &in_progress,
            nav,
            props.drawn_followed_card,
            compact,
            modal_open,
        )
    });
    let sticky_viewport = row_interaction::StickyViewport::default();
    if projects.is_empty() && unavailable.is_empty() {
        let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
        return project_scroll(
            match in_progress {
                Some(in_progress) => {
                    let in_progress = widget::container(in_progress)
                        .padding(RowGrid::list_padding(compact))
                        .width(Length::Fill)
                        .into();
                    if searching {
                        // The search matched, just nothing that needs the user:
                        // "No matches" above the matches would contradict them.
                        in_progress
                    } else {
                        // Nothing needs the user, though agents are still at work.
                        widget::column::with_children(vec![
                            empty(nav, compact, modal_open),
                            in_progress,
                        ])
                        .into()
                    }
                }
                None => empty(nav, compact, modal_open),
            },
            nav.filter,
            sticky_viewport,
        );
    }

    // Search results are revealed while their input is available, including
    // the compact popover. Otherwise preserve explicit project collapses.
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let selection = nav.drawn_selection();
    let rows = projects.len() + unavailable.len();
    let mut column =
        widget::column::with_capacity(rows).spacing(if compact { space::XS } else { space::S });
    let mut ids = Vec::with_capacity(rows);
    let rows = if query.is_empty() {
        props.interleave_unavailable(
            &projects,
            |project| &project.project.repository,
            unavailable,
        )
    } else {
        // Search results follow their score; ranks would scatter the
        // unavailable matches among them, so they follow the rest.
        projects
            .iter()
            .map(ListedRow::Project)
            .chain(unavailable.into_iter().map(ListedRow::Unavailable))
            .collect()
    };
    for row in rows {
        match row {
            ListedRow::Project(project) => {
                let project_id = project.project.id;
                column = column.push(project_view(
                    project,
                    searching || !nav.collapsed_projects.contains(&project_id),
                    compact,
                    selection,
                    modal_open,
                    sticky_viewport.clone(),
                ));
                ids.push(Some(project_id));
            }
            ListedRow::Unavailable(row) => {
                column = column.push(unavailable_project(
                    row,
                    nav,
                    compact,
                    modal_open,
                    sticky_viewport.clone(),
                ));
                ids.push(None);
            }
        }
    }

    let mut column = RowInteraction::projects(
        column.into(),
        ids,
        !modal_open && !compact,
        sticky_viewport.clone(),
    );
    // Under the pointer, the control neither comes nor goes: it would move
    // the In progress rows below it.
    if nav
        .list_hold
        .get()
        .map_or(lists_kept_attention_rows(&projects), |hold| hold.hide_read)
    {
        column =
            widget::column::with_children(vec![column, hide_read_attention(compact, modal_open)])
                .spacing(space::XS)
                .into();
    }
    if let Some(in_progress) = in_progress {
        column = widget::column::with_children(vec![column, in_progress])
            .spacing(if compact { space::XS } else { space::S })
            .into();
    }
    project_scroll(
        widget::container(column)
            .padding(RowGrid::list_padding(compact))
            .width(Length::Fill)
            .into(),
        nav.filter,
        sticky_viewport,
    )
}

/// Whether the Attention list holds a row only because it was dealt with
/// there and has not needed attention since.
fn lists_kept_attention_rows(projects: &[FilteredProject<'_>]) -> bool {
    projects.iter().any(|project| {
        project
            .channels
            .iter()
            .any(|channel| project.nav.channel_listing(channel) != Listing::Live)
            || project
                .cards
                .iter()
                .any(|card| project.nav.card_listing(card) != Listing::Live)
    })
}

/// The Attention list keeps rows the user dealt with where they were, so
/// working down it never moves it. This is how the user asks for the list
/// without them. It closes the list rather than heading it: appearing above
/// the rows on the first read would push every row down, the very move the
/// kept rows avoid. It names no count: a search or a collapsed project can
/// hide kept rows that hiding still drops. Its name extends the visible
/// "Hide read" to say it drops handled rows too, keeping the label within it.
fn hide_read_attention(compact: bool, modal_open: bool) -> Element<'static, SidebarAction> {
    let action = gated(SidebarAction::HideReadAttention, modal_open);
    let id = stable_id("attention.hide_read");
    if compact {
        return icon_action(Icon::Hide, "Hide read and handled rows", action, id);
    }
    widget::container(
        crate::ui_controls::button::quiet("Hide read")
            .name("Hide read and handled rows")
            .on_press_maybe(action)
            .id(id),
    )
    .padding([space::XS, space::M])
    .width(Length::Fill)
    .into()
}

fn project_scroll(
    content: Element<'_, SidebarAction>,
    filter: SidebarFilter,
    viewport: row_interaction::StickyViewport,
) -> Element<'_, SidebarAction> {
    // Rows passing either edge fade into the pane, but while a project
    // header is pinned the top edge is the header's, which fades what passes
    // under it. The fade wraps the filtered scroll, whose direct child must
    // stay the scrollable: it swaps that child's state between filters.
    crate::interaction::overflow_fade_y_under_headers(
        RowInteraction::filtered_scroll(
            widget::scrollable(content)
                .id(stable_id("projects.scroll"))
                .direction(sidebar_scroll_direction())
                .class(cosmic::style::iced::Scrollable::Minimal)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            filter,
            viewport,
        ),
        pane_fill,
    )
}

/// The fill of a pinned project header, which hides the rows passing under
/// it: opaque even when the pane itself is translucent.
fn pinned_header_fill(theme: &cosmic::Theme) -> cosmic::iced::Color {
    cosmic::iced::Color::from(theme.cosmic().primary(false).base)
}

/// The pane's own fill, as [`crate::design::docked_primary`] draws it, which
/// rows passing an edge of the list fade into.
fn pane_fill(theme: &cosmic::Theme) -> cosmic::iced::Color {
    cosmic::iced::Color::from(theme.cosmic().primary(theme.transparent).base)
}

fn loading() -> Element<'static, SidebarAction> {
    let content = widget::column::with_children(vec![crate::ui_controls::activity_spinner(
        f32::from(STATUS_ICON_SIZE),
        design::accent_color,
    )])
    .align_x(Alignment::Center)
    .spacing(space::S);
    widget::container(content)
        .center(Length::Fill)
        .padding(space::M)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn error<'a>(message: &'a str, compact: bool, modal_open: bool) -> Element<'a, SidebarAction> {
    if compact {
        return widget::container(
            widget::column::with_children(vec![
                Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
                icon_action(
                    Icon::Refresh,
                    format!("Couldn't load projects. {message}. Try again"),
                    gated(SidebarAction::Refresh, modal_open),
                    stable_id("error.retry"),
                ),
            ])
            .spacing(space::S)
            .align_x(Alignment::Center),
        )
        .center(Length::Fill)
        .height(Length::Fill)
        .into();
    }
    widget::container(
        widget::column::with_children(vec![
            Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
            design::heading("Couldn’t load projects").into(),
            design::caption(message)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            crate::ui_controls::button::secondary("Try again")
                .id(stable_id("error.retry"))
                .on_press_maybe(gated(SidebarAction::Refresh, modal_open))
                .into(),
        ])
        .align_x(Alignment::Center)
        .spacing(space::S),
    )
    .center(Length::Fill)
    .padding(space::L)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn empty(
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let (icon_name, title, detail, action_label, action) = if searching {
        (
            Icon::Search,
            "No matches",
            "Try a different project, branch, or path.",
            "Clear search",
            SidebarAction::SearchChanged(String::new()),
        )
    } else {
        match nav.filter {
            SidebarFilter::All => (
                Icon::OpenFolder,
                "No projects",
                "Open a folder to add a project.",
                "Open folder",
                SidebarAction::OpenRepositoryPicker,
            ),
            SidebarFilter::Attention => (
                Icon::Check,
                "No unread updates",
                "No panes currently need your attention.",
                "Show all",
                SidebarAction::SetFilter(SidebarFilter::All),
            ),
        }
    };
    if compact {
        return icon_action(
            icon_name,
            format!("{title}. {detail} {action_label}"),
            gated(action, modal_open),
            stable_id("empty.action"),
        );
    }
    let action_icon = if searching {
        Icon::Clear
    } else if nav.filter == SidebarFilter::All {
        Icon::OpenFolder
    } else {
        Icon::Tree
    };
    let action_button =
        crate::ui_controls::icon_button(action_icon, format!("{action_label} · {detail}"))
            .on_press_maybe(gated(action, modal_open))
            .id(stable_id("empty.action"));
    widget::container(
        widget::row::with_children(vec![
            design::caption(title).width(Length::Fill).into(),
            action_button.into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .padding(space::M)
    .width(Length::Fill)
    .into()
}

/// Which of the two grids a navigation row sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    /// A project header. It owns the group's disclosure and "new …" commands,
    /// so it reserves room for those instead of a live indicator.
    Project,
    /// A row inside a project: a channel, a worktree, or one of the rail's
    /// "new …" actions.
    Child,
}

/// The content grid every sidebar navigation row is laid out on.
///
/// Projects, channels, worktrees and "new …" actions used to be four
/// independent layout paths: one boxed its icon in a fixed slot while the next
/// let a glyph size itself, one reserved its trailing controls while the next
/// pushed a badge only while an agent happened to be working. Adjacent labels
/// therefore started at three different x positions, and a rail row moved
/// sideways whenever a spinner appeared. Every row is built from this type, so
/// the grid can only move as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowGrid {
    kind: RowKind,
    /// The rail renders one centred glyph per row, with its status pinned to
    /// the glyph's corners; see [`rail`].
    compact: bool,
}

/// One row's content while its slots are being filled.
type RowContent<'a> = widget::Row<'a, SidebarAction, cosmic::Theme, cosmic::Renderer>;

impl RowGrid {
    const fn project(compact: bool) -> Self {
        Self {
            kind: RowKind::Project,
            compact,
        }
    }

    const fn child(compact: bool) -> Self {
        Self {
            kind: RowKind::Child,
            compact,
        }
    }

    fn gutter(self) -> f32 {
        if self.compact { 0.0 } else { ROW_GUTTER }
    }

    fn height(self) -> f32 {
        match self.kind {
            RowKind::Project => PROJECT_HEADER_HEIGHT,
            RowKind::Child => WORKTREE_ROW_HEIGHT,
        }
    }

    /// The scroll viewport's own inset, rail included.
    ///
    /// The rail belongs to the content inside the viewport rather than to a
    /// container around the scrollable: an outer gutter moves the thumb along
    /// with the content and leaves the two touching exactly as before. The
    /// compact rail mirrors the scrollbar's rail on the left, which leaves
    /// exactly [`rail::CELL_WIDTH`] centred in the pane.
    fn list_padding(compact: bool) -> Padding {
        design::with_vertical_rail(if compact {
            Padding {
                top: ROW_GUTTER,
                right: 0.0,
                bottom: ROW_GUTTER,
                left: design::SCROLLBAR_GUTTER,
            }
        } else {
            Padding::from(space::XS)
        })
    }

    /// Leading icon slot, then the label across the rest of the row, ended
    /// by the live indicator while there is one.
    ///
    /// Durable badges - primary, detached, locked, dirty, checks - are pushed
    /// after this and inherit the gutter: they are facts about a worktree
    /// rather than live activity, so they neither compete with the indicator
    /// nor move when an agent wakes up.
    fn content<'a>(
        self,
        icon: impl Into<Element<'a, SidebarAction>>,
        label: Option<Element<'a, SidebarAction>>,
        status: Option<Element<'a, SidebarAction>>,
    ) -> RowContent<'a> {
        let mut content = widget::row::with_capacity(3)
            .align_y(Alignment::Center)
            .height(Length::Fill)
            .spacing(self.gutter())
            .push(
                widget::container(icon)
                    .center_x(Length::Fixed(ROW_ICON_WIDTH))
                    .center_y(Length::Fill),
            );
        match (label, self.kind) {
            (Some(label), RowKind::Child) => {
                // The indicator's column is laid out only while it has
                // something in it, so an idle row's label reaches its end.
                let width = if status.is_some() {
                    ROW_STATUS_WIDTH
                } else {
                    0.0
                };
                let status = at_least(slot(status), width, Alignment::Center);
                content = content.push(
                    widget::container(
                        crate::ui_controls::row_end(label, Some(status)).gap(self.gutter()),
                    )
                    .width(Length::Fill)
                    .center_y(Length::Fill),
                );
            }
            (Some(label), RowKind::Project) => content = content.push(label),
            (None, _) => {}
        }
        content
    }

    /// A rail row's content: its glyph and corner badges, and nothing else.
    fn rail<'a>(
        self,
        glyph: impl Into<Element<'a, SidebarAction>>,
        badges: rail::Badges,
    ) -> RowContent<'a> {
        debug_assert!(self.compact, "only the rail draws rail cells");
        widget::row::with_capacity(1)
            .height(Length::Fill)
            .push(rail::cell(glyph, badges))
    }

    /// The button a row is: one height, one inset, one width rule.
    fn control<'a>(
        self,
        content: RowContent<'a>,
        selected: bool,
    ) -> button::Button<'a, SidebarAction> {
        if self.compact {
            return rail::control(content.into(), selected);
        }
        button::custom(content)
            .class(match self.kind {
                RowKind::Project => row_button_style::<false, false, SIDEBAR_FILL>(selected),
                RowKind::Child => row_button_style::<true, false, SIDEBAR_FILL>(selected),
            })
            .selected(selected)
            .padding([0.0, self.gutter()])
            .width(Length::Fill)
            .height(Length::Fixed(self.height()))
    }

    /// Navigation rows share the entire list width and the same icon column.
    fn mount<'a>(
        self,
        control: impl Into<Element<'a, SidebarAction>>,
    ) -> Element<'a, SidebarAction> {
        control.into()
    }
}

/// A project header: its identity row, with the hover-revealed commands
/// mounted over the row's own trailing edge.
///
/// Only the identity yields space to hover commands. The disclosure stays at
/// the right edge, so revealing commands cannot move its click target.
fn project_header_row<'a>(
    identity: Element<'a, SidebarAction>,
    commands: Vec<Element<'a, SidebarAction>>,
    disclosure: Element<'a, SidebarAction>,
) -> Element<'a, SidebarAction> {
    let reserve = commands.len() as f32 * ICON_CONTROL_SIZE;
    let identity = RowInteraction::actions(
        identity,
        widget::container(
            widget::row::with_children(commands)
                .align_y(Alignment::Center)
                .height(PROJECT_HEADER_HEIGHT),
        )
        .align_right(Length::Fill)
        .into(),
        reserve,
    );
    widget::row::with_children(vec![identity, disclosure])
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
}

/// What a folded project holds: the badge's short form, and the full
/// description its accessible name reads.
struct FoldedContents {
    badge: String,
    described: String,
}

impl FoldedContents {
    /// `channels` channels and `others` of `noun` (worktrees or panes). One
    /// kind is named; a mix is counted as items in the badge, and broken
    /// down in the description.
    fn of(channels: usize, others: usize, noun: &str) -> Self {
        let counted = |count: usize, noun: &str| match count {
            1 => format!("1 {noun}"),
            count => format!("{count} {noun}s"),
        };
        match (channels, others) {
            (channels, 0) => {
                let text = counted(channels, "channel");
                Self {
                    badge: text.clone(),
                    described: text,
                }
            }
            (0, others) => {
                let text = counted(others, noun);
                Self {
                    badge: text.clone(),
                    described: text,
                }
            }
            (channels, others) => Self {
                badge: counted(channels + others, "item"),
                described: format!(
                    "{}, {}",
                    counted(channels, "channel"),
                    counted(others, noun)
                ),
            },
        }
    }
}

#[derive(Default)]
struct ProjectIdentityDetails<'a> {
    contents: Option<&'a str>,
    scheduled: Option<&'a str>,
    /// What the header's trailing indicator shows, which its name says in
    /// the words the indicator's tooltip does, as a channel or pane row's
    /// name says its own.
    attention: AttentionSummary,
}

/// A project header's identity row: its icon and its name, across the whole
/// row.
///
/// The hover-revealed commands are mounted over this row by
/// `RowInteraction::actions`, which narrows it only while they are on screen,
/// so a long project name reads in full until the moment it would run under
/// them.
fn project_identity_row(
    project: &SidebarProject,
    selected: bool,
    modal_open: bool,
    compact: bool,
    query: &str,
    details: ProjectIdentityDetails<'_>,
) -> Element<'static, SidebarAction> {
    let chrome = &project.chrome;
    let grid = RowGrid::project(compact);
    let label = (!compact).then(|| project_name_label(project, query));
    let mut name = if compact {
        chrome.compact_open_name.to_string()
    } else {
        chrome.open_name.to_string()
    };
    if let Some(contents) = details.contents {
        name.push_str(", ");
        name.push_str(contents);
    }
    let attention = details.attention.description();
    if !attention.is_empty() {
        name.push_str(", ");
        name.push_str(&attention);
    }
    if let Some(scheduled) = details.scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    let control = grid
        .control(
            grid.content(project_icon(project, ROW_ICON_SIZE), label, None),
            selected,
        )
        .id(chrome.open_id.clone())
        .name(name)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    let tip: Cow<'static, str> = if compact {
        Cow::Owned(chrome.compact_open_name.to_string())
    } else {
        Cow::Owned(project.folder().display().to_string())
    };
    grid.mount(crate::interaction::tooltip(control, tip))
}

fn row_open(current: navigation::Current<'_>) -> SidebarAction {
    SidebarAction::ActivateRow(navigation::Activation::open(current))
}

fn project_heading_action(project: &SidebarProject) -> Option<SidebarAction> {
    navigation::Activation::project_heading(project).map(SidebarAction::ActivateRow)
}

/// The project's name, on one line, fading rather than wrapping so a long
/// name cannot change a header's height.
fn project_name_label(project: &SidebarProject, query: &str) -> Element<'static, SidebarAction> {
    name_label(&project.name, query)
}

fn name_label(name: &str, query: &str) -> Element<'static, SidebarAction> {
    search_label(
        name,
        query,
        design::TEXT_HEADING,
        theme::Text::default(),
        true,
    )
}

/// The rows for a project's worktree creations that have no worktree row yet.
///
/// These do not come from reading the checkout: they are rebuilt from the
/// application's own record of what it is running, so they outlive a failed
/// read and are shown beside the failure. A running creation looks like the
/// worktree row it is about to become, muted and with a spinner, so a slow
/// `git worktree add` shows up the moment it is asked for.
fn operation_rows(
    project: &SidebarProject,
    modal_open: bool,
) -> impl Iterator<Item = Element<'static, SidebarAction>> {
    let grid = RowGrid::child(false);
    project.operations.iter().map(move |operation| {
        let label = crate::ui_controls::fade_text(operation.label.to_string())
            .class(theme::Text::Custom(design::muted_text))
            .width(Length::Fill)
            .into();
        let content = grid.content(
            operation_icon(operation.phase, CHILD_ROW_ICON_SIZE),
            Some(label),
            operation_status(operation.phase),
        );
        // A failure the dialog can take back opens there, beside the input
        // that caused it.
        let control = grid
            .control(content, false)
            .name(operation_accessible_name(operation))
            .on_press_maybe(
                gated(
                    SidebarAction::EditWorktreeOperation(operation.id),
                    modal_open,
                )
                .filter(|_| operation.reopenable),
            )
            .width(Length::Fill);
        let control = crate::interaction::tooltip(control, operation.detail.to_string());
        let retry = operation.reopenable.then(|| {
            icon_action(
                Icon::Refresh,
                format!("Retry creating {}", operation.label),
                gated(
                    SidebarAction::RetryWorktreeOperation(operation.id),
                    modal_open,
                ),
                stable_id(format!("operation.{}.retry", operation.id)),
            )
        });
        let trailing = operation_control(operation, modal_open);
        grid.mount(
            widget::row::with_capacity(3)
                .align_y(Alignment::Center)
                .push(control)
                .push_maybe(retry)
                .push_maybe(trailing),
        )
    })
}

/// The same operation rows as [`operation_rows`], reduced to the icon rail the
/// compact sidebar is made of: the one glyph is also the row's one control.
fn compact_operation_rows(
    project: &SidebarProject,
    modal_open: bool,
) -> impl Iterator<Item = Element<'static, SidebarAction>> {
    let grid = RowGrid::child(true);
    project.operations.iter().map(move |operation| {
        let control = grid
            .control(
                grid.rail(
                    operation_icon(operation.phase, rail::CHILD_GLYPH),
                    match operation.phase {
                        WorktreeOperationPhase::Working => rail::Badges::busy(),
                        WorktreeOperationPhase::Failed => rail::Badges::default(),
                    },
                ),
                false,
            )
            .name(operation_accessible_name(operation))
            .on_press_maybe(gated_operation_action(operation, modal_open));
        grid.mount(crate::interaction::tooltip(
            control,
            operation.detail.to_string(),
        ))
    })
}

/// The leading glyph: the worktree icon the row will keep, muted, while the
/// creation runs; the error glyph once it has failed. The spinner is the status
/// slot's in a row, and a corner badge's in the rail.
fn operation_icon(phase: WorktreeOperationPhase, size: u16) -> Element<'static, SidebarAction> {
    match phase {
        WorktreeOperationPhase::Working => worktree_glyph_muted(size).into(),
        WorktreeOperationPhase::Failed => toned_icon_sized(Icon::Error, BadgeTone::Danger, size),
    }
}

fn operation_status(phase: WorktreeOperationPhase) -> Option<Element<'static, SidebarAction>> {
    match phase {
        WorktreeOperationPhase::Working => Some(crate::ui_controls::activity_spinner(
            f32::from(ROW_ICON_SIZE),
            design::muted_icon_color,
        )),
        WorktreeOperationPhase::Failed => None,
    }
}

/// Cancel while the creation can still be stopped; dismiss once it has failed.
fn gated_operation_action(
    operation: &WorktreeOperationRow,
    modal_open: bool,
) -> Option<SidebarAction> {
    if operation.cancellable {
        gated(
            SidebarAction::CancelWorktreeOperation(operation.id),
            modal_open,
        )
    } else if operation.phase == WorktreeOperationPhase::Failed {
        gated(
            SidebarAction::DismissWorktreeOperation(operation.id),
            modal_open,
        )
    } else {
        None
    }
}

fn operation_control(
    operation: &WorktreeOperationRow,
    modal_open: bool,
) -> Option<Element<'static, SidebarAction>> {
    let action = gated_operation_action(operation, modal_open)?;
    let (icon_name, label) = if operation.cancellable {
        (Icon::Cancel, format!("Cancel creating {}", operation.label))
    } else {
        (Icon::Close, format!("Dismiss {}", operation.label))
    };
    Some(icon_action(
        icon_name,
        label,
        Some(action),
        stable_id(format!("operation.{}.control", operation.id)),
    ))
}

fn operation_accessible_name(operation: &WorktreeOperationRow) -> String {
    match operation.phase {
        WorktreeOperationPhase::Working => {
            format!(
                "Creating worktree {}: {}",
                operation.label, operation.detail
            )
        }
        WorktreeOperationPhase::Failed if operation.reopenable => {
            format!(
                "Worktree {} was not created: {}. Activate to edit and retry.",
                operation.label, operation.detail
            )
        }
        WorktreeOperationPhase::Failed => {
            format!(
                "Worktree {} was not created: {}",
                operation.label, operation.detail
            )
        }
    }
}

/// A project whose checkout could not be read, or that waits on its device.
///
/// The row keeps the project's name, because the reader's first question is
/// which project is unreadable, and is drawn by [`stand_in_row`] as every
/// unavailable project's is. The project's worktrees, channels and pull
/// requests are not drawn, because the read which would have listed them is
/// the read that failed and rows left over from an earlier one would claim a
/// structure the project cannot currently be shown to have. Worktree
/// operations are drawn, because a `git worktree add` this application is
/// running is still running, and its cancel is the only way to stop it.
///
/// A project waiting on its device has nothing listed yet. Its row says,
/// quietly and as the window's chats and terminals do, that it loads once
/// the device is back, with no warning and no Try again: the window's banner
/// already names the outage, and a read now could only fail the same way.
fn unreachable_project<'a>(
    project: &'a SidebarProject,
    nav: &NavigationListState,
    stand_in: StandIn<'a>,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let chrome = &project.chrome;
    let waiting = matches!(stand_in, StandIn::Waiting(_));
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: project.avatar.as_ref(),
            icon: if waiting {
                project_icon(project, ROW_ICON_SIZE)
            } else {
                toned_icon(Icon::Warning, BadgeTone::Warning)
            },
            stand_in,
            reloading: project.reloading,
            retry: project_heading_action(project),
            remove: (!waiting).then_some(SidebarAction::ProjectCommand {
                project_id: project.id,
                worktree_id: None,
                command: ProjectCommand::Remove,
            }),
            open_id: Some(chrome.open_id.clone()),
            retry_id: Some(chrome.retry_id.clone()),
            selection: Some(SelectionRow::Project(project.id)),
            operations: if compact {
                compact_operation_rows(project, modal_open).collect()
            } else {
                operation_rows(project, modal_open).collect()
            },
        },
        nav,
        compact,
        modal_open,
        sticky_viewport,
    )
}

/// A project the shared model names whose checkout this computer has not
/// read yet. It is drawn as an unreadable project is, because to the person
/// using the sidebar it is one: the same warning, reason, Try again and
/// Remove, in the place it will take once it loads.
fn unavailable_project(
    project: &UnavailableProject,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: None,
            icon: toned_icon(Icon::Warning, BadgeTone::Warning),
            stand_in: StandIn::Unreadable(&project.reason),
            reloading: project.reloading,
            retry: (!project.reloading)
                .then(|| SidebarAction::RetryUnavailableProject(project.repository.clone())),
            remove: Some(SidebarAction::RemoveUnavailableProject(
                project.repository.clone(),
            )),
            open_id: None,
            retry_id: None,
            selection: None,
            operations: Vec::new(),
        },
        nav,
        compact,
        modal_open,
        sticky_viewport,
    )
}

/// What an unavailable project's row says and offers, whichever list it
/// comes from.
struct StandInRow<'a> {
    name: &'a str,
    avatar: Option<&'a cosmic::iced::advanced::image::Handle>,
    /// The expanded row's leading icon.
    icon: Element<'static, SidebarAction>,
    stand_in: StandIn<'a>,
    /// A read is in flight, so Try again says so and waits for it.
    reloading: bool,
    /// What reading the project again presses, while that is possible.
    retry: Option<SidebarAction>,
    remove: Option<SidebarAction>,
    open_id: Option<Id>,
    retry_id: Option<Id>,
    selection: Option<SelectionRow>,
    /// The project's worktree operations, already laid out for the mode.
    operations: Vec<Element<'static, SidebarAction>>,
}

/// One row for every project that cannot be listed: its name under a
/// warning, the reason beneath it, aligned with the name, and the two ways
/// out of the state, Try again and Remove. Pressing the header tries again,
/// and its context menu offers both, which is how the compact rail, with no
/// room for buttons, reaches Remove.
fn stand_in_row(
    row: StandInRow<'_>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::project(compact);
    let waiting = matches!(row.stand_in, StandIn::Waiting(_));
    // A dialog disables both buttons rather than hiding either, so the row
    // keeps its shape while the dialog covers it.
    let removable = row.remove.is_some();
    let retry = row.retry.and_then(|action| gated(action, modal_open));
    let remove = row.remove.and_then(|action| gated(action, modal_open));
    let (description, caption) = match row.stand_in {
        StandIn::Unreadable(reason) => {
            let reason = crate::ui_controls::sentence(reason);
            let progress = if row.reloading {
                "Trying again"
            } else {
                "Try again"
            };
            (
                format!("Couldn’t read project {}. {reason} {progress}", row.name),
                // A raw failure such as Git's needs saying what it stopped.
                format!("Couldn’t read this project. {reason}"),
            )
        }
        StandIn::Waiting(device) => (
            format!("Project {} loads once {device} is back", row.name),
            format!("This project loads once {device} is back."),
        ),
    };
    // The rail keeps the project's own chip, because which project could not
    // be read is the first thing to know, and marks a failure with the
    // warning. One that waits is only muted, as a project nobody can open
    // yet.
    let content = if compact {
        let (initials, color) = project_identity(row.name);
        grid.rail(
            rail::project_chip(row.avatar, initials, color, true),
            if waiting {
                rail::Badges::default()
            } else {
                rail::Badges::warning()
            },
        )
    } else {
        grid.content(row.icon, Some(name_label(row.name, &nav.query)), None)
    };
    let mut control = grid
        .control(content, false)
        .name(description.clone())
        .on_press_maybe(retry.clone());
    if let Some(id) = row.open_id {
        control = control.id(id);
    }
    let control = grid.mount(crate::interaction::tooltip(control, description.clone()));
    let control = stand_in_menu(control, retry.clone(), remove.clone());
    let header = match row.selection {
        Some(selection) => RowInteraction::selectable(control, selection, nav, !modal_open),
        None => control,
    };
    if compact {
        // The compact rail has no room for the reason, which the tooltip and
        // the accessible name carry instead, but a running operation's cancel
        // is still the only way to stop it and has to stay reachable.
        let operations = !row.operations.is_empty();
        let mut column = widget::column::with_capacity(row.operations.len() + 1)
            .width(Length::Fill)
            .push(header);
        for operation in row.operations {
            column = column.push(operation);
        }
        return rail::group(column.into(), operations);
    }
    let mut failure = widget::column::with_capacity(2)
        .spacing(space::XS)
        .width(Length::Fill)
        .push(design::caption(caption).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph));
    if !waiting {
        // Each control is named after its project, because two unreadable
        // projects would otherwise offer a reader two controls announced
        // identically.
        let mut try_again = crate::ui_controls::button::secondary(if row.reloading {
            "Trying again…"
        } else {
            "Try again"
        })
        .name(description)
        .on_press_maybe(retry);
        if let Some(id) = row.retry_id {
            try_again = try_again.id(id);
        }
        let mut actions = widget::row::with_capacity(2)
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .push(try_again);
        if removable {
            actions = actions.push(
                crate::ui_controls::button::quiet("Remove…")
                    .name(format!("Remove project {}", row.name))
                    .on_press_maybe(remove),
            );
        }
        failure = failure.push(actions);
    }
    let mut details = widget::column::with_capacity(row.operations.len() + 1)
        .spacing(space::XS)
        // The reason and its actions start where the project's name does.
        .push(widget::container(failure).padding(Padding {
            left: ROW_GUTTER + design::list::TEXT_INDENT,
            ..Padding::ZERO
        }));
    for operation in row.operations {
        details = details.push(operation);
    }
    // Grouped like every other project row, because the enclosing list
    // hit-tests each row's header through `sticky_header_bounds` whether the
    // row pins its header or not, and an ungrouped row would put the drag
    // origin over the reason and the retry once it scrolled past the top.
    RowInteraction::group(header, details.into(), sticky_viewport)
}

/// The header's context menu: Try again, while it can run, and Remove.
fn stand_in_menu(
    content: Element<'static, SidebarAction>,
    retry: Option<SidebarAction>,
    remove: Option<SidebarAction>,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    if retry.is_none() && remove.is_none() {
        return content;
    }
    crate::interaction::context_menu_lazy(content, move || {
        let mut entries = Vec::with_capacity(2);
        if let Some(retry) = &retry {
            entries.push(Item::Button(
                "Try again".to_owned(),
                Some(Icon::Refresh.handle()),
                StandInCommand(retry),
            ));
        }
        if let Some(remove) = &remove {
            entries.push(Item::Button(
                "Remove project…".to_owned(),
                Some(Icon::Delete.handle()),
                StandInCommand(remove),
            ));
        }
        items(&std::collections::HashMap::new(), entries)
    })
}

/// A stand-in row's menu entry, which presses what the row's own control
/// does.
#[derive(Clone, Copy, Debug)]
struct StandInCommand<'a>(&'a SidebarAction);

impl PartialEq for StandInCommand<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for StandInCommand<'_> {}

impl widget::menu::Action for StandInCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        self.0.clone()
    }
}

fn worktree_group_focus_id(project: ProjectId) -> widget::Id {
    entity_id("worktrees.toggle", project)
}

fn worktree_group_row(
    project: &SidebarProject,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let expanded = nav.worktree_group_expanded(project);
    let count = project
        .worktrees
        .iter()
        .filter(|worktree| !project.is_primary_worktree(&worktree.path))
        .count();
    let attention = if expanded {
        AttentionSummary::default()
    } else {
        nav.grouped_attention(project)
    };
    // Folded, the row speaks for the linked worktrees' rows, loop marks too.
    let scheduled = (!expanded)
        .then(|| nav.row_schedule(ScheduledRow::Worktrees(project.id)))
        .flatten();
    let mut name = format!(
        "{} Worktrees ({count}){}",
        if expanded { "Collapse" } else { "Expand" },
        if attention.state().is_some() {
            format!(", {}", attention.description())
        } else {
            String::new()
        }
    );
    if let Some(scheduled) = scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    let grid = RowGrid::child(compact);
    let glyph: Element<'static, SidebarAction> = if expanded {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    }
    .handle()
    .icon()
    .size(CHILD_ROW_ICON_SIZE)
    .into();
    let content = if compact {
        grid.rail(
            glyph,
            rail::Badges::attention(attention).scheduled(scheduled.is_some()),
        )
    } else {
        let label = widget::row::with_children(vec![
            design::body("Worktrees").into(),
            // The row's name says the count.
            crate::ui_controls::decorative(crate::ui_controls::count_badge(
                count.to_string(),
                Default::default(),
            )),
            widget::Space::new().width(Length::Fill).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        let status = attention_status(attention, StatusTooltip::Row)
            .or_else(|| scheduled.map(|_| scheduled_status()))
            .map(|status| {
                widget::container(status.element)
                    .id(entity_id("worktrees.attention", project.id))
                    .into()
            });
        grid.content(
            worktree_icon().icon().size(CHILD_ROW_ICON_SIZE),
            Some(label.into()),
            status,
        )
        .push(
            widget::container(glyph)
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .center_y(Length::Fill),
        )
    };
    let control = grid
        .control(content, false)
        .id(worktree_group_focus_id(project.id))
        .name(name.clone())
        .on_press_maybe(gated(
            SidebarAction::ToggleWorktrees(project.id),
            modal_open,
        ));
    RowInteraction::worktree_disclosure(
        grid.mount(crate::interaction::tooltip(control, name)),
        project.id,
        !modal_open,
    )
}

/// Whether the project's checkouts sit behind a "Worktrees" disclosure. The
/// Attention list lists no checkout rows, so it has none to fold away.
fn has_worktree_group(project: &SidebarProject, nav: &NavigationListState) -> bool {
    nav.filter != SidebarFilter::Attention
        && nav.worktree_display(project.id) == crate::settings::SidebarWorktrees::Grouped
        && project
            .worktrees
            .iter()
            .any(|worktree| !project.is_primary_worktree(&worktree.path))
}

fn primary_worktree_id(project: &SidebarProject) -> Option<WorktreeId> {
    project
        .worktrees
        .iter()
        .find(|worktree| project.is_primary_worktree(&worktree.path))
        .map(|worktree| worktree.id)
}

fn member_is_grouped(primary: Option<WorktreeId>, row: SelectionRow) -> bool {
    matches!(row, SelectionRow::Worktree(_, id) if Some(id) != primary)
}

fn ordered_members<T>(
    members: &mut [T],
    project: &SidebarProject,
    nav: &NavigationListState,
    row: impl Fn(&T) -> SelectionRow,
) {
    if nav.query.trim().is_empty() {
        apply_partial_navigation_order(members, &project.navigation_order, |entry| {
            navigation_item(project, row(entry))
        });
    } else {
        let ranks = navigation_search_ranks(project, &fold(nav.query.trim()));
        members.sort_by_cached_key(|entry| ranks.get(&row(entry)).copied().unwrap_or(usize::MAX));
    }
    if nav.worktree_display(project.id) != crate::settings::SidebarWorktrees::Expanded {
        // Stable partition preserves the relative channel and worktree orders.
        let primary = primary_worktree_id(project);
        members.sort_by_key(|entry| member_is_grouped(primary, row(entry)));
    }
}

fn member_rows(
    members: Vec<(SelectionRow, Element<'static, SidebarAction>)>,
    project: &SidebarProject,
    nav: &NavigationListState,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let ids = members.iter().map(|(row, _)| *row).collect();
    let disabled = project
        .channels
        .iter()
        .filter(|channel| channel.deletion == Some(RowDeletion::Deleting))
        .map(|channel| SelectionRow::Channel(channel.id))
        .chain(
            project
                .worktrees
                .iter()
                .filter(|worktree| worktree.deletion == Some(RowDeletion::Deleting))
                .map(|worktree| SelectionRow::Worktree(project.id, worktree.id)),
        )
        // A pane row is a way to a pane, not a destination with a place in
        // the project's order.
        .chain(project.panes.iter().map(|card| SelectionRow::Card(card.id)))
        .collect();
    let content = widget::column::with_children(members.into_iter().map(|(_, element)| element))
        .width(Length::Fill);
    RowInteraction::members(
        content.into(),
        project.id,
        ids,
        disabled,
        !modal_open && nav.query.trim().is_empty(),
    )
}

/// The selection a project header draws. A current channel names the place
/// more exactly than the header, so the header does not light up for it,
/// whether or not the filter draws that channel's row; nor for a current
/// pane whose row the list draws. A checkout whose row is hidden names no
/// place the list draws, so the project stands in for it.
fn header_selection(
    project: &SidebarProject,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    selection: Option<SidebarSelection>,
) -> Option<SidebarSelection> {
    let lists_panes = nav.lists_panes(project);
    let named_by_row = project.channels.iter().any(|channel| channel.selected)
        || project
            .panes
            .iter()
            .any(|card| drawn_followed_card == Some(card.id) && nav.draws_pane(project, card));
    match selection.filter(|_| !named_by_row)? {
        SidebarSelection::Worktree { project_id, .. } if lists_panes => {
            Some(SidebarSelection::Project(project_id))
        }
        selection => Some(selection),
    }
}

/// A project's news that none of the channel and pane rows drawn under it
/// shows: news of a pane a search leaves out, or of no pane at all. Folder
/// roots and hidden checkouts need this on their header, or nobody shows it.
fn undrawn_attention<'a>(
    nav: &NavigationListState,
    project: ProjectId,
    channels: impl Iterator<Item = &'a SidebarChannel>,
    cards: impl Iterator<Item = &'a SidebarCard>,
) -> AttentionSummary {
    // Only what the project's own count holds of the channels comes off it,
    // once: a channel can show a conversation the project does not count,
    // and two channels the same one, and taking that off again would hide
    // news of the project's own (#3558).
    let mut drawn = nav.channels_share_of_project(channels);
    for card in cards {
        drawn.add(card.attention);
    }
    nav.project_attention(project).without(drawn)
}

fn project_view<'a>(
    project: &FilteredProject<'a>,
    expanded: bool,
    compact: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let entity = project.project;
    let nav = project.nav;
    let chrome = &entity.chrome;
    let project_id = entity.id;
    if let Some(stand_in) = entity.stand_in() {
        return unreachable_project(entity, nav, stand_in, compact, modal_open, sticky_viewport);
    }
    let selection = header_selection(entity, nav, project.drawn_followed_card, selection);
    if compact {
        return compact_project(project, expanded, selection, modal_open, sticky_viewport);
    }

    let worktree_count = project.worktrees.len();
    let has_children =
        worktree_count > 0 || !project.channels.is_empty() || !project.cards.is_empty();
    let attention_list = nav.filter == SidebarFilter::Attention;
    // Collapsed headers keep the aggregate over all children. The Attention
    // list gives every pane and channel it counts a row of its own, so an
    // expanded header there repeats none of it. Otherwise an expanded header
    // says only what none of the rows drawn under it does: a Folder root,
    // which has no row in the sidebar, whatever the checkout
    // display, and for hidden checkouts news of a pane a search leaves out
    // or of no pane at all.
    let header_attention = if !expanded {
        nav.shown_attention(nav.project_attention(project_id))
    } else if attention_list {
        AttentionSummary::default()
    } else if nav.lists_panes(entity) || entity.kind == ProjectKind::Folder {
        undrawn_attention(
            nav,
            project_id,
            project.channels.iter().copied(),
            project.cards.iter().copied(),
        )
    } else if !nav.shows_checkouts(project_id) {
        nav.project_attention(project_id)
    } else {
        AttentionSummary::default()
    };
    // A folded header speaks for every row under it, loop marks too, and a
    // Folder's for its root, which has no row of its own.
    let scheduled = if !expanded {
        nav.row_schedule(ScheduledRow::Project(project_id))
    } else if entity.kind == ProjectKind::Folder && !attention_list {
        nav.row_schedule(ScheduledRow::Worktree(project_id, folder_root(entity)))
    } else {
        None
    }
    .filter(|_| header_attention.state().is_none());
    // A folded project says what it holds in words, so the count can't be
    // read as a count of the status mark beside it.
    let contents = (!expanded).then(|| {
        let (others, noun) = if nav.lists_panes(entity) {
            (entity.panes.len(), "pane")
        } else {
            (entity.worktrees.len(), "worktree")
        };
        FoldedContents::of(entity.channels.len(), others, noun)
    });
    let project_identity = project_identity_row(
        entity,
        selection == Some(SidebarSelection::Project(project_id)),
        modal_open,
        false,
        &nav.query,
        ProjectIdentityDetails {
            contents: contents
                .as_ref()
                .map(|contents| contents.described.as_str()),
            scheduled,
            attention: header_attention,
        },
    );

    let disclosure: Element<'static, SidebarAction> = if has_children {
        icon_action(
            if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            if expanded {
                chrome.collapse_name.to_string()
            } else {
                chrome.expand_name.to_string()
            },
            gated(SidebarAction::ToggleProject(project_id), modal_open),
            chrome.toggle_id.clone(),
        )
    } else {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(ICON_CONTROL_SIZE))
            .height(Length::Fixed(ICON_CONTROL_SIZE))
            .into()
    };
    let add_worktree = icon_action(
        Icon::WorktreeAdd,
        chrome.new_worktree_name.to_string(),
        gated(
            SidebarAction::NewWorktree {
                project_id,
                repository: entity.repository.clone(),
            },
            modal_open,
        ),
        chrome.new_worktree_id.clone(),
    );
    let add_channel = icon_action(
        Icon::ChannelAdd,
        chrome.new_channel_name.to_string(),
        gated(SidebarAction::NewChannel { project_id }, modal_open),
        chrome.new_channel_id.clone(),
    );
    let mut identity = widget::row::with_children(vec![project_identity])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
    // The badge and the indicator sit beside the header's control rather
    // than in it, and its name already says both, so assistive technology
    // hears them once, as part of the control they describe.
    if let Some(contents) = contents {
        identity = identity.push(crate::ui_controls::decorative(
            crate::ui_controls::count_badge(contents.badge, Default::default()),
        ));
    }
    // The adjacent identity's tooltip shows the project path.
    // Folded, the header speaks for every row under it, so its unread count
    // stands for their work; open, the rows show their own.
    let indicator = if expanded {
        attention_indicator(header_attention)
    } else {
        folded_project_indicator(header_attention)
    };
    if let Some(indicator) = indicator.or_else(|| {
        scheduled.map(|scheduled| {
            crate::interaction::tooltip(scheduled_status().element, scheduled_line(scheduled))
        })
    }) {
        identity = identity.push(crate::ui_controls::decorative(indicator));
    }
    let header = project_header_row(
        identity.into(),
        if entity.kind == ProjectKind::Git {
            vec![add_channel, add_worktree]
        } else {
            vec![add_channel]
        },
        disclosure,
    );
    let header = context_controls_with_display(
        header,
        project_id,
        None,
        modal_open,
        entity.kind == ProjectKind::Git,
        true,
        entity.github_ready,
        project.menus,
        nav.rows.group_size(SelectionRow::Project(project_id)),
        nav.checkout_choices(entity.id),
    );
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(project_id), nav, !modal_open);
    let mut column = widget::column::with_capacity(worktree_count + 2);
    for row in operation_rows(entity, modal_open) {
        column = column.push(row);
    }

    if expanded {
        let mut members = Vec::new();
        for channel in &project.channels {
            members.push((
                SelectionRow::Channel(channel.id),
                RowInteraction::selectable(
                    channel_view(
                        entity,
                        channel,
                        nav.channel_listing(channel),
                        nav.shown_attention(channel.attention),
                        modal_open,
                        false,
                        nav.rows.group_size(SelectionRow::Channel(channel.id)),
                        &nav.query,
                        nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
                    ),
                    SelectionRow::Channel(channel.id),
                    nav,
                    !modal_open && channel.deletion != Some(RowDeletion::Deleting),
                ),
            ));
        }
        for &worktree in project
            .worktrees
            .iter()
            .filter(|worktree| nav.shows_worktree(entity, worktree))
        {
            members.push((
                SelectionRow::Worktree(project_id, worktree.id),
                RowInteraction::selectable(
                    worktree_view(
                        entity,
                        worktree,
                        entity.is_primary_worktree(&worktree.path),
                        selection,
                        modal_open,
                        entity.github_ready,
                        project.menus,
                        nav.worktree_row_state(project_id, worktree.id),
                        false,
                        nav.rows
                            .group_size(SelectionRow::Worktree(project_id, worktree.id)),
                        &nav.query,
                        !nav.hide_worktree_changes_icons,
                    ),
                    SelectionRow::Worktree(project_id, worktree.id),
                    nav,
                    !modal_open && worktree.deletion != Some(RowDeletion::Deleting),
                ),
            ));
        }
        for card in &project.cards {
            members.push((
                SelectionRow::Card(card.id),
                card_view(
                    entity,
                    card,
                    nav,
                    project.drawn_followed_card,
                    modal_open,
                    false,
                ),
            ));
        }
        ordered_members(&mut members, entity, nav, |(row, _)| *row);
        if has_worktree_group(entity, nav) {
            let primary = primary_worktree_id(entity);
            let (grouped, top): (Vec<_>, Vec<_>) = members
                .into_iter()
                .partition(|(row, _)| member_is_grouped(primary, *row));
            column = column.push(member_rows(top, entity, nav, modal_open));
            column = column.push(worktree_group_row(entity, nav, false, modal_open));
            column = column.push(member_rows(grouped, entity, nav, modal_open));
        } else {
            column = column.push(member_rows(members, entity, nav, modal_open));
        }
    }

    RowInteraction::group(header, column.into(), sticky_viewport)
}

/// The key a Folder's root goes by, which has no worktree row.
fn folder_root(project: &SidebarProject) -> WorktreeId {
    WorktreeId::from_uuid(project.id.as_uuid())
}

pub fn is_primary_worktree(repository: &Path, worktree: &Path) -> bool {
    crate::workspace_model::primary_checkout(repository) == worktree
}

/// Stable identity independent of process hashes, theme, load order, and IDs.
fn project_identity(name: &str) -> (String, cosmic::iced::Color) {
    let letters: Vec<_> = name.chars().filter(|ch| ch.is_alphanumeric()).collect();
    let initials = match (letters.first(), letters.last()) {
        (Some(first), Some(last)) if letters.len() > 1 => format!("{first}{last}"),
        (Some(first), _) => first.to_string(),
        _ => "?".to_owned(),
    }
    .to_uppercase();
    let hash = name.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    // Saturated, moderately dark colours support white text in either theme.
    let hue = (hash % 360) as f32 / 60.0;
    let x = 0.40 * (1.0 - (hue % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u8 {
        0 => (0.40, x, 0.0),
        1 => (x, 0.40, 0.0),
        2 => (0.0, 0.40, x),
        3 => (0.0, x, 0.40),
        4 => (x, 0.0, 0.40),
        _ => (0.40, 0.0, x),
    };
    (
        initials,
        cosmic::iced::Color::from_rgb(r + 0.08, g + 0.08, b + 0.08),
    )
}

fn compact_project_identity(
    project: &SidebarProject,
    selected: bool,
    modal_open: bool,
    nav: &NavigationListState,
    badge: Option<AttentionSummary>,
    scheduled: Option<&str>,
) -> Element<'static, SidebarAction> {
    let (initials, color) = project_identity(&project.name);
    let chip = rail::project_chip(project.avatar.as_ref(), initials, color, false);
    let news = nav.project_attention(project.id).description();
    let mut description = project.name.clone();
    for worktree in &project.worktrees {
        use std::fmt::Write as _;
        let selected = nav.selection
            == Some(SidebarSelection::Worktree {
                project_id: project.id,
                worktree_id: worktree.id,
            });
        let _ = write!(
            description,
            "\n{}{}: {}",
            if selected { "Selected " } else { "" },
            worktree.label(),
            status_summary(
                worktree.detached,
                worktree.locked,
                worktree.dirty.as_ref(),
                worktree.untracked_omitted,
                worktree.ahead,
                worktree.behind
            )
        );
        let worktree_news = nav
            .worktree_attention(project.id, worktree.id)
            .description();
        if !worktree_news.is_empty() {
            description.push_str(", ");
            description.push_str(&worktree_news);
        }
    }
    if !news.is_empty() {
        description.push('\n');
        description.push_str(&news);
    }
    // The tooltip names the project and says what is going on in it; the
    // per-worktree breakdown is for a screen reader, which cannot glance at
    // the rows below.
    let mut tip = project.name.clone();
    if !news.is_empty() {
        tip.push('\n');
        tip.push_str(&news);
    }
    if let Some(scheduled) = scheduled {
        let line = scheduled_line(scheduled);
        description.push('\n');
        description.push_str(&line);
        tip.push('\n');
        tip.push_str(&line);
    }
    let grid = RowGrid::project(true);
    let control = grid
        .control(
            grid.rail(
                chip,
                badge
                    .map_or_else(rail::Badges::default, |summary| {
                        rail::Badges::attention(nav.shown_attention(summary))
                    })
                    .scheduled(scheduled.is_some()),
            ),
            selected,
        )
        .id(project.chrome.open_id.clone())
        .name(description)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    grid.mount(crate::interaction::tooltip(control, tip))
}

fn compact_project<'a>(
    project: &FilteredProject<'a>,
    expanded: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let entity = project.project;
    let nav = project.nav;
    let selected = matches!(
        selection,
        Some(SidebarSelection::Project(project_id))
            | Some(SidebarSelection::Worktree { project_id, .. })
            | Some(SidebarSelection::PullRequest { project_id, .. })
            if project_id == entity.id
    );
    let selection = if entity.channels.iter().any(|channel| channel.selected) {
        None
    } else {
        selection
    };
    let mut column = widget::column::with_capacity(project.worktrees.len() + 1).width(Length::Fill);
    for row in compact_operation_rows(entity, modal_open) {
        column = column.push(row);
    }
    let mut members = Vec::new();
    let drawn_channels: Vec<&SidebarChannel> = project
        .channels
        .iter()
        .copied()
        .filter(|channel| expanded && compact_rail_shows_channel(nav, channel))
        .collect();
    for channel in &drawn_channels {
        members.push((
            SelectionRow::Channel(channel.id),
            RowInteraction::selectable(
                channel_view(
                    entity,
                    channel,
                    nav.channel_listing(channel),
                    nav.shown_attention(channel.attention),
                    modal_open,
                    true,
                    nav.rows.group_size(SelectionRow::Channel(channel.id)),
                    &nav.query,
                    nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
                ),
                SelectionRow::Channel(channel.id),
                nav,
                !modal_open && channel.deletion != Some(RowDeletion::Deleting),
            ),
        ));
    }
    for &worktree in project.worktrees.iter().filter(|worktree| {
        expanded
            && nav.shows_worktree(entity, worktree)
            && compact_rail_shows_worktree(nav, entity.id, worktree)
    }) {
        members.push((
            SelectionRow::Worktree(entity.id, worktree.id),
            RowInteraction::selectable(
                worktree_view(
                    entity,
                    worktree,
                    entity.is_primary_worktree(&worktree.path),
                    selection,
                    modal_open,
                    entity.github_ready,
                    project.menus,
                    nav.worktree_row_state(entity.id, worktree.id),
                    true,
                    nav.rows
                        .group_size(SelectionRow::Worktree(entity.id, worktree.id)),
                    &nav.query,
                    !nav.hide_worktree_changes_icons,
                ),
                SelectionRow::Worktree(entity.id, worktree.id),
                nav,
                !modal_open && worktree.deletion != Some(RowDeletion::Deleting),
            ),
        ));
    }
    for card in project.cards.iter().filter(|_| expanded) {
        members.push((
            SelectionRow::Card(card.id),
            card_view(
                entity,
                card,
                nav,
                project.drawn_followed_card,
                modal_open,
                true,
            ),
        ));
    }
    if !nav.query.trim().is_empty() {
        let ranks = navigation_search_ranks(entity, &fold(nav.query.trim()));
        members.sort_by_cached_key(|(row, _)| ranks.get(row).copied().unwrap_or(usize::MAX));
    }
    let has_children = !members.is_empty() || !entity.operations.is_empty();
    // Drawn children carry their own badges, so only an empty group needs
    // the full project aggregate. In All, a Folder root has no row of its
    // own and hidden checkouts leave their panes' rows, so the chip keeps
    // what no drawn channel or pane carries. The Attention list draws every
    // row it counts, in its main section or In progress, so its chip
    // repeats none of them, as the expanded header does not.
    let badge = if members.is_empty() {
        Some(nav.project_attention(entity.id))
    } else if nav.lists_panes(entity)
        || (entity.kind == ProjectKind::Folder && nav.filter == SidebarFilter::All)
    {
        Some(undrawn_attention(
            nav,
            entity.id,
            drawn_channels.iter().copied(),
            project.cards.iter().copied(),
        ))
    } else {
        None
    };
    let header = context_controls_with_display(
        compact_project_identity(
            entity,
            selected,
            modal_open,
            nav,
            badge,
            // A chip with nothing under it speaks for every row it folds,
            // and a Folder's in All for its root.
            if members.is_empty() {
                nav.row_schedule(ScheduledRow::Project(entity.id))
            } else if entity.kind == ProjectKind::Folder && nav.filter == SidebarFilter::All {
                nav.row_schedule(ScheduledRow::Worktree(entity.id, folder_root(entity)))
            } else {
                None
            },
        ),
        entity.id,
        None,
        modal_open,
        entity.kind == ProjectKind::Git,
        true,
        entity.github_ready,
        project.menus,
        nav.rows.group_size(SelectionRow::Project(entity.id)),
        nav.checkout_choices(entity.id),
    );
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(entity.id), nav, !modal_open);
    let primary = primary_worktree_id(entity);
    if nav.worktree_display(entity.id) != crate::settings::SidebarWorktrees::Expanded {
        members.sort_by_key(|(row, _)| member_is_grouped(primary, *row));
    }
    let mut group_pending = expanded && has_worktree_group(entity, nav);
    for (row, member) in members {
        if group_pending && member_is_grouped(primary, row) {
            column = column.push(worktree_group_row(entity, nav, true, modal_open));
            group_pending = false;
        }
        column = column.push(member);
    }
    if group_pending {
        column = column.push(worktree_group_row(entity, nav, true, modal_open));
    }
    rail::group(
        RowInteraction::group(header, column.into(), sticky_viewport),
        has_children,
    )
}

/// How strongly a navigation row draws where no state color claims it.
///
/// A worktree or channel with an open pane, or with unread news, is
/// somewhere the user has a reason to be, so its glyph keeps full strength;
/// one with nothing open is idle, and only its glyph recedes. The label is
/// what the user reads and navigates by, so an idle row keeps it at full
/// contrast: in a long-lived workspace most rows are idle, and greying every
/// one of their names made ordinary content look disabled. Live work is
/// told by the provider mark, the spinner and the badges, not by the name.
///
/// A row receding as a whole, label too, says something transient about it:
/// it is being deleted, or the Attention list keeps it after it was dealt
/// with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowInk {
    Full,
    /// Nothing open and nothing new: a quieter glyph, a full-strength label.
    Idle,
    /// Receding as a whole, glyph and label.
    Muted,
}

impl RowInk {
    fn of(has_panes: bool, unread: bool) -> Self {
        if has_panes || unread {
            Self::Full
        } else {
            Self::Idle
        }
    }

    fn listed(self, listing: Listing) -> Self {
        match listing {
            Listing::Live => self,
            Listing::Read | Listing::Handled => Self::Muted,
        }
    }

    /// Whether the glyph steps back from the label's full strength.
    fn quiet_glyph(self) -> bool {
        self != Self::Full
    }

    fn icon_color(self, theme: &cosmic::Theme) -> cosmic::iced::Color {
        if self.quiet_glyph() {
            design::muted_icon_color(theme)
        } else {
            theme.current_container().on.into()
        }
    }

    fn text_class(self) -> theme::Text {
        match self {
            Self::Full | Self::Idle => theme::Text::default(),
            Self::Muted => theme::Text::Custom(design::muted_text),
        }
    }
}

/// How the Attention filter lists a row. A row kept because it was dealt
/// with under Attention holds its place but recedes, label and glyph, since
/// it is no longer news.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Listing {
    /// Listed, if at all, for what the row is now.
    #[default]
    Live,
    /// Kept because the user read its update.
    Read,
    /// Kept because its waiting agent carried on. Who answered it, if anyone
    /// did, is not known here.
    Handled,
}

impl Listing {
    /// Spoken after the row's name, as the muted ink shows it.
    fn accessible_suffix(self) -> &'static str {
        match self {
            Self::Live => "",
            Self::Read => ", read",
            Self::Handled => ", handled",
        }
    }
}

/// A row outside the channels that says its idle chats will run again by
/// themselves; see [`SidebarState::scheduled_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScheduledRow {
    /// A worktree's row, or a checkout's.
    Worktree(ProjectId, WorktreeId),
    /// The folded Worktrees row, which speaks for the linked worktrees' rows.
    Worktrees(ProjectId),
    /// A folded project's header, which speaks for every row under it.
    Project(ProjectId),
    /// A pane's own row.
    Card(CardId),
}

/// Everything a worktree row draws about the agents and panes in it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct WorktreeRowState {
    attention: AttentionSummary,
    unread: bool,
    activity: Option<crate::agent::ActivityState>,
    has_panes: bool,
    /// What its idle chats will run by themselves; see [`ScheduledRow`].
    scheduled: Option<Arc<str>>,
}

impl WorktreeRowState {
    fn ink(&self) -> RowInk {
        RowInk::of(self.has_panes, self.unread)
    }
}

/// The color a navigation row's leading glyph takes.
///
/// Worktree pull requests retain their state colors; channel identity stays
/// neutral, with activity shown separately in the indicator slot. Small and
/// `Copy` so the style closure resolves it against the drawing theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlyphTone {
    Ink(RowInk),
    PullRequest(PullRequestTone),
}

impl GlyphTone {
    fn color(self, theme: &cosmic::Theme) -> cosmic::iced::Color {
        match self {
            Self::Ink(ink) => ink.icon_color(theme),
            Self::PullRequest(tone) => tone.color(theme),
        }
    }
}

fn channel_ink(channel: &SidebarChannel, listing: Listing) -> RowInk {
    deletion_ink(
        RowInk::of(channel.has_panes, channel.unread).listed(listing),
        channel.deletion.as_ref(),
    )
}

/// The kind of workspace a row stands for, which decides the glyph it leads
/// with wherever it is drawn.
#[derive(Debug, Clone, Copy)]
enum WorkspaceGlyph<'a> {
    Channel,
    /// The main checkout's own channel, marked as the primary worktree is.
    MainCheckout,
    Worktree(&'a SidebarWorktree),
}

impl WorkspaceGlyph<'_> {
    fn icon(self) -> widget::icon::Handle {
        match self {
            Self::Channel => Icon::Channel.handle(),
            Self::MainCheckout => Icon::Home.handle(),
            Self::Worktree(worktree) => worktree
                .chrome
                .pull_request
                .as_ref()
                .map_or_else(worktree_icon, pull_request_icon),
        }
    }

    /// A channel's identity stays neutral, its activity shown beside it; a
    /// worktree's pull request keeps its state's tone.
    fn tone(self, ink: RowInk) -> GlyphTone {
        match self {
            Self::Channel | Self::MainCheckout => GlyphTone::Ink(ink),
            Self::Worktree(worktree) => worktree_glyph_tone(
                worktree.chrome.pull_request.as_ref().map(pull_request_tone),
                ink,
            ),
        }
    }
}

/// The glyph a channel or worktree row leads with, in the row's `ink`. Every
/// row and mark for a workspace draws its glyph with it, so a workspace looks
/// the same wherever it is drawn.
fn row_glyph<'a, Message: 'a>(
    kind: WorkspaceGlyph<'_>,
    ink: RowInk,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    toned_glyph(kind.icon(), kind.tone(ink), size)
}

/// A workspace the sidebar lists, for drawing its row's glyph elsewhere.
#[derive(Debug, Clone, Copy)]
pub enum WorkspaceMark<'a> {
    /// A folder project, opened as a whole.
    Project(&'a SidebarProject),
    /// A folder outside any project.
    Folder,
    /// A worktree, or `None` for one no longer in the model, which keeps
    /// the plain worktree glyph.
    Worktree(Option<&'a SidebarWorktree>),
    /// A channel, or `None` for one no longer in the model, which keeps the
    /// plain channel glyph.
    Channel(Option<&'a SidebarChannel>),
}

/// The glyph the expanded sidebar leads a workspace's row with, in its
/// column: a folder project's avatar, a worktree's pull request or branch,
/// and a channel's members or else its own glyph. The workspace switcher
/// draws its rows with it, so a workspace is recognised by the same mark in
/// both places.
pub fn workspace_mark<Message: 'static>(
    mark: WorkspaceMark<'_>,
    ink: RowInk,
) -> Element<'static, Message> {
    let glyph = match mark {
        WorkspaceMark::Project(project) => project_icon(project, ROW_ICON_SIZE),
        WorkspaceMark::Folder => folder_icon(ROW_ICON_SIZE),
        WorkspaceMark::Worktree(Some(worktree)) => worktree_status_glyph(worktree, false, ink),
        WorkspaceMark::Worktree(None) => {
            ink_glyph(worktree_icon(), ink, CHILD_ROW_ICON_SIZE).into()
        }
        WorkspaceMark::Channel(channel) => channel
            .and_then(|channel| members::view(&channel.members, members::Ground::Row, ink))
            .unwrap_or_else(|| {
                row_glyph(
                    channel.map_or(WorkspaceGlyph::Channel, SidebarChannel::glyph),
                    ink,
                    CHILD_ROW_ICON_SIZE,
                )
                .into()
            }),
    };
    widget::container(glyph)
        .center_x(Length::Fixed(ROW_ICON_WIDTH))
        .into()
}

/// Any other glyph that stands in a row's glyph column, in the row's `ink`.
fn ink_glyph<'a, Message: 'a>(
    icon: widget::icon::Handle,
    ink: RowInk,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    toned_glyph(icon, GlyphTone::Ink(ink), size)
}

fn toned_glyph<'a, Message: 'a>(
    icon: widget::icon::Handle,
    tone: GlyphTone,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(widget::icon(icon).size(size)).class(theme::Container::custom(move |theme| {
        cosmic::iced::widget::container::Style {
            // Resolved here, against the theme this frame is drawing with: this
            // builder runs once per visible row, and reaching for
            // `cosmic::theme::active()` locked the process-global theme and
            // cloned it that many times per frame.
            icon_color: Some(tone.color(theme)),
            ..Default::default()
        }
    }))
}

/// A neutral pull request carries no news, so its glyph follows the row's ink
/// like the plain worktree glyph it stands in for. A draft is always drawn
/// quiet: beside open rows that sets it apart, and beside idle rows, whose
/// glyphs are just as quiet, its draft glyph's shape is what tells it apart.
fn worktree_glyph_tone(pull_request: Option<PullRequestTone>, ink: RowInk) -> GlyphTone {
    match pull_request {
        None | Some(PullRequestTone::Neutral) => GlyphTone::Ink(ink),
        Some(tone) => GlyphTone::PullRequest(tone),
    }
}

/// The one live indicator a channel row shows in its reserved slot.
///
/// Attention outranks the chat count: a channel whose agent is working or
/// waiting is the reason to look at the sidebar at all, and the count stays in
/// the row's accessible name and tooltip either way. A chat the provider will
/// run again by itself is next: without its mark a looping chat reads as
/// finished.
fn channel_status(
    attention: AttentionSummary,
    chats: usize,
    scheduled: Option<&str>,
) -> Option<RowStatus<SidebarAction>> {
    attention_status(attention, StatusTooltip::Row)
        .or_else(|| scheduled.map(|_| scheduled_status()))
        .or_else(|| {
            (chats > 1).then(|| {
                let label = rail::count_label(chats);
                RowStatus {
                    width_bound: crate::ui_controls::count_badge_width_bound(&label),
                    // The row's name says how many chats it holds.
                    element: crate::ui_controls::decorative(crate::ui_controls::count_badge(
                        label,
                        Default::default(),
                    )),
                }
            })
        })
}

/// The one live indicator a worktree or checkout row shows in its reserved
/// slot. Every attention state outranks the loop mark, which asks nothing of
/// the user; without it a looping chat's row reads as finished between runs.
fn worktree_status(row_state: &WorktreeRowState) -> Option<RowStatus<SidebarAction>> {
    match worktree_indicator(row_state)? {
        // The row tooltip describes the checkout and its schedule. Live
        // attention still needs the mark's own tooltip.
        // The row's name says the same news and its agent's state, so the
        // mark is not read again after it.
        WorktreeIndicator::Attention(summary) => attention_status(summary, StatusTooltip::Mark)
            .map(|status| RowStatus {
                element: crate::ui_controls::decorative(status.element),
                width_bound: status.width_bound,
            }),
        WorktreeIndicator::Scheduled => Some(scheduled_status()),
    }
}

/// Which of its states a worktree row's slot shows; see [`worktree_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeIndicator {
    Attention(AttentionSummary),
    Scheduled,
}

fn worktree_indicator(row_state: &WorktreeRowState) -> Option<WorktreeIndicator> {
    [
        row_state.attention,
        AttentionSummary::card(row_state.activity, row_state.unread, None),
    ]
    .into_iter()
    .find(|summary| summary.state().is_some())
    .map(WorktreeIndicator::Attention)
    .or(row_state
        .scheduled
        .is_some()
        .then_some(WorktreeIndicator::Scheduled))
}

/// What a row's tooltip and accessible name say of its chats the provider
/// will run again by themselves, as the chat's own footer mark names it.
fn scheduled_line(scheduled: &str) -> String {
    format!("Scheduled: {scheduled}")
}

/// The loop mark of a row whose idle chats the provider will run again by
/// themselves. It is muted and asks nothing of the user, so it gives way to
/// every attention state. Rows describe the schedule in their own tooltip.
fn scheduled_status<Message: Clone + 'static>() -> RowStatus<Message> {
    RowStatus {
        element: crate::ui_controls::passive_icon(Icon::Repeat.handle(), ROW_ICON_SIZE),
        width_bound: ROW_STATUS_WIDTH,
    }
}

/// A state's mark at `size`, in its tone: the one drawing of each state that
/// every surface showing an agent's state uses.
pub fn attention_mark<'a, Message: Clone + 'a>(
    state: AttentionState,
    size: u16,
) -> Element<'a, Message> {
    let look = state.look();
    let ink = look.tone.color();
    match look.mark {
        attention::Mark::Spinner => crate::ui_controls::activity_spinner(f32::from(size), ink),
        attention::Mark::Dot => {
            // The dot is a third of the glyph box, centred in it, so it
            // takes the glyph's room in a row rather than moving its text.
            let dot = (f32::from(size) / 3.0).round();
            widget::container(
                widget::container(cosmic::iced::widget::Space::new())
                    .width(Length::Fixed(dot))
                    .height(Length::Fixed(dot))
                    .class(theme::Container::custom(move |theme| {
                        cosmic::iced::widget::container::Style {
                            background: Some(cosmic::iced::Background::Color(ink(theme))),
                            border: cosmic::iced::Border {
                                radius: (dot / 2.0).into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    })),
            )
            .center(Length::Fixed(f32::from(size)))
            .into()
        }
        attention::Mark::Glyph(icon) => widget::container(widget::icon(icon.handle()).size(size))
            .class(theme::Container::custom(move |theme| {
                cosmic::iced::widget::container::Style {
                    icon_color: Some(ink(theme)),
                    ..Default::default()
                }
            }))
            .into(),
    }
}

/// A status glyph at `size`: an agent state's mark where the glyph names one,
/// else the glyph in the muted ink of an informative icon.
pub fn status_glyph<'a, Message: Clone + 'a>(glyph: Icon, size: u16) -> Element<'a, Message> {
    match AttentionState::of_glyph(glyph) {
        Some(state) => attention_mark(state, size),
        None => crate::ui_controls::passive_icon(glyph, size),
    }
}

/// A row's live state at its trailing end, or nothing when there is none.
///
/// Unread news on its own is an accent count badge, the same pill the
/// projects rail pins to a glyph. A more urgent state keeps its own mark at
/// the end, where every row's state sits, with the unread count badged beside
/// it: the count stays the accent's, so a red or yellow mark never reads as
/// a count of failures or waits. The tooltip says the whole summary.
pub fn attention_indicator<Message: Clone + 'static>(
    summary: AttentionSummary,
) -> Option<Element<'static, Message>> {
    attention_status(summary, StatusTooltip::Mark).map(|status| status.element)
}

/// A folded project header's state at its end: as [`attention_indicator`],
/// but with the unread count standing for work in progress beside it; see
/// [`AttentionSummary::folded_header_state`].
fn folded_project_indicator(summary: AttentionSummary) -> Option<Element<'static, SidebarAction>> {
    summary
        .folded_header_state()
        .map(|state| status_of(summary, state, StatusTooltip::Mark).element)
}

/// Which tooltip describes the status when the pointer rests on its mark.
enum StatusTooltip {
    Row,
    Mark,
}

/// What a row draws at its end, with the most room it can take there, for a
/// control laid over the row's end that must cover it. The two come from one
/// place so they cannot disagree.
struct RowStatus<Message> {
    element: Element<'static, Message>,
    width_bound: f32,
}

impl<Message> RowStatus<Message> {
    fn split(status: Option<Self>) -> (Option<Element<'static, Message>>, f32) {
        status.map_or((None, 0.0), |status| {
            (Some(status.element), status.width_bound)
        })
    }
}

fn attention_status<Message: Clone + 'static>(
    summary: AttentionSummary,
    tooltip: StatusTooltip,
) -> Option<RowStatus<Message>> {
    summary
        .state()
        .map(|state| status_of(summary, state, tooltip))
}

/// What a row with `summary` draws at its end for `state`, the state it
/// shows.
fn status_of<Message: Clone + 'static>(
    summary: AttentionSummary,
    state: AttentionState,
    tooltip: StatusTooltip,
) -> RowStatus<Message> {
    if summary.unread == 0 {
        let mark = attention_mark(state, ROW_ICON_SIZE);
        return RowStatus {
            element: match tooltip {
                StatusTooltip::Row => crate::ui_controls::decorative(mark),
                StatusTooltip::Mark => crate::interaction::tooltip(mark, state.look().label),
            },
            width_bound: ROW_STATUS_WIDTH,
        };
    }
    let label = rail::count_label(summary.unread);
    let count_width = crate::ui_controls::count_badge_width_bound(&label);
    let count = crate::ui_controls::count_badge(label, crate::ui_controls::CountTone::Accent);
    let (indicator, width_bound) = if state == AttentionState::Unread {
        (count, count_width)
    } else {
        // The mark keeps the slot's own width, so it lines up with the bare
        // mark on the next row.
        let mark = widget::container(attention_mark(state, ROW_ICON_SIZE))
            .center_x(Length::Fixed(ROW_STATUS_WIDTH));
        (
            widget::row::with_children(vec![count, mark.into()])
                .spacing(ATTENTION_COUNT_GAP)
                .align_y(Alignment::Center)
                .into(),
            count_width + ATTENTION_COUNT_GAP + ROW_STATUS_WIDTH,
        )
    };
    RowStatus {
        element: match tooltip {
            // The row's own name says the count, in the summary's words, so
            // its digits are not read again after it.
            StatusTooltip::Row => crate::ui_controls::decorative(indicator),
            StatusTooltip::Mark => crate::interaction::tooltip(indicator, summary.description()),
        },
        width_bound,
    }
}

/// Between an unread count and the more urgent mark it sits beside.
const ATTENTION_COUNT_GAP: f32 = space::XS;

/// A deletion under way takes the reserved slot: it is the one live thing
/// about the row, and outranks whatever the row was doing before.
fn deleting_indicator() -> Element<'static, SidebarAction> {
    crate::interaction::tooltip(
        crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::muted_icon_color),
        "Deleting…",
    )
}

/// A failed deletion is a fact about the row until it is retried, so it is a
/// badge after the reserved slot and leaves live activity where it was. The
/// rail shows it as a warning badge instead; see [`rail_deletion_badges`].
fn deletion_failed_badge(reason: &str) -> Element<'static, SidebarAction> {
    status_icon(Icon::Warning, reason.to_owned(), BadgeTone::Warning)
}

/// A rail row's badges: a deletion under way or failed takes them over, as it
/// takes over the expanded row's status slot; otherwise its live attention.
fn rail_deletion_badges(
    deletion: Option<&RowDeletion>,
    attention: AttentionSummary,
    scheduled: bool,
) -> rail::Badges {
    match deletion {
        Some(RowDeletion::Deleting) => rail::Badges::busy(),
        Some(RowDeletion::Failed { .. }) => rail::Badges::warning(),
        None => rail::Badges::attention(attention).scheduled(scheduled),
    }
}

/// A row's tooltip. The rail has no room for the expanded row's "Deleting…"
/// caption or its failure badge, so its tooltip says what they would.
fn rail_tooltip(
    tooltip: &str,
    deletion: Option<&RowDeletion>,
    compact: bool,
) -> crate::interaction::TipBody<'static> {
    let tip = crate::interaction::RichTip::new(tooltip.to_owned());
    match deletion.filter(|_| compact) {
        Some(RowDeletion::Deleting) => tip.note("Deleting…").into(),
        Some(RowDeletion::Failed { reason, .. }) => {
            tip.error(format!("Could not delete: {reason}")).into()
        }
        None => tooltip.to_owned().into(),
    }
}

/// A row being deleted reads as muted as a creation's row does, glyph and
/// label alike; the name stays so the user can tell which row it is.
fn deletion_ink(ink: RowInk, deletion: Option<&RowDeletion>) -> RowInk {
    if deletion == Some(&RowDeletion::Deleting) {
        RowInk::Muted
    } else {
        ink
    }
}

/// The answers a row's failed deletion offers: run it again, or keep the row
/// and stop asking.
struct FailedDeletionAnswers {
    retry: Option<SidebarAction>,
    retry_id: Id,
    dismiss: Option<SidebarAction>,
    dismiss_id: Id,
}

/// Mounts a row with the trailing answers a failed deletion offers.
fn with_failed_deletion_answers(
    row: Element<'static, SidebarAction>,
    deletion: Option<&RowDeletion>,
    compact: bool,
    label: &str,
    answers: FailedDeletionAnswers,
) -> Element<'static, SidebarAction> {
    let Some(RowDeletion::Failed { can_keep, .. }) = deletion.filter(|_| !compact) else {
        return row;
    };
    let mut row = widget::row::with_capacity(3)
        .align_y(Alignment::Center)
        .push(row)
        .push(icon_action(
            Icon::Refresh,
            format!("Retry deleting {label}"),
            answers.retry,
            answers.retry_id,
        ));
    if *can_keep {
        row = row.push(icon_action(
            Icon::Close,
            format!("Keep {label} and dismiss the failed deletion"),
            answers.dismiss,
            answers.dismiss_id,
        ));
    }
    row.into()
}

/// A row's accessible name with the deletion it is part of.
fn with_deletion_name(
    name: Cow<'static, str>,
    kind: &str,
    label: &str,
    deletion: Option<&RowDeletion>,
) -> Cow<'static, str> {
    match deletion {
        None => name,
        Some(RowDeletion::Deleting) => Cow::Owned(format!("Deleting {kind} {label}")),
        Some(RowDeletion::Failed { reason, .. }) => {
            Cow::Owned(format!("{name}, could not be deleted: {reason}"))
        }
    }
}

/// `attention` is the news the row draws; see [`SidebarState::shown_attention`].
fn channel_view(
    project: &SidebarProject,
    channel: &SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let deletion = channel.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = channel_ink(channel, listing);
    // Who is at work stands in for the glyph. A channel on its way out shows
    // only the muted glyph its label recedes with.
    let mark = (!deleting)
        .then(|| {
            members::view(
                &channel.members,
                if compact {
                    members::Ground::Rail
                } else {
                    members::Ground::Row
                },
                ink,
            )
        })
        .flatten();
    let has_members = mark.is_some();
    let glyph: Element<'static, SidebarAction> = mark.unwrap_or_else(|| {
        row_glyph(
            channel.glyph(),
            ink,
            if compact {
                rail::CHILD_GLYPH
            } else {
                CHILD_ROW_ICON_SIZE
            },
        )
        .into()
    });
    let mut indicator_width = 0.0;
    let mut content = if compact {
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, channel.scheduled.is_some()),
        )
    } else {
        let label = search_label(
            &channel.title,
            query,
            CHILD_ROW_TEXT_SIZE,
            ink.text_class(),
            false,
        );
        let (indicator, width) = match deletion {
            Some(RowDeletion::Deleting) => (Some(deleting_indicator()), ROW_STATUS_WIDTH),
            // The mark and its badge show who is there, and the tooltip
            // lists them, so the row's end keeps to news.
            _ if has_members => RowStatus::split(
                attention_status(attention, StatusTooltip::Row)
                    .or_else(|| channel.scheduled.as_ref().map(|_| scheduled_status())),
            ),
            _ => RowStatus::split(channel_status(
                attention,
                channel.chats,
                channel.scheduled.as_deref(),
            )),
        };
        indicator_width = width;
        grid.content(glyph, Some(label), indicator)
    };
    if !compact {
        match deletion {
            Some(RowDeletion::Deleting) => content = content.push(design::caption("Deleting…")),
            Some(RowDeletion::Failed { reason, .. }) => {
                content = content.push(deletion_failed_badge(reason))
            }
            None => {}
        }
    }
    // A channel on its way out is not somewhere to go, nor something to
    // delete twice.
    let inert = modal_open || deleting;
    let action = grid
        .control(content, channel.selected)
        .id(channel.open_id.clone())
        .name(with_deletion_name(
            Cow::Owned(format!(
                "{}{}",
                channel.accessible_name,
                listing.accessible_suffix()
            )),
            "channel",
            &channel.title,
            deletion,
        ))
        .on_press_maybe(gated(
            row_open(navigation::Current::Channel(project, channel)),
            inert,
        ));
    let action = row_quick_delete(
        crate::interaction::tooltip(
            action,
            rail_tooltip(
                &with_new_slot_hint(channel.tooltip(compact), new_slot),
                deletion,
                compact,
            ),
        ),
        &channel.delete_name,
        gated(
            SidebarAction::DeleteChannel {
                channel_id: channel.id,
            },
            inert,
        ),
        channel.delete_id.clone(),
        compact,
        channel.selected,
        indicator_width,
    );
    crate::reorder::channel_target(
        grid.mount(with_failed_deletion_answers(
            channel_context_controls(action, channel.id, inert, selection_count, new_slot),
            deletion,
            compact,
            &channel.title,
            FailedDeletionAnswers {
                retry: gated(
                    SidebarAction::RetryChannelDeletion {
                        channel_id: channel.id,
                    },
                    modal_open,
                ),
                retry_id: entity_id("channel.retry-delete", channel.id),
                dismiss: gated(
                    SidebarAction::DismissChannelDeletion {
                        channel_id: channel.id,
                    },
                    modal_open,
                ),
                dismiss_id: entity_id("channel.dismiss-delete", channel.id),
            },
        )),
        channel.id,
        !inert,
    )
}

/// A child row's leading glyph, in the row's tone.
fn child_glyph(icon: Icon, tone: GlyphTone, compact: bool) -> Element<'static, SidebarAction> {
    widget::container(widget::icon(icon.handle()).size(if compact {
        rail::CHILD_GLYPH
    } else {
        CHILD_ROW_ICON_SIZE
    }))
    .class(theme::Container::custom(move |theme| {
        cosmic::iced::widget::container::Style {
            icon_color: Some(tone.color(theme)),
            ..Default::default()
        }
    }))
    .into()
}

/// A row's title followed by where it is, dimmed: "Codex chat · fix-sidebar".
/// The title keeps the width it needs and the place gives way first, since
/// the title is what tells two rows apart. Only once the place is gone does
/// the title itself fade.
fn titled_label(
    title: &str,
    place: Option<&str>,
    query: &str,
    ink: RowInk,
) -> Element<'static, SidebarAction> {
    let Some(place) = place else {
        return search_label(title, query, CHILD_ROW_TEXT_SIZE, ink.text_class(), false);
    };
    // The title shrinks to its text and is laid out before the filling
    // place, so it fades only if the row cannot hold even that.
    widget::row::with_children(vec![
        search_text(title, query, CHILD_ROW_TEXT_SIZE, ink.text_class(), false).into(),
        crate::ui_controls::fade_text(format!(" · {place}"))
            .size(CHILD_ROW_TEXT_SIZE)
            .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
                ROW_TEXT_LINE.into(),
            ))
            .class(theme::Text::Custom(design::secondary_text))
            .width(Length::Fill)
            .into(),
    ])
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

/// One pane the Attention list names on its own row: its kind, its title and
/// the checkout it runs in, and its news in the indicator slot. Opening it
/// goes to that checkout, focuses the pane and reads it.
fn card_view(
    project: &SidebarProject,
    card: &SidebarCard,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    modal_open: bool,
    compact: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let listing = nav.card_listing(card);
    let ink = RowInk::Full.listed(listing);
    let checkout = card.checkout(project);
    let glyph = child_glyph(card.icon(), GlyphTone::Ink(ink), compact);
    let shown = nav.shown_attention(card.attention);
    let scheduled = nav.row_schedule(ScheduledRow::Card(card.id));
    let content = if compact {
        grid.rail(
            glyph,
            rail::Badges::attention(shown).scheduled(scheduled.is_some()),
        )
    } else {
        grid.content(
            glyph,
            Some(titled_label(&card.title, checkout, &nav.query, ink)),
            attention_status(shown, StatusTooltip::Row)
                .or_else(|| scheduled.map(|_| scheduled_status()))
                .map(|status| status.element),
        )
    };
    let place = checkout.map_or_else(String::new, |checkout| format!(" in {checkout}"));
    let news = card.attention.description();
    let news = if news.is_empty() {
        news
    } else {
        format!(", {news}")
    };
    let schedule = scheduled.map_or_else(String::new, |scheduled| {
        format!(", {}", scheduled_line(scheduled))
    });
    let name = format!(
        "Open pane {}{place}{news}{schedule}{}",
        card.title,
        listing.accessible_suffix()
    );
    let mut tip = checkout.map_or_else(
        || card.title.clone(),
        |checkout| format!("{} · {checkout}", card.title),
    );
    let news = card.attention.description();
    if !news.is_empty() {
        tip.push('\n');
        tip.push_str(&news);
    }
    if let Some(scheduled) = scheduled {
        tip.push('\n');
        tip.push_str(&scheduled_line(scheduled));
    }
    let new_slot = nav.opens_in_new_slot(SelectionRow::Card(card.id));
    let tip = with_new_slot_hint(Cow::Owned(tip), new_slot).into_owned();
    let control = grid
        .control(content, drawn_followed_card == Some(card.id))
        .id(card.open_id.clone())
        .name(name)
        .on_press_maybe(gated(
            row_open(navigation::Current::Card(project, card)),
            modal_open,
        ));
    RowInteraction::selectable(
        grid.mount(card_context_controls(
            crate::interaction::tooltip(control, tip),
            card.id,
            modal_open,
            new_slot,
        )),
        SelectionRow::Card(card.id),
        nav,
        !modal_open,
    )
}

pub fn in_progress_focus_id() -> Id {
    stable_id("attention.in_progress")
}

/// Whether keyboard focus is on one of the In progress rows drawn now.
///
/// Folding the section takes those rows out of the widget tree and their
/// focus with them, which would leave the next Tab to start over from the
/// window's first control. Only the tree drawn before the fold can say where
/// focus is, so a fold asks this first and then hands focus to the header.
pub fn in_progress_holds_focus(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> cosmic::iced::Task<bool> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Probe {
        rows: Vec<Id>,
        inside: bool,
    }
    impl Operation<bool> for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<bool>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.inside |= state.is_focused() && id.is_some_and(|id| self.rows.contains(id));
        }
        // Unlike `find_focused`, this always answers, so the fold it gates
        // happens whether or not anything has focus.
        fn finish(&self) -> operation::Outcome<bool> {
            operation::Outcome::Some(self.inside)
        }
    }
    let rows = in_progress_rows(&model.projects, &state.nav, compact)
        .into_iter()
        .map(|row| selection_row_focus_id(row.row()))
        .collect();
    cosmic::iced::advanced::widget::operate(Probe {
        rows,
        inside: false,
    })
}

/// Which of `rows` has keyboard focus, if any.
pub fn focused_row(rows: Vec<SelectionRow>) -> cosmic::iced::Task<Option<SelectionRow>> {
    cosmic::iced::advanced::widget::operate(focused_row_probe(rows))
}

/// The operation behind [`focused_row`].
fn focused_row_probe(
    rows: Vec<SelectionRow>,
) -> impl cosmic::iced::advanced::widget::Operation<Option<SelectionRow>> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Probe {
        rows: Vec<(Id, SelectionRow)>,
        focused: Option<SelectionRow>,
    }
    impl Operation<Option<SelectionRow>> for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<SelectionRow>>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused()
                && let Some(id) = id
                && let Some((_, row)) = self.rows.iter().find(|(row_id, _)| row_id == id)
            {
                self.focused = Some(*row);
            }
        }
        // Always answers, so the caller hears that no row has focus too.
        fn finish(&self) -> operation::Outcome<Option<SelectionRow>> {
            operation::Outcome::Some(self.focused)
        }
    }
    Probe {
        rows: rows
            .into_iter()
            .map(|row| (selection_row_focus_id(row), row))
            .collect(),
        focused: None,
    }
}

/// The Attention list's last section: channels and panes whose agents are
/// working and need nothing from the user yet. They are worth knowing about
/// but not acting on, so they sit below everything that is, under one header
/// the user can fold; folded, the header's spinner still says work goes on.
fn in_progress_section(
    rows: &[InProgressRow<'_>],
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let collapsed = nav.in_progress_collapsed;
    let count = rows.len();
    // A channel can have more than one agent at work, so the header counts
    // agents, as its accessible name does, rather than the rows below it.
    let agents: usize = rows.iter().map(|row| row.attention().working).sum();
    let name = format!(
        "{} In progress, {agents} agent{} working",
        if collapsed { "Expand" } else { "Collapse" },
        if agents == 1 { "" } else { "s" }
    );
    let grid = RowGrid::child(compact);
    let glyph: Element<'static, SidebarAction> = if collapsed {
        Icon::ChevronRight
    } else {
        Icon::ChevronDown
    }
    .handle()
    .icon()
    .size(CHILD_ROW_ICON_SIZE)
    .into();
    let content = if compact {
        grid.rail(glyph, rail::Badges::in_progress(agents, collapsed))
    } else {
        // The count follows the label, as the Worktrees header's does. Folded,
        // a spinner in the indicator slot says the hidden rows are still at
        // work.
        let label = widget::row::with_children(vec![
            design::body("In progress").into(),
            crate::ui_controls::count_badge(agents.to_string(), Default::default()),
            widget::Space::new().width(Length::Fill).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        let indicator = collapsed.then(|| {
            crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::activity_color)
        });
        grid.content(
            Icon::AgentWorking.handle().icon().size(CHILD_ROW_ICON_SIZE),
            Some(label.into()),
            indicator,
        )
        .push(
            widget::container(glyph)
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .center_y(Length::Fill),
        )
    };
    let header = grid
        .control(content, false)
        .id(in_progress_focus_id())
        .name(name.clone())
        .on_press_maybe(gated(SidebarAction::ToggleInProgress, modal_open));
    let mut column = widget::column::with_capacity(1 + if collapsed { 0 } else { count })
        .width(Length::Fill)
        .push(grid.mount(crate::interaction::tooltip(header, name)));
    if !collapsed {
        for row in rows {
            column = column.push(in_progress_row(
                *row,
                nav,
                drawn_followed_card,
                compact,
                modal_open,
            ));
        }
    }
    if compact {
        rail::group(column.into(), true)
    } else {
        column.into()
    }
}

/// An "In progress" row, drawn like the row it stands for: its kind, its
/// title and where it is, and its work in the indicator slot. The section
/// gathers rows from every project, so the place names the project, and for
/// a pane also its checkout: "Claude Code · cagents › fix-sidebar".
fn in_progress_row(
    row: InProgressRow<'_>,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let place = row.place();
    let (kind, title, icon, attention, selected, id, action) = match row.item {
        InProgressItem::Channel(channel) => (
            "channel",
            &channel.title,
            Icon::Channel,
            channel.attention,
            channel.selected,
            channel.open_id.clone(),
            row_open(navigation::Current::Channel(row.project, channel)),
        ),
        InProgressItem::Card(card) => (
            "pane",
            &card.title,
            card.icon(),
            card.attention,
            drawn_followed_card == Some(card.id),
            card.open_id.clone(),
            row_open(navigation::Current::Card(row.project, card)),
        ),
    };
    let glyph = child_glyph(icon, GlyphTone::Ink(RowInk::Full), compact);
    let content = if compact {
        grid.rail(glyph, rail::Badges::attention(attention))
    } else {
        grid.content(
            glyph,
            Some(titled_label(title, Some(&place), &nav.query, RowInk::Full)),
            attention_status(attention, StatusTooltip::Row).map(|status| status.element),
        )
    };
    let news = attention.description();
    let control = grid
        .control(content, selected)
        .id(id)
        .name(format!("Open {kind} {title} in {place}, {news}"))
        .on_press_maybe(gated(action, modal_open));
    let tip = format!("{title} · {place}\n{news}");
    let tip = with_new_slot_hint(Cow::Owned(tip), nav.opens_in_new_slot(row.row())).into_owned();
    let control = grid.mount(crate::interaction::tooltip(control, tip));
    let control = match row.item {
        InProgressItem::Channel(channel) => channel_context_controls(
            control,
            channel.id,
            modal_open,
            nav.rows.group_size(SelectionRow::Channel(channel.id)),
            nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
        ),
        InProgressItem::Card(card) => card_context_controls(
            control,
            card.id,
            modal_open,
            nav.opens_in_new_slot(SelectionRow::Card(card.id)),
        ),
    };
    RowInteraction::selectable(control, row.row(), nav, !modal_open)
}

/// Keep the row's primary button and its destructive quick action separate.
/// An expanded row shows the button on hover or focus, over the end of the
/// row on the row's own hovered fill, `selected` saying whether that is the
/// selected row's. The content keeps its whole width either way, so nothing
/// in the row moves when the pointer enters it. The rail has no room for the
/// action at all.
///
/// The fill reaches `covers` in from the row's content edge where that is
/// further than the button, so a status wider than its reserved slot, such
/// as a long unread count, is hidden whole rather than peeking out beside
/// the button.
fn row_quick_delete(
    content: Element<'static, SidebarAction>,
    label: &str,
    action: Option<SidebarAction>,
    id: Id,
    compact: bool,
    selected: bool,
    covers: f32,
) -> Element<'static, SidebarAction> {
    // A rail cell is one glyph wide: a hover-revealed delete would land on
    // the badges and next to the glyph a press means to open. The row's
    // context menu and the Delete key still reach it.
    if compact {
        return content;
    }
    let control = centered_icon_button(Icon::Delete, ICON_CONTROL_SIZE, WORKTREE_ROW_HEIGHT)
        .class(sidebar_button_style(false))
        .id(id)
        .name(label.to_owned())
        .on_press_maybe(action);
    let width = quick_delete_width(covers) + QUICK_DELETE_LEAD;
    let ground = widget::container(crate::interaction::tooltip(control, label.to_owned()))
        .align_right(width)
        .height(WORKTREE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .class(hovered_row_end(selected, width, QUICK_DELETE_LEAD));
    let controls = widget::container(ground).align_right(Length::Fill).into();
    RowInteraction::actions(content, controls, 0.0)
}

/// How far [`row_quick_delete`]'s fill fades in over the title before the
/// part of it that covers: as far as a title that runs out of room fades.
const QUICK_DELETE_LEAD: f32 = crate::interaction::OVERFLOW_FADE;

/// How far in from a row's end [`row_quick_delete`]'s opaque fill reaches
/// over a status `covers` wide at the end of the row's content.
fn quick_delete_width(covers: f32) -> f32 {
    ICON_CONTROL_SIZE.max(ROW_GUTTER + covers).ceil()
}

/// The opaque fill of a hovered row's trailing end: the row's hovered fill
/// laid over the sidebar's ground, rounded on the right as the row is. Its
/// first `lead` pixels of `width` fade in over the title beneath, so the
/// title gives way to the control rather than being cut at its edge.
fn hovered_row_end(selected: bool, width: f32, lead: f32) -> theme::Container<'static> {
    theme::Container::custom(move |theme| {
        let ground: cosmic::iced::Color = theme.cosmic().primary(false).base.into();
        let fill = opaque_row_fill(theme, ground, HOVERED_ROW_ALPHA, selected);
        let radius = theme.cosmic().corner_radii.radius_s;
        let opaque = (lead / width).clamp(0.0, 1.0);
        cosmic::iced::widget::container::Style {
            // iced points 0 rad upwards; a quarter turn runs the fill from
            // clear at the start towards its opaque end.
            background: Some(cosmic::iced::Background::Gradient(
                cosmic::iced::Gradient::Linear(
                    cosmic::iced::gradient::Linear::new(cosmic::iced::Radians(
                        std::f32::consts::FRAC_PI_2,
                    ))
                    .add_stop(0.0, cosmic::iced::Color { a: 0.0, ..fill })
                    .add_stop(opaque, fill)
                    .add_stop(1.0, fill),
                ),
            )),
            border: cosmic::iced::Border {
                radius: [0.0, radius[1], radius[2], 0.0].into(),
                ..Default::default()
            },
            ..Default::default()
        }
    })
}

/// The fill a row in [`sidebar_button_style`] shows over `ground`, made
/// opaque: what a control laid over the row's end paints so the row runs
/// on beneath it unseen. `pointer` is how much the pointer deepens it:
/// nothing, [`HOVERED_ROW_ALPHA`] or [`PRESSED_ROW_ALPHA`].
pub fn opaque_row_fill(
    theme: &cosmic::Theme,
    ground: cosmic::iced::Color,
    pointer: f32,
    selected: bool,
) -> cosmic::iced::Color {
    let ink: cosmic::iced::Color = theme.current_container().on.into();
    let alpha = pointer + if selected { SELECTED_ROW_ALPHA } else { 0.0 };
    design::mix(ground, ink, alpha)
}

/// The commands a channel row offers on right-click.
///
/// A channel is the only navigation row whose contents exist nowhere else, so
/// deleting one is destructive and the entry says so with an ellipsis: the
/// application answers it with a confirmation rather than a removal.
fn channel_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    channel_id: ChannelId,
    modal_open: bool,
    selection_count: Option<usize>,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    let Some(menu) = (!modal_open && selection_count.is_some()).then(|| {
        let mut entries = vec![Item::Button(
            match selection_count {
                Some(count) if count > 1 => format!(
                    "{}…",
                    SelectionRow::Channel(channel_id).deletion_label(count)
                ),
                _ => "Delete channel…".to_owned(),
            },
            Some(Icon::Delete.handle()),
            ChannelContextCommand(
                channel_id,
                selection_count.unwrap_or(1) > 1,
                ChannelMenuCommand::Delete,
            ),
        )];
        if selection_count == Some(1) {
            entries.insert(
                0,
                Item::Button(
                    "Rename channel…".into(),
                    Some(Icon::Rename.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::Rename),
                ),
            );
            entries.insert(
                1,
                Item::Button(
                    "Mark as read".into(),
                    Some(Icon::Check.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::MarkRead),
                ),
            );
        }
        if selection_count == Some(1) {
            entries.insert(2, Item::Divider);
            if new_slot {
                entries.insert(0, Item::Divider);
                entries.insert(
                    0,
                    Item::Button(
                        NEW_SLOT_LABEL.into(),
                        Some(Icon::Grid.handle()),
                        ChannelContextCommand(channel_id, false, ChannelMenuCommand::OpenInNewSlot),
                    ),
                );
            }
        }
        items(&std::collections::HashMap::new(), entries)
    }) else {
        return content.into();
    };
    crate::interaction::context_menu(content, menu)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChannelContextCommand(ChannelId, bool, ChannelMenuCommand);

/// What a row's menu calls opening it in a new slot of the workspace.
const NEW_SLOT_LABEL: &str = "Open in new slot";

/// How a row's tooltip says to open it in a new slot.
const NEW_SLOT_HINT: &str = if cfg!(target_os = "macos") {
    "Middle-click or Cmd+Enter to open in a new slot"
} else {
    "Middle-click or Ctrl+Enter to open in a new slot"
};

/// `tooltip`, saying how to open the row in a new slot when it can be.
fn with_new_slot_hint(tooltip: Cow<'_, str>, new_slot: bool) -> Cow<'_, str> {
    if new_slot {
        Cow::Owned(format!("{tooltip}\n{NEW_SLOT_HINT}"))
    } else {
        tooltip
    }
}

/// A pane row's menu, which holds only Open in new slot, marked with the
/// workspace's own icon, while the workspace shows; otherwise the row has
/// none, as before.
fn card_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    card: CardId,
    modal_open: bool,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    if modal_open || !new_slot {
        return content.into();
    }
    let menu = widget::menu::items(
        &std::collections::HashMap::new(),
        vec![widget::menu::Item::Button(
            NEW_SLOT_LABEL,
            Some(Icon::Grid.handle()),
            CardContextCommand(card),
        )],
    );
    crate::interaction::context_menu(content, menu)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CardContextCommand(CardId);

impl widget::menu::Action for CardContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        SidebarAction::OpenInNewSlot(SelectionRow::Card(self.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelMenuCommand {
    OpenInNewSlot,
    Delete,
    Rename,
    MarkRead,
}

impl widget::menu::Action for ChannelContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self.2 {
            ChannelMenuCommand::Rename => return SidebarAction::RenameChannel(self.0),
            ChannelMenuCommand::MarkRead => return SidebarAction::MarkChannelRead(self.0),
            ChannelMenuCommand::OpenInNewSlot => {
                return SidebarAction::OpenInNewSlot(SelectionRow::Channel(self.0));
            }
            ChannelMenuCommand::Delete => {}
        }
        if self.1 {
            SidebarAction::DeleteSelectedRows
        } else {
            SidebarAction::DeleteChannel { channel_id: self.0 }
        }
    }
}

fn worktree_accessible_name(
    worktree: &SidebarWorktree,
    WorktreeRowState {
        attention,
        has_panes,
        scheduled,
        ..
    }: &WorktreeRowState,
) -> Cow<'static, str> {
    let mut name = if *has_panes {
        worktree.chrome.accessible_name.to_string()
    } else {
        worktree.chrome.paneless_accessible_name.to_string()
    };
    // Every agent in it, counted by what it is doing, as channel and pane
    // rows count theirs: three working are not one, and one waiting doesn't
    // hide the rest at work.
    let news = attention.description();
    if !news.is_empty() {
        name.push_str(", ");
        name.push_str(&news);
    }
    if let Some(scheduled) = scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    Cow::Owned(name)
}

/// What a worktree's own state contributes to an indicator, as inputs rather
/// than widgets.
///
/// The navigation rail's row and the context inspector both resolve their
/// badges through this, so the two cannot report the same worktree
/// differently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorktreeIndicators<'a> {
    /// The dirty badge's label, such as `3 changes`.
    pub dirty: Option<&'a str>,
    /// The count that label states.
    pub dirty_count: Option<u64>,
    pub pull_request: Option<&'a SidebarPullRequest>,
    pub pending_checks: bool,
}

pub fn worktree_indicators(worktree: &SidebarWorktree) -> WorktreeIndicators<'_> {
    let pull_request = worktree.chrome.pull_request.as_ref();
    WorktreeIndicators {
        dirty: worktree.chrome.dirty_badge.as_deref(),
        dirty_count: worktree
            .dirty
            .as_ref()
            .filter(|dirty| dirty.is_dirty())
            .map(dirty_count),
        pull_request,
        pending_checks: pull_request.is_some_and(SidebarPullRequest::has_pending_checks),
    }
}

fn worktree_view(
    project: &SidebarProject,
    worktree: &SidebarWorktree,
    primary: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    row_state: WorktreeRowState,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    show_changes_icons: bool,
) -> Element<'static, SidebarAction> {
    let project_id = project.id;
    let WorktreeRowState {
        unread: agent_update,
        activity,
        ..
    } = row_state;
    let scheduled = row_state.scheduled.as_deref();
    let chrome = &worktree.chrome;
    // A merged pull request's worktree has served its purpose, so hovering
    // it offers to delete it.
    let quick_delete = !primary
        && worktree
            .pull_request()
            .is_some_and(|pr| pr.state == Some(WorktreePullRequestState::Merged));
    // A worktree's badges follow its status, so the delete covers them as
    // well as the end of its name.
    let grid = RowGrid::child(compact);
    let deletion = worktree.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = row_state.ink();
    // How much of the row's end its status takes, while nothing follows it.
    let mut status_width = 0.0;
    let mut content = if compact {
        // The rail is for live news only. Dirty changes and pending checks are
        // durable facts about the worktree, kept in its tooltip and accessible
        // name and in the expanded row; drawn here they made every worktree
        // look like it wanted attention.
        let mut attention = row_state.attention;
        attention.union(AttentionSummary::card(activity, agent_update, None));
        let glyph = if deleting {
            worktree_glyph_muted(rail::CHILD_GLYPH)
        } else {
            row_glyph(WorkspaceGlyph::Worktree(worktree), ink, rail::CHILD_GLYPH)
        };
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, scheduled.is_some()),
        )
    } else {
        let label = search_label(
            &chrome.label,
            query,
            CHILD_ROW_TEXT_SIZE,
            deletion_ink(ink, deletion).text_class(),
            false,
        );
        let (indicator, width) = match deletion {
            Some(RowDeletion::Deleting) => (Some(deleting_indicator()), ROW_STATUS_WIDTH),
            _ => RowStatus::split(worktree_status(&row_state)),
        };
        status_width = width;
        let glyph = if deleting {
            worktree_glyph_muted(CHILD_ROW_ICON_SIZE).into()
        } else {
            worktree_status_icon(worktree, false, ink)
        };
        grid.content(glyph, Some(label), indicator)
    };
    if !compact {
        match deletion {
            Some(RowDeletion::Deleting) => content = content.push(design::caption("Deleting…")),
            Some(RowDeletion::Failed { reason, .. }) => {
                content = content.push(deletion_failed_badge(reason))
            }
            None => {}
        }
    }
    // Durable attributes, after the live status: each is a fact about the
    // worktree rather than live activity, so none of them moves while an agent
    // starts or stops working. The rail has no room for any of them, and a
    // worktree on its way out has no use for them.
    // A badge after the status ends the row instead, and the delete covers
    // it as it always has.
    if !compact && !deleting {
        let indicators = worktree_indicators(worktree);
        if show_changes_icons && let Some(label) = indicators.dirty {
            content = content.push(status_icon(
                Icon::Changes,
                label.to_owned(),
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
        if let Some(pr) = indicators.pull_request.filter(|pr| pr.review_requested()) {
            content = content.push(crate::interaction::tooltip(
                design::caption(if pr.review_requested_again {
                    "Review again"
                } else {
                    "Review"
                }),
                if pr.review_requested_again {
                    "Your review was requested again"
                } else {
                    "Your review is requested"
                },
            ));
            status_width = 0.0;
        }
        if let Some(checks) = indicators
            .pull_request
            .and_then(SidebarPullRequest::active_checks)
            && matches!(
                checks,
                CheckStatus::Failing | CheckStatus::Pending | CheckStatus::Passing
            )
        {
            content = content.push(check_indicator(checks));
            status_width = 0.0;
        }
        if primary {
            content = content.push(status_icon(
                Icon::Home,
                "Primary worktree",
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
        if worktree.detached {
            content = content.push(status_icon(Icon::Info, "Detached HEAD", BadgeTone::Neutral));
            status_width = 0.0;
        }
        if worktree.locked {
            content = content.push(status_icon(
                Icon::Lock,
                "Locked worktree",
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
    }

    let selected = selection
        == Some(SidebarSelection::Worktree {
            project_id,
            worktree_id: worktree.id,
        });
    // A worktree on its way out is not somewhere to go: opening it would start
    // sessions in a directory Git is about to remove.
    let inert = modal_open || deleting;
    let action = grid
        .control(content, selected)
        .id(chrome.open_id.clone())
        .name(with_deletion_name(
            worktree_accessible_name(worktree, &row_state),
            "worktree",
            &chrome.label,
            deletion,
        ))
        .on_press_maybe(gated(
            row_open(navigation::Current::Worktree(project, worktree)),
            inert,
        ));
    let action: Element<'static, SidebarAction> = action.into();
    let tooltip = match scheduled.filter(|_| !deleting) {
        Some(scheduled) => Cow::Owned(format!("{}\n{}", chrome.tooltip, scheduled_line(scheduled))),
        None => Cow::Borrowed(chrome.tooltip.as_ref()),
    };
    let action = crate::interaction::tooltip(action, rail_tooltip(&tooltip, deletion, compact));
    let action = if quick_delete {
        row_quick_delete(
            action,
            &chrome.delete_name,
            gated(
                SidebarAction::ProjectCommand {
                    project_id,
                    worktree_id: Some(worktree.id),
                    command: ProjectCommand::Delete,
                },
                inert,
            ),
            chrome.delete_id.clone(),
            compact,
            selected,
            status_width,
        )
    } else {
        action
    };
    grid.mount(with_failed_deletion_answers(
        context_controls(
            action,
            project_id,
            Some(worktree.id),
            inert,
            true,
            worktree.branch.is_some(),
            github_ready,
            menus,
            selection_count,
        ),
        deletion,
        compact,
        &chrome.label,
        FailedDeletionAnswers {
            retry: gated(
                SidebarAction::RetryWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open,
            ),
            retry_id: entity_id("worktree.retry-delete", worktree.id),
            dismiss: gated(
                SidebarAction::DismissWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open,
            ),
            dismiss_id: entity_id("worktree.dismiss-delete", worktree.id),
        },
    ))
}

fn project_icon<Message: 'static>(
    project: &SidebarProject,
    size: u16,
) -> Element<'static, Message> {
    match &project.avatar {
        Some(handle) => cosmic::iced::widget::image(handle.clone())
            .width(size)
            .height(size)
            .into(),
        None => folder_icon(size),
    }
}

/// A folder with no avatar of its own.
fn folder_icon<Message: 'static>(size: u16) -> Element<'static, Message> {
    widget::container(Icon::Folder.handle().icon().size(size))
        .class(theme::Container::custom(move |theme| {
            cosmic::iced::widget::container::Style {
                icon_color: Some(design::muted_icon_color(theme)),
                ..Default::default()
            }
        }))
        .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCommand {
    CopyPath,
    CopyBranch,
    PullRequest,
    NewWorktreeFromBranch,
    MoveUp,
    MoveDown,
    ResetSidebarOrder,
    Reveal,
    NewTerminal,
    NewChannel,
    NewWorktree,
    RepositoryUrl,
    OpenEditor(String),
    Delete,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextCommand<'a> {
    Project(ProjectId, Option<WorktreeId>, &'a ProjectCommand, bool),
    Display(ProjectId, Option<crate::settings::SidebarWorktrees>),
    /// Shows the project's hidden checkouts: its own Hidden mode gives way
    /// to the default, and a Hidden default is shown in every project, since
    /// it overrides each project's own mode.
    ShowCheckouts(ProjectId, crate::settings::SidebarWorktrees),
}

impl widget::menu::Action for ContextCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self {
            Self::Project(_, _, _, true) => SidebarAction::DeleteSelectedRows,
            Self::Project(project, worktree, command, false) => SidebarAction::ProjectCommand {
                project_id: *project,
                worktree_id: *worktree,
                command: (*command).clone(),
            },
            Self::Display(project, mode) => SidebarAction::SetWorktreeDisplay {
                project_id: *project,
                mode: *mode,
            },
            Self::ShowCheckouts(_, global) if !global.shows_checkouts() => {
                SidebarAction::ToggleCheckouts
            }
            Self::ShowCheckouts(project, _) => SidebarAction::SetWorktreeDisplay {
                project_id: *project,
                mode: None,
            },
        }
    }
}

fn project_channel_command_label(worktree: Option<WorktreeId>) -> &'static str {
    if worktree.is_some() {
        "New thread"
    } else {
        "New channel"
    }
}

fn project_menu_group(command: &ProjectCommand) -> u8 {
    match command {
        ProjectCommand::NewTerminal
        | ProjectCommand::NewChannel
        | ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch => 0,
        ProjectCommand::CopyPath | ProjectCommand::CopyBranch => 1,
        ProjectCommand::Reveal
        | ProjectCommand::OpenEditor(_)
        | ProjectCommand::RepositoryUrl
        | ProjectCommand::PullRequest => 2,
        ProjectCommand::MoveUp | ProjectCommand::MoveDown | ProjectCommand::ResetSidebarOrder => 3,
        ProjectCommand::Delete | ProjectCommand::Remove => 4,
    }
}

fn project_menu_icon(command: &ProjectCommand) -> Icon {
    match command {
        ProjectCommand::NewTerminal => Icon::Terminal,
        ProjectCommand::NewChannel => Icon::ChannelAdd,
        ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch
        | ProjectCommand::CopyBranch => Icon::Branch,
        ProjectCommand::CopyPath => Icon::CopyPath,
        ProjectCommand::Reveal | ProjectCommand::OpenEditor(_) => Icon::OpenFolder,
        ProjectCommand::RepositoryUrl => Icon::Browser,
        ProjectCommand::PullRequest => Icon::Changes,
        ProjectCommand::MoveUp => Icon::ChevronUp,
        ProjectCommand::MoveDown => Icon::ChevronDown,
        ProjectCommand::ResetSidebarOrder => Icon::History,
        ProjectCommand::Delete | ProjectCommand::Remove => Icon::Delete,
    }
}

/// What a window's project and checkout menus can offer beyond the row
/// itself: this computer's external editors, and the device the window
/// works on, if it isn't this computer.
#[derive(Clone, Copy, Debug, Default)]
struct ProjectMenus<'a> {
    editors: &'a [SidebarEditor],
    device: Option<&'a str>,
}

/// The commands a device window's menu offers for a project row
/// (`worktree_id` `None`) or a checkout row, alone or as one of several
/// selected rows. The app checks that its device routing runs every one.
pub fn device_menu_commands(
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    device: &str,
) -> Vec<ProjectCommand> {
    [None, Some(2)]
        .into_iter()
        .flat_map(|selection_count| {
            project_menu_commands(
                project_id,
                worktree_id,
                true,
                true,
                ProjectMenus {
                    editors: &[],
                    device: Some(device),
                },
                selection_count,
            )
        })
        .map(|(_, _, command)| command)
        .collect()
}

/// The commands a project or checkout row's menu lists, before grouping.
/// A device window lists only what runs on the device, and says where: its
/// files open in cagents' own browser, its GitHub commands use the device's
/// gh, and this computer's editors are left out rather than offered as dead
/// ends.
fn project_menu_commands(
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    git: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
) -> Vec<(String, Option<icon::Handle>, ProjectCommand)> {
    let local = menus.device.is_none();
    let mut commands = vec![
        (
            match menus.device {
                Some(device) => format!("Browse files on {device}"),
                None => "Show in file manager".to_owned(),
            },
            None,
            ProjectCommand::Reveal,
        ),
        ("New terminal".to_owned(), None, ProjectCommand::NewTerminal),
        (
            project_channel_command_label(worktree_id).to_owned(),
            None,
            ProjectCommand::NewChannel,
        ),
    ];
    if git {
        commands.push(("New worktree".to_owned(), None, ProjectCommand::NewWorktree));
    }
    commands.push(("Copy path".into(), None, ProjectCommand::CopyPath));
    if worktree_id.is_some() {
        if git {
            commands.push(("Copy branch".into(), None, ProjectCommand::CopyBranch));
            commands.push((
                "New worktree from this branch…".into(),
                None,
                ProjectCommand::NewWorktreeFromBranch,
            ));
            if github_ready {
                commands.push((
                    "Open or create pull request…".into(),
                    None,
                    ProjectCommand::PullRequest,
                ));
            }
        }
    } else {
        commands.push(("Move project up".into(), None, ProjectCommand::MoveUp));
        commands.push(("Move project down".into(), None, ProjectCommand::MoveDown));
        commands.push((
            "Reset sidebar order".into(),
            None,
            ProjectCommand::ResetSidebarOrder,
        ));
    }
    // Editors run on this computer, so a device window has none to offer.
    commands.extend(menus.editors.iter().filter(|_| local).map(|editor| {
        (
            editor.name.clone(),
            Some(editor_icon(editor)),
            ProjectCommand::OpenEditor(editor.id.clone()),
        )
    }));
    if github_ready {
        commands.push((
            "Open repository on GitHub".to_owned(),
            None,
            ProjectCommand::RepositoryUrl,
        ));
    }
    if selection_count != Some(1) {
        commands.clear();
    }
    if let Some(count) = selection_count {
        // Every row names its own kind, so one label covers both counts.
        let (row, command) = match worktree_id {
            Some(worktree_id) => (
                SelectionRow::Worktree(project_id, worktree_id),
                ProjectCommand::Delete,
            ),
            None => (SelectionRow::Project(project_id), ProjectCommand::Remove),
        };
        let label = if count > 1 {
            row.deletion_label(count)
        } else {
            format!("{} {}", row.deletion_verb(), row.noun(1))
        };
        commands.push((format!("{label}…"), None, command));
    }
    commands
}

fn context_controls<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    modal_open: bool,
    git: bool,
    has_branch: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
) -> Element<'a, SidebarAction> {
    context_controls_with_display(
        content,
        project_id,
        worktree_id,
        modal_open,
        git,
        has_branch,
        github_ready,
        menus,
        selection_count,
        None,
    )
}

fn context_controls_with_display<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    modal_open: bool,
    git: bool,
    has_branch: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
    display: Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )>,
) -> Element<'a, SidebarAction> {
    use widget::menu::{Item, items};
    let editors = menus.editors.to_vec();
    let device = menus.device.map(str::to_owned);
    if modal_open || selection_count.is_none() {
        return content.into();
    }
    crate::interaction::context_menu_lazy(content, move || {
        let mut commands = project_menu_commands(
            project_id,
            worktree_id,
            git,
            github_ready,
            ProjectMenus {
                editors: &editors,
                device: device.as_deref(),
            },
            selection_count,
        );
        commands.sort_by_key(|(_, _, command)| project_menu_group(command));
        let mut previous_group = None;
        let mut entries = Vec::new();
        for (label, icon, command) in &commands {
            let group = project_menu_group(command);
            if previous_group.is_some_and(|previous| previous != group) {
                entries.push(Item::Divider);
            }
            previous_group = Some(group);
            let item = if !has_branch
                && matches!(
                    command,
                    ProjectCommand::CopyBranch
                        | ProjectCommand::NewWorktreeFromBranch
                        | ProjectCommand::PullRequest
                ) {
                Item::ButtonDisabled
            } else {
                Item::Button
            };
            entries.push(item(
                if !has_branch
                    && matches!(
                        command,
                        ProjectCommand::CopyBranch
                            | ProjectCommand::NewWorktreeFromBranch
                            | ProjectCommand::PullRequest
                    )
                {
                    format!("{label} (detached HEAD)")
                } else {
                    label.clone()
                },
                Some(
                    icon.clone()
                        .unwrap_or_else(|| project_menu_icon(command).handle()),
                ),
                ContextCommand::Project(
                    project_id,
                    worktree_id,
                    command,
                    selection_count.is_some_and(|count| count > 1)
                        && matches!(command, ProjectCommand::Delete | ProjectCommand::Remove),
                ),
            ));
            if let Some((global, override_mode)) = display.filter(|_| {
                selection_count == Some(1) && git && *command == ProjectCommand::NewWorktree
            }) {
                if !global.shows_checkouts() {
                    entries.push(Item::Button(
                        "Show checkouts in every project".into(),
                        Some(worktree_icon()),
                        ContextCommand::ShowCheckouts(project_id, global),
                    ));
                } else if override_mode.is_some_and(|mode| !mode.shows_checkouts()) {
                    entries.push(Item::Button(
                        "Show checkouts".into(),
                        Some(worktree_icon()),
                        ContextCommand::ShowCheckouts(project_id, global),
                    ));
                }
            }
        }
        if let Some((global, override_mode)) = display.filter(|_| selection_count == Some(1) && git)
        {
            // A hidden default hides every project's checkouts, whatever
            // mode the project has; that mode applies once they show, so
            // the choices lead with showing them.
            let mut choices = Vec::new();
            if !global.shows_checkouts() {
                choices.push(Item::Button(
                    "Show checkouts in every project".into(),
                    Some(worktree_icon()),
                    ContextCommand::ShowCheckouts(project_id, global),
                ));
                choices.push(Item::Divider);
            }
            choices.push(Item::CheckBox(
                if global.shows_checkouts() {
                    format!("Use default ({})", global.label())
                } else {
                    "Use default (Hidden in every project)".to_owned()
                },
                None,
                override_mode.is_none(),
                ContextCommand::Display(project_id, None),
            ));
            choices.extend(
                crate::settings::SidebarWorktrees::ALL
                    .into_iter()
                    .map(|mode| {
                        Item::CheckBox(
                            mode.label().into(),
                            None,
                            override_mode == Some(mode),
                            ContextCommand::Display(project_id, Some(mode)),
                        )
                    }),
            );
            entries.push(Item::Divider);
            entries.push(Item::Folder("Checkouts in sidebar".into(), choices));
        }
        items(&std::collections::HashMap::new(), entries)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileContextCommand<'a> {
    Manage {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        command: FileCommand,
    },
    Editor {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        editor_id: &'a str,
    },
}

impl widget::menu::Action for FileContextCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self {
            Self::Manage { key, path, command } => SidebarAction::FileCommand {
                key: (*key).clone(),
                path: (*path).clone(),
                command: *command,
            },
            Self::Editor {
                key,
                path,
                editor_id,
            } => SidebarAction::OpenFileInEditor {
                key: (*key).clone(),
                path: (*path).clone(),
                editor_id: (*editor_id).to_owned(),
            },
        }
    }
}

/// What a file row's menu can offer beyond copying its path: the host's
/// willingness to mutate the working tree, this computer's external editors,
/// and the device the window works on, if it isn't this computer.
#[derive(Clone, Copy, Debug, Default)]
struct FileMenus<'a> {
    editors: &'a [SidebarEditor],
    file_management: bool,
    device: Option<&'a str>,
}

impl<'a> FileMenus<'a> {
    fn of(model: &'a SidebarModel) -> Self {
        let device = model.device.as_deref();
        Self {
            // Editors run on this computer, so a device's files have none.
            editors: if device.is_some() {
                &[]
            } else {
                &model.external_editors
            },
            file_management: device.is_none()
                && model.file_management
                && matches!(model.data_state, SidebarDataState::Ready),
            device,
        }
    }
}

/// The file commands a row offers, in the order its menu draws them.
///
/// `file_management` is the host's willingness to mutate the working tree, so
/// it gates Rename and Duplicate and nothing else: copying a path is a
/// clipboard write, and a row that offers no command at all reads as dead
/// chrome. Directories are copyable for the same reason, and only the two
/// mutations have nothing to do on one. A device's file shows in its own
/// folder in cagents' device browser, since this computer's file manager
/// can't reach it.
fn file_commands(
    directory: bool,
    menus: FileMenus<'_>,
) -> impl Iterator<Item = (String, Icon, FileCommand)> {
    let reveal = match menus.device {
        Some(device) => format!("Browse folder on {device}"),
        None => "Reveal in file manager".to_owned(),
    };
    [
        ("Rename…".to_owned(), Icon::Rename, FileCommand::Rename),
        (
            "Duplicate file…".to_owned(),
            Icon::Copy,
            FileCommand::CopyFile,
        ),
        (
            "Copy path".to_owned(),
            Icon::CopyPath,
            FileCommand::CopyPath,
        ),
        (
            "Copy relative path".to_owned(),
            Icon::CopyRelativePath,
            FileCommand::CopyRelativePath,
        ),
        (reveal, Icon::OpenFolder, FileCommand::RevealInFileManager),
    ]
    .into_iter()
    .filter(move |(_, _, command)| {
        !matches!(command, FileCommand::Rename | FileCommand::CopyFile)
            || (menus.file_management && !directory)
    })
}

/// The right-click menu for one file-tree row. Every row has one: see
/// [`file_commands`].
fn file_context_controls<'a>(
    content: Element<'a, SidebarAction>,
    key: &ActiveWorktreeKey,
    row: &FileRow,
    menus: FileMenus<'a>,
    blocked: bool,
) -> Element<'a, SidebarAction> {
    if blocked {
        return content;
    }
    let path = &row.path;
    let editors = menus.editors;
    let mut entries = Vec::with_capacity(5 + editors.len());
    let mut previous_group = None;
    for (label, icon, command) in file_commands(row.directory, menus) {
        let group = match command {
            FileCommand::Rename | FileCommand::CopyFile => 0,
            FileCommand::CopyPath | FileCommand::CopyRelativePath => 1,
            FileCommand::RevealInFileManager => 2,
        };
        if previous_group.is_some_and(|previous| previous != group) {
            entries.push(widget::menu::Item::Divider);
        }
        previous_group = Some(group);
        entries.push(widget::menu::Item::Button(
            label,
            Some(icon.handle()),
            FileContextCommand::Manage { key, path, command },
        ));
    }
    if !row.directory {
        entries.extend(editors.iter().map(|editor| {
            widget::menu::Item::Button(
                editor.name.clone(),
                Some(editor_icon(editor)),
                FileContextCommand::Editor {
                    key,
                    path,
                    editor_id: &editor.id,
                },
            )
        }));
    }
    crate::interaction::context_menu(
        content,
        widget::menu::items(&std::collections::HashMap::new(), entries),
    )
}

fn editor_icon(editor: &SidebarEditor) -> icon::Handle {
    if Path::new(&editor.icon).is_absolute() {
        icon::from_path(PathBuf::from(&editor.icon))
    } else {
        icon::from_name(editor.icon.as_str()).handle()
    }
}

/// The plain worktree glyph, muted: a worktree being created or deleted.
fn worktree_glyph_muted(size: u16) -> widget::Container<'static, SidebarAction, cosmic::Theme> {
    widget::container(widget::icon(worktree_icon()).size(size)).class(theme::Container::custom(
        |theme| cosmic::iced::widget::container::Style {
            icon_color: Some(design::muted_icon_color(theme)),
            ..Default::default()
        },
    ))
}

fn worktree_status_icon(
    worktree: &SidebarWorktree,
    update: bool,
    ink: RowInk,
) -> Element<'static, SidebarAction> {
    crate::interaction::tooltip(
        worktree_status_glyph(worktree, update, ink),
        if update {
            "Unread agent update".to_owned()
        } else if let Some(pr) = &worktree.chrome.pull_request {
            pr.state_words()
        } else {
            "Worktree status".to_owned()
        },
    )
}

/// A worktree row's glyph, with the dot beside it that marks an update.
fn worktree_status_glyph<Message: 'static>(
    worktree: &SidebarWorktree,
    update: bool,
    ink: RowInk,
) -> Element<'static, Message> {
    let glyph = row_glyph(WorkspaceGlyph::Worktree(worktree), ink, CHILD_ROW_ICON_SIZE);
    let dot = widget::container(cosmic::iced::widget::Space::new().width(4).height(4)).class(
        theme::Container::Custom(Box::new(move |theme| {
            cosmic::iced::widget::container::Style {
                background: update.then(|| {
                    cosmic::iced::Background::Color((*theme.cosmic().accent_color()).into())
                }),
                border: cosmic::iced::Border {
                    radius: 2.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        })),
    );
    widget::row::with_children(vec![glyph.into(), dot.into()])
        .align_y(Alignment::Center)
        .into()
}

/// The selected worktree's Git surface, independent of the focused card kind.
///
/// A stale snapshot never mounts mutation controls. Main binds the state to
/// the selected worktree and loads its source-control model before rendering.
pub fn git_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    worktree_panel(
        model,
        state,
        width,
        modal_open,
        WorktreePanel::Changes,
        PanelNavigation::GitViews,
        false,
    )
}

/// File navigation for the active worktree. Opens files in workspace columns;
/// this panel contains only the filter, list-mode controls, and file list.
pub fn file_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    worktree_panel(
        model,
        state,
        width,
        modal_open,
        WorktreePanel::Files,
        PanelNavigation::None,
        false,
    )
}

/// Files, Git changes, or pull requests, with one tab row between them. Used
/// by the standalone editor, which has no context-inspector tab strip.
///
/// `git` is the host's own knowledge that the folder is a Git worktree. It
/// decides the tab row up front rather than from a snapshot that is still
/// loading: a plain folder has only Files, and one tab is not a choice, so it
/// draws no row at all instead of one that vanishes when the read lands.
pub fn worktree_sidebar<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
    panel: WorktreePanel,
    git: bool,
) -> Element<'a, SidebarAction> {
    let (panel, navigation) = standalone_navigation(panel, git);
    worktree_panel(model, state, width, modal_open, panel, navigation, true)
}

/// Standalone panel with application-owned footer actions.
pub fn worktree_sidebar_with_footer<'a, M: 'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
    panel: WorktreePanel,
    git: bool,
    footer: Element<'a, M>,
    map: impl Fn(SidebarAction) -> M + 'a,
) -> Element<'a, M> {
    let (panel, navigation) = standalone_navigation(panel, git);
    widget::column::with_children(vec![
        worktree_panel(model, state, width, modal_open, panel, navigation, false).map(map),
        crate::design::horizontal_rule(),
        footer,
    ])
    .width(Length::Fixed(sidebar_pane_width(width)))
    .height(Length::Fill)
    .into()
}

/// The panel and tab row the standalone sidebar shows for a folder that is,
/// or is not, a Git worktree.
fn standalone_navigation(panel: WorktreePanel, git: bool) -> (WorktreePanel, PanelNavigation) {
    if git {
        (panel, PanelNavigation::Panels)
    } else {
        (WorktreePanel::Files, PanelNavigation::None)
    }
}

/// [`worktree_sidebar`] for a panel whose body the shell renders itself: the
/// sidebar keeps the worktree header, its panel switch, and the loading and
/// error notices, and `body` fills the space beneath them once the worktree
/// is readable. Every panel the sidebar owns renders as usual.
pub fn worktree_sidebar_with_body<'a, M: 'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
    panel: WorktreePanel,
    git: bool,
    body: Element<'a, M>,
    footer: Element<'a, M>,
    map: impl Fn(SidebarAction) -> M + 'a,
) -> Element<'a, M> {
    let ready = bound_source_control(model, state)
        .filter(|source| matches!(source.data_state, SidebarDataState::Ready));
    let (panel, navigation) = standalone_navigation(panel, git);
    let (Some(source), WorktreePanel::PullRequests) = (ready, panel) else {
        return worktree_sidebar_with_footer(
            model, state, width, modal_open, panel, git, footer, map,
        );
    };
    let worktree = bound_worktree(model, source);
    let view = PanelView::new(panel, navigation, state).shown(source);
    let header = source_control_header(state, source, worktree, modal_open, view);
    let navigation = panel_navigation(
        source,
        modal_open,
        view,
        navigation,
        sidebar_pane_width(width),
    );
    let notices: Element<'a, SidebarAction> = source_control_notices(source).into();
    // The body sits between the sidebar's own header and footer, so each of
    // those maps on its own; the mapper is shared rather than cloned.
    let map = std::rc::Rc::new(map);
    let map_header = map.clone();
    let map_navigation = map.clone();
    let map_notices = map.clone();
    let pane = widget::column::with_children(vec![
        widget::container(worktree_panel_chrome(
            header.map(move |action| map_header(action)),
            navigation.map(|navigation| navigation.map(move |action| map_navigation(action))),
            notices.map(move |action| map_notices(action)),
            Some(body),
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .into(),
        crate::design::horizontal_rule(),
        footer,
    ])
    .width(Length::Fill)
    .height(Length::Fill);
    widget::container(pane)
        .width(Length::Fixed(sidebar_pane_width(width)))
        .height(Length::Fill)
        .into()
}

/// The pane width the worktree sidebar renders at for a requested `width`.
fn sidebar_pane_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(0.0, design::INSPECTOR_MAX_WIDTH)
    } else {
        design::INSPECTOR_DEFAULT_WIDTH
    }
}

/// The sidebar row for the worktree a source-control model describes.
fn bound_worktree<'a>(
    model: &'a SidebarModel,
    source: &SourceControlModel,
) -> Option<&'a SidebarWorktree> {
    model
        .projects
        .iter()
        .find(|project| project.id == source.key.project_id)
        .and_then(|project| {
            project
                .worktrees
                .iter()
                .find(|worktree| worktree.id == source.key.worktree_id)
        })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorktreePanel {
    #[default]
    Files,
    Changes,
    /// The shell's pull request review. The sidebar draws this panel's
    /// header and notices; the shell supplies the body through
    /// [`worktree_sidebar_with_body`], because the review's actions are not
    /// sidebar actions.
    PullRequests,
}

impl WorktreePanel {
    const ALL: [Self; 3] = [Self::Files, Self::Changes, Self::PullRequests];

    /// The tab label. Pull requests has a short form for a narrow pane,
    /// where three full words do not fit on one row.
    fn label(self, narrow: bool) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Changes => "Changes",
            Self::PullRequests if narrow => "PRs",
            Self::PullRequests => "Pull requests",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Files => "Files in this worktree",
            Self::Changes => "Uncommitted changes in this worktree",
            Self::PullRequests => "Pull requests for this repository",
        }
    }
}

/// A count as a tab states it. Past three digits the exact figure stops
/// telling the reader anything the section headers do not, and a wider figure
/// would push the tab row past a narrow pane.
fn tab_count_label(count: usize) -> Box<str> {
    if count > 999 {
        "999+".into()
    } else {
        count.to_string().into_boxed_str()
    }
}

/// Below this pane width the panel tabs use their short labels and compact
/// insets. At it, "Files", "Changes 999+", and "Pull requests" fit with their
/// full insets; below it, the short forms fit down to the narrowest sidebar.
const FULL_PANEL_LABELS_MIN_WIDTH: f32 = 320.0;

/// What the tab row beneath the worktree header switches between.
///
/// A pane gets exactly one level of navigation. Where the host's own chrome
/// already picked the panel, the row switches that panel's views; where the
/// host has no such chrome, the row switches the panels themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelNavigation {
    /// No row: the host's chrome chose a panel with a single view.
    None,
    /// The Git panel's Changes, Branch, and History views, for the cagents
    /// context inspector, whose own tab strip chose the Git panel.
    GitViews,
    /// Files, Changes, and Pull requests, for the standalone editor. It loads
    /// no history and no base comparison, so its Git panel is Changes alone
    /// rather than two views that could only ever say "not loaded".
    Panels,
}

/// The one view on screen, whichever level of navigation chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelView {
    Files,
    Git(ChangesTab),
    PullRequests,
}

impl PanelView {
    fn new(panel: WorktreePanel, navigation: PanelNavigation, state: &SidebarState) -> Self {
        match panel {
            WorktreePanel::Files => Self::Files,
            WorktreePanel::PullRequests => Self::PullRequests,
            WorktreePanel::Changes => Self::Git(match navigation {
                PanelNavigation::GitViews => state.changes_tab,
                PanelNavigation::None | PanelNavigation::Panels => ChangesTab::Changes,
            }),
        }
    }

    /// The view `source` can show: the Branch view isn't offered on the
    /// branch it would compare with, so a Branch choice saved elsewhere opens
    /// what is uncommitted there, or its history when nothing is.
    fn shown(self, source: &SourceControlModel) -> Self {
        match self {
            Self::Git(ChangesTab::Branch)
                if matches!(source.branch_changes, BranchChanges::OnBase) =>
            {
                Self::Git(
                    if source.has_uncommitted_changes() || source.operation.is_some() {
                        ChangesTab::Changes
                    } else {
                        ChangesTab::History
                    },
                )
            }
            view => view,
        }
    }

    fn panel(self) -> WorktreePanel {
        match self {
            Self::Files => WorktreePanel::Files,
            Self::Git(_) => WorktreePanel::Changes,
            Self::PullRequests => WorktreePanel::PullRequests,
        }
    }
}

fn worktree_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    width: f32,
    modal_open: bool,
    panel: WorktreePanel,
    navigation: PanelNavigation,
    settings_footer: bool,
) -> Element<'a, SidebarAction> {
    let width = sidebar_pane_width(width);
    let content = match bound_source_control(model, state) {
        Some(source) => source_control_panel(
            state,
            source,
            bound_worktree(model, source),
            FileMenus::of(model),
            modal_open,
            panel,
            navigation,
            width,
        ),
        None => unbound_placeholder(model, state, modal_open),
    };
    let pane = if settings_footer {
        widget::column::with_children(vec![
            widget::container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            crate::design::horizontal_rule(),
            footer(false, modal_open),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else {
        content
    };
    widget::container(pane)
        .width(Length::Fixed(width))
        .height(Length::Fill)
        .into()
}

/// Whether the worktree the pane is bound to is a folder project's, which
/// has no Git checkout, before or after its panel has been read.
fn active_folder(model: &SidebarModel, state: &SidebarState) -> bool {
    state.active_worktree().is_some_and(|key| {
        model
            .project(key.project_id)
            .is_some_and(|project| project.folder_key().as_ref() == Some(key))
    })
}

/// What a worktree panel shows with no worktree read: that one is loading,
/// or that none is chosen, with a way to open one.
fn unbound_placeholder<'a>(
    model: &SidebarModel,
    state: &SidebarState,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let loading = state.active_worktree().is_some();
    let folder = active_folder(model, state);
    widget::container(
        widget::column::with_children(vec![
            if folder {
                crate::file_icon::folder(false).size(28).into()
            } else {
                worktree_icon().icon().size(28).into()
            },
            design::heading(match (loading, folder) {
                (true, true) => "Loading folder",
                (true, false) => "Loading worktree",
                (false, _) => "No worktree selected",
            })
            .into(),
            design::caption(match (loading, folder) {
                (true, true) => "Reading its files.",
                (true, false) => "Reading files, working-tree changes, and branch history.",
                (false, _) => "Choose a worktree in Projects, or open a repository.",
            })
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into(),
            crate::ui_controls::button::secondary("Open folder")
                .on_press_maybe(gated(SidebarAction::OpenRepositoryPicker, modal_open))
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill),
    )
    .padding(space::M)
    .width(Length::Fill)
    .into()
}

pub fn bound_source_control<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
) -> Option<&'a SourceControlModel> {
    let key = state.active_worktree()?;
    model
        .source_control
        .as_ref()
        .filter(|source| &source.key == key)
}

/// What heads a worktree panel, before it is laid out as a row: what is
/// running, the title and its tooltip, and the controls that end the row.
struct HeaderParts<'a> {
    activity: Option<&'static str>,
    title: &'a str,
    tooltip: &'a str,
    /// Push or publish, which leads the controls where the header draws it.
    upload: Option<Element<'a, SidebarAction>>,
    /// Copy branch, which follows it.
    copy_branch: Option<Element<'a, SidebarAction>>,
    controls: Vec<Element<'a, SidebarAction>>,
}

/// The worktree's identity, then the options of the view on screen - the
/// file filter for Files, the tree/flat switch for a list of changed files -
/// and nothing else. Navigation lives in its own row beneath, so an option
/// never sits beside a peer it does not belong to.
///
#[cfg(test)]
fn source_control_header_parts<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    worktree: Option<&'a SidebarWorktree>,
    modal_open: bool,
    view: PanelView,
    dense: bool,
) -> HeaderParts<'a> {
    source_control_header_parts_scoped(
        state,
        source,
        worktree,
        modal_open,
        view,
        dense,
        PanelScope::Standalone,
    )
}

/// `dense` sizes the controls for the inspector's dense header row (`28x28`,
/// `14px` glyphs) and keeps push as a quiet icon button without divergence
/// counts beside it.
fn source_control_header_parts_scoped<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    worktree: Option<&'a SidebarWorktree>,
    modal_open: bool,
    view: PanelView,
    dense: bool,
    scope: PanelScope,
) -> HeaderParts<'a> {
    let chrome = &source.chrome;
    let key = &source.key;
    // A folder project's filter is answered by reading the folder again,
    // so that read is the search the filter asked for.
    let searching = matches!(view, PanelView::Files)
        && !state.files_query().trim().is_empty()
        && (matches!(source.file_search, FileSearch::Pending { .. })
            || (source.folder && source.reloading));
    let activity = if searching && source.mutation.is_none() {
        Some("Searching files…")
    } else if let Some(label) = source.progress_label() {
        Some(label)
    } else if matches!(source.data_state, SidebarDataState::Loading) {
        Some(if source.folder {
            "Loading folder…"
        } else {
            "Loading worktree…"
        })
    } else if matches!(view, PanelView::Git(ChangesTab::History)) && source.history_loading {
        Some("Loading commits…")
    } else {
        None
    };
    let scale = |button: crate::ui_controls::IconButton<'a, SidebarAction>| {
        if dense { button.dense() } else { button }
    };
    let mut controls = Vec::with_capacity(1);
    // Pushing belongs to the branch the header names, not to the commit box:
    // committed work is pushed from whichever Git view is open, and the
    // commit box is gone while there is nothing to commit. Files and Pull
    // requests have no place for the publish form it may open.
    let upload = (matches!(view, PanelView::Git(_))
        && matches!(source.data_state, SidebarDataState::Ready))
    .then(|| upload_control_scoped(source, modal_open, dense, scope))
    .flatten();
    let copy_branch = worktree
        .and_then(|row| row.branch.as_deref())
        .filter(|_| !worktree.is_some_and(|row| row.detached))
        .map(|branch| {
            scale(crate::ui_controls::icon_button(
                if dense { Icon::Copy } else { Icon::CopyPath },
                format!("Copy branch {branch}"),
            ))
            .on_press_maybe(gated(
                SidebarAction::ProjectCommand {
                    project_id: key.project_id,
                    worktree_id: Some(key.worktree_id),
                    command: ProjectCommand::CopyBranch,
                },
                modal_open,
            ))
            .id(scope.entity("source.copy-branch", key.worktree_id))
            .into()
        });
    match view {
        PanelView::Files => {
            controls.push(
                scale(crate::ui_controls::icon_button(
                    Icon::Search,
                    if state.files_filter_open {
                        "Hide file filter"
                    } else {
                        "Filter files"
                    },
                ))
                .selected(state.files_filter_open)
                .on_press_maybe(gated(
                    SidebarAction::ToggleFilesFilter { key: key.clone() },
                    modal_open,
                ))
                .id(scope.id(
                    &chrome.files_filter_id,
                    "panel.files.filter",
                    key.worktree_id,
                ))
                .into(),
            );
        }
        // File browsing is always a tree, so only a list of changed files
        // offers the tree/flat switch: the flat list exists for reading
        // diffs, not for browsing. An empty list has nothing to arrange.
        PanelView::Git(tab) if lists_changed_files(source, tab) => {
            controls.push(list_mode_toggle(
                key,
                chrome,
                state.change_list_mode(),
                modal_open,
                dense,
                scope,
            ));
        }
        PanelView::Git(_) | PanelView::PullRequests => {}
    }
    // A folder is named by its own chrome: a worktree row an application
    // keeps for it knows no branch, and its tooltip would call that a
    // detached `HEAD`.
    let (title, tooltip) = match worktree.filter(|_| !source.folder) {
        Some(row) => (&*row.chrome.label, &*row.chrome.tooltip),
        None if source.folder => (&*chrome.subheading, &*chrome.path_label),
        None => (&*chrome.subheading, &*chrome.subheading),
    };
    HeaderParts {
        activity,
        title,
        tooltip,
        upload,
        copy_branch,
        controls,
    }
}

/// The worktree title row of the standalone and full-height panels.
fn source_control_header<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    worktree: Option<&'a SidebarWorktree>,
    modal_open: bool,
    view: PanelView,
) -> Element<'a, SidebarAction> {
    let parts = source_control_header_parts_scoped(
        state,
        source,
        worktree,
        modal_open,
        view,
        false,
        PanelScope::Standalone,
    );
    // Replace the identity glyph in place: neither the title nor the body
    // gives up room when a background read or mutation starts.
    let mut header = widget::row::with_children(vec![
        crate::interaction::tooltip(
            widget::container(if parts.activity.is_some() {
                crate::ui_controls::activity_spinner(14.0, design::muted_icon_color)
            } else if source.folder {
                crate::file_icon::folder(false).size(ROW_ICON_SIZE).into()
            } else {
                worktree_icon().icon().size(ROW_ICON_SIZE).into()
            })
            .center(Length::Fixed(ROW_ICON_WIDTH)),
            parts
                .activity
                .unwrap_or(if source.folder { "Folder" } else { "Worktree" }),
        ),
        widget::container(crate::interaction::tooltip(
            crate::ui_controls::FadeText::heading(parts.title).width(Length::Fill),
            parts.tooltip,
        ))
        .width(Length::Fill)
        .into(),
    ]);
    for control in parts
        .upload
        .into_iter()
        .chain(parts.copy_branch)
        .chain(parts.controls)
    {
        header = header.push(control);
    }
    header
        .align_y(Alignment::Center)
        .spacing(space::XS)
        .height(design::HEADER_CONTENT_HEIGHT)
        .width(Length::Fill)
        .into()
}

/// Whether `tab` shows a list of changed files right now, which the
/// tree/flat switch arranges; an empty or unread list has nothing to
/// arrange.
fn lists_changed_files(source: &SourceControlModel, tab: ChangesTab) -> bool {
    match tab {
        ChangesTab::Changes => source.has_uncommitted_changes(),
        ChangesTab::Branch => {
            matches!(&source.branch_changes, BranchChanges::Ready(branch) if !branch.rows.is_empty())
        }
        ChangesTab::History => false,
    }
}

/// Error notices beneath the header. Activity stays in the header's fixed
/// icon slot so a background read or mutation cannot move the body. Why a
/// branch can't be pushed is not one: the push control says so, disabled,
/// in the views that offer pushing.
fn source_control_notices<'a>(
    source: &'a SourceControlModel,
) -> cosmic::iced::widget::Column<'a, SidebarAction, cosmic::Theme, cosmic::Renderer> {
    widget::column::with_capacity(3)
        .spacing(space::XS)
        .push(slot(source.error.as_deref().map(|error| {
            design::caption(error)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into()
        })))
}

/// What a worktree panel shows beneath its header and navigation, before
/// it is laid out: the notices, the view's content at its natural height,
/// and the commit box, which the layout pins below the content.
struct PanelParts<'a> {
    notices: cosmic::iced::widget::Column<'a, SidebarAction, cosmic::Theme, cosmic::Renderer>,
    /// Whether `notices` says anything; empty, it still takes its spacing.
    has_notices: bool,
    content: PanelContent<'a>,
    footer: Option<Element<'a, SidebarAction>>,
}

enum PanelContent<'a> {
    /// Nothing beneath the notices: the worktree is loading or unreadable,
    /// or the shell renders the view; see `worktree_sidebar_with_body`.
    None,
    Files(FilesParts<'a>),
    /// A Git view's rows, beneath the publish form when it is open.
    Git(Element<'a, SidebarAction>),
}

fn panel_parts<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    menus: FileMenus<'a>,
    modal_open: bool,
    view: PanelView,
    rows: bool,
    scope: PanelScope,
) -> PanelParts<'a> {
    let chrome = &source.chrome;
    let key = &source.key;
    let mut notices = source_control_notices(source);
    let has_notices =
        source.error.is_some() || matches!(source.data_state, SidebarDataState::Error(_));
    let content = match (&source.data_state, view) {
        // A read usually finishes within a frame or two, and a caption that
        // says "loading" for that long is a flash of text where the files
        // are about to be. The panel stays blank under its header; the
        // header's own busy spinner is what says a read is running.
        (SidebarDataState::Loading, _) => PanelContent::None,
        (SidebarDataState::Error(message), _) => {
            notices = notices
                .push(
                    design::caption(if source.folder {
                        format!("Couldn’t read this folder. {message}")
                    } else {
                        format!("Couldn’t read this worktree. {message}")
                    })
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word),
                )
                .push(
                    crate::ui_controls::button::secondary("Try again")
                        .id(scope.id(&chrome.retry_id, "panel.retry", key.worktree_id))
                        .on_press_maybe(gated(
                            SidebarAction::RefreshWorktree { key: key.clone() },
                            modal_open,
                        )),
                );
            PanelContent::None
        }
        // Rows that won't be shown aren't built.
        (SidebarDataState::Ready, PanelView::PullRequests) => PanelContent::None,
        (SidebarDataState::Ready, _) if !rows => PanelContent::None,
        (SidebarDataState::Ready, PanelView::Files) => {
            PanelContent::Files(files_section_parts(state, source, modal_open, menus, scope))
        }
        (SidebarDataState::Ready, PanelView::Git(tab)) => {
            let body = match tab {
                ChangesTab::Changes => changes_section(state, source, modal_open, scope),
                ChangesTab::Branch => branch_changes_section(state, source, modal_open),
                ChangesTab::History => history_section_scoped(state, source, modal_open, scope),
            };
            // The publish form is several rows tall and grows a wrapping
            // refusal, so it scrolls with the rows: pinned beside the commit
            // box it could push its own Cancel and Publish past the bottom of
            // a short panel. It leads them, so opening it beside a long list
            // shows it where the list begins. The header opens it from any
            // view, so every view shows it.
            PanelContent::Git(
                match state
                    .publish_draft()
                    .filter(|draft| draft.key == source.key)
                {
                    Some(publish) => widget::column::with_children(vec![
                        publish_picker(source, publish, modal_open, scope),
                        crate::design::horizontal_rule(),
                        body,
                    ])
                    .spacing(space::XS)
                    .into(),
                    None => body,
                },
            )
        }
    };
    // The commit box belongs to the working tree, so only the working-tree
    // view carries it, and only while there is something to commit. The
    // full panel pins it to its bottom edge; the inspector heads the view
    // with it.
    let footer = (matches!(content, PanelContent::Git(_))
        && view == PanelView::Git(ChangesTab::Changes)
        && offers_commit(state, source))
    .then(|| changes_footer(state, source, modal_open, scope));
    PanelParts {
        notices,
        has_notices,
        content,
        footer,
    }
}

/// Shared worktree identity and loading slots around file or Git navigation.
fn source_control_panel<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    worktree: Option<&'a SidebarWorktree>,
    menus: FileMenus<'a>,
    modal_open: bool,
    panel: WorktreePanel,
    navigation: PanelNavigation,
    width: f32,
) -> Element<'a, SidebarAction> {
    let view = PanelView::new(panel, navigation, state).shown(source);
    let header = source_control_header(state, source, worktree, modal_open, view);
    let tabs = panel_navigation(source, modal_open, view, navigation, width);
    let parts = panel_parts(
        state,
        source,
        menus,
        modal_open,
        view,
        true,
        PanelScope::Standalone,
    );
    let notices = parts.notices.into();
    match parts.content {
        PanelContent::None => worktree_panel_chrome(header, tabs, notices, None),
        PanelContent::Files(files) => {
            worktree_panel_chrome(header, tabs, notices, Some(files.scrolled(&source.key)))
        }
        PanelContent::Git(body) => worktree_panel_chrome_with_footer(
            header,
            tabs,
            notices,
            // The rows pass under the tab row and the commit box's rule;
            // they fade into the pane there rather than being cut at either
            // edge.
            Some(crate::interaction::keyboard_list(
                crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::container(body)
                            .padding(design::with_vertical_rail(Padding::from([0.0, space::S])))
                            .width(Length::Fill),
                    )
                    .direction(sidebar_scroll_direction())
                    .class(cosmic::style::iced::Scrollable::Minimal)
                    .width(Length::Fill)
                    .height(Length::Fill),
                    design::base,
                ),
                !modal_open,
            )),
            parts.footer.map(|footer| {
                widget::container(footer)
                    .padding(Padding::from([space::S, space::S]))
                    .width(Length::Fill)
                    .into()
            }),
        ),
    }
}

/// A source-control section of the context inspector's floating card, in
/// pieces the card lays out itself. Everything is at its natural height: the
/// card is as tall as its content and scrolls as one region once it runs out
/// of room, so nothing here scrolls, fades at an edge or fills its height.
///
/// The body carries no horizontal inset of its own; the card insets its
/// sections. Rows keep their own small inset for their hover fill.
///
/// Nothing is pinned to the card: the card stacks other sections, and a
/// control pinned beneath all of them, such as the commit box, would sit
/// under whichever section was scrolled into view.
pub struct InspectorPanel<'a> {
    /// What heads the section: the branch (or a detached head or folder
    /// label) and its tooltip. `None` while no worktree is read.
    pub title: Option<(String, String)>,
    /// What the header's leading glyph says is happening - loading the
    /// worktree, searching files, loading commits, a mutation in progress -
    /// for the app to show as a spinner; `None` at rest.
    pub busy: Option<&'static str>,
    /// Push or publish, which leads the header's controls unless a summary
    /// beside them offers the branch's next step itself.
    pub upload: Option<Element<'a, SidebarAction>>,
    /// Copy branch, which follows it.
    pub copy_branch: Option<Element<'a, SidebarAction>>,
    /// The controls that arrange the body, which end the header's row: the
    /// files filter or the tree/flat switch. Compact icon buttons, sized for
    /// a dense header row.
    pub controls: Vec<Element<'a, SidebarAction>>,
    /// What went wrong or needs an answer, such as a failed push, for the
    /// app to draw above the body; `None` while there is nothing to say.
    pub notices: Option<Element<'a, SidebarAction>>,
    /// For Git the Uncommitted / Branch / History pills, the
    /// commit box while the Uncommitted view has something to commit, and the
    /// view's rows (and the publish form when open); for Files the filter,
    /// the file rows and their pager. Arrow keys move between its rows; a
    /// row moved to is revealed only by a scrollable inside the
    /// [`keyboard_list`](crate::interaction::keyboard_list) that moves it,
    /// so the card wraps its own scrollable in one too.
    pub body: Element<'a, SidebarAction>,
}

/// The Git section of the context inspector's floating card; see
/// [`InspectorPanel`].
pub fn git_inspector_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    modal_open: bool,
) -> InspectorPanel<'a> {
    git_inspector_panel_for(
        model,
        state,
        bound_source_control(model, state),
        PanelScope::Standalone,
        modal_open,
    )
}

/// [`git_inspector_panel`] for an explicit `source` and pane `scope`.
pub fn git_inspector_panel_for<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    source: Option<&'a SourceControlModel>,
    scope: PanelScope,
    modal_open: bool,
) -> InspectorPanel<'a> {
    inspector_panel(
        model,
        state,
        source,
        scope,
        modal_open,
        WorktreePanel::Changes,
        true,
    )
}

/// The Git section as [`git_inspector_panel`] gives it while a summary folds
/// its rows away: the header's parts and the notices, with an empty body, so
/// a frame doesn't lay out every changed file only to hide it.
pub fn folded_git_inspector_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    modal_open: bool,
) -> InspectorPanel<'a> {
    folded_git_inspector_panel_for(
        model,
        state,
        bound_source_control(model, state),
        PanelScope::Standalone,
        modal_open,
    )
}

/// [`folded_git_inspector_panel`] for an explicit `source` and pane `scope`.
pub fn folded_git_inspector_panel_for<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    source: Option<&'a SourceControlModel>,
    scope: PanelScope,
    modal_open: bool,
) -> InspectorPanel<'a> {
    inspector_panel(
        model,
        state,
        source,
        scope,
        modal_open,
        WorktreePanel::Changes,
        false,
    )
}

/// The Files section of the context inspector's floating card; see
/// [`InspectorPanel`].
pub fn files_inspector_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    modal_open: bool,
) -> InspectorPanel<'a> {
    files_inspector_panel_for(
        model,
        state,
        bound_source_control(model, state),
        PanelScope::Standalone,
        modal_open,
    )
}

/// [`files_inspector_panel`] for an explicit `source` and pane `scope`.
pub fn files_inspector_panel_for<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    source: Option<&'a SourceControlModel>,
    scope: PanelScope,
    modal_open: bool,
) -> InspectorPanel<'a> {
    inspector_panel(
        model,
        state,
        source,
        scope,
        modal_open,
        WorktreePanel::Files,
        true,
    )
}

fn inspector_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    source: Option<&'a SourceControlModel>,
    scope: PanelScope,
    modal_open: bool,
    panel: WorktreePanel,
    rows: bool,
) -> InspectorPanel<'a> {
    let Some(source) = source else {
        let loading = state.active_worktree().is_some();
        return InspectorPanel {
            title: None,
            busy: loading.then_some(if active_folder(model, state) {
                "Loading folder…"
            } else {
                "Loading worktree…"
            }),
            upload: None,
            copy_branch: None,
            controls: Vec::new(),
            notices: None,
            // The spinner says a read is running; a caption would flash.
            body: if loading {
                widget::Space::new().into()
            } else {
                unbound_placeholder(model, state, modal_open)
            },
        };
    };
    let worktree = bound_worktree(model, source);
    let view = PanelView::new(panel, PanelNavigation::GitViews, state).shown(source);
    let header =
        source_control_header_parts_scoped(state, source, worktree, modal_open, view, true, scope);
    let parts = panel_parts(
        state,
        source,
        FileMenus::of(model),
        modal_open,
        view,
        rows,
        scope,
    );
    // The notices stand apart from the body, so a summary that folds the
    // body away still shows a failed push or a refused read.
    let notices = parts.has_notices.then(|| {
        widget::container(parts.notices)
            .padding([0.0, 0.0, space::XS, 0.0])
            .width(Length::Fill)
            .into()
    });
    let body = if rows {
        inspector_body(source, parts.content, parts.footer, modal_open, view, scope)
    } else {
        widget::Space::new().into()
    };
    InspectorPanel {
        title: Some((header.title.to_owned(), header.tooltip.to_owned())),
        busy: header.activity,
        upload: header.upload,
        copy_branch: header.copy_branch,
        controls: header.controls,
        notices,
        body,
    }
}

/// The inspector panel's tabs, commit box and rows.
fn inspector_body<'a>(
    source: &'a SourceControlModel,
    content: PanelContent<'a>,
    footer: Option<Element<'a, SidebarAction>>,
    modal_open: bool,
    view: PanelView,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let mut body = widget::column::with_capacity(3);
    if let PanelView::Git(_) = view {
        body = body.push(crate::ui_controls::pill_tabs(git_view_tabs(
            source, modal_open, view, scope,
        )));
    }
    // The commit box heads what it commits, so a long list of changes never
    // puts it out of reach, and it goes wherever that list goes.
    body = body.push(slot(footer.map(|commit| {
        widget::container(commit)
            .padding([space::XS, 0.0])
            .width(Length::Fill)
            .into()
    })));
    body = match content {
        PanelContent::None => body,
        PanelContent::Files(files) => body.push(
            widget::container(files.natural())
                .id(files_block_id_for(scope, &source.key))
                .width(Length::Fill),
        ),
        PanelContent::Git(content) => body.push(content),
    };
    crate::interaction::keyboard_list(body.width(Length::Fill), !modal_open)
}

/// The Git panel's Uncommitted, Branch and History views as tabs, each
/// counting the files it lists.
fn git_view_tabs<'a>(
    source: &'a SourceControlModel,
    modal_open: bool,
    view: PanelView,
    scope: PanelScope,
) -> Vec<crate::ui_controls::ViewTab<'a, SidebarAction>> {
    ChangesTab::ALL
        .into_iter()
        .filter(|tab| {
            !(*tab == ChangesTab::Branch && matches!(source.branch_changes, BranchChanges::OnBase))
        })
        .map(|tab| crate::ui_controls::ViewTab {
            label: Cow::Borrowed(tab.label()),
            description: Cow::Borrowed(tab.description()),
            count: match tab {
                ChangesTab::Changes => source
                    .change_count_label
                    .as_deref()
                    .map(|count| (Cow::Borrowed(count), crate::ui_controls::CountTone::Neutral)),
                ChangesTab::Branch => match &source.branch_changes {
                    BranchChanges::Ready(branch) if !branch.rows.is_empty() => Some((
                        Cow::Borrowed(&*branch.count_label),
                        crate::ui_controls::CountTone::Neutral,
                    )),
                    _ => None,
                },
                ChangesTab::History => None,
            },
            selected: view == PanelView::Git(tab),
            id: Some(scope.id(
                source.chrome.changes_tab_id(tab),
                "panel.tab",
                format!("{}.{tab:?}", source.key.worktree_id),
            )),
            on_press: gated(
                SidebarAction::SetChangesTab {
                    key: source.key.clone(),
                    tab,
                },
                modal_open,
            ),
        })
        .collect()
}

/// The pane's one row of navigation, or `None` where there is nothing to
/// switch between.
///
/// Every tab is a word, never a bare glyph, and each keeps a stable id so
/// focus and the accessibility tree survive a switch. A view that holds a
/// countable list states its count in a badge beside its name, so what is
/// behind a tab is readable before it is opened.
fn panel_navigation<'a>(
    source: &'a SourceControlModel,
    modal_open: bool,
    view: PanelView,
    navigation: PanelNavigation,
    width: f32,
) -> Option<Element<'a, SidebarAction>> {
    let chrome = &source.chrome;
    let tabs = match navigation {
        PanelNavigation::None => return None,
        PanelNavigation::GitViews => {
            git_view_tabs(source, modal_open, view, PanelScope::Standalone)
        }
        // The host said this is a Git worktree; see `worktree_sidebar`.
        PanelNavigation::Panels => {
            let narrow = width < FULL_PANEL_LABELS_MIN_WIDTH;
            WorktreePanel::ALL
                .into_iter()
                .map(|panel| crate::ui_controls::ViewTab {
                    label: Cow::Borrowed(panel.label(narrow)),
                    description: Cow::Borrowed(panel.description()),
                    count: match panel {
                        WorktreePanel::Changes => {
                            source.change_count_label.as_deref().map(|count| {
                                (Cow::Borrowed(count), crate::ui_controls::CountTone::Neutral)
                            })
                        }
                        WorktreePanel::Files | WorktreePanel::PullRequests => None,
                    },
                    selected: view.panel() == panel,
                    id: Some(chrome.panel_tab_id(panel).clone()),
                    on_press: gated(SidebarAction::SetWorktreePanel { panel }, modal_open),
                })
                .collect()
        }
    };
    Some(
        widget::container(crate::ui_controls::view_tabs(
            tabs,
            width < FULL_PANEL_LABELS_MIN_WIDTH,
        ))
        .padding(Padding::from([space::XS, space::S]))
        .width(Length::Fill)
        .into(),
    )
}

/// Worktree title, full-width rule, the pane's tab row when it has one, then
/// padded notices and the panel body.
///
/// The projects sidebar already pads its header without padding the rule
/// beneath it. Wrapping both in one inset container left a gap between the
/// rule and the pane's vertical borders, so the files and Git headers looked
/// disconnected from the splitter they share with the editor tab strip.
fn worktree_panel_chrome<'a, M: 'a>(
    header: Element<'a, M>,
    tabs: Option<Element<'a, M>>,
    notices: Element<'a, M>,
    body: Option<Element<'a, M>>,
) -> Element<'a, M> {
    worktree_panel_chrome_with_footer(header, tabs, notices, body, None)
}

/// The same chrome with a region pinned below the scrolling body, for the
/// commit box: a terminal action the user must not have to scroll to reach.
fn worktree_panel_chrome_with_footer<'a, M: 'a>(
    header: Element<'a, M>,
    tabs: Option<Element<'a, M>>,
    notices: Element<'a, M>,
    body: Option<Element<'a, M>>,
    footer: Option<Element<'a, M>>,
) -> Element<'a, M> {
    // The divider is the header's bottom edge; spacing would move it below
    // the tab strip's matching rule.
    let mut chrome = widget::column::with_capacity(4);
    chrome = chrome.push(
        widget::container(header)
            .padding([0.0, space::S])
            .width(Length::Fill),
    );
    chrome = chrome.push(crate::design::horizontal_rule());
    // Always a child, so the notices below keep their index as the row
    // comes and goes; see `source_control_notices`.
    chrome = chrome.push(widget::column::with_children(tabs).width(Length::Fill));
    chrome = chrome.push(
        widget::container(notices)
            .padding([0.0, space::S])
            .width(Length::Fill),
    );
    match body {
        Some(body) => {
            let mut column = widget::column::with_capacity(4).push(chrome).push(body);
            if let Some(footer) = footer {
                column = column.push(crate::design::horizontal_rule()).push(footer);
            }
            column.width(Length::Fill).height(Length::Fill).into()
        }
        None => chrome.width(Length::Fill).into(),
    }
}

/// The parts of one section header row: what it shows, and the single intent
/// the whole row raises.
///
/// Derived as one value so the chevron and the title beside it cannot drift
/// into two different intents: the row is one control, and what it says and
/// what it does are decided together.
///
/// Not `Eq`: it holds a [`SidebarAction`], and a resize request carries a
/// width.
#[derive(Debug, Clone, PartialEq)]
struct SectionHeader {
    icon: Icon,
    title: &'static str,
    /// Drawn as a badge after the title.
    count: Option<RowCount>,
    /// The accessible name and the tooltip. Both name the action rather than
    /// the section, because the row is a control.
    action_name: String,
    /// `None` while a dialog is on screen; see [`gated`].
    toggle: Option<SidebarAction>,
}

impl SectionHeader {
    fn new(
        key: &ActiveWorktreeKey,
        section: PanelSection,
        count: Option<RowCount>,
        expanded: bool,
        modal_open: bool,
    ) -> Self {
        Self {
            icon: if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            title: section.title(),
            count,
            action_name: format!(
                "{} {}",
                if expanded { "Collapse" } else { "Expand" },
                section.title()
            ),
            toggle: gated(
                SidebarAction::ToggleSection {
                    key: key.clone(),
                    section,
                },
                modal_open,
            ),
        }
    }
}

/// One collapsible section. The body closure runs only when it is expanded, so
/// a collapsed file tree costs nothing to build.
///
/// The whole header row is the disclosure control rather than only the chevron
/// on its left: the row is what a pointer aims at, and a title that sits inside
/// a toggle and does nothing reads as a dead surface. One control also keeps
/// one accessible name for one action, where a chevron button beside a title
/// button would announce the same toggle twice.
fn panel_section<'a>(
    key: &ActiveWorktreeKey,
    section: PanelSection,
    id: Id,
    count: Option<RowCount>,
    expanded: bool,
    modal_open: bool,
    actions: Option<Element<'a, SidebarAction>>,
    body: impl FnOnce() -> Element<'a, SidebarAction>,
) -> Element<'a, SidebarAction> {
    let parts = SectionHeader::new(key, section, count, expanded, modal_open);
    let row = button::custom(
        widget::row::with_children(vec![
            crate::ui_controls::FadeText::heading(parts.title).into(),
            parts.count.map_or_else(
                || widget::Space::new().into(),
                |count| crate::ui_controls::count_badge(count.to_string(), Default::default()),
            ),
            widget::Space::new().width(Length::Fill).into(),
            widget::container(parts.icon.handle().icon().size(ROW_ICON_SIZE))
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .into(),
        ])
        .align_y(Alignment::Center)
        .spacing(space::XS)
        .height(Length::Fill),
    )
    .class(sidebar_button_style(false))
    .id(id)
    .name(parts.action_name.clone())
    .padding([0.0, space::XS])
    .height(Length::Fixed(PANEL_ROW_HEIGHT))
    .width(Length::Fill)
    .on_press_maybe(parts.toggle);
    let header = crate::interaction::tooltip(row, parts.action_name);
    let header: Element<'a, SidebarAction> = if let Some(actions) = actions {
        RowInteraction::actions(
            header,
            widget::container(actions)
                .padding(Padding::ZERO.right(ROW_ICON_WIDTH + space::XS))
                .align_right(Length::Fill)
                .into(),
            0.0,
        )
    } else {
        header
    };
    let mut column = widget::column::with_capacity(2).push(header);
    if expanded {
        column = column.push(widget::container(body()).padding([0.0, 0.0, space::S, 0.0]));
    }
    column.into()
}

/// The tracked-file tree, its filter, and whatever the filter left out.
///
/// Four children, always: filter and modes, the notice, scrollable rows, and
/// the cap's remainder. Both notices used to be pushed only when they had
/// something to say, which moved every row behind them; the rows are their own
/// nested column so that a list whose length is the repository's business
/// cannot move anything that is not a row.
///
/// Inside that nested column the rows are the only child kind and they carry no
/// [`Id`], which is what makes an arity nobody can fix survivable — see
/// [`panel_row`].
fn files_section_parts<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    menus: FileMenus<'a>,
    scope: PanelScope,
) -> FilesParts<'a> {
    let key = &source.key;
    let filter_key = key.clone();
    // A text input with no `on_input` is disabled, which is what standing the
    // filter down means here: the pane keeps the focus it held when the dialog
    // opened, so a keystroke the overlay does not consume would otherwise still
    // be typed into this box.
    let mut filter = crate::ui_controls::field::search("Filter files", state.files_query())
        .id(files_filter_focus_id_for(scope, key))
        .width(Length::Fill);
    if !modal_open {
        filter = filter.on_input(move |query| SidebarAction::FilesQueryChanged {
            key: filter_key.clone(),
            query,
        });
    }
    let folded = fold(state.files_query().trim());
    // File browsing is always a tree: the flat list exists only for
    // diff/change review. A text filter still flattens to matching files.
    let flat = !folded.is_empty();
    let (visible, hidden, notice): (Vec<&FileRow>, usize, Option<Cow<'_, str>>) =
        match &source.file_search {
            FileSearch::Pending { query }
                if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() =>
            {
                let (visible, hidden) = file_row_page(
                    &source.files,
                    &state.expanded_directories,
                    &folded,
                    true,
                    false,
                    state.files_page,
                );
                let hidden = hidden.saturating_sub(visible.len());
                (visible, hidden, None)
            }
            FileSearch::Ready {
                query,
                files,
                hidden,
                coverage,
            } if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() => (
                files.iter().collect(),
                *hidden,
                search_notice(!files.is_empty(), *coverage),
            ),
            FileSearch::Failed { query, message }
                if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() =>
            {
                (Vec::new(), 0, Some(Cow::Borrowed(message.as_str())))
            }
            _ => {
                let (visible, hidden) = file_row_page(
                    &source.files,
                    &state.expanded_directories,
                    &folded,
                    flat,
                    false,
                    state.files_page,
                );
                let notice = if source.folder && source.reloading && flat {
                    // These rows belong to the previous read. The header already
                    // says the folder search is still running.
                    None
                } else if !source.files_built() {
                    // Only Changes was showing when the rows were read; the read
                    // that showing Files starts is building them.
                    Some("Loading files…")
                } else if source.files.is_empty() {
                    Some("This worktree has no tracked files.")
                } else if visible.is_empty() {
                    Some("No files match this filter.")
                } else {
                    None
                }
                .map(Cow::Borrowed);
                let hidden = if flat {
                    hidden.saturating_sub(visible.len())
                } else {
                    hidden
                };
                (visible, hidden, notice)
            }
        };
    let page = if flat {
        0
    } else {
        state
            .files_page
            .min(hidden.saturating_sub(1) / MAX_VISIBLE_FILE_ROWS)
    };
    let mut rows = widget::column::with_capacity(visible.len());
    for row in visible {
        let chrome = &row.chrome;
        let action = if row.directory {
            SidebarAction::ToggleDirectory {
                key: key.clone(),
                path: row.path.clone(),
            }
        } else {
            SidebarAction::OpenFile {
                key: key.clone(),
                path: row.path.clone(),
            }
        };
        let expanded = state.expanded_directories.contains(&row.path);
        let file_icon = if row.directory {
            crate::file_icon::folder(expanded)
        } else {
            crate::file_icon::icon(row.path.as_path())
        }
        .opacity(if row.ignored { 0.5 } else { 1.0 });
        let selected = matches!(
            state.panel_selection.as_ref(),
            Some(PanelSelection { path, basis: None }) if *path == row.path
        );
        let identity = panel_row(
            &*chrome.accessible_name,
            if flat || page > 0 { 0 } else { row.depth },
            widget::row::with_children(vec![
                widget::container(file_icon)
                    .center_x(Length::Fixed(ROW_ICON_WIDTH))
                    .into(),
                if flat || page > 0 {
                    flat_file_label(&row.path, row.ignored)
                } else {
                    crate::ui_controls::file_label(&*chrome.label)
                        .class(if row.ignored {
                            theme::Text::Custom(design::muted_text)
                        } else {
                            theme::Text::Default
                        })
                        .width(Length::Fill)
                        .into()
                },
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS),
            Some(action),
            selected,
            modal_open,
        );
        rows = rows.push(file_context_controls(
            identity,
            key,
            row,
            menus,
            modal_open || source.reloading || source.busy(),
        ));
        if expanded && let Some(error) = source.ignored_directory_errors.get(&row.path) {
            rows = rows.push(
                widget::container(
                    design::caption(format!(
                        "Could not list {}: {error} Collapse and expand the folder to retry.",
                        row.path.display()
                    ))
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word),
                )
                .padding([0.0, space::S])
                .width(Length::Fill),
            );
        }
    }
    let list = widget::column::with_children(vec![
        rows.into(),
        slot((flat && hidden > 0).then(|| {
            design::caption(format!(
                "{} more {} not shown — narrow the filter.",
                grouped_count(hidden as u64),
                if hidden == 1 { "file" } else { "files" }
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into()
        })),
    ]);
    FilesParts {
        filter: state.files_filter_open.then(|| filter.into()),
        notice: notice.map(|notice| {
            design::caption(notice)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into()
        }),
        list: list.into(),
        pager: if flat {
            None
        } else {
            file_pager(state, key, hidden, modal_open)
        },
    }
}

/// What the search can say about its results, beside the filter.
fn search_notice(
    has_matches: bool,
    coverage: crate::repository_widget::SearchCoverage,
) -> Option<Cow<'static, str>> {
    match (has_matches, coverage.stopped, coverage.skipped_folders) {
        (false, None, false) => Some(Cow::Borrowed("No files match this filter.")),
        (false, Some(stop), false) => Some(Cow::Owned(format!(
            "No files match this filter in {}.",
            searched_extent(stop)
        ))),
        (true, Some(stop), false) => Some(Cow::Owned(format!(
            "Only {} were searched. Files beyond them may also match.",
            searched_extent(stop)
        ))),
        (true, None, false) => None,
        (has_matches, stop, true) => {
            let incomplete = if has_matches {
                "Some folders could not be searched."
            } else {
                "No files match this filter in the folders searched. Some folders could not be searched."
            };
            Some(stop.map_or(Cow::Borrowed(incomplete), |stop| {
                Cow::Owned(format!(
                    "{incomplete} The search was limited to {}.",
                    searched_extent(stop)
                ))
            }))
        }
    }
}

/// How much of a folder a search that stopped early reached, as
/// "the first 500 folders".
fn searched_extent(stop: crate::repository_widget::SearchStop) -> String {
    use crate::repository_widget::SearchStop;
    match stop {
        SearchStop::Folders(count) => {
            format!("the first {} folders", grouped_count(count as u64))
        }
        SearchStop::Entries(count) => {
            format!(
                "the first {} files and folders",
                grouped_count(count as u64)
            )
        }
    }
}

/// The tracked-file tree in pieces, laid out either filling a pane with the
/// rows scrolling between the options and the pager, or at natural height
/// for a region that scrolls as a whole.
struct FilesParts<'a> {
    /// The filter, while it is open.
    filter: Option<Element<'a, SidebarAction>>,
    /// Why results are empty, incomplete, or still loading.
    notice: Option<Element<'a, SidebarAction>>,
    /// The rows, then what a flat filter left out.
    list: Element<'a, SidebarAction>,
    /// Previous and Next, while the rows run to more than one page.
    pager: Option<Element<'a, SidebarAction>>,
}

impl<'a> FilesParts<'a> {
    /// Filling the pane, with only the rows scrolling.
    fn scrolled(self, key: &ActiveWorktreeKey) -> Element<'a, SidebarAction> {
        widget::column::with_children(vec![
            widget::container(
                widget::column::with_children(vec![slot(self.filter), slot(self.notice)])
                    .spacing(space::XS),
            )
            .padding([0.0, space::S])
            .width(Length::Fill)
            .into(),
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(self.list)
                        .padding(design::with_vertical_rail(Padding::from([
                            space::XS,
                            space::S,
                        ])))
                        .width(Length::Fill),
                )
                .id(files_scroll_id(key))
                .direction(sidebar_scroll_direction())
                .class(cosmic::style::iced::Scrollable::Minimal)
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
            slot(self.pager.map(|pager| {
                widget::container(pager)
                    .padding(space::XS)
                    .width(Length::Fill)
                    .into()
            })),
        ])
        .height(Length::Fill)
        .into()
    }

    /// At its natural height, with no scrollable of its own, the pager
    /// after the rows it turns. What is absent leaves no gap; each part keeps
    /// its slot, so the rows' state survives the filter opening.
    fn natural(self) -> Element<'a, SidebarAction> {
        let spaced = |part: Element<'a, SidebarAction>| -> Element<'a, SidebarAction> {
            widget::container(part)
                .padding([0.0, 0.0, space::XS, 0.0])
                .width(Length::Fill)
                .into()
        };
        widget::column::with_children(vec![
            slot(self.filter.map(spaced)),
            slot(self.notice.map(spaced)),
            self.list,
            slot(self.pager.map(|pager| {
                widget::container(pager)
                    .padding([space::XS, 0.0, 0.0, 0.0])
                    .width(Length::Fill)
                    .into()
            })),
        ])
        .width(Length::Fill)
        .into()
    }
}

/// A file as a flat list names it: its name, then the folder it is in as a
/// faint caption on the same line ("cache.rs  src"). The name keeps its
/// width; the folder gives way first in a narrow pane.
fn flat_file_label<'a>(path: &'a RepoPath, faint: bool) -> Element<'a, SidebarAction> {
    let name = crate::ui_controls::file_label(path.file_name()).class(if faint {
        theme::Text::Custom(design::muted_text)
    } else {
        theme::Text::Default
    });
    match path
        .as_path()
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        None => name.width(Length::Fill).into(),
        Some(folder) => widget::row::with_children(vec![
            name.into(),
            crate::ui_controls::shrinkable(crate::ui_controls::FadeText::caption(
                folder.to_string_lossy(),
            )),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
    }
}

/// Previous and Next through `total` file rows, if they run to more than
/// one page.
fn file_pager<'a>(
    state: &SidebarState,
    key: &ActiveWorktreeKey,
    total: usize,
    disabled: bool,
) -> Option<Element<'a, SidebarAction>> {
    if total <= MAX_VISIBLE_FILE_ROWS {
        return None;
    }
    let last = total.saturating_sub(1) / MAX_VISIBLE_FILE_ROWS;
    let page = state.files_page.min(last);
    let action = |page| {
        gated(
            SidebarAction::FilesPage {
                key: key.clone(),
                page,
            },
            disabled,
        )
    };
    Some(pager(
        format!(
            "{}–{} of {total}",
            page * MAX_VISIBLE_FILE_ROWS + 1,
            ((page + 1) * MAX_VISIBLE_FILE_ROWS).min(total)
        ),
        (page > 0).then(|| action(page - 1)).flatten(),
        (page < last).then(|| action(page + 1)).flatten(),
    ))
}

/// Turns the pages of a long list: the range shown, between the controls
/// for the pages before and after it, as the editor's and PDF viewer's
/// pagers do.
fn pager<'a>(
    range: String,
    previous: Option<SidebarAction>,
    next: Option<SidebarAction>,
) -> Element<'a, SidebarAction> {
    widget::row::with_children(vec![
        crate::ui_controls::icon_button(Icon::ChevronLeft, "Previous page")
            .on_press_maybe(previous)
            .into(),
        design::caption(range)
            .width(Length::Fill)
            .align_x(Alignment::Center)
            .into(),
        crate::ui_controls::icon_button(Icon::ChevronRight, "Next page")
            .on_press_maybe(next)
            .into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .into()
}

/// One bounded page of browsable file rows and the total visible row count.
///
/// Flat mode and queries show file paths without directory rows. Tree mode
/// shows only the children of expanded directories: everything starts
/// collapsed, so a whole project tree renders as its top level until the user
/// opens folders. Change review uses its own collapsed state below.
///
/// At most [`MAX_VISIBLE_FILE_ROWS`] references are ever collected. This runs
/// on every view rebuild, including rebuilds caused by terminal output the
/// panel has nothing to do with, so a worktree of a hundred thousand tracked
/// paths must not make a frame fill - and drop - a hundred-thousand-entry
/// vector to render four hundred rows. Counting the remainder allocates
/// nothing.
#[cfg(test)]
fn visible_file_rows<'a>(
    rows: &'a [FileRow],
    expanded: &BTreeSet<RepoPath>,
    folded_query: &str,
    flat: bool,
    expand_all: bool,
) -> (Vec<&'a FileRow>, usize) {
    file_row_page(rows, expanded, folded_query, flat, expand_all, 0)
}

fn file_row_page<'a>(
    rows: &'a [FileRow],
    expanded: &BTreeSet<RepoPath>,
    folded_query: &str,
    flat: bool,
    expand_all: bool,
    page: usize,
) -> (Vec<&'a FileRow>, usize) {
    let mut visible: Vec<&'a FileRow> = Vec::with_capacity(rows.len().min(MAX_VISIBLE_FILE_ROWS));
    let start = page.saturating_mul(MAX_VISIBLE_FILE_ROWS);
    let mut count = 0usize;
    if flat {
        for row in rows {
            if row.directory || !row.chrome.folded.contains(folded_query) {
                continue;
            }
            if count >= start && visible.len() < MAX_VISIBLE_FILE_ROWS {
                visible.push(row);
            }
            count += 1;
        }
        return (visible, count);
    }
    let mut skip_below: Option<usize> = None;
    for row in rows {
        if let Some(depth) = skip_below {
            if row.depth > depth {
                continue;
            }
            skip_below = None;
        }
        if count >= start && visible.len() < MAX_VISIBLE_FILE_ROWS {
            visible.push(row);
        }
        count += 1;
        if row.directory && !expand_all && !expanded.contains(&row.path) {
            skip_below = Some(row.depth);
        }
    }
    if visible.is_empty() && count > 0 && page > 0 {
        return file_row_page(
            rows,
            expanded,
            folded_query,
            flat,
            expand_all,
            (count - 1) / MAX_VISIBLE_FILE_ROWS,
        );
    }
    (visible, count)
}

/// Change trees start expanded. A folded directory hides its descendants
/// without walking a second copy of the tree or allocating hidden rows.
#[cfg(test)]
fn visible_change_rows<'a>(
    rows: &'a [FileRow],
    collapsed: Option<&BTreeSet<RepoPath>>,
    flat: bool,
) -> (Vec<&'a FileRow>, usize) {
    change_row_page(rows, collapsed, flat, 0)
}

/// Mount one bounded page, while retaining the complete change model.
fn change_row_page<'a>(
    rows: &'a [FileRow],
    collapsed: Option<&BTreeSet<RepoPath>>,
    flat: bool,
    page: usize,
) -> (Vec<&'a FileRow>, usize) {
    let mut visible = Vec::with_capacity(rows.len().min(MAX_VISIBLE_CHANGE_ROWS));
    let mut count = 0;
    let mut skip_below = None;
    for row in rows {
        if flat && row.directory {
            continue;
        }
        if let Some(depth) = skip_below {
            if row.depth > depth {
                continue;
            }
            skip_below = None;
        }
        if count >= page.saturating_mul(MAX_VISIBLE_CHANGE_ROWS)
            && visible.len() < MAX_VISIBLE_CHANGE_ROWS
        {
            visible.push(row);
        }
        count += 1;
        if !flat && row.directory && collapsed.is_some_and(|paths| paths.contains(&row.path)) {
            skip_below = Some(row.depth);
        }
    }
    if visible.is_empty() && count > 0 && page > 0 {
        return change_row_page(rows, collapsed, flat, (count - 1) / MAX_VISIBLE_CHANGE_ROWS);
    }
    (visible, count)
}

fn change_pager<'a>(
    state: &SidebarState,
    key: &ActiveWorktreeKey,
    scope: ChangeTreeScope,
    total: usize,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    if total <= MAX_VISIBLE_CHANGE_ROWS {
        return cosmic::iced::widget::Space::new().height(0).into();
    }
    let last = total.saturating_sub(1) / MAX_VISIBLE_CHANGE_ROWS;
    let page = state
        .change_pages
        .get(&scope)
        .copied()
        .unwrap_or(0)
        .min(last);
    let action = |target| {
        gated(
            SidebarAction::ChangePage {
                key: key.clone(),
                scope,
                page: target,
            },
            modal_open,
        )
    };
    pager(
        format!(
            "{}–{} of {total}",
            page * MAX_VISIBLE_CHANGE_ROWS + 1,
            ((page + 1) * MAX_VISIBLE_CHANGE_ROWS).min(total)
        ),
        (page > 0).then(|| action(page - 1)).flatten(),
        (page < last).then(|| action(page + 1)).flatten(),
    )
}

/// The tree/flat switch for a list of changed files, as one action that
/// names the arrangement it switches to. Two segments for a two-state choice
/// drew a second selector beside the panel's navigation.
fn list_mode_toggle<'a>(
    key: &ActiveWorktreeKey,
    chrome: &SourceControlChrome,
    current: FileListMode,
    modal_open: bool,
    dense: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let (label, icon, mode) = match current {
        FileListMode::Tree => ("View as list", Icon::List, FileListMode::Flat),
        FileListMode::Flat => ("View as tree", Icon::Tree, FileListMode::Tree),
    };
    let mut button = crate::ui_controls::icon_button(icon, label);
    if dense {
        button = button.dense();
    }
    button
        .on_press_maybe(gated(
            SidebarAction::SetChangeListMode {
                key: key.clone(),
                mode,
            },
            modal_open,
        ))
        .id(scope.id(&chrome.list_mode_id, "panel.list-mode", key.worktree_id))
        .into()
}

/// The merge, rebase, cherry-pick or revert the worktree stopped in: what it
/// is, what is left to do, and how to finish or abandon it.
///
/// A step that a commit concludes offers no Continue of its own, because
/// the commit box beneath is that action, already filled with the message
/// Git prepared; two controls for one commit would read as two different
/// things.
fn operation_banner<'a>(
    source: &'a SourceControlModel,
    operation: &'a InProgressOperation,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    // A rebase of a detached HEAD has no branch to name.
    let subject = operation
        .subject
        .as_deref()
        .filter(|subject| *subject != "detached HEAD");
    let mut title = match (operation.kind, subject) {
        (OperationKind::Merge, _) => "Merge in progress".to_owned(),
        (OperationKind::Rebase, Some(subject)) => format!("Rebasing {subject}"),
        (OperationKind::Rebase, None) => "Rebase in progress".to_owned(),
        (OperationKind::CherryPick, Some(subject)) => format!("Cherry-picking “{subject}”"),
        (OperationKind::CherryPick, None) => "Cherry-pick in progress".to_owned(),
        (OperationKind::Revert, Some(subject)) => format!("Reverting “{subject}”"),
        (OperationKind::Revert, None) => "Revert in progress".to_owned(),
    };
    if let Some((step, steps)) = operation.progress {
        title.push_str(&format!(" · step {step} of {steps}"));
    }
    let conflicts = source.conflict_count();
    let noun = operation.kind.noun();
    let skips = source.can_skip();
    // The commit box concludes a pending merge or pick and commits a rebase
    // step; only a sequence between two steps needs a Continue of its own.
    let continues = !operation.pending_commit && operation.kind != OperationKind::Rebase;
    let status = if conflicts > 0 {
        format!(
            "Resolve {conflicts} conflicted {}, then mark {} resolved.",
            if conflicts == 1 { "file" } else { "files" },
            if conflicts == 1 { "it" } else { "each" },
        )
    } else if operation.kind == OperationKind::Rebase && source.has_unstaged_changes() {
        "Stage or discard the unstaged changes, then continue the rebase.".to_owned()
    } else if skips && operation.kind == OperationKind::Rebase {
        "Nothing is staged for this step. Continue to go on without it, or skip it.".to_owned()
    } else if skips {
        "Its changes are already here, so there is nothing to commit. Skip it to go on.".to_owned()
    } else if operation.pending_commit && operation.sequence {
        "Commit this step, then continue with the rest.".to_owned()
    } else if operation.pending_commit {
        format!("Commit to conclude the {noun}.")
    } else if operation.kind == OperationKind::Rebase {
        "Continue the rebase below to commit this step and replay the rest.".to_owned()
    } else {
        format!("Continue to apply the rest of the {noun}.")
    };
    let gate = modal_open || source.busy();
    let abort = crate::ui_controls::button::secondary("Abort")
        .name(format!("Abort the {noun}"))
        .on_press_maybe(gated(
            SidebarAction::RequestAbortOperation {
                key: key.clone(),
                kind: operation.kind,
            },
            gate,
        ));
    let mut actions = widget::row::with_capacity(4)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .push(widget::Space::new().width(Length::Fill))
        .push(abort);
    if skips {
        let skip = crate::ui_controls::button::secondary("Skip")
            .name(format!("Skip this {noun} step"))
            .on_press_maybe(gated(
                SidebarAction::SkipOperation {
                    key: key.clone(),
                    kind: operation.kind,
                },
                gate,
            ));
        actions = actions.push(skip);
    }
    if continues {
        actions = actions.push(
            crate::ui_controls::button::primary("Continue")
                .name(format!("Continue the {noun}"))
                .on_press_maybe(gated(
                    SidebarAction::ContinueOperation {
                        key: key.clone(),
                        kind: operation.kind,
                    },
                    gate || conflicts > 0,
                )),
        );
    }
    widget::container(
        widget::column::with_children(vec![
            widget::row::with_children(vec![
                widget::icon(Icon::Warning.handle()).size(16).into(),
                design::body(title)
                    .font(design::title_font())
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into(),
            design::caption(status)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            actions.into(),
        ])
        .spacing(space::XS),
    )
    .padding(Padding::from([space::S, space::S]))
    .width(Length::Fill)
    .class(theme::Container::custom(|theme| {
        cosmic::iced::widget::container::Style {
            background: Some(cosmic::iced::Background::Color(design::raised(theme))),
            border: cosmic::iced::Border {
                radius: design::RADIUS_S.into(),
                width: 1.0,
                color: design::warning_color(theme),
            },
            icon_color: Some(design::warning_color(theme)),
            ..Default::default()
        }
    }))
    .into()
}

fn changes_section<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let mut column = widget::column::with_capacity(source.groups().len() + 2)
        .spacing(space::XS)
        // A slot, so the banner coming and going moves no row's state.
        .push(slot(source.operation.as_ref().map(|operation| {
            operation_banner(source, operation, modal_open)
        })));
    if source.groups().iter().all(ChangeGroup::is_empty) {
        column = column.push(design::caption(
            // Under a banner that asks for a commit, "clean" would read as
            // nothing left to do.
            if source.operation.is_some() {
                "No changes in the working tree."
            } else if state.section_expanded(PanelSection::Untracked) {
                "Working tree clean."
            } else {
                "No tracked changes."
            },
        ));
        // With nothing to commit the commit box is gone, but the last commit
        // can still be reworded: amending brings the box back for it. Not
        // once it is pushed, where amending would split the branch from its
        // upstream so that a plain push could no longer send it.
        let pushed = source.upstream.is_some()
            && matches!(source.tracking, TrackingState::Compared { ahead: 0, .. });
        if source.head_oid.is_some()
            && source.operation.is_none()
            && !pushed
            && !offers_commit(state, source)
        {
            column = column.push(
                crate::ui_controls::button::secondary("Amend last commit")
                    .icon(Icon::Commit.handle())
                    .on_press_maybe(gated(
                        SidebarAction::AmendChanged {
                            key: source.key.clone(),
                            amend: true,
                        },
                        modal_open || source.busy(),
                    )),
            );
        }
    }
    for group in source.groups() {
        // A collapsed untracked group remains discoverable because its
        // snapshot omits the walk. Hide a measured empty group instead of
        // spending two rows announcing that there are no files.
        if group.is_empty()
            && (group.area != ChangeArea::Untracked
                || state.section_expanded(PanelSection::Untracked))
        {
            continue;
        }
        let section = PanelSection::for_area(group.area);
        let expanded = state.section_expanded(section);
        let actions = expanded.then(|| {
            // Bulk commands materialize the complete group when activated.
            widget::container(widget::row::with_children(
                group_commands_scoped(source, group, modal_open, scope)
                    .into_iter()
                    .map(IconCommand::into_element),
            ))
            .align_right(Length::Fill)
            .height(PANEL_ROW_HEIGHT)
            .align_y(Alignment::Center)
            .into()
        });
        column = column.push(panel_section(
            &source.key,
            section,
            scope.id(
                source.chrome.section_id(section),
                "panel.section",
                format!("{}.{section:?}", source.key.worktree_id),
            ),
            // A count matters most while the rows are not drawn: a bare
            // "Unstaged" does not say it is folding forty files away. A
            // folded Untracked group was not walked, so it has no count.
            (group.area != ChangeArea::Untracked || expanded)
                .then(|| RowCount::exact(group.rows().len())),
            expanded,
            modal_open,
            actions,
            || {
                if group.is_empty() {
                    let noun = match group.area {
                        ChangeArea::Conflict => "conflicted files",
                        ChangeArea::Staged => "staged changes",
                        ChangeArea::Unstaged => "unstaged changes",
                        ChangeArea::Untracked => "untracked files",
                    };
                    design::caption(format!("No {noun}.")).into()
                } else {
                    change_group_view(state, source, group, modal_open, scope)
                }
            },
        ));
    }
    column.into()
}

fn branch_changes_section<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let mut column = widget::column::with_capacity(4).spacing(space::XS);
    let branch = match &source.branch_changes {
        BranchChanges::Ready(branch) => branch,
        other => {
            return match other {
                BranchChanges::Unavailable(reason) => column.push(design::caption(*reason)).into(),
                // The view isn't offered; see `PanelView::shown`.
                BranchChanges::OnBase => column.into(),
                BranchChanges::Loading(base_ref) => column
                    .push(
                        widget::row::with_children(vec![
                            crate::ui_controls::activity_spinner(14.0, design::muted_icon_color),
                            design::caption(format!("Comparing with {}…", base_ref.short_name()))
                                .into(),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                    )
                    .into(),
                BranchChanges::Error { base_ref, message } => column
                    .push(
                        design::caption(format!(
                            "Could not compare with {}: {message}",
                            base_ref.short_name()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word),
                    )
                    .push(
                        crate::ui_controls::button::secondary("Try again").on_press_maybe(gated(
                            SidebarAction::RefreshWorktree {
                                key: source.key.clone(),
                            },
                            modal_open,
                        )),
                    )
                    .into(),
                BranchChanges::Ready(_) => unreachable!(),
            };
        }
    };
    // The tab above already names the view and counts its rows; the body
    // says only what the rows were measured against.
    column = column.push(design::caption(&*branch.base_label));
    if branch.rows.is_empty() {
        return column
            .push(design::caption(
                "No committed changes relative to this base.",
            ))
            .into();
    }
    let flat = state.change_list_mode() == FileListMode::Flat;
    let scope = ChangeTreeScope::Branch;
    let collapsed = state.collapsed_change_directories.get(&scope);
    let (tree, total) = change_row_page(
        &branch.tree,
        collapsed,
        flat,
        state.change_pages.get(&scope).copied().unwrap_or(0),
    );
    let mut rows = Vec::with_capacity(tree.len());
    for file in tree {
        if file.directory {
            let folded = collapsed.is_some_and(|paths| paths.contains(&file.path));
            rows.push(crate::sticky_tree::Row {
                depth: file.depth,
                directory: true,
                element: panel_row(
                    format!(
                        "{} folder {}",
                        if folded { "Expand" } else { "Collapse" },
                        file.path.display()
                    ),
                    file.depth,
                    widget::row::with_children(vec![
                        crate::file_icon::folder(!folded).into(),
                        crate::ui_controls::file_label(&*file.chrome.label)
                            .width(Length::Fill)
                            .into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                    Some(SidebarAction::ToggleChangeDirectory {
                        key: source.key.clone(),
                        scope,
                        path: file.path.clone(),
                    }),
                    false,
                    modal_open,
                ),
            });
            continue;
        }
        let Ok(index) = branch
            .rows
            .binary_search_by(|row| row.entry.path.cmp(&file.path))
        else {
            continue;
        };
        let row = &branch.rows[index];
        let tone = match row.entry.kind {
            ChangeKind::Added => BadgeTone::Success,
            ChangeKind::Deleted => BadgeTone::Danger,
            _ => BadgeTone::Neutral,
        };
        rows.push(crate::sticky_tree::Row {
            depth: file.depth,
            directory: false,
            element: panel_row(
                &*row.label,
                if flat { 0 } else { file.depth },
                widget::row::with_children(vec![
                    crate::file_icon::icon(row.entry.path.as_path()).into(),
                    if row.entry.old_path.is_some() {
                        crate::ui_controls::file_label(&*row.label)
                            .width(Length::Fill)
                            .into()
                    } else if flat {
                        flat_file_label(&row.entry.path, false)
                    } else {
                        crate::ui_controls::file_label(row.entry.path.file_name())
                            .width(Length::Fill)
                            .into()
                    },
                    semantic_caption(&*row.status, tone),
                    design::caption(&*row.counts).into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
                Some(SidebarAction::OpenBranchFile {
                    key: source.key.clone(),
                    path: row.entry.path.clone(),
                    old_path: row.entry.old_path.clone(),
                    base_ref: branch.base_ref.clone(),
                    head: branch.head.clone(),
                    merge_base: branch.merge_base.clone(),
                }),
                matches!(&state.panel_selection,
                    Some(PanelSelection {
                        path, basis: Some(DiffBasis::MergeBaseToHead { base_ref, head, merge_base })
                    }) if path == &row.entry.path && base_ref == &branch.base_ref
                        && head == &branch.head && merge_base == &branch.merge_base
                ),
                modal_open,
            ),
        });
    }
    column = column.push(crate::sticky_tree::rows(rows, PANEL_ROW_HEIGHT));
    column
        .push(change_pager(state, &source.key, scope, total, modal_open))
        .into()
}

fn change_group_view<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    group: &'a ChangeGroup,
    modal_open: bool,
    panel_scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let flat = state.change_list_mode() == FileListMode::Flat;
    let scope = ChangeTreeScope::Area(group.area);
    let collapsed = state.collapsed_change_directories.get(&scope);
    let (tree, total) = change_row_page(
        &group.tree,
        collapsed,
        flat,
        state.change_pages.get(&scope).copied().unwrap_or(0),
    );
    // The disclosure header above this view already carries the group's name,
    // its count, and its commands; the body is only the rows.
    let mut rows = Vec::with_capacity(tree.len());
    for file in tree {
        if file.directory {
            let folded = collapsed.is_some_and(|paths| paths.contains(&file.path));
            rows.push(crate::sticky_tree::Row {
                depth: file.depth,
                directory: true,
                element: panel_row(
                    format!(
                        "{} folder {}",
                        if folded { "Expand" } else { "Collapse" },
                        file.path.display()
                    ),
                    file.depth,
                    widget::row::with_children(vec![
                        crate::file_icon::folder(!folded).into(),
                        crate::ui_controls::file_label(&*file.chrome.label)
                            .width(Length::Fill)
                            .into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                    Some(SidebarAction::ToggleChangeDirectory {
                        key: source.key.clone(),
                        scope,
                        path: file.path.clone(),
                    }),
                    false,
                    modal_open,
                ),
            });
        } else if let Some(row) = group.visible_path(&file.path) {
            rows.push(crate::sticky_tree::Row {
                depth: file.depth,
                directory: false,
                element: change_row_view(
                    state,
                    source,
                    group.area,
                    row,
                    modal_open,
                    if flat { 0 } else { file.depth },
                    !flat,
                    panel_scope,
                ),
            });
        }
    }
    let mut column =
        widget::column::with_children(vec![crate::sticky_tree::rows(rows, PANEL_ROW_HEIGHT)]);
    column = column.push(change_pager(state, &source.key, scope, total, modal_open));
    column.into()
}

fn change_row_view<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    modal_open: bool,
    depth: usize,
    tree: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let chrome = &row.chrome;
    let selected = matches!(
        state.panel_selection.as_ref(),
        Some(PanelSelection { path, basis: Some(basis) })
            if *path == row.entry.path && match basis {
                DiffBasis::HeadToIndex => area == ChangeArea::Staged,
                DiffBasis::IndexToWorktree => area != ChangeArea::Staged,
                _ => false,
            }
    );
    let tone = if row.entry.conflict.is_some() {
        BadgeTone::Danger
    } else {
        match row.entry.kind {
            ChangeKind::Added | ChangeKind::Untracked => BadgeTone::Success,
            ChangeKind::Deleted | ChangeKind::Unmerged => BadgeTone::Danger,
            _ => BadgeTone::Neutral,
        }
    };
    let mut status = widget::row::with_capacity(3)
        .align_y(Alignment::Center)
        .spacing(space::XS);
    status = status.push(
        if row.entry.conflict.is_none()
            && matches!(row.entry.kind, ChangeKind::Added | ChangeKind::Untracked)
        {
            status_icon(Icon::AddedFile, "Added file", tone)
        } else {
            semantic_caption(
                if row.entry.conflict.is_some() {
                    "U"
                } else {
                    &chrome.status
                },
                tone,
            )
        },
    );
    if let Some(split) = chrome.counts_split {
        status = status
            .push(semantic_caption(
                &chrome.counts[..split],
                BadgeTone::Success,
            ))
            .push(semantic_caption(
                &chrome.counts[split + 1..],
                BadgeTone::Danger,
            ));
    } else if !chrome.counts.is_empty() {
        status = status.push(semantic_caption(
            &*chrome.counts,
            if chrome.counts.starts_with('+') {
                BadgeTone::Success
            } else {
                BadgeTone::Danger
            },
        ));
    }
    let identity = panel_row(
        &*chrome.accessible_name,
        depth,
        widget::row::with_children(vec![
            widget::container(crate::file_icon::icon(row.entry.path.as_path()))
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .into(),
            if row.entry.old_path.is_some() {
                crate::ui_controls::file_label(&*chrome.label)
                    .width(Length::Fill)
                    .into()
            } else if tree {
                crate::ui_controls::file_label(row.entry.path.file_name())
                    .width(Length::Fill)
                    .into()
            } else {
                flat_file_label(&row.entry.path, false)
            },
            widget::container(status)
                .align_right(CHANGE_STATUS_WIDTH)
                .center_y(Length::Fill)
                .into(),
        ])
        .align_y(Alignment::Center)
        .spacing(space::XS),
        Some(SidebarAction::OpenChange {
            key: source.key.clone(),
            path: row.entry.path.clone(),
            area,
        }),
        selected,
        modal_open,
    );
    let commands = row_commands_scoped(source, area, row, modal_open, scope);
    if commands.is_empty() {
        return identity;
    }
    let actions = widget::container(
        widget::row::with_children(commands.into_iter().map(IconCommand::into_element))
            .align_y(Alignment::Center),
    )
    .align_right(CHANGE_STATUS_WIDTH + space::XS)
    .height(PANEL_ROW_HEIGHT)
    .align_y(Alignment::Center)
    .class(theme::Container::Custom(Box::new(move |theme| {
        let base: cosmic::iced::Color = theme.current_container().base.into();
        let fill = opaque_row_fill(theme, base, HOVERED_ROW_ALPHA, selected);
        let radius = theme.cosmic().corner_radii.radius_s;
        cosmic::iced::widget::container::Style {
            background: Some(cosmic::iced::Background::Color(fill)),
            border: cosmic::iced::Border {
                radius: [0.0, radius[1], radius[2], 0.0].into(),
                ..Default::default()
            },
            ..Default::default()
        }
    })));
    RowInteraction::actions(
        identity,
        widget::container(actions).align_right(Length::Fill).into(),
        0.0,
    )
}

const CHANGE_STATUS_WIDTH: f32 = 100.0;

fn semantic_caption<'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    tone: BadgeTone,
) -> Element<'a, SidebarAction> {
    design::caption(label)
        .wrapping(cosmic::iced::widget::text::Wrapping::None)
        .class(theme::Text::Custom(match tone {
            BadgeTone::Success => |theme| cosmic::iced::widget::text::Style {
                color: Some(theme.cosmic().success.base.into()),
                ..Default::default()
            },
            BadgeTone::Warning => design::warning_text,
            BadgeTone::Danger => |theme| cosmic::iced::widget::text::Style {
                color: Some(theme.cosmic().destructive.base.into()),
                ..Default::default()
            },
            BadgeTone::Neutral => |theme| cosmic::iced::widget::text::Style {
                color: Some(theme.current_container().on.into()),
                ..Default::default()
            },
        }))
        .into()
}

/// One icon command a change header or a change row offers, derived rather
/// than pushed inline.
///
/// Derived independently of rendering so group and row mutations share the
/// same path-scoping and modal gating rules.
struct IconCommand<'a> {
    icon: Icon,
    name: &'a str,
    /// `None` while a dialog is on screen; see [`gated`].
    action: Option<SidebarAction>,
    id: Id,
}

impl<'a> IconCommand<'a> {
    fn into_element(self) -> Element<'a, SidebarAction> {
        panel_icon_action(self.icon, self.name, self.action, self.id)
    }
}

/// The commands one change group's header offers, in the order it draws them.
///
/// Which commands exist is a fact about the area: conflicts are staged to mark
/// them resolved, there is no unstage for an unmerged path, and untracked paths
/// have nothing to unstage from. An in-flight Git command disables the actions
/// in place, because a second mutation against the same index would race the first.
#[cfg(test)]
fn group_commands<'a>(
    source: &'a SourceControlModel,
    group: &'a ChangeGroup,
    modal_open: bool,
) -> Vec<IconCommand<'a>> {
    group_commands_scoped(source, group, modal_open, PanelScope::Standalone)
}

fn group_commands_scoped<'a>(
    source: &'a SourceControlModel,
    group: &'a ChangeGroup,
    modal_open: bool,
    scope: PanelScope,
) -> Vec<IconCommand<'a>> {
    let key = &source.key;
    let chrome = &group.chrome;
    if group.is_empty() {
        return Vec::new();
    }
    let suffix = format!("{}.{:?}", key.worktree_id, group.area);
    let mut commands = Vec::with_capacity(2);
    if group.area == ChangeArea::Staged {
        commands.push(IconCommand {
            icon: Icon::Minus,
            name: &chrome.unstage_all_name,
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Unstage,
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.unstage_all_id, "panel.group.unstage", &suffix),
        });
    } else {
        commands.push(IconCommand {
            icon: Icon::Plus,
            name: &chrome.stage_all_name,
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Stage,
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.stage_all_id, "panel.group.stage", &suffix),
        });
    }
    if matches!(group.area, ChangeArea::Unstaged | ChangeArea::Untracked) {
        commands.push(IconCommand {
            icon: Icon::Undo,
            name: &chrome.discard_all_name,
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Discard,
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.discard_all_id, "panel.group.discard", &suffix),
        });
    }
    commands
}

/// Resolve against the current fenced model, rather than cloning every path
/// into every redraw's button message.
pub fn resolve_group_command(
    source: &SourceControlModel,
    action: &SidebarAction,
) -> Option<SidebarAction> {
    let SidebarAction::ChangeGroup { key, area, command } = action else {
        return None;
    };
    if key != &source.key || source.busy() {
        return None;
    }
    let group = source.group(*area)?;
    if group.is_empty() {
        return None;
    }
    let selection = || group.rows().iter().map(ChangeRow::selection).collect();
    match command {
        ChangeGroupCommand::Stage if *area != ChangeArea::Staged => Some(SidebarAction::Stage {
            key: key.clone(),
            selection: selection(),
        }),
        ChangeGroupCommand::Unstage if *area == ChangeArea::Staged => {
            Some(SidebarAction::Unstage {
                key: key.clone(),
                selection: selection(),
            })
        }
        ChangeGroupCommand::Discard
            if matches!(area, ChangeArea::Unstaged | ChangeArea::Untracked) =>
        {
            Some(SidebarAction::RequestDiscard {
                key: key.clone(),
                request: discard_request(key, *area, selection(), group),
            })
        }
        _ => None,
    }
}

/// The same three commands for one row, against that row alone.
#[cfg(test)]
fn row_commands<'a>(
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    modal_open: bool,
) -> Vec<IconCommand<'a>> {
    row_commands_scoped(source, area, row, modal_open, PanelScope::Standalone)
}

fn row_commands_scoped<'a>(
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    modal_open: bool,
    scope: PanelScope,
) -> Vec<IconCommand<'a>> {
    let key = &source.key;
    let chrome = &row.chrome;
    let suffix = format!(
        "{}.{:?}.{}",
        key.worktree_id,
        area,
        row.entry.path.as_path().display()
    );
    let mut commands = Vec::with_capacity(2);
    if area == ChangeArea::Staged {
        commands.push(IconCommand {
            icon: Icon::Minus,
            name: &chrome.unstage_name,
            action: gated(
                SidebarAction::Unstage {
                    key: key.clone(),
                    selection: vec![row.selection()],
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.unstage_id, "panel.change.unstage", &suffix),
        });
    } else {
        commands.push(IconCommand {
            icon: Icon::Plus,
            name: &chrome.stage_name,
            action: gated(
                SidebarAction::Stage {
                    key: key.clone(),
                    selection: vec![row.selection()],
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.stage_id, "panel.change.stage", &suffix),
        });
    }
    if matches!(area, ChangeArea::Unstaged | ChangeArea::Untracked) {
        commands.push(IconCommand {
            icon: Icon::Undo,
            name: &chrome.discard_name,
            action: gated(
                SidebarAction::RequestDiscard {
                    key: key.clone(),
                    request: single_discard_request(key, area, row),
                },
                modal_open || source.busy(),
            ),
            id: scope.id(&chrome.discard_id, "panel.change.discard", &suffix),
        });
    }
    commands
}

/// An unconfirmed discard for a whole group's visible rows.
fn discard_request(
    key: &ActiveWorktreeKey,
    area: ChangeArea,
    selection: Vec<PathSelection>,
    _group: &ChangeGroup,
) -> DiscardRequest {
    match area {
        // Untracked paths exist nowhere but the worktree, so discarding them
        // deletes files rather than restoring them from the index.
        ChangeArea::Untracked => DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: Vec::new(),
            untracked: selection
                .into_iter()
                .map(|selection| selection.path)
                .collect(),
            confirmed: false,
        },
        _ => DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: selection,
            untracked: Vec::new(),
            confirmed: false,
        },
    }
}

fn single_discard_request(
    key: &ActiveWorktreeKey,
    area: ChangeArea,
    row: &ChangeRow,
) -> DiscardRequest {
    match area {
        ChangeArea::Untracked => DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: Vec::new(),
            untracked: vec![row.entry.path.clone()],
            confirmed: false,
        },
        _ => DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: vec![row.selection()],
            untracked: Vec::new(),
            confirmed: false,
        },
    }
}

fn compose_commit_message(subject: &str, description: &str) -> String {
    if description.trim().is_empty() {
        subject.to_owned()
    } else {
        format!("{subject}\n\n{description}")
    }
}

fn commit_input_border(theme: &cosmic::Theme, focused: bool) -> cosmic::iced::Border {
    cosmic::iced::Border {
        radius: design::RADIUS_S.into(),
        width: design::BORDER_WIDTH,
        color: if focused {
            design::accent_color(theme)
        } else {
            design::hairline(theme)
        },
    }
}

fn commit_description_style(
    theme: &cosmic::Theme,
    status: cosmic::iced::widget::text_editor::Status,
) -> cosmic::iced::widget::text_editor::Style {
    cosmic::iced::widget::text_editor::Style {
        background: design::sunken(theme).into(),
        border: commit_input_border(
            theme,
            matches!(
                status,
                cosmic::iced::widget::text_editor::Status::Focused { .. }
            ),
        ),
        placeholder: design::field_placeholder_color(theme),
        value: design::field_text_color(theme),
        selection: design::accent_color(theme),
    }
}

/// Whether the working tree offers a commit: it has changes, or a commit
/// draft is under way, which stays on screen rather than vanishing with the
/// last change it was written for.
fn offers_commit(state: &SidebarState, source: &SourceControlModel) -> bool {
    let draft = state.commit_draft_for(&source.key);
    source.has_uncommitted_changes()
        || source.concludes_operation()
        || source.commits_by_continuing()
        || (draft.amend && source.operation.is_none())
        || !draft.message.trim().is_empty()
}

fn fill_commit_draft_entry(draft: &mut CommitDraft, message: &str) {
    message.clone_into(&mut draft.message);
    let (subject, description) = message.split_once('\n').unwrap_or((message, ""));
    draft.subject = subject.to_owned();
    draft.subject_composer = CommitComposer(cosmic::iced::widget::text_editor::Content::with_text(
        subject,
    ));
    draft.composer = CommitComposer(cosmic::iced::widget::text_editor::Content::with_text(
        description.trim_start_matches('\n'),
    ));
}

#[cfg(test)]
fn upload_control<'a>(
    source: &'a SourceControlModel,
    modal_open: bool,
    dense: bool,
) -> Option<Element<'a, SidebarAction>> {
    upload_control_scoped(source, modal_open, dense, PanelScope::Standalone)
}

/// The branch's push or publish control for the panel header, where it is
/// reachable from every view, or `None` when there is nothing to send: an
/// up-to-date branch, a behind-only branch in the inspector, or no branch Git
/// could be given.
fn upload_control_scoped<'a>(
    source: &'a SourceControlModel,
    modal_open: bool,
    dense: bool,
    scope: PanelScope,
) -> Option<Element<'a, SidebarAction>> {
    let scale = |button: crate::ui_controls::IconButton<'a, SidebarAction>| {
        if dense { button.dense() } else { button }
    };
    let key = &source.key;
    let chrome = &source.chrome;
    let push_id = scope.id(&chrome.push_id, "panel.push", key.worktree_id);
    if let Some(reason) = source.unpushable_reason() {
        // Disabled, but still a Tab stop, so the keyboard can reach it and
        // read why from its tooltip.
        return Some(
            scale(crate::ui_controls::icon_button(
                Icon::Push,
                crate::interaction::RichTip::new("Can’t push").note(reason),
            ))
            .focus_stop()
            .id(push_id)
            .into(),
        );
    }
    let branch = source.branch.as_ref()?;
    match &source.upstream {
        Some(_) if source.up_to_date => None,
        // In the inspector header, a branch that is only behind its upstream
        // has nothing to push and shouldn't add divergence noise.
        Some(_) if dense && matches!(source.tracking, TrackingState::Compared { ahead: 0, .. }) => {
            None
        }
        Some(target) => {
            let counts = (!dense)
                .then_some(match &source.tracking {
                    TrackingState::Compared { ahead, behind, .. } if *behind > 0 => {
                        Some(format!("↑{ahead} ↓{behind}"))
                    }
                    TrackingState::Compared { ahead, .. } if *ahead > 0 => {
                        Some(format!("↑{ahead}"))
                    }
                    _ => None,
                })
                .flatten();
            let push = scale(crate::ui_controls::icon_button(
                Icon::Push,
                push_label(branch.as_str(), target, &source.tracking),
            ))
            .on_press_maybe(
                (source.can_push() && !modal_open).then(|| SidebarAction::Push {
                    key: key.clone(),
                    branch: branch.clone(),
                    target: target.clone(),
                }),
            )
            .id(push_id);
            if let Some(counts) = counts {
                Some(
                    widget::row::with_children(vec![push.into(), design::caption(counts).into()])
                        .spacing(space::XXS)
                        .align_y(cosmic::iced::Alignment::Center)
                        .into(),
                )
            } else {
                Some(push.into())
            }
        }
        // A repository with no remote has nowhere to publish to.
        None if source.remotes.is_empty() => None,
        None if !source.upstream_reported() => Some(
            scale(crate::ui_controls::icon_button(
                Icon::Push,
                format!("Publish {}… Choose a remote and upstream", branch.as_str()),
            ))
            .on_press_maybe((source.can_publish() && !modal_open).then(|| {
                SidebarAction::OpenPublish {
                    key: key.clone(),
                    branch: branch.clone(),
                    remotes: source.remotes.clone(),
                }
            }))
            .id(push_id)
            .into(),
        ),
        // `git status` reported an upstream this panel could not name, so
        // publishing would re-point the branch at whatever remote the picker
        // offered rather than push to the upstream it has;
        // `unpushable_reason` has already said why there is no push.
        None => None,
    }
}

/// What the push control says it does, in the reader's terms: how many
/// commits go where, as `origin/main` rather than a refspec.
fn push_label(branch: &str, target: &PushTarget, tracking: &TrackingState) -> String {
    let destination = match target.remote_side_ref() {
        Ok(reference) => {
            let reference = reference.as_str();
            let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            format!("{}/{name}", target.remote())
        }
        Err(_) => target.remote().to_owned(),
    };
    let commits = |count: u64| match count {
        1 => "1 commit".to_owned(),
        count => format!("{} commits", grouped_count(count)),
    };
    match tracking {
        TrackingState::Compared { ahead, behind, .. } if *ahead > 0 => {
            let mut label = format!("Push {} to {destination}", commits(*ahead));
            if *behind > 0 {
                label.push_str(&format!(
                    ". {destination} also has {} that {branch} doesn’t",
                    commits(*behind)
                ));
            }
            label
        }
        _ => format!("Push {branch} to {destination}"),
    }
}

/// `count` with its thousands grouped, as `1,797`.
fn grouped_count(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

fn changes_footer<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    let chrome = &source.chrome;
    let draft = state.commit_draft_for(key);
    let message = draft.message.as_str();
    let input_key = key.clone();
    // Git refuses to amend in the middle of a merge, cherry-pick or rebase,
    // so a ticked Amend waits until the operation is over.
    let amending = draft.amend && source.operation.is_none();
    let continuing = source.commits_by_continuing();
    // With nothing staged, Continue commits nothing for the step and the
    // message is not used, so it needs none.
    let continues_without_commit = continuing && source.staged_count == 0;
    let can_commit = !modal_open
        && !source.busy()
        && (continues_without_commit || !draft.subject.trim().is_empty())
        && (if continuing {
            source.conflict_count() == 0 && !source.has_unstaged_changes()
        } else if amending {
            source.head_oid.is_some() && source.conflict_count() == 0
        } else {
            source.has_commit_content()
        });
    let commit_action = if continuing {
        SidebarAction::ContinueOperation {
            key: key.clone(),
            kind: OperationKind::Rebase,
        }
    } else {
        SidebarAction::Commit {
            key: key.clone(),
            message: message.to_owned(),
            amend: amending,
        }
    };
    let submit = commit_action.clone();
    let subject_submit = commit_action.clone();
    let mut subject_input =
        crate::ui_controls::field::editor("Commit subject", &draft.subject_composer.0)
            .placeholder("Commit subject")
            .id(scope.id(
                &chrome.commit_input_id,
                "panel.commit.message",
                key.worktree_id,
            ))
            .font(cosmic::iced::Font::DEFAULT)
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .height(Length::Fixed(design::TEXT_BODY * 1.3 + 16.0))
            .size(design::TEXT_BODY)
            .padding([space::S, 10.0])
            .style(commit_description_style)
            .key_binding(move |press| {
                if !matches!(
                    press.status,
                    cosmic::iced::widget::text_editor::Status::Focused { .. }
                ) {
                    return None;
                }
                if matches!(
                    press.key,
                    cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Enter)
                ) {
                    if press.modifiers.command() && can_commit {
                        Some(cosmic::iced::widget::text_editor::Binding::Custom(
                            subject_submit.clone(),
                        ))
                    } else {
                        None
                    }
                } else {
                    cosmic::iced::widget::text_editor::Binding::from_key_press(press)
                }
            });
    if !modal_open {
        let key = key.clone();
        let cursor_key = key.clone();
        subject_input = subject_input
            .on_action(move |action| SidebarAction::CommitSubjectEditorAction {
                key: key.clone(),
                action,
            })
            .on_cursor(move |cursor| SidebarAction::CommitSubjectEditorCursor {
                key: cursor_key.clone(),
                cursor,
            });
    }
    let mut column = widget::column::with_capacity(5)
        .spacing(space::S)
        .push(subject_input);
    let has_subject = !draft.subject.trim().is_empty();

    let mut commit_input =
        crate::ui_controls::field::editor("Commit description", &draft.composer.0)
            .placeholder("Description (optional)")
            .id(scope.id(
                &chrome.commit_description_id,
                "panel.commit.description",
                key.worktree_id,
            ))
            .height(Length::Fixed(
                (draft.composer.0.line_count().clamp(2, 4) as f32) * design::TEXT_BODY * 1.3 + 16.0,
            ))
            .font(cosmic::iced::Font::DEFAULT)
            .style(commit_description_style)
            .size(design::TEXT_BODY)
            .padding([space::XS, space::S])
            .key_binding(move |press| {
                if !matches!(
                    press.status,
                    cosmic::iced::widget::text_editor::Status::Focused { .. }
                ) {
                    return None;
                }
                if press.modifiers.command()
                    && matches!(
                        press.key,
                        cosmic::iced::keyboard::Key::Named(
                            cosmic::iced::keyboard::key::Named::Enter
                        )
                    )
                {
                    can_commit
                        .then(|| cosmic::iced::widget::text_editor::Binding::Custom(submit.clone()))
                } else {
                    cosmic::iced::widget::text_editor::Binding::from_key_press(press)
                }
            });
    if !modal_open {
        let cursor_key = input_key.clone();
        commit_input = commit_input
            .on_action(move |action| SidebarAction::CommitEditorAction {
                key: input_key.clone(),
                action,
            })
            .on_cursor(move |cursor| SidebarAction::CommitEditorCursor {
                key: cursor_key.clone(),
                cursor,
            });
    }

    let commit_label = if continuing {
        "Continue rebase"
    } else if amending {
        "Amend commit"
    } else {
        "Commit"
    };
    let kind = source.operation.as_ref().map(|operation| operation.kind);
    let commit_hint = if !has_subject && !continues_without_commit {
        "Enter a commit summary"
    } else if source.busy() {
        "Git operation in progress"
    } else if continuing && source.conflict_count() > 0 {
        "Resolve conflicts to continue the rebase"
    } else if continuing && source.has_unstaged_changes() {
        "Stage or discard unstaged changes to continue the rebase"
    } else if continues_without_commit {
        "Nothing is staged; go on with the rest of the rebase"
    } else if continuing {
        "Commit this step and replay the rest"
    } else if source.conflict_count() > 0 {
        "Resolve conflicts to commit"
    } else if !amending && source.can_skip() {
        match kind {
            Some(OperationKind::Revert) => "Nothing to commit; skip this revert",
            _ => "Nothing to commit; skip this cherry-pick",
        }
    } else if !source.has_commit_content() && !amending {
        "Stage changes to commit"
    } else if !amending
        && source
            .operation
            .as_ref()
            .is_some_and(|operation| operation.pending_commit)
    {
        match kind {
            Some(OperationKind::CherryPick) => "Commit to conclude the cherry-pick",
            Some(OperationKind::Revert) => "Commit to conclude the revert",
            _ => "Commit to conclude the merge",
        }
    } else if !can_commit && amending && source.head_oid.is_none() {
        "No commit to amend"
    } else {
        commit_label
    };
    // The subject and description fields commit on the platform's command
    // modifier with Enter.
    let commit_chord = crate::interaction::KeyChord::new(format!(
        "{}+Enter",
        cagents::settings::ModifierNames::CURRENT.primary
    ));
    let commit = crate::interaction::tooltip(
        // Ticking Amend relabels Commit in place, as a rebase does.
        crate::ui_controls::button::primary(if continuing {
            "Continue rebase"
        } else {
            "Commit"
        })
        .instead("Amend commit", amending)
        .icon(Icon::Commit)
        .name(commit_label)
        .description(format!("Shortcut: {commit_chord}"))
        .id(scope.id(&chrome.commit_id, "panel.commit", key.worktree_id))
        .on_press_maybe(can_commit.then_some(commit_action)),
        crate::interaction::RichTip::new(commit_hint).shortcut(commit_chord),
    );

    if has_subject {
        column = column.push(commit_input);
    }
    // Amending needs a commit; an unborn branch has none to offer, and Git
    // will not amend while an operation is stopped.
    let amend = (source.head_oid.is_some() && source.operation.is_none()).then(|| {
        crate::ui_controls::field::checkbox(draft.amend)
            .label("Amend")
            .size(14)
            .text_size(design::TEXT_CAPTION)
            .spacing(6)
            .on_toggle_maybe((!modal_open && !source.busy()).then(|| {
                let key = key.clone();
                move |amend| SidebarAction::AmendChanged {
                    key: key.clone(),
                    amend,
                }
            }))
    });
    let buttons = widget::row::with_capacity(3)
        .spacing(space::S)
        .align_y(cosmic::iced::Alignment::Center)
        .push(commit);
    let mut buttons = buttons.push(widget::Space::new().width(Length::Fill));
    if let Some(amend) = amend {
        buttons = buttons.push(amend);
    }
    column = column.push(buttons);
    column.into()
}

/// The remote picker shown for a branch with no upstream. The remote branch
/// text defaults to the local branch name and Git's own `check-ref-format`
/// remains the authority on whether it is legal.
///
/// `Publish` is refused out loud. It used to be refused in silence: a click on
/// the disabled button reported nothing, ran no Git and created no ref, and
/// with the remote unselected by default that was every first publish.
fn publish_picker<'a>(
    source: &'a SourceControlModel,
    publish: &'a PublishDraft,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let chrome = &source.chrome;
    let key = &publish.key;
    let mut remotes = widget::row::with_capacity(source.remotes.len()).spacing(space::XS);
    for (index, remote) in source.remotes.iter().enumerate() {
        let canonical = chrome
            .publish_remote_ids
            .get(index)
            .cloned()
            .unwrap_or_else(|| entity_id("panel.publish.remote", index));
        let id = scope.id(
            &canonical,
            "panel.publish.remote",
            format!("{}.{remote}", key.worktree_id),
        );
        let name: &str = chrome
            .publish_remote_names
            .get(index)
            .map_or(remote.as_str(), |name| name);
        remotes = remotes.push(
            button::custom(design::caption(remote.as_str()))
                .class(sidebar_button_style(publish.remote == *remote))
                .id(id)
                .name(name)
                .selected(publish.remote == *remote)
                .on_press_maybe(gated(
                    SidebarAction::PublishRemoteChanged {
                        key: key.clone(),
                        remote: remote.clone(),
                    },
                    modal_open,
                )),
        );
    }
    let branch_key = key.clone();
    let mut branch_input = crate::ui_controls::field::text("Remote branch", &publish.remote_branch)
        .id(publish_branch_focus_id_for(scope, key))
        .width(Length::Fill);
    if !modal_open {
        branch_input =
            branch_input.on_input(move |remote_branch| SidebarAction::PublishBranchChanged {
                key: branch_key.clone(),
                remote_branch,
            });
    }
    let blocked = publish.blocked_reason(source.busy());
    let mut confirm = crate::ui_controls::button::secondary("Publish").id(scope.id(
        &chrome.publish_id,
        "panel.publish",
        key.worktree_id,
    ));
    if let Some(push) = publish
        .push_action()
        .filter(|_| blocked.is_none() && !modal_open)
    {
        confirm = confirm.on_press(push);
    }
    widget::column::with_children(vec![
        design::caption("Publish to").into(),
        remotes.into(),
        branch_input.into(),
        // A permanent slot: the reason comes and goes as the picker is filled
        // in, and the named controls below it must not move when it does.
        slot(blocked.map(|reason| {
            design::caption(reason)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into()
        })),
        widget::row::with_children(vec![
            crate::ui_controls::button::secondary("Cancel")
                .id(scope.id(
                    &chrome.publish_cancel_id,
                    "panel.publish.cancel",
                    key.worktree_id,
                ))
                .on_press_maybe(gated(SidebarAction::CancelPublish, modal_open))
                .into(),
            confirm.into(),
        ])
        .spacing(space::S)
        .into(),
    ])
    .spacing(space::XS)
    .into()
}

/// This branch's own commits.
///
/// The list is a walk from `HEAD` — the application loads it with
/// [`crate::repository::HistoryRevision::Head`] — so it is the branch's
/// history. Selecting a row drills into its immutable changed-file list.
fn commit_changes_section<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    changes: &'a CommitChanges,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    let commit = &changes.commit;
    let mut column = widget::column::with_capacity(5)
        .spacing(space::XS)
        .push(
            crate::ui_controls::button::quiet("History")
                .icon(Icon::ChevronLeft)
                .name("Back to history")
                .on_press_maybe(gated(
                    SidebarAction::CloseCommit { key: key.clone() },
                    modal_open,
                )),
        )
        .push(design::heading(&*commit.chrome.subject).width(Length::Fill))
        .push(commit.chrome.byline())
        .push(design::caption(if commit.parent.is_some() {
            "Changes against first parent"
        } else {
            "Initial commit"
        }));
    match &changes.result {
        None => column = column.push(design::caption("Loading changed files…")),
        Some(Err(error)) => {
            column = column
                .push(design::caption(error).width(Length::Fill))
                .push(
                    crate::ui_controls::button::secondary("Try again").on_press_maybe(gated(
                        SidebarAction::OpenCommit {
                            key: key.clone(),
                            oid: commit.oid.clone(),
                        },
                        modal_open,
                    )),
                );
        }
        Some(Ok(entries)) => {
            column = column.push(design::caption(format!("{} changed files", entries.len())));
            for entry in entries.iter().take(changes.visible_files) {
                let label = entry.old_path.as_ref().map_or_else(
                    || entry.path.display().into_owned(),
                    |old| format!("{} → {}", old.display(), entry.path.display()),
                );
                let tone = match entry.kind {
                    ChangeKind::Added => BadgeTone::Success,
                    ChangeKind::Deleted => BadgeTone::Danger,
                    _ => BadgeTone::Neutral,
                };
                column = column.push(panel_row(
                    label.clone(),
                    0,
                    widget::row::with_children(vec![
                        crate::file_icon::icon(entry.path.as_path()).into(),
                        crate::ui_controls::file_label(label).width(Length::Fill)
                            .into(),
                        semantic_caption(change_kind_label(entry.kind), tone),
                        design::caption(crate::repository::line_change_counts(
                            entry.added_lines,
                            entry.removed_lines,
                        ))
                        .into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                    Some(SidebarAction::OpenCommitFile {
                        key: key.clone(),
                        oid: commit.oid.clone(),
                        path: entry.path.clone(),
                    }),
                    matches!(&state.panel_selection, Some(PanelSelection { path, basis: Some(DiffBasis::CommitToParent { oid, .. }) }) if oid == &commit.oid && path == &entry.path),
                    modal_open,
                ));
            }
            if entries.len() > changes.visible_files {
                column = column.push(
                    button::custom(design::caption(format!(
                        "Show more files ({} remaining)",
                        entries.len() - changes.visible_files
                    )))
                    .class(sidebar_button_style(false))
                    .on_press_maybe(gated(
                        SidebarAction::ShowMoreCommitFiles {
                            key: key.clone(),
                            oid: commit.oid.clone(),
                        },
                        modal_open,
                    )),
                );
            }
        }
    }
    column.into()
}

#[cfg(test)]
fn history_section<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    history_section_scoped(state, source, modal_open, PanelScope::Standalone)
}

fn history_section_scoped<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    if let Some(changes) = &source.commit_changes {
        return commit_changes_section(state, source, changes, modal_open);
    }
    // The notice, the row list, and the pager. The notice and the pager are
    // slots because both come and go — the notice the moment the first page
    // lands, the pager when the walk runs out — and the pager is a named
    // button.
    let mut column = widget::column::with_capacity(3).spacing(space::XS);
    column = column.push(slot(
        source
            .history_error
            .as_deref()
            .or_else(|| history_notice(source))
            .map(|notice| {
                design::caption(notice)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into()
            }),
    ));
    let mut rows = widget::column::with_capacity(source.history.len());
    for row in &source.history {
        let chrome = &row.chrome;
        rows = rows.push(crate::interaction::keyboard_list_row(
            button::custom(
                widget::row::with_children(vec![
                    widget::container(Icon::Commit.handle().icon().size(ROW_ICON_SIZE))
                        .center_x(Length::Fixed(ROW_ICON_WIDTH))
                        .into(),
                    widget::column::with_children(vec![
                        crate::ui_controls::fade_text(&*chrome.subject)
                            .width(Length::Fill)
                            .into(),
                        chrome.byline(),
                    ])
                    .width(Length::Fill)
                    .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            )
            .padding([space::XS, space::XS])
            .class(sidebar_button_style(false))
            .on_press_maybe(gated(
                SidebarAction::OpenCommit {
                    key: key.clone(),
                    oid: row.oid.clone(),
                },
                modal_open,
            ))
            .width(Length::Fill),
        ));
    }
    column = column.push(rows);
    column = column.push(slot((!source.history_complete && !source.unborn).then(
        || {
            // The first page is not "more": labelling it that way while the list is
            // empty hides that nothing has been asked for yet.
            button::custom(design::caption(if source.history.is_empty() {
                format!("Load {HISTORY_PAGE_SIZE} commits")
            } else {
                format!("Load {HISTORY_PAGE_SIZE} more commits")
            }))
            .class(sidebar_button_style(false))
            .padding([0.0, space::XS])
            .height(PANEL_ROW_HEIGHT)
            .id(scope.id(
                &source.chrome.more_history_id,
                "panel.history.more",
                key.worktree_id,
            ))
            .on_press_maybe(gated(
                SidebarAction::LoadMoreHistory {
                    key: key.clone(),
                    page: source.next_history_page,
                },
                modal_open || !source.can_load_history(),
            ))
            .into()
        },
    )));
    column.into()
}

/// What the `History` section says instead of, or above, its commit rows.
///
/// Returns `None` only when there are rows to show. "No commits yet." is
/// reserved for an unborn `HEAD`, because a branch whose commits nobody has
/// asked for yet is a different fact: reporting it as an empty repository is
/// how this section came to contradict the commits the repository card beside
/// it was listing at the same moment.
fn history_notice(source: &SourceControlModel) -> Option<&'static str> {
    if source.history_loading && source.history.is_empty() {
        return Some("Loading commits…");
    }
    if source.unborn {
        return Some("No commits yet.");
    }
    if !source.history_loaded {
        return Some("This branch’s commits have not been loaded yet.");
    }
    if source.history.is_empty() {
        return Some("HEAD names a commit, but the page of history that loaded held none.");
    }
    None
}

/// One selectable panel row, indented by tree depth.
///
/// Rows use positional widget state. Their accessible name labels them, and
/// no command addresses an individual row through a widget [`Id`]. Keeping
/// these rows nameless also avoids retaining state for every filtered entry.
fn panel_row<'a>(
    name: impl Into<Cow<'a, str>>,
    depth: usize,
    content: impl Into<Element<'a, SidebarAction>>,
    // `None` renders an inert hierarchy label.
    action: Option<SidebarAction>,
    selected: bool,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let indent = u16::try_from(depth).unwrap_or(u16::MAX).saturating_mul(12);
    crate::interaction::keyboard_list_row(
        button::custom(
            widget::row::with_children(vec![
                cosmic::iced::widget::Space::new()
                    .width(Length::Fixed(f32::from(indent)))
                    .into(),
                content.into(),
            ])
            .align_y(Alignment::Center)
            .height(Length::Fill),
        )
        .class(sidebar_button_style(selected))
        .name(name)
        .selected(selected)
        .padding([0.0, space::XS])
        .height(Length::Fixed(PANEL_ROW_HEIGHT))
        .width(Length::Fill)
        .on_press_maybe(action.and_then(|action| gated(action, modal_open))),
    )
}

/// The confirmation the application mounts before any discard runs.
///
/// It lives here so the copy, the counted paths, and the confirmed request all
/// come from the surface that raised the intent; the application mounting it
/// decides only where to put it and which `surface_id` identifies it.
pub fn discard_confirmation_dialog(
    pending: &DiscardConfirmation,
    surface_id: Id,
) -> Element<'_, SidebarAction> {
    let tracked = pending.tracked_count();
    let untracked = pending.untracked_count();
    let mut detail = Vec::with_capacity(2);
    if tracked > 0 {
        detail.push(format!(
            "{tracked} tracked {} will be restored from the index",
            if tracked == 1 { "path" } else { "paths" }
        ));
    }
    if untracked > 0 {
        detail.push(format!(
            "{untracked} untracked {} will be deleted from the worktree",
            if untracked == 1 { "file" } else { "files" }
        ));
    }
    crate::dialog_ui::confirmation_surface(
        surface_id,
        widget::column::with_children(vec![
            design::title("Discard changes?").into(),
            design::body(detail.join(". "))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            design::caption("Discarded work is not recoverable from Git.").into(),
        ])
        .spacing(space::M),
        crate::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(discard_cancel_id())
                .on_press(SidebarAction::CancelDiscard),
            crate::ui_controls::button::destructive("Discard")
                .id(discard_confirm_id())
                .on_press(pending.confirm_action()),
        ),
        520.0,
    )
}

/// The confirmation the application mounts before a [`GitConfirmation`] runs,
/// on the same terms as [`discard_confirmation_dialog`].
pub fn git_confirmation_dialog<'a>(
    pending: &'a GitConfirmation,
    source: Option<&SourceControlModel>,
    surface_id: Id,
) -> Element<'a, SidebarAction> {
    // The worktree is named because the dialog acts on it, and the panel is
    // not the only place showing one. It is named as the panel header names
    // it: by its branch, or by its directory when detached.
    let key = pending.key();
    let worktree = source
        .filter(|source| source.key.canonical_path == key.canonical_path)
        .and_then(|source| source.branch.as_ref())
        .map(|branch| branch.as_str().to_owned())
        .unwrap_or_else(|| {
            key.canonical_path.file_name().map_or_else(
                || key.canonical_path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        });
    let (title, body, consequence, confirm): (String, String, &str, &str) = match pending {
        GitConfirmation::StageConflictMarkers { paths, .. } => {
            let named = match paths.as_slice() {
                [path] => path.display().into_owned(),
                paths => format!("{} files", paths.len()),
            };
            (
                format!("Mark {named} resolved?"),
                if paths.len() == 1 {
                    format!(
                        "{named} in {worktree} still contains conflict markers (<<<<<<< and >>>>>>>)."
                    )
                } else {
                    let list = paths
                        .iter()
                        .take(5)
                        .map(|path| path.display().into_owned())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let more = paths.len().saturating_sub(5);
                    let more = if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    };
                    format!(
                        "{list}{more} in {worktree} still contain conflict markers (<<<<<<< and >>>>>>>)."
                    )
                },
                if paths.len() == 1 {
                    "Marking it resolved stages the markers, and the next commit records them."
                } else {
                    "Marking them resolved stages the markers, and the next commit records them."
                },
                "Mark resolved",
            )
        }
        GitConfirmation::AbortOperation { kind, .. } => {
            let noun = kind.noun();
            (
                format!("Abort the {noun} in {worktree}?"),
                format!(
                    "{worktree} returns to where it was before the {noun} began. \
                     Conflicts you resolved and changes you staged for it are lost."
                ),
                "There is no undo for this.",
                "Abort",
            )
        }
    };
    crate::dialog_ui::confirmation_surface(
        surface_id,
        widget::column::with_children(vec![
            design::title(title).into(),
            design::body(body)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            design::caption(consequence)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
        ])
        .spacing(space::M),
        crate::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(git_confirmation_cancel_id())
                .on_press(SidebarAction::CancelGitConfirmation),
            crate::ui_controls::button::destructive(confirm)
                .id(git_confirmation_confirm_id())
                .on_press(pending.confirm_action()),
        ),
        520.0,
    )
}

/// The two answers of [`git_confirmation_dialog`].
pub fn git_confirmation_cancel_id() -> Id {
    stable_id("git-confirmation.cancel")
}

pub fn git_confirmation_confirm_id() -> Id {
    stable_id("git-confirmation.confirm")
}

/// The discard confirmation's two answers. Named here because the dialog is
/// mounted by the application rather than by [`view`].
pub fn discard_cancel_id() -> Id {
    stable_id("discard.cancel")
}

pub fn discard_confirm_id() -> Id {
    stable_id("discard.confirm")
}

/// One position in a row or column that may be empty.
///
/// A child that comes and goes shifts every sibling behind it, and iced
/// reconciles a child carrying a custom widget name at the index that name held
/// last frame while leaving the tree at its new index alone — so a named
/// control that moved downcasts a foreign sibling's state and panics. Mounting
/// the optional child as a permanent, sometimes-empty slot pins every index
/// behind it. An empty column has no size of its own, so an unused slot costs
/// only the enclosing container's spacing.
fn slot<'a>(
    children: impl IntoIterator<Item = Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    widget::column::with_children(children)
        .spacing(space::XS)
        .into()
}

/// `content`, at least `width` wide: narrower content sits at `align` inside
/// that width, and wider content widens it towards the row's label, which
/// gives way rather than being painted over.
fn at_least<'a>(
    content: Element<'a, SidebarAction>,
    width: f32,
    align: Alignment,
) -> Element<'a, SidebarAction> {
    widget::column::with_children(vec![
        widget::Space::new().width(Length::Fixed(width)).into(),
        content,
    ])
    .align_x(align)
    .into()
}

/// `action`, or nothing at all while a dialog is on screen.
///
/// The dialog is an overlay, so the reasons [`view`] gives apply to every
/// command this pane draws, not only to the resize handle: the pane keeps the
/// focus it held when the dialog opened, a keystroke the overlay does not
/// consume still reaches the base tree, and libcosmic's modal popover captures
/// pointer and touch but leaves the accessibility action path alone - a
/// `Click` request addressed to a button behind the dialog reaches it
/// untouched. The panel's commands stage, unstage, discard, commit and push, so
/// the one that must not fire from behind a dialog is exactly the one that
/// would be hardest to undo.
///
/// Withholding the message is the whole of standing a command down. A libcosmic
/// button with no `on_press` publishes nothing for a bare `Enter`, nothing for
/// an accessibility `Click`, reports itself disabled to assistive technologies,
/// and paints disabled - and it keeps its place in the layout and in the
/// accessibility tree, so no index and no name moves while the dialog is up.
fn gated(action: SidebarAction, modal_open: bool) -> Option<SidebarAction> {
    (!modal_open).then_some(action)
}

/// Neutral text, transparent rows, and restrained pointer/keyboard feedback.
pub fn sidebar_button_style(selected: bool) -> theme::Button {
    row_button_style::<true, false, SIDEBAR_FILL>(selected)
}

/// A row of a list whose selection a field's keys move, such as the
/// workspace switcher's or the resume picker's: the selected row is the one
/// Enter takes, tinted with the accent as [`highlighted_row_style`]'s is. It
/// takes no hover fill of its own.
pub fn navigation_row_style(selected: bool) -> theme::Button {
    row_button_style::<false, false, HIGHLIGHTED_FILL>(selected)
}

/// A row of a menu or of a picker's list: the row the keyboard is on, the
/// one Enter takes, is tinted with the accent as the command palette's
/// highlighted row is (see [`design::current_row_fill`]), and the pointer's
/// hover is the neutral fill of a hovered sidebar row.
///
/// A menu has no selection for the fill to be mistaken for: the row the
/// keyboard is on is the one Enter takes, as the row under the pointer is the
/// one a click takes, so the two are drawn alike and the row stands out by
/// its fill alone, as in a native menu, rather than by the focus ring a
/// control elsewhere takes. A picker marks its current choice with a check
/// mark instead of a fill. A high-contrast theme, which asks for edges at
/// full strength, rings the row as well. Pair the rows with
/// [`crate::ui_controls::pointer_moves_focus`] so the pointer moves the
/// keyboard's row and only one row is ever filled.
pub fn menu_row_style() -> theme::Button {
    row_button_style::<true, true, MENU_FILL>(false)
}

/// A row of a list whose highlight a field's keys move while the keyboard
/// stays in the field, as the command palette's results: the highlighted
/// row is the one Enter takes, and no focus ring marks it, so it is filled
/// as [`design::current_row_fill`], with the accent, while the pointer's row
/// takes the neutral [`HOVERED_ROW_ALPHA`] of the text color. The two differ
/// in hue, not only in shade, so the pointer's row can't be taken for the
/// highlighted one in any theme, the light one included. A row that has the
/// keyboard itself is ringed as a sidebar row is.
pub fn highlighted_row_style(highlighted: bool) -> theme::Button {
    row_button_style::<true, false, HIGHLIGHTED_FILL>(highlighted)
}

/// How strongly a selected navigation row is tinted with the text color.
pub const SELECTED_ROW_ALPHA: f32 = 0.10;
/// How much more strongly a hovered sidebar row is.
pub(crate) const HOVERED_ROW_ALPHA: f32 = 0.06;
/// How much more strongly a sidebar row held down by the pointer is.
pub(crate) const PRESSED_ROW_ALPHA: f32 = 0.10;

/// A selection filled as the sidebar's: see [`SELECTED_ROW_ALPHA`].
const SIDEBAR_FILL: u8 = 0;
/// A selection tinted with the accent as a menu's keyboard row: see
/// [`menu_row_style`].
const MENU_FILL: u8 = 1;
/// A selection tinted with the accent as a field's highlighted row: see
/// [`highlighted_row_style`].
const HIGHLIGHTED_FILL: u8 = 2;

/// Inset navigation fills use the theme radius; project labels remain plain
/// on hover. `MENU` fills the row the keyboard is on rather than ringing it:
/// see [`menu_row_style`]. `FILL` says how strongly a selection is filled:
/// [`SIDEBAR_FILL`], [`MENU_FILL`] or [`HIGHLIGHTED_FILL`].
fn row_button_style<const HOVER: bool, const MENU: bool, const FILL: u8>(
    selected: bool,
) -> theme::Button {
    fn appearance(
        theme: &cosmic::Theme,
        focused: bool,
        selected: bool,
        alpha: f32,
        disabled: bool,
        menu: bool,
        fill: u8,
    ) -> button::Style {
        let mut style = button::Style::new();
        let foreground: cosmic::iced::Color = theme.current_container().on.into();
        let mut text = foreground;
        if disabled {
            text.a *= 0.5;
        }
        // A menu's keyboard row is its current row, filled as a selection.
        let selected = selected || (menu && focused && !disabled);
        style.text_color = Some(text);
        style.icon_color = Some(if selected || focused {
            text
        } else {
            design::muted_icon_color(theme)
        });
        style.border_radius = theme.cosmic().corner_radii.radius_s.into();
        if selected || alpha > 0.0 {
            let surface = if disabled {
                foreground.scale_alpha(0.04)
            } else if selected && fill != SIDEBAR_FILL {
                // The row Enter or a click takes, in a menu or a list a
                // field steers: a selected control's fill under the accent,
                // so it differs from the pointer's neutral hover in hue as
                // well as strength. The pointer over it, or pressing it,
                // strengthens the fill.
                design::current_row_fill(theme, alpha)
            } else {
                // A sidebar row is selected in the text color, a shade
                // lighter beside its own focus ring.
                foreground.scale_alpha(if selected { SELECTED_ROW_ALPHA } else { 0.0 } + alpha)
            };
            style.background = Some(cosmic::iced::Background::Color(surface));
        }
        // Keyboard focus rings a navigation row; a fill would read as hover
        // or as a second selection. A menu's row is filled instead, and
        // ringed only where the theme asks for full-strength edges.
        let ring = focused && (!menu || theme.cosmic().is_high_contrast);
        crate::ui_controls::focus_ring(style, ring, theme)
    }
    // Noncapturing closures keep the boxed callbacks allocation-free for the
    // hundreds of file rows rebuilt on terminal wakes.
    fn class<const SELECTED: bool, const HOVER: bool, const MENU: bool, const FILL: u8>()
    -> theme::Button {
        theme::Button::Custom {
            active: Box::new(|focused, theme| {
                appearance(theme, focused, SELECTED, 0.0, false, MENU, FILL)
            }),
            disabled: Box::new(|theme| appearance(theme, false, SELECTED, 0.0, true, MENU, FILL)),
            // In a menu the pointer over the keyboard's row adds nothing:
            // the two are one row, and stacking the fills would make a row
            // the pointer moved the keyboard to stronger than one it stepped
            // to.
            hovered: Box::new(|focused, theme| {
                appearance(
                    theme,
                    focused,
                    SELECTED,
                    if HOVER && !(MENU && focused) {
                        HOVERED_ROW_ALPHA
                    } else {
                        0.0
                    },
                    false,
                    MENU,
                    FILL,
                )
            }),
            pressed: Box::new(|focused, theme| {
                appearance(
                    theme,
                    focused,
                    SELECTED,
                    if HOVER { PRESSED_ROW_ALPHA } else { 0.0 },
                    false,
                    MENU,
                    FILL,
                )
            }),
        }
    }
    if selected {
        class::<true, HOVER, MENU, FILL>()
    } else {
        class::<false, HOVER, MENU, FILL>()
    }
}

/// One source-control command, as tall as the panel's dense rows.
fn panel_icon_action<'a>(
    icon_name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    action: Option<SidebarAction>,
    id: Id,
) -> Element<'a, SidebarAction> {
    crate::ui_controls::icon_button(icon_name, label)
        .dense()
        .on_press_maybe(action)
        .id(id)
        .into()
}

/// A fixed-size icon target whose glyph sits in the middle of its whole
/// hit area, for a row's hover-revealed delete: it spans the row's height
/// and takes the row's style, so it reads as part of the row it ends rather
/// than as a toolbar control laid over it.
///
/// libcosmic's `button::icon` lays its glyph out in a row, and a row has no
/// main-axis alignment: given a fixed width wider than the glyph, the glyph
/// stays at the leading edge and the rest of the target is blank.
fn centered_icon_button<'a>(
    icon_name: Icon,
    width: f32,
    height: f32,
) -> button::Button<'a, SidebarAction> {
    button::custom(
        widget::container(widget::icon(icon_name.handle()).size(ROW_ICON_SIZE))
            .class(design::transparent())
            .center(Length::Fill),
    )
    .padding(0)
    .width(width)
    .height(height)
}

/// One icon command in shared workspace chrome.
fn icon_action<'a>(
    icon_name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    action: Option<SidebarAction>,
    id: Id,
) -> Element<'a, SidebarAction> {
    crate::ui_controls::icon_button(icon_name, label)
        .on_press_maybe(action)
        .id(id)
        .into()
}

/// A "new …" command that is a row of its own, on the grid of the rows it
/// creates.
///
/// The rule between the pane and the workspace, doubling as the pane's resize
/// handle.
///
/// A widget of its own rather than `widget::mouse_area`, because `mouse_area`
/// reports pointer motion only while the pointer is inside its own bounds: a
/// handle this narrow would lose the gesture on the first pixel of travel. A
/// widget sees every event, so the grab survives the pointer leaving it.
fn resize_handle(width: f32, modal_open: bool) -> Splitter<'static, SidebarAction> {
    Splitter::new(
        resize_handle_id(),
        RESIZE_HANDLE_NAME,
        width,
        EXPANDED_WIDTH_MIN,
        EXPANDED_WIDTH_MAX,
        SplitterEdge::Trailing,
        modal_open,
        |width| SidebarAction::Resize { width },
        || SidebarAction::ResizeFinished,
    )
    .quiet()
}

/// A badge's palette. `Warning` and `Danger` are for what needs the user;
/// see [`design::warning_color`]. Durable facts, such as uncommitted changes,
/// are `Neutral`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    Neutral,
    Success,
    Warning,
    Danger,
}

fn status_summary(
    detached: bool,
    locked: bool,
    dirty: Option<&DirtyState>,
    untracked_omitted: bool,
    ahead: Option<u64>,
    behind: Option<u64>,
) -> String {
    let mut parts = Vec::with_capacity(4);
    match dirty {
        Some(dirty) if dirty.is_dirty() => parts.push(dirty_label(dirty, untracked_omitted)),
        Some(_) if untracked_omitted => parts.push("no tracked changes".to_owned()),
        Some(_) => parts.push("clean".to_owned()),
        None => parts.push("status unavailable".to_owned()),
    }
    if detached {
        parts.push("detached".to_owned());
    }
    if let Some(ahead) = ahead.filter(|ahead| *ahead > 0) {
        parts.push(format!("{ahead} ahead"));
    }
    if let Some(behind) = behind.filter(|behind| *behind > 0) {
        parts.push(format!("{behind} behind"));
    }
    if locked {
        parts.push("locked".to_owned());
    }
    parts.join(", ")
}

/// `1 change`, `3 tracked changes`: how much a worktree has uncommitted,
/// saying when untracked files were not counted.
fn dirty_label(dirty: &DirtyState, untracked_omitted: bool) -> String {
    let count = dirty_count(dirty);
    format!(
        "{count} {}{}",
        if untracked_omitted { "tracked " } else { "" },
        if count == 1 { "change" } else { "changes" }
    )
}

fn dirty_count(dirty: &DirtyState) -> u64 {
    u64::from(dirty.staged)
        + u64::from(dirty.unstaged)
        + u64::from(dirty.untracked)
        + u64::from(dirty.conflicted)
        + u64::from(dirty.submodule)
}

fn check_tone(status: CheckStatus) -> BadgeTone {
    match status {
        CheckStatus::Passing => BadgeTone::Success,
        CheckStatus::Pending => BadgeTone::Neutral,
        CheckStatus::Failing => BadgeTone::Danger,
        CheckStatus::Unknown => BadgeTone::Neutral,
    }
}

fn check_description(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passing => "passing",
        CheckStatus::Pending => "pending",
        CheckStatus::Failing => "failing",
        CheckStatus::Unknown => "unknown",
    }
}

/// A row icon in one of the semantic tones.
///
/// The tone is resolved by the drawing theme rather than read from the
/// process-global one while the view is built, so a row that carries a tone
/// costs no theme lock per frame.
fn toned_icon<'a, Message: 'a>(icon_name: Icon, tone: BadgeTone) -> Element<'a, Message> {
    toned_icon_sized(icon_name, tone, ROW_ICON_SIZE)
}

pub(crate) fn toned_icon_sized<'a, Message: 'a>(
    icon_name: Icon,
    tone: BadgeTone,
    size: u16,
) -> Element<'a, Message> {
    widget::container(widget::icon(icon_name.handle()).size(size))
        .class(theme::Container::custom(move |theme| {
            let cosmic = theme.cosmic();
            cosmic::iced::widget::container::Style {
                icon_color: Some(match tone {
                    BadgeTone::Success => cosmic.success.base.into(),
                    BadgeTone::Warning => cosmic.warning.base.into(),
                    BadgeTone::Danger => cosmic.destructive.base.into(),
                    BadgeTone::Neutral => design::muted_icon_color(theme),
                }),
                ..Default::default()
            }
        }))
        .into()
}

/// A badge: a toned glyph that explains itself on hover.
///
/// Public and generic over the message because the context rail draws the very
/// same badges as the navigation rail, and two rails describing one worktree
/// differently is the defect this shares its way out of.
pub fn status_icon<'a, Message: Clone + 'a>(
    icon_name: Icon,
    label: impl Into<Cow<'a, str>> + 'a,
    tone: BadgeTone,
) -> Element<'a, Message> {
    crate::interaction::tooltip(
        toned_icon(icon_name, tone),
        crate::interaction::TipBody::Text(label.into()),
    )
}

pub fn check_indicator<Message: Clone + 'static>(status: CheckStatus) -> Element<'static, Message> {
    if status == CheckStatus::Pending {
        return crate::interaction::tooltip(
            crate::ui_controls::activity_spinner(
                f32::from(ROW_ICON_SIZE),
                design::muted_icon_color,
            ),
            "CI checks pending or running",
        );
    }
    status_icon(
        match status {
            CheckStatus::Passing => Icon::Check,
            CheckStatus::Failing => Icon::Error,
            _ => Icon::Info,
        },
        check_description(status),
        check_tone(status),
    )
}

#[derive(Debug)]
struct FilteredProject<'a> {
    project: &'a SidebarProject,
    worktrees: Vec<&'a SidebarWorktree>,
    channels: Vec<&'a SidebarChannel>,
    /// Pane rows: the Attention list's, or every open pane's while the
    /// project's checkouts are hidden.
    cards: Vec<&'a SidebarCard>,
    menus: ProjectMenus<'a>,
    nav: &'a NavigationListState,
    drawn_followed_card: Option<CardId>,
}

/// Cache each visible row's rank once. Newly created channels precede the
/// saved mixed order; new worktrees follow it. Neither changes the relative
/// order the user chose for existing destinations.
pub fn apply_navigation_order<T>(
    rows: &mut [T],
    order: &[crate::workspace_model::NavigationItem],
    item: impl Fn(&T) -> crate::workspace_model::NavigationItem,
) {
    apply_partial_navigation_order(rows, order, |row| Some(item(row)));
}

/// [`apply_navigation_order`] for rows some of which name no destination,
/// such as a pane whose checkout is unknown. Those keep their relative order
/// after every row that names one.
fn apply_partial_navigation_order<T>(
    rows: &mut [T],
    order: &[crate::workspace_model::NavigationItem],
    item: impl Fn(&T) -> Option<crate::workspace_model::NavigationItem>,
) {
    if order.is_empty() || rows.len() < 2 {
        return;
    }
    let ranks: std::collections::HashMap<_, _> = order
        .iter()
        .enumerate()
        .map(|(rank, item)| (item, rank))
        .collect();
    rows.sort_by_cached_key(|row| {
        let Some(item) = item(row) else {
            return (3, 0);
        };
        match ranks.get(&item) {
            Some(rank) => (1, *rank),
            None if matches!(item, crate::workspace_model::NavigationItem::Channel(_)) => (0, 0),
            None => (2, 0),
        }
    });
}

fn navigation_item(
    project: &SidebarProject,
    row: SelectionRow,
) -> Option<crate::workspace_model::NavigationItem> {
    use crate::workspace_model::NavigationItem;
    match row {
        SelectionRow::Channel(id) => Some(NavigationItem::Channel(id)),
        SelectionRow::Worktree(_, id) => project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == id)
            .map(|worktree| NavigationItem::Worktree(worktree.path.clone())),
        // A pane row stands where its checkout does.
        SelectionRow::Card(id) => {
            let worktree = project.panes.iter().find(|card| card.id == id)?.worktree?;
            project
                .worktrees
                .iter()
                .find(|row| row.id == worktree)
                .map(|row| row.path.clone())
                .or_else(|| project.folder_key().map(|key| key.canonical_path))
                .map(NavigationItem::Worktree)
        }
        SelectionRow::Project(_) => None,
    }
}

fn navigation_search_ranks(
    project: &SidebarProject,
    query: &str,
) -> std::collections::HashMap<SelectionRow, usize> {
    project
        .channels
        .iter()
        .map(|channel| {
            (
                SelectionRow::Channel(channel.id),
                search_score(&channel.folded_title, query).unwrap_or(usize::MAX),
            )
        })
        .chain(project.worktrees.iter().map(|worktree| {
            (
                SelectionRow::Worktree(project.id, worktree.id),
                worktree.search_rank(query).unwrap_or(usize::MAX),
            )
        }))
        .chain(project.panes.iter().map(|card| {
            (
                SelectionRow::Card(card.id),
                card.search_rank(project, query).unwrap_or(usize::MAX),
            )
        }))
        .collect()
}

/// The rail has room only for rows worth a glance: a search's matches, where
/// the user is, what the Attention list holds (news, and an agent a usage
/// limit still stops after its news is read), live agents, deletions, and
/// rows the Attention list keeps in place. Drawing and keyboard order both
/// ask this, so the two cannot disagree about which rows exist.
fn compact_rail_shows_channel(nav: &NavigationListState, channel: &SidebarChannel) -> bool {
    let row = SelectionRow::Channel(channel.id);
    // The Attention list holds only channels worth a glance.
    nav.filter == SidebarFilter::Attention
        || compact_rail_searching(nav)
        || channel.selected
        || channel.deletion.is_some()
        || rail_holds(
            nav,
            row,
            channel.needs_attention()
                || channel.activity.is_some()
                || nav.retained_in_attention(row),
            channel.attention.waits_on_user()
                || channel
                    .activity
                    .is_some_and(crate::agent::ActivityState::waits_on_user),
        )
}

/// Whether the rail draws `row`, which `news` says is worth a glance now.
/// While the pointer holds the rail, a row it drew stays drawn though what
/// put it there is over, and a row whose agent `asks` the user for something
/// joins at once. Other news waits for the pointer to leave: the rail keeps
/// its rows in list order, so a row joining above the one under the pointer
/// would push that one down (#4770).
fn rail_holds(nav: &NavigationListState, row: SelectionRow, news: bool, asks: bool) -> bool {
    match nav.list_hold.get() {
        Some(hold) if !compact_rail_searching(nav) => hold.rail.contains(&row) || (news && asks),
        _ => news,
    }
}

/// [`compact_rail_shows_channel`], for a worktree. A worktree with open panes
/// counts as where the user is: the rail is how they switch back to it.
fn compact_rail_shows_worktree(
    nav: &NavigationListState,
    project: ProjectId,
    worktree: &SidebarWorktree,
) -> bool {
    let activity = nav.agent_activity(project, worktree.id);
    compact_rail_searching(nav)
        || nav.drawn_selection()
            == Some(SidebarSelection::Worktree {
                project_id: project,
                worktree_id: worktree.id,
            })
        || nav.worktree_has_panes(project, worktree.id)
        || worktree.deletion.is_some()
        || rail_holds(
            nav,
            SelectionRow::Worktree(project, worktree.id),
            nav.has_agent_update(project, worktree.id) || activity.is_some(),
            activity.is_some_and(crate::agent::ActivityState::waits_on_user),
        )
}

/// The rail searches only while its popover holds the query.
fn compact_rail_searching(nav: &NavigationListState) -> bool {
    nav.controls_expanded && !nav.query.trim().is_empty()
}

/// The selectable rows actually drawn, including disclosure and filter state.
pub fn visible_selection_rows(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> Vec<SelectionRow> {
    let nav = &state.nav;
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let mut rows = Vec::new();
    for project in filtered_projects(
        &model.projects,
        model.project_menus(),
        nav,
        state.drawn_followed_card(),
        compact,
    ) {
        rows.push(SelectionRow::Project(project.project.id));
        if searching || !nav.collapsed_projects.contains(&project.project.id) {
            let first = rows.len();
            rows.extend(
                project
                    .channels
                    .iter()
                    .filter(|channel| channel.deletion != Some(RowDeletion::Deleting))
                    .filter(|channel| !compact || compact_rail_shows_channel(nav, channel))
                    .map(|channel| SelectionRow::Channel(channel.id)),
            );
            rows.extend(
                project
                    .worktrees
                    .iter()
                    .filter(|worktree| worktree.deletion != Some(RowDeletion::Deleting))
                    .filter(|worktree| nav.shows_worktree(project.project, worktree))
                    .filter(|worktree| {
                        !compact || compact_rail_shows_worktree(nav, project.project.id, worktree)
                    })
                    .map(|worktree| SelectionRow::Worktree(project.project.id, worktree.id)),
            );
            rows.extend(project.cards.iter().map(|card| SelectionRow::Card(card.id)));
            if compact {
                if searching {
                    let ranks = navigation_search_ranks(project.project, &fold(nav.query.trim()));
                    rows[first..]
                        .sort_by_cached_key(|row| ranks.get(row).copied().unwrap_or(usize::MAX));
                }
                if nav.worktree_display(project.project.id)
                    != crate::settings::SidebarWorktrees::Expanded
                {
                    let primary = primary_worktree_id(project.project);
                    rows[first..].sort_by_key(|row| member_is_grouped(primary, *row));
                }
            } else {
                ordered_members(&mut rows[first..], project.project, nav, |row| *row);
            }
        }
    }
    if !nav.in_progress_collapsed {
        rows.extend(
            in_progress_rows(&model.projects, nav, compact)
                .into_iter()
                .map(InProgressRow::row),
        );
    }
    rows
}

/// A compact query applies only while its search popover is available.
/// Closing the controls clears the query anyway; this keeps a query restored
/// from an older saved view from filtering the rail invisibly.
fn project_filter_query(nav: &NavigationListState, compact: bool) -> Box<str> {
    if compact && !nav.controls_expanded {
        fold("")
    } else {
        fold(nav.query.trim())
    }
}

fn filtered_projects<'a>(
    projects: &'a [SidebarProject],
    menus: ProjectMenus<'a>,
    nav: &'a NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
) -> Vec<FilteredProject<'a>> {
    let query = project_filter_query(nav, compact);
    let mut filtered: Vec<_> = projects
        .iter()
        .filter_map(|project| {
            let project_matches = query.is_empty() || project.matches(query.as_ref());
            // A project that stands in for its contents (see
            // `SidebarProject::stand_in`) draws none of its children, so it must
            // not be matched or counted through them either: the attention
            // filter asks which worktrees need looking at, and
            // rows from a read that has since failed cannot answer that. The
            // project itself survives every filter, because a project that
            // cannot be read is exactly something needing attention, and
            // hiding it is the complaint this row exists to answer.
            if project.stand_in().is_some() {
                return (project_matches || !project.operations.is_empty()).then_some(
                    FilteredProject {
                        project,
                        worktrees: Vec::new(),
                        channels: Vec::new(),
                        cards: Vec::new(),
                        menus,
                        nav,
                        drawn_followed_card,
                    },
                );
            }
            let mut channels =
                channels_in_display_order(project.channels.iter().filter(|channel| {
                    (project_matches
                        || search_score(&channel.folded_title, query.as_ref()).is_some())
                        && match nav.filter {
                            SidebarFilter::All => true,
                            SidebarFilter::Attention => nav.lists_channel(channel),
                        }
                }));
            // The Attention list names the panes needing the user instead of
            // their checkouts; hidden checkouts give way to every open pane.
            let lists_panes = nav.lists_panes(project);
            let mut cards = if nav.filter == SidebarFilter::Attention || lists_panes {
                cards_in_display_order(
                    project,
                    nav.worktree_sort,
                    project.panes.iter().filter(|card| {
                        (lists_panes || nav.lists_card(card))
                            && (project_matches
                                || card.search_rank(project, query.as_ref()).is_some())
                    }),
                )
            } else {
                Vec::new()
            };
            let shows_checkouts = nav.shows_checkouts(project.id);
            let mut worktrees = worktrees_in_display_order(
                project,
                nav.worktree_sort,
                project
                    .worktrees
                    .iter()
                    .filter(|_| shows_checkouts && nav.filter == SidebarFilter::All)
                    .filter(|worktree| {
                        nav.selected_worktree(project) == Some(worktree.id)
                            || project_matches
                            || worktree.matches(query.as_ref())
                    }),
            );
            if !query.is_empty() {
                channels.sort_by_key(|channel| {
                    search_score(&channel.folded_title, &query).unwrap_or(usize::MAX)
                });
                worktrees
                    .sort_by_key(|worktree| worktree.search_rank(&query).unwrap_or(usize::MAX));
                cards.sort_by_key(|card| card.search_rank(project, &query).unwrap_or(usize::MAX));
            }
            let visible = match nav.filter {
                SidebarFilter::All => {
                    project_matches
                        || !worktrees.is_empty()
                        || !channels.is_empty()
                        || !cards.is_empty()
                }
                SidebarFilter::Attention => !channels.is_empty() || !cards.is_empty(),
            };
            (visible || !project.operations.is_empty()).then_some(FilteredProject {
                project,
                worktrees,
                channels,
                cards,
                menus,
                nav,
                drawn_followed_card,
            })
        })
        .collect();
    if !query.is_empty() {
        filtered.sort_by_key(|project| {
            project
                .project
                .search_rank(&query)
                .into_iter()
                .chain(
                    project
                        .channels
                        .iter()
                        .filter_map(|channel| search_score(&channel.folded_title, &query)),
                )
                .chain(
                    project
                        .worktrees
                        .iter()
                        .filter_map(|worktree| worktree.search_rank(&query)),
                )
                .chain(
                    project
                        .cards
                        .iter()
                        .filter_map(|card| card.search_rank(project.project, &query)),
                )
                .min()
                .unwrap_or(usize::MAX)
        });
    }
    filtered
}

/// The one place a project's worktree rows are ordered for display.
///
/// The primary worktree is pinned first whatever order is asked for: it is the
/// repository itself rather than one of its branches and it is never the
/// newest, so letting the order move it would hide the row every other row is
/// read relative to.
///
/// A row with no creation time sorts after every row that has one, under both
/// time orders. Creation time is the only evidence a time order can use, and
/// the creation path stamps the instant it created a worktree, so a row
/// without one is a worktree Git listed on a filesystem that keeps no birth
/// time - an import this cannot place in time at all. Sorting those last
/// leaves them out of an answer they cannot contribute to; sorting them first
/// would lift every row of such a filesystem above the worktree the user just
/// made, which is the complaint this ordering exists to answer. Among
/// themselves they fall back to path, which is the same across frames,
/// reloads and restarts.
pub fn worktrees_in_display_order<'a>(
    project: &SidebarProject,
    sort: crate::settings::WorktreeSort,
    rows: impl IntoIterator<Item = &'a SidebarWorktree>,
) -> Vec<&'a SidebarWorktree> {
    use crate::settings::WorktreeSort;
    // The primary-worktree test compares paths, and the comparator ran it for
    // both sides of every comparison: a fact that is one per row cost
    // O(n log n) path comparisons per project per frame, on a list rebuilt by
    // every terminal wake. Resolve it once per row instead.
    let mut keyed = rows
        .into_iter()
        .map(|worktree| (project.is_primary_worktree(&worktree.path), worktree))
        .collect::<Vec<_>>();
    keyed.sort_by(|(left_primary, left), (right_primary, right)| {
        right_primary
            .cmp(left_primary)
            .then_with(|| match sort {
                WorktreeSort::Alphabetical => left.chrome.label.cmp(&right.chrome.label),
                order => match (left.created_at_unix_ms, right.created_at_unix_ms) {
                    (Some(left), Some(right)) => {
                        if order == WorktreeSort::Newest {
                            right.cmp(&left)
                        } else {
                            left.cmp(&right)
                        }
                    }
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
            })
            .then_with(|| left.path.cmp(&right.path))
    });
    keyed.into_iter().map(|(_, worktree)| worktree).collect()
}

/// The one place a project's channel rows are ordered for display.
///
/// Newest first, by the creation rank the shared registry assigned. A channel
/// is created to be used now, so it belongs where the pointer already is; and
/// the rank is the registry's, so two windows showing one project show it in
/// one order whichever of them created which channel.
///
/// A channel created here holds a provisional rank one above the highest this
/// window knows until the registry answers, so a channel created a moment ago
/// sorts where its real rank will put it. Equal assigned ranks keep their
/// source order. At the pending sentinel, the later insertion is newer until
/// an authoritative read supplies distinct ranks.
pub fn channels_in_display_order<'a>(
    rows: impl IntoIterator<Item = &'a SidebarChannel>,
) -> Vec<&'a SidebarChannel> {
    // A folded remote create can still carry the pending sentinel. Its stable
    // insertion position is the only creation order known until the read.
    let mut rows = rows.into_iter().collect::<Vec<_>>();
    rows.sort_by_key(|channel| std::cmp::Reverse(channel.ordinal));
    let pending = rows
        .iter()
        .take_while(|channel| channel.ordinal == crate::workspace_model::PENDING_ORDINAL)
        .count();
    rows[..pending].reverse();
    rows
}

/// Pane rows in the order their checkouts are drawn: the primary worktree
/// first, then the worktree order the user chose. Panes in one checkout keep
/// their workspace order, and a pane whose checkout is unknown comes last.
fn cards_in_display_order<'a>(
    project: &'a SidebarProject,
    sort: crate::settings::WorktreeSort,
    cards: impl IntoIterator<Item = &'a SidebarCard>,
) -> Vec<&'a SidebarCard> {
    let mut cards = cards.into_iter().collect::<Vec<_>>();
    if cards.len() > 1 {
        let positions: std::collections::HashMap<_, _> =
            worktrees_in_display_order(project, sort, &project.worktrees)
                .into_iter()
                .enumerate()
                .map(|(position, worktree)| (worktree.id, position))
                .collect();
        // A pane with no checkout row to follow - a Folder project's root, or a
        // conversation split across checkouts - comes after those that have.
        cards.sort_by_key(|card| {
            card.worktree
                .and_then(|id| positions.get(&id).copied())
                .unwrap_or(usize::MAX)
        });
    }
    cards
}

/// Which rows the list showed, and where, when the pointer came over it.
///
/// Agents start, finish and come to need the user all the time, and each
/// change moved rows between the Attention list's sections, or in and out of
/// the compact rail, under a resting pointer. While the pointer stays, each
/// row stays where it was and shows its new state: a row kept in the main
/// list stays there, an In progress row keeps its slot even once its agent
/// finishes or asks something, and a rail row stays drawn. Work that starts
/// meanwhile joins In progress after the held rows. Anything else waits for
/// the pointer to leave; the header's attention control still counts it.
/// The one exception is a row whose agent asks the user for something, an
/// approval, plan, question or wait: it joins at once, even above a held
/// row, since hiding a request costs more than a row moving (#4770).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ListHold {
    /// The rows the Attention list's main section listed.
    listed: BTreeSet<SelectionRow>,
    /// The In progress section's rows, in order.
    in_progress: crate::interaction::hover_hold::Held<SelectionRow>,
    /// The channel and worktree rows the compact rail drew.
    rail: BTreeSet<SelectionRow>,
    /// Whether the list closed with its "Hide read" control.
    hide_read: bool,
}

impl ListHold {
    /// What `state`, holding nothing, shows of `model` now.
    fn capture(model: &SidebarModel, state: &SidebarState, compact: bool) -> Self {
        let nav = &state.nav;
        let projects = filtered_projects(
            &model.projects,
            model.project_menus(),
            nav,
            state.drawn_followed_card(),
            compact,
        );
        let mut hold = Self {
            in_progress: crate::interaction::hover_hold::Held::new(
                state
                    .held_progress_rows(model, compact)
                    .map(InProgressRow::row),
            ),
            hide_read: lists_kept_attention_rows(&projects),
            ..Self::default()
        };
        if compact {
            hold.rail = Self::rail_rows(&model.projects, nav).collect();
        }
        for project in projects {
            hold.listed.extend(
                project
                    .channels
                    .iter()
                    .filter(|channel| nav.lists_channel(channel))
                    .map(|channel| SelectionRow::Channel(channel.id)),
            );
            hold.listed.extend(
                project
                    .cards
                    .iter()
                    .filter(|card| nav.lists_card(card))
                    .map(|card| SelectionRow::Card(card.id)),
            );
        }
        hold
    }

    /// The channel and worktree rows the compact rail draws now.
    fn rail_rows<'a>(
        projects: &'a [SidebarProject],
        nav: &'a NavigationListState,
    ) -> impl Iterator<Item = SelectionRow> + 'a {
        projects
            .iter()
            .filter(|project| project.stand_in().is_none())
            .flat_map(move |project| {
                let channels = project
                    .channels
                    .iter()
                    .filter(move |channel| compact_rail_shows_channel(nav, channel))
                    .map(|channel| SelectionRow::Channel(channel.id));
                let worktrees = project
                    .worktrees
                    .iter()
                    .filter(move |worktree| compact_rail_shows_worktree(nav, project.id, worktree))
                    .map(move |worktree| SelectionRow::Worktree(project.id, worktree.id));
                channels.chain(worktrees)
            })
    }
}

/// One row of the Attention list's "In progress" section: a channel or a
/// pane whose agents are working and that needs nothing from the user.
#[derive(Debug, Clone, Copy)]
struct InProgressRow<'a> {
    project: &'a SidebarProject,
    item: InProgressItem<'a>,
}

#[derive(Debug, Clone, Copy)]
enum InProgressItem<'a> {
    Channel(&'a SidebarChannel),
    Card(&'a SidebarCard),
}

impl InProgressRow<'_> {
    /// Where the row is, as its suffix and accessible name say: the project,
    /// and for a pane the checkout it runs in.
    fn place(self) -> String {
        let project = &self.project.name;
        match self.item {
            InProgressItem::Card(card) => match card.checkout(self.project) {
                Some(checkout) => format!("{project} › {checkout}"),
                None => project.clone(),
            },
            InProgressItem::Channel(_) => project.clone(),
        }
    }

    fn attention(self) -> AttentionSummary {
        match self.item {
            InProgressItem::Channel(channel) => channel.attention,
            InProgressItem::Card(card) => card.attention,
        }
    }

    fn row(self) -> SelectionRow {
        match self.item {
            InProgressItem::Channel(channel) => SelectionRow::Channel(channel.id),
            InProgressItem::Card(card) => SelectionRow::Card(card.id),
        }
    }
}

/// Where the list draws a row, folded or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneRowPlace {
    /// Under its project: in the Attention list's main section, or in a
    /// project whose checkouts are hidden.
    Project(ProjectId),
    /// In the Attention list's In progress section.
    InProgress,
}

/// Which section of the list holds `row`, before any project or the In
/// progress section is folded; `None` when the list does not draw it, under
/// the current filter and search.
pub fn pane_row_place(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
    row: SelectionRow,
) -> Option<PaneRowPlace> {
    filtered_projects(
        &model.projects,
        model.project_menus(),
        &state.nav,
        state.drawn_followed_card(),
        compact,
    )
    .iter()
    .find(|project| match row {
        SelectionRow::Card(card) => project.cards.iter().any(|row| row.id == card),
        SelectionRow::Channel(channel) => project.channels.iter().any(|row| row.id == channel),
        SelectionRow::Project(_) | SelectionRow::Worktree(..) => false,
    })
    .map(|project| PaneRowPlace::Project(project.project.id))
    .or_else(|| {
        in_progress_rows(&model.projects, &state.nav, compact)
            .into_iter()
            .any(|candidate| candidate.row() == row)
            .then_some(PaneRowPlace::InProgress)
    })
}

/// The Attention list's "In progress" rows, in project order and then each
/// project's own row order. A row here is never also in the main list: that
/// one holds whatever needs the user or was dealt with there.
fn in_progress_rows<'a>(
    projects: &'a [SidebarProject],
    nav: &NavigationListState,
    compact: bool,
) -> Vec<InProgressRow<'a>> {
    if nav.filter != SidebarFilter::Attention {
        return Vec::new();
    }
    let query = if compact && !nav.controls_expanded {
        fold("")
    } else {
        fold(nav.query.trim())
    };
    let mut rows = Vec::new();
    let reachable = projects
        .iter()
        .filter(|project| project.stand_in().is_none());
    for project in reachable.clone() {
        let project_matches = query.is_empty() || project.matches(query.as_ref());
        let matches =
            |title: &str| project_matches || search_score(title, query.as_ref()).is_some();
        rows.extend(
            channels_in_display_order(project.channels.iter().filter(|channel| {
                channel.deletion != Some(RowDeletion::Deleting)
                    && channel.attention.only_working()
                    && !nav.lists_channel(channel)
                    && matches(&channel.folded_title)
            }))
            .into_iter()
            .map(|channel| InProgressRow {
                project,
                item: InProgressItem::Channel(channel),
            }),
        );
        rows.extend(
            cards_in_display_order(
                project,
                nav.worktree_sort,
                project.panes.iter().filter(|card| {
                    card.attention.only_working()
                        && !nav.lists_card(card)
                        && (project_matches || card.search_rank(project, query.as_ref()).is_some())
                }),
            )
            .into_iter()
            .map(|card| InProgressRow {
                project,
                item: InProgressItem::Card(card),
            }),
        );
    }
    let Some(hold) = nav.list_hold.get().filter(|_| !nav.in_progress_collapsed) else {
        return rows;
    };
    // Held rows keep their slots whatever their agents have done since;
    // only a row that went, or is going, gives its slot up. One pass finds
    // them all, however many rows are held.
    let mut held = BTreeMap::new();
    for project in reachable {
        for channel in &project.channels {
            let row = SelectionRow::Channel(channel.id);
            if channel.deletion != Some(RowDeletion::Deleting) && hold.in_progress.contains(&row) {
                let item = InProgressItem::Channel(channel);
                held.insert(row, InProgressRow { project, item });
            }
        }
        for card in &project.panes {
            let row = SelectionRow::Card(card.id);
            if hold.in_progress.contains(&row) {
                let item = InProgressItem::Card(card);
                held.insert(row, InProgressRow { project, item });
            }
        }
    }
    let live: Vec<_> = rows.into_iter().map(|row| (row.row(), row)).collect();
    hold.in_progress
        .arrange(
            |row| held.remove(row).map(|found| (*row, found)),
            live,
            |(row, _)| row,
        )
        .into_iter()
        .map(|(_, row)| row)
        .collect()
}

/// Every top-level destination the sidebar lists -- each project's worktrees
/// and then its channels -- in the order the reader sees them.
///
/// This supplies candidates for workspace history. Unvisited destinations use
/// the same fallback ordering as the rows rather than model storage order.
/// The active filter is deliberately not applied: a transient search must not
/// silently shrink what a keyboard shortcut can reach. A row being deleted is
/// passed over: it is on its way out and cannot be opened meanwhile.
pub fn workspace_cycle(model: &SidebarModel, state: &SidebarState) -> Vec<SidebarAction> {
    workspace_rows(model, state)
        .iter()
        .map(navigation::Current::open_action)
        .collect()
}

pub fn workspace_rows<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
) -> Vec<navigation::Current<'a>> {
    use navigation::Current;
    let mut destinations = Vec::new();
    for project in &model.projects {
        if project.kind == ProjectKind::Folder {
            destinations.push(Current::Project(project));
        }
        let first = destinations.len();
        destinations.extend(
            channels_in_display_order(&project.channels)
                .into_iter()
                .filter(|channel| channel.deletion != Some(RowDeletion::Deleting))
                .map(|channel| Current::Channel(project, channel)),
        );
        destinations.extend(
            worktrees_in_display_order(project, state.nav.worktree_sort, &project.worktrees)
                .into_iter()
                .filter(|worktree| worktree.deletion != Some(RowDeletion::Deleting))
                .map(|worktree| Current::Worktree(project, worktree)),
        );
        apply_navigation_order(
            &mut destinations[first..],
            &project.navigation_order,
            |row| match row {
                Current::Channel(_, channel) => {
                    crate::workspace_model::NavigationItem::Channel(channel.id)
                }
                Current::Worktree(_, worktree) => {
                    crate::workspace_model::NavigationItem::Worktree(worktree.path.clone())
                }
                _ => unreachable!(),
            },
        );
    }
    destinations
}

/// A search query in the form row matchers compare it in.
pub(crate) fn fold_query(query: &str) -> Box<str> {
    fold(query.trim())
}

/// Case-folds a filter key. Entities store the result so the free-text filter
/// never folds a candidate while rendering.
fn fold(value: &str) -> Box<str> {
    value.case_fold().collect::<String>().into_boxed_str()
}

/// Match names first; ordered abbreviations allow narrow searches without
/// allocating another folded candidate on each frame.
fn search_score(candidate: &str, query: &str) -> Option<usize> {
    crate::search_match::score(candidate, query)
}

/// Ranges in the displayed spelling, including full Unicode case-fold
/// expansions. For example, `ss` highlights the single character `ß`.
fn search_highlight_ranges(label: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let query: Vec<_> = query.trim().case_fold().collect();
    if query.is_empty() {
        return Vec::new();
    }
    let folded: Vec<_> = label
        .char_indices()
        .flat_map(|(start, ch)| {
            let range = start..start + ch.len_utf8();
            ch.to_string()
                .case_fold()
                .map(move |folded| (folded, range.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let contiguous = folded
        .windows(query.len())
        .position(|window| window.iter().map(|(ch, _)| ch).eq(query.iter()));
    let mut ranges = Vec::new();
    if let Some(start) = contiguous {
        ranges.extend(
            folded[start..start + query.len()]
                .iter()
                .map(|(_, range)| range.clone()),
        );
    }
    // Subsequence matching is useful for discovery, but scattered emphasis is
    // noise: only a contiguous match earns visual highlighting.
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && previous.end >= range.start
        {
            previous.end = previous.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

/// A row's label, fading where its row runs out of room, with the search's
/// match in it set in bold and the accent colour. It shrinks to its text, so
/// whatever follows it in the row takes the room that is left.
fn search_text(
    label: &str,
    query: &str,
    size: f32,
    class: theme::Text,
    heading: bool,
) -> crate::ui_controls::FadeText<'static> {
    crate::ui_controls::fade_text(label.to_owned())
        .size(size)
        .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
            ROW_TEXT_LINE.into(),
        ))
        .font(search_label_font(heading))
        .class(class)
        .highlight(
            &search_highlight_ranges(label, query),
            theme::Text::Custom(design::accent_text),
        )
}

/// [`search_text`] filling its row.
fn search_label(
    label: &str,
    query: &str,
    size: f32,
    class: theme::Text,
    heading: bool,
) -> Element<'static, SidebarAction> {
    search_text(label, query, size, class, heading)
        .width(Length::Fill)
        .into()
}

/// A search label's font; its matches are set in its bold.
fn search_label_font(heading: bool) -> cosmic::iced::Font {
    cosmic::font::Font {
        weight: if heading {
            cosmic::iced::font::Weight::Medium
        } else {
            cosmic::iced::font::Weight::Normal
        },
        ..cosmic::font::default()
    }
}

pub(crate) fn is_check_failure(value: &str) -> bool {
    matches!(
        value,
        "fail"
            | "failure"
            | "failed"
            | "error"
            | "cancel"
            | "cancelled"
            | "canceled"
            | "timed_out"
            | "action_required"
    )
}

pub(crate) fn is_check_pending(value: &str) -> bool {
    matches!(
        value,
        "pending" | "queued" | "in_progress" | "waiting" | "expected"
    )
}

pub(crate) fn is_check_success(value: &str) -> bool {
    matches!(
        value,
        "pass" | "success" | "successful" | "skipping" | "skipped" | "neutral"
    )
}

fn toggle_membership<T: Ord + Copy>(set: &mut BTreeSet<T>, value: T) {
    if !set.remove(&value) {
        set.insert(value);
    }
}

fn stable_id(value: impl Into<String>) -> Id {
    Id::new(format!("sidebar.{}", value.into()))
}

/// The worktree's or folder's directory name, or its whole path when it has
/// none.
fn folder_name(key: &ActiveWorktreeKey) -> String {
    key.canonical_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| key.canonical_path.display().to_string())
}

fn entity_id(kind: &str, id: impl std::fmt::Display) -> Id {
    stable_id(format!("{kind}.{id}"))
}

/// Event decorators keep native buttons, focus operations, menus and accessible
/// names intact instead of replacing rows with mouse-only hit targets.
mod row_interaction {
    use super::{
        HEADER_ACTION_WIDTH, PROJECT_HEADER_HEIGHT, ProjectId, SidebarAction, SidebarFilter,
    };
    use crate::interaction::PinnedHeaders;
    use cosmic::iced::advanced::Renderer as _;
    #[cfg(target_os = "linux")]
    use cosmic::iced::event::{PlatformSpecific, wayland};
    use cosmic::iced::{
        Event, Length, Point, Rectangle, Size, Vector,
        advanced::{
            Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
            widget::{Id, Operation, Tree, operation, tree},
        },
        keyboard, mouse, window,
    };
    use cosmic::{Element, Renderer, Theme};
    use std::{cell::Cell, rc::Rc};

    /// Broadcasts that leave focus alone: redraw, the runtime's resize
    /// request, pointer motion and wheel scrolling.
    ///
    /// A row scrolled out of the list's view can let these pass it by. It
    /// can't be under the pointer, and either isn't drawn or, as a member
    /// passing under its group's pinned header, is drawn hidden by it.
    /// Whatever its widgets would note from these, such as their hover
    /// status, they note from the redraw that precedes their next visible
    /// draw. Keys, modifier changes, presses and releases still reach every
    /// row, since a focused or pressed row may be scrolled away.
    fn routine(event: &Event) -> bool {
        match event {
            Event::Window(window::Event::RedrawRequested(_))
            | Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::WheelScrolled { .. }) => {
                true
            }
            #[cfg(target_os = "linux")]
            Event::PlatformSpecific(PlatformSpecific::Wayland(
                wayland::Event::RequestResize | wayland::Event::Frame(..),
            )) => true,
            _ => false,
        }
    }

    #[cfg(test)]
    thread_local! {
        /// How many times a row walked its controls to find its focus.
        pub(super) static FOCUS_WALKS: Cell<usize> = const { Cell::new(0) };
    }

    /// A key's press or release that doesn't move focus, which only a row
    /// with focus, the pointer, a menu or a drag can act on. Keys that move
    /// focus still reach every row: the tooltip of the control they move it
    /// to watches for them while it has none, to open for a key's focus.
    fn is_inert_key(event: &Event) -> bool {
        matches!(
            event,
            Event::Keyboard(
                keyboard::Event::KeyPressed { key, .. } | keyboard::Event::KeyReleased { key, .. }
            ) if !crate::interaction::moves_focus(key)
        )
    }

    /// One coordinate shared by the list and its groups, refreshed on each widget
    /// callback, including operations/accessibility before the next draw.
    #[derive(Clone, Default)]
    pub(super) struct StickyViewport(Rc<Cell<f32>>, Rc<Cell<Option<f32>>>);

    impl StickyViewport {
        fn content_top(&self, layout: Layout<'_>) -> f32 {
            self.1.get().unwrap_or(layout.bounds().y) + layout.virtual_offset().y
        }
    }

    #[cfg(test)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum HeaderPass {
        Draw,
        /// The layer a pinned header draws in.
        Clip,
        Drag,
    }

    #[cfg(test)]
    std::thread_local! {
        static HEADER_GEOMETRY: std::cell::RefCell<Option<(HeaderPass, Vec<Rectangle>)>> = const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    pub(super) fn capture_headers(pass: HeaderPass, collect: impl FnOnce()) -> Vec<Rectangle> {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                HEADER_GEOMETRY.with(|headers| {
                    headers.replace(None);
                });
            }
        }
        HEADER_GEOMETRY.with(|headers| {
            assert!(headers.replace(Some((pass, Vec::new()))).is_none());
        });
        let _reset = Reset;
        collect();
        HEADER_GEOMETRY.with(|headers| headers.take().unwrap().1)
    }

    #[cfg(test)]
    fn record_header(pass: HeaderPass, layout: Layout<'_>) {
        record_rectangle(pass, layout.bounds(), layout);
    }

    /// Records `rectangle`, in `layout`'s space, as the header's report is.
    #[cfg(test)]
    fn record_rectangle(pass: HeaderPass, rectangle: Rectangle, layout: Layout<'_>) {
        HEADER_GEOMETRY.with(|headers| {
            if let Some((current, headers)) = headers.borrow_mut().as_mut()
                && *current == pass
            {
                headers.push(rectangle - layout.virtual_offset());
            }
        });
    }

    /// Widget-operation context is scoped to members of this actual group.
    /// Header targets themselves do not inherit their own sticky obstruction.
    pub(super) enum RevealInset {
        Enter(f32),
        Exit,
    }

    fn sticky_header_bounds(group: Rectangle, height: f32, top: f32) -> Rectangle {
        Rectangle {
            y: top
                .max(group.y)
                .min(group.y + (group.height - height).max(0.0)),
            height,
            ..group
        }
    }

    enum Kind {
        WorktreeDisclosure {
            project: ProjectId,
            enabled: bool,
        },
        Selectable {
            row: super::SelectionRow,
            /// This row is in the explicit multi-selection.
            selected: bool,
            /// Some row is, so Escape has a selection to clear.
            any_selected: bool,
            enabled: bool,
            /// A middle-click opens the row in a new slot of the workspace,
            /// which shows.
            new_slot: bool,
        },
        FilteredScroll {
            filter: SidebarFilter,
            viewport: StickyViewport,
        },
        Search {
            enabled: bool,
        },
        Reorder {
            /// One per row, in order. A row with none, an unavailable
            /// project, is neither dragged nor dropped before.
            ids: Vec<Option<super::SelectionRow>>,
            disabled: Vec<super::SelectionRow>,
            project: Option<ProjectId>,
            enabled: bool,
            viewport: StickyViewport,
        },
        Group {
            viewport: StickyViewport,
        },
        /// `reserve` is the width the overlay controls cover at the row's
        /// trailing edge. It is subtracted from the base row only while those
        /// controls are on screen, which is the whole point of drawing them
        /// over the row instead of beside it.
        Actions {
            reserve: f32,
        },
    }

    /// How near a drag must come to the list's top or bottom to scroll it.
    const DRAG_EDGE: f32 = 32.0;

    /// Which of the list's edges a drag may scroll toward: those whose zone
    /// it has been outside of since it began.
    #[derive(Clone, Copy, Default)]
    struct EdgesArmed {
        top: bool,
        bottom: bool,
    }

    impl EdgesArmed {
        fn saw(self, point: Point, viewport: &Rectangle) -> Self {
            Self {
                top: self.top || point.y >= viewport.y + DRAG_EDGE,
                bottom: self.bottom || point.y <= viewport.y + viewport.height - DRAG_EDGE,
            }
        }
    }

    #[derive(Default)]
    struct State {
        modifiers: keyboard::Modifiers,
        /// Where the row's own target sits, relative to the row, so that it
        /// follows the row when a pinned header or the list moves it.
        selection_area: Option<Rectangle>,
        origin: Option<(super::SelectionRow, Point)>,
        dragging: bool,
        edges_armed: EdgesArmed,
        drop: Option<(Option<super::SelectionRow>, f32)>,
        hovered: bool,
        focused: bool,
        /// Whether any control in the row has focus, such as its delete
        /// button, not only the row's own target.
        focus_within: bool,
        /// Whether `focused`, `focus_within` and `selection_area` are
        /// current: they are found again after each event that may move
        /// focus and each operation, and lapse when the row is rebuilt or
        /// laid out again.
        focus_known: bool,
        /// Whether the last layout narrowed the base row for its actions.
        revealed: bool,
        /// Whether something in the row, such as a menu, was open the last
        /// time the window collected overlays.
        overlaid: Cell<bool>,
        header_node: Option<layout::Node>,
        scroll: Option<Box<FilterScrollState>>,
    }

    impl State {
        /// Where the row's own target is drawn in `layout`.
        fn selection_bounds(&self, layout: Layout<'_>) -> Option<Rectangle> {
            self.selection_area
                .map(|area| area + (layout.position() - Point::ORIGIN))
        }
    }

    struct FilterScrollState {
        active: SidebarFilter,
        saved: [Option<tree::State>; 2],
    }

    impl FilterScrollState {
        fn index(filter: SidebarFilter) -> usize {
            match filter {
                SidebarFilter::All => 0,
                SidebarFilter::Attention => 1,
            }
        }
    }

    pub(super) struct RowInteraction<'a> {
        children: Vec<Element<'a, SidebarAction>>,
        kind: Kind,
    }

    #[derive(Default)]
    struct FocusWithin(bool, Option<Id>, Option<Rectangle>, bool);

    impl Operation for FocusWithin {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.3 |= state.is_focused();
            if self.1.as_ref().is_none_or(|target| Some(target) == id) {
                self.0 |= state.is_focused();
                self.2 = Some(bounds);
            }
        }
    }

    impl<'a> RowInteraction<'a> {
        pub(super) fn selectable(
            content: Element<'a, SidebarAction>,
            row: super::SelectionRow,
            nav: &super::NavigationListState,
            enabled: bool,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::Selectable {
                    row,
                    selected: nav.rows.contains(row),
                    any_selected: !nav.rows.is_empty(),
                    enabled,
                    new_slot: nav.opens_in_new_slot(row),
                },
            })
        }
        pub(super) fn worktree_disclosure(
            content: Element<'a, SidebarAction>,
            project: ProjectId,
            enabled: bool,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::WorktreeDisclosure { project, enabled },
            })
        }

        pub(super) fn filtered_scroll(
            content: Element<'a, SidebarAction>,
            filter: SidebarFilter,
            viewport: StickyViewport,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::FilteredScroll { filter, viewport },
            })
        }

        pub(super) fn search(
            content: Element<'a, SidebarAction>,
            enabled: bool,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::Search { enabled },
            })
        }

        pub(super) fn projects(
            content: Element<'a, SidebarAction>,
            ids: Vec<Option<ProjectId>>,
            enabled: bool,
            viewport: StickyViewport,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::Reorder {
                    ids: ids
                        .into_iter()
                        .map(|id| id.map(super::SelectionRow::Project))
                        .collect(),
                    disabled: Vec::new(),
                    project: None,
                    enabled,
                    viewport,
                },
            })
        }

        pub(super) fn members(
            content: Element<'a, SidebarAction>,
            project: ProjectId,
            ids: Vec<super::SelectionRow>,
            disabled: Vec<super::SelectionRow>,
            enabled: bool,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![content],
                kind: Kind::Reorder {
                    ids: ids.into_iter().map(Some).collect(),
                    disabled,
                    project: Some(project),
                    enabled,
                    viewport: StickyViewport::default(),
                },
            })
        }

        pub(super) fn group(
            header: Element<'a, SidebarAction>,
            members: Element<'a, SidebarAction>,
            viewport: StickyViewport,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![header, members],
                kind: Kind::Group { viewport },
            })
        }

        /// `reserve` is how much of the row's trailing edge `actions` covers
        /// once it is visible; pass `0.0` when the strip paints its own
        /// background and the base row may run underneath it.
        pub(super) fn actions(
            base: Element<'a, SidebarAction>,
            actions: Element<'a, SidebarAction>,
            reserve: f32,
        ) -> Element<'a, SidebarAction> {
            Element::new(Self {
                children: vec![base, actions],
                kind: Kind::Actions { reserve },
            })
        }

        fn capture_viewport_origin(&self, layout: Layout<'_>) {
            if let Kind::FilteredScroll { viewport, .. } = &self.kind {
                // The scrollable is this wrapper's direct child. Its viewport
                // origin is distinct from the padded project content origin.
                viewport.1.set(Some(layout.child(0).bounds().y));
            }
        }

        /// Whether `focus` finds this row's focus, rather than leaving it to
        /// the members of a container.
        fn tracks_focus(&self) -> bool {
            matches!(
                self.kind,
                Kind::Selectable { .. }
                    | Kind::WorktreeDisclosure { .. }
                    | Kind::Actions { .. }
                    | Kind::Search { .. }
            )
        }

        fn focus(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
            let mut focus = FocusWithin::default();
            #[cfg(test)]
            if self.tracks_focus() {
                FOCUS_WALKS.with(|walks| walks.set(walks.get() + 1));
            }
            match self.kind {
                Kind::Selectable { row, .. } => focus.1 = Some(super::selection_row_focus_id(row)),
                Kind::WorktreeDisclosure { project, .. } => {
                    focus.1 = Some(super::worktree_group_focus_id(project))
                }
                Kind::Actions { .. } => {}
                Kind::Search { .. } => focus.1 = Some(super::search_focus_id()),
                _ => return,
            }
            for ((child, tree), layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child
                    .as_widget_mut()
                    .operate(tree, layout, renderer, &mut focus);
            }
            let state = tree.state.downcast_mut::<State>();
            state.focused = focus.0;
            state.selection_area = focus
                .2
                .map(|bounds| bounds - (layout.position() - Point::ORIGIN));
            state.focus_within = focus.3;
            state.focus_known = true;
        }

        fn header_at(&self, layout: Layout<'_>, point: Point) -> Option<super::SelectionRow> {
            let Kind::Reorder {
                ids,
                enabled: true,
                viewport,
                project,
                disabled,
            } = &self.kind
            else {
                return None;
            };
            ids.iter()
                .zip(layout.children().next()?.children())
                .filter_map(|(id, row)| Some((id.as_ref()?, row)))
                .find_map(|(id, row)| {
                    let bounds = if project.is_some() {
                        row.bounds()
                    } else {
                        sticky_header_bounds(row.bounds(), PROJECT_HEADER_HEIGHT, viewport.0.get())
                    };
                    // Leave expansion and new-worktree buttons as ordinary controls.
                    let header = Rectangle {
                        x: bounds.x,
                        y: bounds.y,
                        width: (bounds.width - HEADER_ACTION_WIDTH).max(0.0),
                        height: bounds.height,
                    };
                    (header.contains(point) && !disabled.contains(id)).then_some(*id)
                })
        }

        fn drop_at(&self, layout: Layout<'_>, point: Point) -> (Option<super::SelectionRow>, f32) {
            let Kind::Reorder {
                ids,
                viewport,
                project,
                ..
            } = &self.kind
            else {
                unreachable!();
            };
            for (id, row) in ids
                .iter()
                .zip(layout.children().next().unwrap().children())
                .filter_map(|(id, row)| Some((id.as_ref()?, row)))
            {
                let header = if project.is_some() {
                    row.bounds()
                } else {
                    sticky_header_bounds(row.bounds(), PROJECT_HEADER_HEIGHT, viewport.0.get())
                };
                if point.y < header.y + header.height / 2.0 {
                    return (Some(*id), header.y);
                }
            }
            (None, layout.bounds().y + layout.bounds().height)
        }
    }

    /// Retain the header's layout node rather than cloning a layout subtree on
    /// every frame. All widget entrypoints receive this same translated layout;
    /// the actual header widget, tree, focus and menu state exist only once.
    fn child_layouts<'a>(
        kind: &Kind,
        state: &'a State,
        layout: Layout<'a>,
    ) -> impl DoubleEndedIterator<Item = Layout<'a>> + ExactSizeIterator + use<'a> {
        let top = match kind {
            Kind::Group { viewport } => Some(viewport.0.get()),
            _ => None,
        };
        layout.children().enumerate().map(move |(index, child)| {
            let child = if index == 0
                && let Some(top) = top
            {
                let node = state.header_node.as_ref().expect("group has been laid out");
                let header = sticky_header_bounds(layout.bounds(), node.size().height, top);
                Layout::with_offset(Vector::new(header.x, header.y), node)
            } else {
                child
            };
            child.with_virtual_offset(layout.virtual_offset())
        })
    }

    impl Widget<SidebarAction, Theme, Renderer> for RowInteraction<'_> {
        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<State>()
        }

        fn state(&self) -> tree::State {
            tree::State::new(State {
                scroll: match self.kind {
                    Kind::FilteredScroll { filter: active, .. } => {
                        Some(Box::new(FilterScrollState {
                            active,
                            saved: [None, None],
                        }))
                    }
                    _ => None,
                },
                ..State::default()
            })
        }

        fn children(&self) -> Vec<Tree> {
            self.children.iter().map(Tree::new).collect()
        }

        fn diff(&mut self, tree: &mut Tree) {
            if let Kind::FilteredScroll { filter, .. } = self.kind {
                let state = tree.state.downcast_mut::<State>();
                let scroll = state.scroll.as_mut().expect("filtered scroll state");
                if scroll.active != filter {
                    // Swap the native scroll state before reconciling shorter
                    // content. No queued viewport event can overwrite another
                    // filter's offset, and only one row subtree stays mounted.
                    let next = scroll.saved[FilterScrollState::index(filter)]
                        .take()
                        .unwrap_or_else(|| self.children[0].as_widget().state());
                    scroll.saved[FilterScrollState::index(scroll.active)] =
                        Some(std::mem::replace(&mut tree.children[0].state, next));
                    scroll.active = filter;
                }
            }
            tree.diff_children(&mut self.children);
            tree.state.downcast_mut::<State>().focus_known = false;
            if let Kind::Reorder {
                ids,
                disabled,
                enabled,
                ..
            } = &self.kind
            {
                let state = tree.state.downcast_mut::<State>();
                if !enabled
                    || state
                        .origin
                        .is_some_and(|(id, _)| !ids.contains(&Some(id)) || disabled.contains(&id))
                {
                    *state = State::default();
                }
            }
        }

        fn size(&self) -> Size<Length> {
            if matches!(self.kind, Kind::Group { .. }) {
                Size::new(Length::Fill, Length::Shrink)
            } else {
                self.children[0].as_widget().size()
            }
        }

        fn layout(
            &mut self,
            tree: &mut Tree,
            renderer: &Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            // Where the row's target sits may change with the layout.
            tree.state.downcast_mut::<State>().focus_known = false;
            // Overlay controls are on screen only while the row is hovered or
            // focused, so only then does the base row lose the width they
            // cover. Every other frame the title is measured against the whole
            // row, which is what keeps a reservation out of the resting state.
            let reserve = match self.kind {
                Kind::Actions { reserve } if reserve > 0.0 => {
                    let state = tree.state.downcast_mut::<State>();
                    state.revealed = state.hovered || state.focused;
                    if state.revealed { reserve } else { 0.0 }
                }
                _ => 0.0,
            };
            let base = self.children[0].as_widget_mut().layout(
                &mut tree.children[0],
                renderer,
                &limits.shrink(Size::new(reserve, 0.0)),
            );
            // The row itself never changes width: only what the title may use
            // does, so the strip lands on the same trailing edge either way.
            let size = Size::new(base.size().width + reserve, base.size().height);
            if matches!(self.kind, Kind::Group { .. }) {
                let members = self.children[1]
                    .as_widget_mut()
                    .layout(
                        &mut tree.children[1],
                        renderer,
                        &layout::Limits::new(
                            Size::ZERO,
                            Size::new(size.width, limits.max().height),
                        ),
                    )
                    .move_to(Point::new(0.0, size.height));
                let group_size = Size::new(
                    size.width.max(members.size().width),
                    size.height + members.size().height,
                );
                tree.state.downcast_mut::<State>().header_node = Some(base);
                return layout::Node::with_children(
                    group_size,
                    vec![layout::Node::new(size), members],
                );
            }
            let mut nodes = vec![base];
            if self.children.len() == 2 {
                nodes.push(self.children[1].as_widget_mut().layout(
                    &mut tree.children[1],
                    renderer,
                    &layout::Limits::new(Size::ZERO, size),
                ));
            }
            layout::Node::with_children(size, nodes)
        }

        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn Operation,
        ) {
            self.capture_viewport_origin(layout);
            if let Kind::Reorder {
                viewport, project, ..
            } = &self.kind
            {
                viewport.0.set(viewport.content_top(layout));
                // The list's top fade keeps clear of its groups' headers.
                if project.is_none() {
                    operation.custom(None, layout.bounds(), &mut PinnedHeaders::List);
                }
            }
            if matches!(self.kind, Kind::Group { .. }) {
                operation.custom(None, layout.bounds(), &mut PinnedHeaders::Group);
            }
            if matches!(self.kind, Kind::Group { .. })
                && let Some(header) =
                    child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout).next()
            {
                crate::reorder::block_channel_drop(
                    operation,
                    header.bounds() - header.virtual_offset(),
                );
            }
            operation.container(None, layout.bounds());
            operation.traverse(&mut |operation| {
                let header_height = matches!(self.kind, Kind::Group { .. }).then(|| {
                    tree.state
                        .downcast_ref::<State>()
                        .header_node
                        .as_ref()
                        .expect("group has been laid out")
                        .size()
                        .height
                });
                for (index, ((child, tree), layout)) in self
                    .children
                    .iter_mut()
                    .zip(&mut tree.children)
                    .zip(child_layouts(
                        &self.kind,
                        tree.state.downcast_ref::<State>(),
                        layout,
                    ))
                    .enumerate()
                {
                    let inset = header_height.filter(|_| index == 1);
                    if let Some(height) = inset {
                        operation.custom(None, layout.bounds(), &mut RevealInset::Enter(height));
                    }
                    child
                        .as_widget_mut()
                        .operate(tree, layout, renderer, operation);
                    if inset.is_some() {
                        operation.custom(None, layout.bounds(), &mut RevealInset::Exit);
                    }
                }
            });
            self.focus(tree, layout, renderer);
        }

        fn update(
            &mut self,
            tree: &mut Tree,
            event: &Event,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &Renderer,
            clipboard: &mut dyn Clipboard,
            shell: &mut Shell<'_, SidebarAction>,
            viewport: &Rectangle,
        ) {
            // Without this, every frame and every message walks each of a
            // long list's rows, however few are in view. A
            // row that last saw the pointer, or that a drag started in, still
            // hears the event that tells it the pointer has gone. A row with
            // focus anywhere in it keeps every frame: its focused control may
            // need redraws, such as an input placing its input method, and a
            // focus moved here by an operation reveals the row's actions on
            // the next one. Containers such as a group don't track focus, which
            // would walk their members on each event; a focused member of a
            // group out of view hears the redraw that brings it back into view
            // before it is drawn.
            // So does a row whose tooltip or menu is still on screen: a
            // tooltip fades out over the frames after the pointer leaves, and
            // would stay frozen there without them.
            let routine = routine(event);
            let state = tree.state.downcast_ref::<State>();
            let idle = !state.hovered
                && !state.focus_within
                && !state.overlaid.get()
                && state.origin.is_none();
            if idle && routine && !layout.bounds().intersects(viewport) {
                return;
            }
            // A key goes to every widget in the window, typing into a
            // composer included, and before this each of a long list's rows
            // walked its controls for focus twice and handed every key to
            // them. A row that tracks its focus and holds none of it, with
            // no pointer, menu or drag on it, has nothing a typed key could
            // reach, in view or not. Focus only arrives through an operation or an
            // event the row handles, and both find it again, so the last
            // focus found holds even after a rebuild lapsed `focus_known`.
            // Containers don't track focus and pass keys on to their
            // members, which decide for themselves. Modifier changes still
            // reach every row, which keep them for the clicks they modify.
            if idle && self.tracks_focus() && is_inert_key(event) {
                return;
            }
            // Finding focus walks the row's controls, so a frame that moves
            // no focus relies on what the last event or operation found.
            if !routine || !state.focus_known {
                self.focus(tree, layout, renderer);
            }
            if let Kind::Reorder {
                viewport: sticky, ..
            } = &self.kind
            {
                sticky.0.set(viewport.y);
            }
            let reserves = matches!(self.kind, Kind::Actions { reserve } if reserve > 0.0);
            let state = tree.state.downcast_mut::<State>();
            // A focus operation moves focus without a shell to ask for the
            // relayout that reveals the actions, so lay out what the last
            // layout did not show on the next event.
            if reserves && (state.hovered || state.focused) != state.revealed {
                shell.invalidate_layout();
            }
            match event {
                Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                    state.modifiers = *modifiers
                }
                Event::Window(window::Event::Unfocused) => {
                    state.modifiers = keyboard::Modifiers::empty()
                }
                _ => {}
            }
            let hovered = cursor.is_over(layout.bounds()) && cursor.is_over(*viewport);
            // Handle the search's own Escape before the input captures it
            // merely to blur. Other focused controls and modal dialogs retain
            // their own dismissal because this requires enabled search focus.
            if matches!(self.kind, Kind::Search { enabled: true })
                && state.focused
                && let Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key),
                    modifiers,
                    ..
                }) = event
                && modifiers.is_empty()
            {
                let action = match key {
                    keyboard::key::Named::ArrowDown => Some(SidebarAction::FocusFirstSearchResult),
                    keyboard::key::Named::Escape => Some(SidebarAction::ToggleControls),
                    _ => None,
                };
                if let Some(action) = action {
                    shell.publish(action);
                    shell.capture_event();
                    return;
                }
            }
            if let Kind::WorktreeDisclosure {
                project,
                enabled: true,
            } = self.kind
                && state.focused
                && let Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character(space),
                    modifiers,
                    ..
                }) = event
                && space.as_str() == " "
                && modifiers.is_empty()
            {
                shell.publish(SidebarAction::ToggleWorktrees(project));
                shell.capture_event();
                return;
            }
            if let Kind::Selectable {
                row,
                selected,
                any_selected,
                enabled: true,
                new_slot,
            } = self.kind
            {
                let additive = state.modifiers.control() || state.modifiers.logo();
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle))
                        if new_slot && hovered =>
                    {
                        shell.publish(SidebarAction::OpenInNewSlot(row));
                        shell.capture_event();
                        return;
                    }
                    // Its keyboard equivalent, as Ctrl+Enter opens to the
                    // side in an editor's file list.
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Enter),
                        modifiers,
                        ..
                    }) if new_slot
                        && state.focused
                        && *modifiers == keyboard::Modifiers::COMMAND =>
                    {
                        shell.publish(SidebarAction::OpenInNewSlot(row));
                        shell.capture_event();
                        return;
                    }
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                        if hovered
                            && state
                                .selection_bounds(layout)
                                .is_some_and(|bounds| cursor.is_over(bounds)) =>
                    {
                        // The button owns a plain click until release. Only a
                        // modified click starts a selection on press.
                        let intent = if row.selectable() && state.modifiers.shift() {
                            Some(super::SelectionIntent::Range { extend: additive })
                        } else if row.selectable() && additive {
                            Some(super::SelectionIntent::Toggle)
                        } else {
                            None
                        };
                        if let Some(intent) = intent {
                            shell.publish(SidebarAction::SelectRows { row, intent });
                            shell.capture_event();
                            return;
                        }
                    }
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(key),
                        modifiers,
                        ..
                    }) if state.focused && modifiers.is_empty() => match key {
                        keyboard::key::Named::ArrowUp
                        | keyboard::key::Named::ArrowDown
                        | keyboard::key::Named::ArrowLeft
                        | keyboard::key::Named::ArrowRight
                        | keyboard::key::Named::Home
                        | keyboard::key::Named::End => {
                            shell.publish(SidebarAction::NavigateRow { row, key: *key });
                            shell.capture_event();
                            return;
                        }
                        // A pane row names a pane rather than owning it;
                        // closing panes belongs to the workspace, not here.
                        keyboard::key::Named::Delete | keyboard::key::Named::Backspace
                            if row.selectable() =>
                        {
                            // The focused row is the target unless it belongs
                            // to the explicit selection, as in VS Code: focus
                            // moved off a selection, or a Ctrl-click that
                            // deselected this row, must not aim at other rows.
                            shell.publish(if selected {
                                SidebarAction::DeleteSelectedRows
                            } else {
                                SidebarAction::DeleteRow(row)
                            });
                            shell.capture_event();
                            return;
                        }
                        // Escape belongs to whatever else wants it unless there
                        // is a selection for it to end.
                        keyboard::key::Named::Escape if any_selected => {
                            shell.publish(SidebarAction::ClearRowSelection);
                            shell.capture_event();
                            return;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            if hovered != state.hovered {
                state.hovered = hovered;
                shell.request_redraw();
                // The base row is measured against a narrower space while the
                // controls show, so revealing them is a relayout, not a repaint.
                if reserves {
                    shell.invalidate_layout();
                }
            }
            if matches!(self.kind, Kind::Reorder { enabled: true, .. }) {
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                        if hovered && state.modifiers.is_empty() =>
                    {
                        if let Some(point) = cursor.position() {
                            state.origin = self.header_at(layout, point).map(|id| (id, point));
                        }
                    }
                    Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                        if let (Some((_, origin)), Some(position)) =
                            (state.origin, cursor.position())
                        {
                            if !state.dragging && origin.distance(position) >= 6.0 {
                                state.dragging = true;
                                state.edges_armed = EdgesArmed::default().saw(origin, viewport);
                                // Cancel the native button press before swallowing the drag.
                                // An unavailable cursor cannot activate the pressed button.
                                self.children[0].as_widget_mut().update(
                                    &mut tree.children[0],
                                    &Event::Mouse(mouse::Event::ButtonReleased(
                                        mouse::Button::Left,
                                    )),
                                    layout
                                        .children()
                                        .next()
                                        .unwrap()
                                        .with_virtual_offset(layout.virtual_offset()),
                                    mouse::Cursor::Unavailable,
                                    renderer,
                                    clipboard,
                                    shell,
                                    viewport,
                                );
                            }
                            if state.dragging {
                                state.drop = hovered.then(|| self.drop_at(layout, position));
                                shell.request_redraw();
                                shell.capture_event();
                                return;
                            }
                        }
                    }
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                        if let Some((project, _)) = state.origin.take()
                            && state.dragging
                        {
                            if let Some((before, _)) = state.drop.take().filter(|_| hovered) {
                                shell.publish(match (&self.kind, project) {
                                    (
                                        Kind::Reorder {
                                            project: Some(owner),
                                            ..
                                        },
                                        source,
                                    ) => SidebarAction::ReorderMember {
                                        project: *owner,
                                        source,
                                        before,
                                    },
                                    (_, super::SelectionRow::Project(project)) => {
                                        SidebarAction::ReorderProject {
                                            project,
                                            before: before.and_then(|row| {
                                                if let super::SelectionRow::Project(id) = row {
                                                    Some(id)
                                                } else {
                                                    None
                                                }
                                            }),
                                        }
                                    }
                                    _ => unreachable!(),
                                });
                            }
                            state.dragging = false;
                            shell.request_redraw();
                            shell.capture_event();
                            return;
                        }
                    }
                    Event::Window(window::Event::Unfocused)
                    | Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        ..
                    }) => {
                        if state.origin.is_some() {
                            self.children[0].as_widget_mut().update(
                                &mut tree.children[0],
                                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                                layout
                                    .children()
                                    .next()
                                    .unwrap()
                                    .with_virtual_offset(layout.virtual_offset()),
                                mouse::Cursor::Unavailable,
                                renderer,
                                clipboard,
                                shell,
                                viewport,
                            );
                        }
                        state.origin = None;
                        state.dragging = false;
                        state.drop = None;
                        shell.request_redraw();
                    }
                    _ => {}
                }
                if state.dragging {
                    if let Some(position) = cursor.position() {
                        state.drop = hovered.then(|| self.drop_at(layout, position));
                        // A row picked up inside an edge's zone doesn't scroll
                        // the list until the drag has left that zone and come
                        // back, and the list stops once this row's group has
                        // nothing more beyond that edge, so the rows can't run
                        // out from under the pointer.
                        state.edges_armed = state.edges_armed.saw(position, viewport);
                        let bounds = layout.bounds();
                        let bottom = viewport.y + viewport.height;
                        let direction = if position.y < viewport.y + DRAG_EDGE
                            && state.edges_armed.top
                            && bounds.y < viewport.y
                        {
                            -1.0
                        } else if position.y > bottom - DRAG_EDGE
                            && state.edges_armed.bottom
                            && bounds.y + bounds.height > bottom
                        {
                            1.0
                        } else {
                            0.0
                        };
                        if direction != 0.0 && hovered {
                            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                                shell.publish(SidebarAction::ScrollProjects(direction * 8.0));
                            }
                            shell.request_redraw();
                        }
                    }
                    if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
                        return;
                    }
                    shell.capture_event();
                    return;
                }
            }
            let show_actions = state.hovered || state.focused;
            let group = matches!(self.kind, Kind::Group { .. });
            let header_bounds = child_layouts(&self.kind, state, layout)
                .next()
                .unwrap()
                .bounds();
            // Members cannot receive pointer/touch events under the pinned
            // header. A header in its own place covers no members, and its
            // bottom is not an edge of the list: a members drag scrolls the
            // list when it nears that edge, so clipping there would scroll
            // the list away from a drag just below an unpinned header.
            let pinned = header_bounds.y > layout.bounds().y + 0.5;
            let members_viewport = if group && pinned {
                let bottom = header_bounds.y + header_bounds.height;
                Rectangle {
                    y: viewport.y.max(bottom),
                    height: (viewport.y + viewport.height - viewport.y.max(bottom)).max(0.0),
                    ..*viewport
                }
            } else {
                *viewport
            };
            for (index, ((child, tree), layout)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(child_layouts(&self.kind, state, layout))
                .enumerate()
                .rev()
            {
                if index == 1
                    && matches!(self.kind, Kind::Actions { .. })
                    && !show_actions
                    && matches!(event, Event::Touch(_))
                {
                    continue;
                }
                let viewport = if group && index == 1 {
                    &members_viewport
                } else {
                    viewport
                };
                let cursor =
                    if (index == 1 && !show_actions && !group) || !cursor.is_over(*viewport) {
                        mouse::Cursor::Unavailable
                    } else {
                        cursor
                    };
                child.as_widget_mut().update(
                    tree, event, layout, cursor, renderer, clipboard, shell, viewport,
                );
                if shell.is_event_captured() {
                    break;
                }
            }
            if !routine {
                let focused = tree.state.downcast_ref::<State>().focused;
                self.focus(tree, layout, renderer);
                if reserves && tree.state.downcast_ref::<State>().focused != focused {
                    shell.invalidate_layout();
                }
            }
        }

        fn mouse_interaction(
            &self,
            tree: &Tree,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            viewport: &Rectangle,
            renderer: &Renderer,
        ) -> mouse::Interaction {
            let state = tree.state.downcast_ref::<State>();
            if let Kind::Reorder {
                viewport: sticky, ..
            } = &self.kind
            {
                sticky.0.set(viewport.y);
            }
            if state.dragging {
                return mouse::Interaction::Grabbing;
            }
            // The pointer can't be over a row out of view.
            if !layout.bounds().intersects(viewport) {
                return mouse::Interaction::None;
            }
            if cursor.is_over(*viewport)
                && cursor
                    .position()
                    .and_then(|point| self.header_at(layout, point))
                    .is_some()
            {
                return mouse::Interaction::Grab;
            }
            self.children
                .iter()
                .zip(&tree.children)
                .zip(child_layouts(&self.kind, state, layout))
                .enumerate()
                .rev()
                .map(|(index, ((child, tree), child_layout))| {
                    let hidden_actions = index == 1
                        && matches!(self.kind, Kind::Actions { .. })
                        && !(state.hovered || state.focused);
                    let covered_members = index == 1
                        && matches!(self.kind, Kind::Group { .. })
                        && cursor.is_over(
                            child_layouts(&self.kind, state, layout)
                                .next()
                                .unwrap()
                                .bounds(),
                        );
                    let cursor = if hidden_actions || covered_members || !cursor.is_over(*viewport)
                    {
                        mouse::Cursor::Unavailable
                    } else {
                        cursor
                    };
                    child.as_widget().mouse_interaction(
                        tree,
                        child_layout,
                        cursor,
                        viewport,
                        renderer,
                    )
                })
                .find(|interaction| *interaction != mouse::Interaction::None)
                .unwrap_or_default()
        }

        fn draw(
            &self,
            tree: &Tree,
            renderer: &mut Renderer,
            theme: &Theme,
            style: &renderer::Style,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            viewport: &Rectangle,
        ) {
            let state = tree.state.downcast_ref::<State>();
            if let Kind::Reorder {
                viewport: sticky, ..
            } = &self.kind
            {
                sticky.0.set(viewport.y);
            }
            if matches!(self.kind, Kind::Group { .. }) {
                let mut layouts = child_layouts(&self.kind, state, layout);
                let header = layouts.next().unwrap();
                let members = layouts.next().unwrap();
                self.children[1].as_widget().draw(
                    &tree.children[1],
                    renderer,
                    theme,
                    style,
                    members,
                    cursor,
                    viewport,
                );
                // How far the header has travelled from its place in the list:
                // rows are passing under it while it is pinned.
                let pinned = header.bounds().y - layout.bounds().y;
                if pinned > 0.0 {
                    // What passes under the header recedes into it rather
                    // than being cut at its edge. The fade grows over the
                    // first stretch of travel, so it never pops in.
                    let area = Rectangle {
                        y: header.bounds().y + header.bounds().height,
                        height: pinned.min(crate::interaction::OVERFLOW_FADE),
                        ..header.bounds()
                    };
                    if let Some(clip) = area
                        .intersection(&layout.bounds())
                        .and_then(|area| area.intersection(viewport))
                    {
                        renderer.with_layer(clip, |renderer| {
                            crate::interaction::fade_below_header(
                                renderer,
                                area,
                                super::pinned_header_fill(theme),
                            );
                        });
                    }
                }
                // Out as far as a focused control's ring reaches, which a
                // clip at the header's own bounds would cut top and bottom.
                if let Some(clip) = crate::ui_controls::ring_clip(header.bounds(), viewport) {
                    renderer.with_layer(clip, |renderer| {
                        if pinned > 0.0 {
                            renderer.fill_quad(
                                renderer::Quad {
                                    bounds: header.bounds(),
                                    ..Default::default()
                                },
                                super::pinned_header_fill(theme),
                            );
                        }
                        // Witness the actual header draw under the scrollable's translation.
                        #[cfg(test)]
                        {
                            record_header(HeaderPass::Draw, header);
                            record_rectangle(HeaderPass::Clip, clip, header);
                        }
                        self.children[0].as_widget().draw(
                            &tree.children[0],
                            renderer,
                            theme,
                            style,
                            header,
                            cursor,
                            viewport,
                        );
                    });
                }
                return;
            }
            // Multi-selection shares the neutral row fill without a leading accent.
            if matches!(self.kind, Kind::Selectable { selected: true, .. }) {
                // The row's own button, not the indented slot around it, so
                // the mark lines up with the active row's highlight.
                let bounds = state.selection_bounds(layout).unwrap_or(layout.bounds());
                if let Some(clip) = bounds.intersection(viewport) {
                    renderer.with_layer(clip, |renderer| {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds,
                                border: cosmic::iced::Border {
                                    radius: theme.cosmic().corner_radii.radius_s.into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            cosmic::iced::Color::from(theme.current_container().on)
                                .scale_alpha(0.08),
                        );
                    });
                }
            }
            for (index, ((child, tree), layout)) in self
                .children
                .iter()
                .zip(&tree.children)
                .zip(child_layouts(&self.kind, state, layout))
                .enumerate()
            {
                if index == 1 && !(state.hovered || state.focused) {
                    continue;
                }
                if index == 1 {
                    // A separate renderer layer paints the opaque action strip
                    // after base-row text instead of batching its quad below it.
                    renderer.with_layer(*viewport, |renderer| {
                        child
                            .as_widget()
                            .draw(tree, renderer, theme, style, layout, cursor, viewport);
                    });
                } else {
                    child
                        .as_widget()
                        .draw(tree, renderer, theme, style, layout, cursor, viewport);
                }
            }
            if let Some((_, y)) = state.drop
                && let Some(clip) = layout.bounds().intersection(viewport)
            {
                renderer.with_layer(clip, |renderer| {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: Rectangle {
                                x: layout.bounds().x,
                                y: y - 1.0,
                                width: layout.bounds().width,
                                height: 2.0,
                            },
                            ..Default::default()
                        },
                        cosmic::iced::Color::from(*theme.cosmic().accent_color()),
                    );
                });
            }
        }

        fn overlay<'a>(
            &'a mut self,
            tree: &'a mut Tree,
            layout: Layout<'a>,
            renderer: &Renderer,
            viewport: &Rectangle,
            translation: Vector,
        ) -> Option<overlay::Element<'a, SidebarAction, Theme, Renderer>> {
            if let Kind::Reorder {
                viewport: sticky, ..
            } = &self.kind
            {
                sticky.0.set(viewport.y - translation.y);
            }
            let state = tree.state.downcast_ref::<State>();
            // The window collects overlays twice a frame, so a long list
            // must not ask each row it has scrolled away. Such a row has
            // nothing to show unless something it had open, such as a menu,
            // is still open as it leaves.
            if !(layout.bounds() + translation).intersects(viewport)
                && !state.overlaid.get()
                && !state.hovered
                && !state.focus_within
            {
                return None;
            }
            let hide_actions =
                matches!(self.kind, Kind::Actions { .. }) && !(state.hovered || state.focused);
            let overlays = self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(child_layouts(
                    &self.kind,
                    tree.state.downcast_ref::<State>(),
                    layout,
                ))
                .enumerate()
                .filter(|(index, _)| !hide_actions || *index == 0)
                .filter_map(|(_, ((child, tree), layout))| {
                    child
                        .as_widget_mut()
                        .overlay(tree, layout, renderer, viewport, translation)
                })
                .collect::<Vec<_>>();
            tree.state
                .downcast_ref::<State>()
                .overlaid
                .set(!overlays.is_empty());
            (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
        }

        fn a11y_nodes(
            &self,
            layout: Layout<'_>,
            tree: &Tree,
            cursor: mouse::Cursor,
        ) -> iced_accessibility::A11yTree {
            self.capture_viewport_origin(layout);
            if let Kind::Reorder { viewport, .. } = &self.kind {
                viewport.0.set(viewport.content_top(layout));
            }
            // The outer list translates every descendant together. Strip only
            // its ancestor offset here; nested scrollables add their own offsets.
            let child_layout = if matches!(self.kind, Kind::Reorder { project: None, .. }) {
                layout.with_virtual_offset(cosmic::iced::Vector::ZERO)
            } else {
                layout
            };
            let mut accessible = iced_accessibility::A11yTree::join(
                self.children
                    .iter()
                    .zip(&tree.children)
                    .zip(child_layouts(
                        &self.kind,
                        tree.state.downcast_ref::<State>(),
                        child_layout,
                    ))
                    .map(|((child, tree), layout)| {
                        child.as_widget().a11y_nodes(layout, tree, cursor)
                    }),
            );
            // Membership adds to the button's own selected state, which marks
            // the active row, rather than replacing it.
            if let Kind::Selectable { selected: true, .. } = self.kind {
                let mut applied = false;
                let mut select = |node: &mut iced_accessibility::A11yNode| {
                    if !applied && node.node().role() == iced_accessibility::accesskit::Role::Button
                    {
                        node.node_mut().set_selected(true);
                        applied = true;
                    }
                };
                accessible.root_mut().iter_mut().for_each(&mut select);
                accessible.children_mut().iter_mut().for_each(select);
            }
            // Descendants received zero ancestor offset above, so their bounds
            // are still in list coordinates even when a button normally applies
            // its virtual offset. Translate once at this outer list boundary.
            if matches!(self.kind, Kind::Reorder { project: None, .. }) {
                let offset = layout.virtual_offset();
                let translate = |node: &mut iced_accessibility::A11yNode| {
                    if let Some(bounds) = node.node().bounds() {
                        node.node_mut()
                            .set_bounds(iced_accessibility::accesskit::Rect::new(
                                bounds.x0 - f64::from(offset.x),
                                bounds.y0 - f64::from(offset.y),
                                bounds.x1 - f64::from(offset.x),
                                bounds.y1 - f64::from(offset.y),
                            ));
                    }
                };
                accessible.root_mut().iter_mut().for_each(translate);
                accessible.children_mut().iter_mut().for_each(translate);
            }
            accessible
        }

        fn drag_destinations(
            &self,
            tree: &Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
        ) {
            self.capture_viewport_origin(layout);
            if let Kind::Reorder { viewport, .. } = &self.kind {
                viewport.0.set(viewport.content_top(layout));
            }
            #[cfg(test)]
            if matches!(self.kind, Kind::Group { .. })
                && let Some(header) =
                    child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout).next()
            {
                record_header(HeaderPass::Drag, header);
            }
            for ((child, tree), layout) in self.children.iter().zip(&tree.children).zip(
                child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout),
            ) {
                child
                    .as_widget()
                    .drag_destinations(tree, layout, renderer, destinations);
            }
        }
    }
}

/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
pub(crate) mod tests;

/// Focus a navigation row and reveal it within the Projects scroll viewport.
pub fn focus_and_reveal<T: Send + 'static>(id: Id) -> cosmic::iced::Task<T> {
    reveal_navigation_row(id, true)
}

/// Reveal a newly selected destination without taking focus from its composer.
pub fn reveal<T: Send + 'static>(id: Id) -> cosmic::iced::Task<T> {
    reveal_navigation_row(id, false)
}

fn reveal_navigation_row<T: Send + 'static>(id: Id, focus: bool) -> cosmic::iced::Task<T> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct FocusRow {
        id: Id,
        bounds: Option<cosmic::iced::Rectangle>,
        focus: bool,
        insets: Vec<f32>,
        top_inset: f32,
    }
    impl<T: 'static> Operation<T> for FocusRow {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn custom(
            &mut self,
            _: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            match state.downcast_ref::<row_interaction::RevealInset>() {
                Some(row_interaction::RevealInset::Enter(height)) => self.insets.push(*height),
                Some(row_interaction::RevealInset::Exit) => {
                    self.insets.pop();
                }
                None => {}
            }
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.id) {
                if self.focus {
                    state.focus();
                }
                self.bounds = Some(bounds);
                self.top_inset = self.insets.last().copied().unwrap_or_default();
            } else if self.focus {
                state.unfocus();
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            self.bounds.map_or(operation::Outcome::None, |bounds| {
                operation::Outcome::Chain(Box::new(RevealRow {
                    bounds,
                    top_inset: self.top_inset,
                }))
            })
        }
    }
    struct RevealRow {
        bounds: cosmic::iced::Rectangle,
        top_inset: f32,
    }
    impl<T> Operation<T> for RevealRow {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: cosmic::iced::Rectangle,
            content: cosmic::iced::Rectangle,
            translation: cosmic::iced::Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id != Some(&stable_id("projects.scroll")) {
                return;
            }
            let row = self.bounds - translation;
            let delta = reveal_scroll(
                row.y - bounds.y..row.y - bounds.y + row.height,
                self.top_inset,
                bounds.height,
                content.height,
                translation.y,
            ) - translation.y;
            if delta.abs() > 0.01 {
                state.scroll_by(
                    operation::scrollable::AbsoluteOffset { x: 0.0, y: delta },
                    bounds,
                    content,
                );
            }
        }
    }
    cosmic::iced::advanced::widget::operate(FocusRow {
        id,
        bounds: None,
        focus,
        insets: Vec::new(),
        top_inset: 0.0,
    })
}

/// The scroll offset that brings `row`, measured from the top of the
/// project list's viewport, into view, with `inset` at the viewport's top
/// held by a pinned header. Rows already in view stay where they are.
///
/// Both edges fade while rows lie beyond them: the top under a pinned header
/// or at the viewport's own edge, the bottom into the pane. The row is
/// revealed clear of either fade, sharing what room a short list has, and the
/// clamp to the list's ends lets the first and last rows sit flush where
/// nothing lies beyond and nothing fades.
fn reveal_scroll(
    row: std::ops::Range<f32>,
    inset: f32,
    viewport: f32,
    content: f32,
    offset: f32,
) -> f32 {
    let height = row.end - row.start;
    let top = inset.min((viewport - height).max(0.0));
    let margin = crate::interaction::OVERFLOW_FADE.min(((viewport - top - height) / 2.0).max(0.0));
    let delta = if row.start - margin < top {
        row.start - margin - top
    } else if row.end + margin > viewport {
        row.end + margin - viewport
    } else {
        0.0
    };
    (offset + delta).clamp(0.0, (content - viewport).max(0.0))
}
