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

mod project_list;
mod rail;
mod source_control;
mod state;
mod worktree_panel;
#[cfg(test)]
use project_list::{
    ATTENTION_COUNT_GAP, CardContextCommand, ChannelContextCommand, ChannelMenuCommand,
    ContextCommand, FoldedContents, GlyphTone, NEW_SLOT_HINT, PROJECT_COMPARISONS,
    ProjectIdentityDetails, QUICK_DELETE_LEAD, RowGrid, RowStatus, SidebarProjectsProps,
    StatusTooltip, WorkspaceGlyph, WorktreeIndicator, attention_status, body, build_project_list,
    card_view, channel_ink, channel_status, channel_view, checkouts_toggle_tooltip,
    compact_project_identity, context_controls, empty, error, file_commands, focused_row_probe,
    header, header_selection, in_progress_section, project_channel_command_label,
    project_header_row, project_heading_action, project_identity, project_identity_row,
    project_menu_commands, project_scroll, project_view, quick_delete_width, rail_deletion_badges,
    row_open, search, search_toggle_lit, titled_label, undrawn_attention, utilities, view_inner,
    with_new_slot_hint, worktree_accessible_name, worktree_glyph_tone, worktree_group_row,
    worktree_indicator, worktree_status, worktree_view,
};
use project_list::{
    FileMenus, Listing, ProjectMenus, WorktreeRowState, file_context_controls, folder_root, footer,
    lists_kept_attention_rows, member_is_grouped, ordered_members, pinned_header_fill,
    primary_worktree_id, scheduled_line, sidebar_scroll_direction, worktree_group_focus_id,
};
pub use project_list::{
    PanelScope, ProjectCommand, RowInk, ScheduledRow, WindowControls, WindowControlsEdge,
    WindowCorner, WorkspaceMark, WorktreeIndicators, attention_filter_focus_id,
    attention_indicator, attention_mark, checkouts_toggle_focus_id, clamp_expanded_width,
    device_menu_commands, effective_width, files_block_id, files_block_id_for,
    files_filter_focus_id, files_filter_focus_id_for, files_scroll_id, files_scroll_id_for,
    focused_row, in_progress_focus_id, in_progress_holds_focus, is_primary_worktree,
    opaque_row_fill, publish_branch_focus_id, publish_branch_focus_id_for, resize_handle_id,
    search_focus_id, search_is_reachable, search_toggle_focus_id, selected_project, status_glyph,
    view, view_in_window, workspace_mark, worktree_indicators,
};
pub use worktree_panel::{
    InspectorPanel, WorktreePanel, bound_source_control, discard_cancel_id, discard_confirm_id,
    discard_confirmation_dialog, file_panel, files_inspector_panel, files_inspector_panel_for,
    folded_git_inspector_panel, folded_git_inspector_panel_for, git_confirmation_cancel_id,
    git_confirmation_confirm_id, git_confirmation_dialog, git_inspector_panel,
    git_inspector_panel_for, git_panel, resolve_group_command, worktree_sidebar,
    worktree_sidebar_with_body, worktree_sidebar_with_footer,
};
#[cfg(test)]
use worktree_panel::{
    PanelView, change_row_page, file_row_page, group_commands, history_notice, history_section,
    push_label, row_commands, source_control_header, source_control_header_parts, upload_control,
    visible_change_rows, visible_file_rows,
};
use worktree_panel::{
    compose_commit_message, fill_commit_draft_entry, grouped_count, tab_count_label,
};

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

    /// The listed worktree, or folder project, that holds `path`: the
    /// deepest one, so a worktree nested in another's checkout, as under
    /// `.worktrees/`, is the one a path inside it names.
    pub fn worktree_holding(&self, path: &Path) -> Option<ActiveWorktreeKey> {
        self.projects
            .iter()
            .flat_map(|project| {
                project
                    .folder_key()
                    .into_iter()
                    .chain(project.worktrees.iter().map(|worktree| ActiveWorktreeKey {
                        project_id: project.id,
                        worktree_id: worktree.id,
                        canonical_path: worktree.path.clone(),
                    }))
            })
            .filter(|key| path.starts_with(&key.canonical_path))
            .max_by_key(|key| key.canonical_path.components().count())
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
    pub fn tooltip_for_test(&self) -> &str {
        &self.tooltip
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
        let mut tooltip = self.title.clone();
        let mut name = format!("Open channel {}", self.title);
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

    /// The worktree that stands for the whole project: a folder itself, or
    /// the main checkout's row once the rows are read.
    pub fn main_key(&self) -> Option<ActiveWorktreeKey> {
        self.folder_key().or_else(|| {
            let folder = self.folder();
            self.worktrees
                .iter()
                .find(|worktree| worktree.path == folder)
                .map(|worktree| ActiveWorktreeKey {
                    project_id: self.id,
                    worktree_id: worktree.id,
                    canonical_path: worktree.path.clone(),
                })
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

    /// Whether [`Self::apply_review_requests`] would change any row's review
    /// flags. Most reads find the requests they found last time, and asking
    /// first leaves the shared project list, and its revision, untouched.
    pub fn review_requests_differ(&self, snapshot: ReviewRequests<'_>) -> bool {
        let differs = |row: &SidebarPullRequest| {
            review_flags(row, snapshot) != (row.needs_review, row.review_requested_again)
        };
        self.pull_requests.iter().any(differs)
            || self
                .cached_display
                .as_ref()
                .is_some_and(|cached| cached.rows.iter().any(differs))
            || self
                .worktrees
                .iter()
                .filter_map(SidebarWorktree::pull_request)
                .any(differs)
    }

    pub fn apply_review_requests(&mut self, snapshot: ReviewRequests<'_>) {
        let flags = |row: &SidebarPullRequest| review_flags(row, snapshot);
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
mod row_interaction;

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

/// The review requests a project's watched repository has, as a read found
/// them.
pub type ReviewRequests<'a> = Option<(
    &'a crate::github::GitHubRepoKey,
    &'a crate::pull_request_review::request_ui::Snapshot,
)>;

/// Whether `row` awaits the viewer's review, and whether that was asked
/// again, by `snapshot`.
fn review_flags(row: &SidebarPullRequest, snapshot: ReviewRequests<'_>) -> (bool, bool) {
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
}
