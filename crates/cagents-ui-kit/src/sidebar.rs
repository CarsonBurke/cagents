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
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque, hash_map::Entry},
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
    agent::Provider,
    design::{self, NavigationLayout, STATUS_ICON_SIZE, space},
    github::{GitHubAvailability, PullRequest},
    model::{CardId, ChannelId, ProjectId, ProjectKind, UnsentCommit, WorktreeId},
    repository::{
        BranchComparison, ChangeArea, ChangeKind, ChangedPath, CommitIdentity, CommitSummary,
        ConflictKind, DiffBasis, DirtyState, DiscardRequest, Discarded, HISTORY_PAGE_SIZE,
        HeadState, InProgressOperation, KeptDiscards, Oid, OperationKind, PathSelection, PullHow,
        PushTarget, RemoteRecord, RepoPath, RepositoryId, RepositorySnapshot, SavedDiscard,
        SnapshotDigest, Stash, StatusSnapshot, StrandedDiscard, TrackingState, UpstreamOthers,
        ValidatedBranchName, ValidatedRefName, WorktreeRecord, bring_over_command,
        build_change_tree, build_file_tree_with_directories, force_push_command,
        upstream_log_command,
    },
    splitter::{Edge as SplitterEdge, Splitter},
    ui_controls::Icon,
    work::CheckOutcome,
};
use row_interaction::{RowInteraction, RowKeys, RowSelect};

mod attention;
mod digest;
pub use crate::agent::standing::{Evidence, Failure, Standing};
pub use attention::{
    Concern as UpdateConcern, State as AttentionState, Summary as AttentionSummary,
};
pub use digest::{ChangesDigest, NextStep, changes_digest, changes_digest_for, conflicts_label};

mod attention_inputs;

mod bots;
#[cfg(test)]
use bots::bot_initials;
pub use bots::{
    bot_chip, bot_row_focus_id, bot_search_focus_id, bots_back_focus_id, bots_heading_focus_id,
    bots_more_focus_id, bots_search_toggle_focus_id,
};

mod members;
pub use members::{
    Ground as MembersGround, Member as ChannelMember, Members as ChannelMembers,
    view as members_mark,
};

pub mod navigation;

mod context_menus;
mod listed_roots;
use listed_roots::ListedRoots;
mod project_list;
mod rail;
mod source_control;
pub use source_control::{
    IndexClicks, MutationOperation, MutationReport, MutationReportOutcome, commit_report,
    failure_text, join_mutation_failures, mutation_report, push_report,
};
mod state;
pub use state::ChatPlaces;
mod worktree_panel;
#[cfg(test)]
use context_menus::{file_row_key, new_entry_commands};
#[cfg(test)]
use project_list::{
    ChannelContextCommand, ChannelMenuCommand, ContextCommand, END_CONTROLS_LEAD, GlyphTone,
    NEW_SLOT_HINT, PROJECT_COMPARISONS, ProjectIdentityDetails, RowStatus, SidebarProjectsProps,
    StatusTooltip, WorkspaceGlyph, WorktreeIndicator, attention_status, body, build_project_list,
    card_view, channel_ink, channel_status, channel_view, checkouts_toggle_tooltip,
    compact_project_identity, context_controls, empty, end_controls_width, error, file_commands,
    focused_row_probe, folded_contents, header, header_selection, in_progress_section,
    names_alike_at_the_start, project_channel_command_label, project_grip, project_header_row,
    project_heading_action, project_identity_row, project_menu_commands, project_scroll,
    project_view, rail_deletion_badges, row_open, search, search_toggle_lit, titled_label,
    undrawn_attention, utilities, view_inner, with_new_slot_hint, worktree_accessible_name,
    worktree_glyph_tone, worktree_group_row, worktree_indicator, worktree_status, worktree_tooltip,
    worktree_view,
};
use project_list::{
    ChannelOffers, FileMenus, Listing, OTHER_FOLDERS, ProjectMenus, WorktreeRowState,
    file_context_controls, folder_root, footer, lists_kept_attention_rows, ordered_members,
    pinned_header_fill, primary_worktree_id, pull_how_focus_id, scheduled_line,
    sidebar_scroll_direction, worktree_group_focus_id,
};
pub use project_list::{
    ChatRow, PanelScope, ProjectCommand, RowInk, WindowControls, WindowControlsEdge, WindowCorner,
    WorkspaceMark, WorktreeIndicators, attention_filter_focus_id, attention_indicator,
    attention_mark, checkouts_toggle_focus_id, clamp_expanded_width, commit_message_focus_id_for,
    effective_width, files_block_id, files_block_id_for, files_filter_focus_id,
    files_filter_focus_id_for, files_scroll_id, files_scroll_id_for, focused_row,
    in_progress_focus_id, in_progress_holds_focus, opaque_row_fill, pane_attention_indicator,
    publish_branch_focus_id, publish_branch_focus_id_for, pull_choice_focus_id, pull_focus_id,
    push_focus_id, resize_handle_id, search_focus_id, search_is_reachable, search_toggle_focus_id,
    selected_project, status_glyph, view, view_in_window, workspace_mark, worktree_indicators,
};
pub use project_list::{MARK_DONE_LABEL, NEW_SLOT_LABEL};
use project_list::{
    RowGrid, pane_fill, project_identity, window_gestures, with_controls_before_end,
    with_end_controls,
};
pub use worktree_panel::{
    InspectorPanel, PanelCommand, WorktreePanel, bound_source_control, delete_focus_candidates,
    discard_cancel_id, discard_confirm_id, discard_confirmation_dialog, file_panel,
    file_row_page_for, files_inspector_panel, files_inspector_panel_for, focus_and_reveal_file_row,
    focus_review_row, git_confirmation_cancel_id, git_confirmation_confirm_id,
    git_confirmation_dialog, git_inspector_panel, git_inspector_panel_for, git_panel,
    inspector_git_tabs, new_entry_control_id, offers_commit, resolve_group_command,
    worktree_sidebar, worktree_sidebar_with_body, worktree_sidebar_with_footer,
};
use worktree_panel::{
    PanelView, compose_commit_message, fill_commit_draft_entry, grouped_count, tab_count_label,
};
#[cfg(test)]
use worktree_panel::{
    change_row_mark, file_row_page, group_commands, history_notice, history_section, push_label,
    row_commands, source_control_header, source_control_header_parts, tree_git_mark,
    upload_control, visible_change_rows, visible_file_rows,
};
pub use worktree_panel::{is_folded, toggle_folded};

pub use crate::revision::{Revisioned, SharedRevisioned};

mod change_selection;
use change_selection::PickedChanges;
pub use change_selection::{ChangeGesture, ChangeSelection, focus_picked_row};

mod selection;
pub use selection::{Intent as SelectionIntent, Row as SelectionRow};

pub fn selection_row_focus_id(row: SelectionRow) -> Id {
    match row {
        SelectionRow::Project(id) => entity_id("project.open", id),
        SelectionRow::Worktree(project, id) => worktree_row_id("worktree.open", project, id),
        SelectionRow::Channel(id) => entity_id("channel.open", id),
        SelectionRow::Card(id) => card_open_id(id),
        SelectionRow::Bot(id) => bot_row_focus_id(id),
    }
}

/// The grip a project's row is dragged by, and moved by from the keyboard.
pub fn project_grip_id(project: ProjectId) -> Id {
    entity_id("project.grip", project)
}

/// Two projects can list one worktree: Git keeps the record of a directory that
/// was deleted and then made again by another repository.
fn worktree_row_id(kind: &str, project: ProjectId, worktree: WorktreeId) -> Id {
    entity_id(kind, format_args!("{project}.{worktree}"))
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
fn child_row_text_size() -> f32 {
    design::text_body()
}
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
/// spinner, a state's mark, and a one-figure chat count all fit in it, so
/// indicators line up down the list; a count of ten or more, or a failure's
/// word and mark, widens it towards the title.
/// A row with no indicator keeps no room for one: its title runs to the
/// row's end, and an indicator that arrives ends the title's visible text
/// earlier without moving anything else in the row.
const ROW_STATUS_WIDTH: f32 = design::ROW_ICON_SIZE as f32;
const _: () = assert!(ROW_STATUS_WIDTH >= crate::ui_controls::COUNT_BADGE_HEIGHT);
/// The trailing edge of a channel's or worktree's row, where its controls are
/// pressed rather than the row dragged; see `row_interaction::member_at`.
const MEMBER_ACTION_WIDTH: f32 = 3.0 * ICON_CONTROL_SIZE;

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
/// saved by a build that had a pull request filter restores as `All`
/// (see `known_or_default`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize,
)]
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

/// Why a bot needs a look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotWarning {
    pub reason: String,
    /// Whether that is only that its last run failed, which is marked as a
    /// failed agent is, rather than something that holds the bot up.
    pub failed: bool,
}

/// One bot presented in the sidebar: under its project, in the Bots section or
/// in Bot Mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidebarBot {
    pub id: uuid::Uuid,
    /// The listed project it works in, which its row is under. The Bots section
    /// has those that work in none or in every one, and those whose project
    /// isn't listed.
    pub project: Option<ProjectId>,
    pub revision: u64,
    pub name: String,
    pub pinned: bool,
    pub enabled: bool,
    pub warning: Option<BotWarning>,
    /// What a notice says of it that nobody has looked at, as that it missed a
    /// run.
    pub notice: Option<String>,
    /// Whether a chat in its place has something nobody has read.
    pub unread: bool,
    pub trigger_summary: String,
    /// Where it runs, how it stands and what starts it, for its tip.
    pub facts: String,
    /// What holds it up, which its row ends in.
    pub end: Option<crate::bot::End>,
    /// What it does meanwhile.
    pub doing: Option<crate::bot::Doing>,
    /// The states a search finds it by.
    pub states: Vec<String>,
    pub offers: crate::bot::Offers,
    pub builtin_key: Option<String>,
    pub selected: bool,
}

/// What the list of bots says beside its rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BotList {
    /// Whether it was read, however its last read went.
    pub loaded: bool,
    /// Why it couldn't be read the last time.
    pub failure: Option<String>,
    /// Whether the daemon has more than are loaded.
    pub more: bool,
    /// Why more of them couldn't be loaded.
    pub more_failure: Option<String>,
    /// Whether the rest are being loaded, for a search to go on in.
    pub reads_rest: bool,
    /// Bots that agents asked for, waiting for the person.
    pub requests: Vec<BotRequest>,
    /// Saved commands that agents asked for, waiting for the person.
    pub command_requests: usize,
    /// Whether a project is open for a built-in bot to run in.
    pub takes_builtins: bool,
    /// Which of the pages every bot shares is focused.
    pub page: Option<BotsPage>,
}

impl BotList {
    /// Whether every bot is loaded, so that one not listed isn't there.
    pub fn complete(&self) -> bool {
        self.loaded && !self.more
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotRequest {
    pub id: uuid::Uuid,
    pub name: String,
    pub place: String,
}

/// A page about no bot in particular.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotsPage {
    History,
    Commands,
}

/// What is done in Bot Mode, and with a bot from its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotsAction {
    /// Does `action` with the bot as it was drawn, at `revision`.
    Do {
        id: uuid::Uuid,
        revision: u64,
        action: crate::bot::BotAction,
    },
    /// Shows what an agent asked for, to approve or refuse.
    Review(uuid::Uuid),
    More,
    Retry,
    Open(BotsPage),
    /// Shows or hides the filter, which clears it.
    ToggleSearch,
    /// Adds the bots of a file the person picks.
    Import,
    /// Writes these to a file the person picks, or every bot there is.
    Export(Option<Vec<uuid::Uuid>>),
}

impl SidebarBot {
    /// Whether it asks something, is held up or failed. As with a chat, mere
    /// news isn't that.
    pub fn needs_attention(&self) -> bool {
        self.warning.is_some() || self.asks()
    }

    /// Whether a chat of its waits for the person.
    pub fn asks(&self) -> bool {
        matches!(self.end, Some(crate::bot::End::Asks(_)))
    }

    pub fn working(&self) -> bool {
        self.doing == Some(crate::bot::Doing::Working)
    }

    /// Whether what its notice says is what its row is marked for, which its
    /// page tells more of.
    pub fn marked_for_notice(&self) -> bool {
        self.notice.is_some()
            && !self.working()
            && !self.asks()
            && self.warning.as_ref().is_none_or(|warning| !warning.failed)
    }
}

/// Immutable data presented by the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarModel {
    pub mode: SidebarMode,
    pub data_state: SidebarDataState,
    /// This computer's editors that open the window's files: in a device's
    /// window, those that reach the device over SSH.
    pub external_editors: SharedRevisioned<Vec<SidebarEditor>>,
    /// Enables standalone editor file actions; other hosts keep editor-only menus.
    pub file_management: bool,
    /// The device whose projects this window shows, or `None` for this
    /// computer. Its menus offer only what runs there.
    pub device: Option<String>,
    /// Whether the workspace shows the start page, which has the button that
    /// opens a first folder, so an empty list offers none of its own.
    pub beside_start_page: bool,
    /// Whether `device` has yet to answer, and its projects with it.
    pub awaiting_device: bool,
    /// Whether the daemon keeps a steward queue, which a worktree's menu then
    /// offers to put its work on.
    pub steward_queue: bool,
    /// Daemon-owned bots, shown in full when the sidebar switches to Bot Mode.
    /// Otherwise each is under its project, which
    /// [`SidebarState::set_project_bots`] has, or in the Bots section.
    pub bots: SharedRevisioned<Vec<SidebarBot>>,
    pub bot_list: BotList,
    /// Revisioned and `Arc`-backed so the navigation list can snapshot and
    /// recognize an unchanged project list in O(1) on every frame.
    pub projects: SharedRevisioned<Vec<SidebarProject>>,
    /// Model projects waiting for their first successful local checkout read.
    /// Each is drawn where its project will sort once it loads; see
    /// [`Self::project_ranks`].
    pub unavailable_projects: SharedRevisioned<Vec<UnavailableProject>>,
    /// The open panes no channel and no project above holds, one per
    /// conversation, in workspace order, which the list names after the
    /// projects. [`Self::set_panes`] fills these too.
    pub other_folders: SharedRevisioned<Vec<SidebarCard>>,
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

/// `path == other` for many others. Paths compare by component, which parses
/// both; one that ends in another name is told apart by its last bytes. Only
/// a trailing `/` or `/.` can follow the name of an equal path.
fn same_path_as(path: &Path) -> impl Fn(&Path) -> bool {
    let name = path.file_name().map(|name| name.as_encoded_bytes());
    move |other| {
        let bytes = other.as_os_str().as_encoded_bytes();
        name.is_none_or(|name| bytes.ends_with(name) || matches!(bytes.last(), Some(b'/' | b'.')))
            && other == path
    }
}

impl SidebarModel {
    pub fn has_project_rows(&self) -> bool {
        !self.projects.is_empty() || !self.unavailable_projects.is_empty()
    }

    /// Replaces the bot list only when it changed, avoiding spurious sidebar
    /// revision bumps on unchanged snapshots.
    pub fn set_bots(&mut self, bots: Vec<SidebarBot>) {
        if *self.bots != bots {
            SharedRevisioned::set(&mut self.bots, bots);
            // The list of bots may come after the panes in their folders.
            if self.other_folders.iter().any(|row| row.bot().is_some()) {
                PaneFolder::tell_apart(&mut self.other_folders, &self.bots);
            }
        }
    }

    /// What a list with no project shows in place of one.
    pub(crate) fn first_project_state(&self) -> &SidebarDataState {
        if self.awaiting_device && !self.has_project_rows() {
            &SidebarDataState::Loading
        } else {
            &self.data_state
        }
    }

    /// Whether the list has a row a filter could keep or drop.
    pub(crate) fn has_filtered_rows(&self) -> bool {
        !self.projects.is_empty() || !self.other_folders.is_empty()
    }

    /// Whether the list has any row at all, before a filter or a search.
    pub fn has_rows(&self) -> bool {
        self.has_project_rows() || !self.other_folders.is_empty()
    }
    /// Apply timestamps from successful, persisted worktree creation journals.
    /// Never substitute a commit time or a discovery time for creation.
    pub fn apply_worktree_creation_times<P: AsRef<Path>>(
        &mut self,
        times: impl IntoIterator<Item = (P, i64)>,
    ) {
        for (path, created) in times {
            let is_path = same_path_as(path.as_ref());
            // The same times are applied again with every change of an
            // operation, so only a row given a later one is borrowed to
            // change it.
            let earlier = self
                .projects
                .iter()
                .enumerate()
                .filter_map(|(project, entity)| {
                    let row = entity.worktrees.iter().position(|row| is_path(&row.path))?;
                    (entity.worktrees[row].created_at_unix_ms < Some(created))
                        .then_some((project, row))
                })
                .collect::<Vec<_>>();
            for (project, row) in earlier {
                self.projects[project].worktrees[row].created_at_unix_ms = Some(created);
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
            bots: SharedRevisioned::default(),
            bot_list: BotList::default(),
            projects: projects.into(),
            unavailable_projects: SharedRevisioned::default(),
            other_folders: SharedRevisioned::default(),
            project_ranks: SharedRevisioned::default(),
            source_control: None,
            external_editors: SharedRevisioned::default(),
            file_management: false,
            device: None,
            beside_start_page: false,
            awaiting_device: false,
            steward_queue: false,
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
            bots: SharedRevisioned::default(),
            bot_list: BotList::default(),
            projects: SharedRevisioned::default(),
            unavailable_projects: SharedRevisioned::default(),
            other_folders: SharedRevisioned::default(),
            project_ranks: SharedRevisioned::default(),
            source_control: None,
            external_editors: SharedRevisioned::default(),
            file_management: false,
            device: None,
            beside_start_page: false,
            awaiting_device: false,
            steward_queue: false,
        }
    }

    fn project_menus(&self) -> ProjectMenus<'_> {
        ProjectMenus {
            editors: &self.external_editors,
            device: self.device.as_deref(),
            primary: false,
            unreadable: false,
            selected_undeletable: 0,
            known_pull_request: false,
            unborn: false,
            steward: self.steward_queue,
            pull_requests: None,
            fold: None,
            between: (false, false),
            arranged: false,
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

    /// The worktree whose path is exactly `path`, or the main checkout when
    /// `path` is the Git directory that stood for it before it was found; see
    /// [`SidebarProject::is_relocated`].
    ///
    /// Equality is exact rather than a prefix or a canonicalizing comparison:
    /// a terminal running in a subdirectory of a worktree is not the worktree,
    /// and resolving symlinks here would be filesystem I/O inside the view.
    pub fn worktree_at(&self, path: &Path) -> Option<ActiveWorktreeKey> {
        let is_path = same_path_as(path);
        self.projects.iter().find_map(|project| {
            if is_path(&project.repository) {
                let main = if project.is_relocated() {
                    project.main_key()
                } else {
                    project.folder_key()
                };
                if main.is_some() {
                    return main;
                }
            }
            project
                .worktrees
                .iter()
                .find(|worktree| is_path(&worktree.path))
                .map(|worktree| project.key_of(worktree))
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
    /// does now; `None` stands for [`Self::other_folders`]. A title report
    /// usually changes no row, so this compares in place and allocates
    /// nothing per row; only the projects it returns need
    /// [`Self::set_panes`].
    pub fn stale_panes<'t>(
        &self,
        state: &SidebarState,
        mut title: impl FnMut(CardId) -> Option<&'t str>,
    ) -> Vec<Option<ProjectId>> {
        // Each project's rows, and how many of them the projection matched.
        let mut matched: HashMap<Option<ProjectId>, (&[SidebarCard], usize)> = self
            .projects
            .iter()
            .map(|project| (Some(project.id), (project.panes.as_slice(), 0)))
            .chain([(None, (self.other_folders.as_slice(), 0))])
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

    /// Rebuilds the [`SidebarProject::panes`] of `projects`, and for `None`
    /// [`Self::other_folders`], from the state's last attention projection;
    /// see [`Self::stale_panes`]. `title` names a card as its pane does; a
    /// card it cannot name gets no row. Unchanged rows are kept.
    pub fn set_panes(
        &mut self,
        state: &SidebarState,
        projects: &[Option<ProjectId>],
        mut title: impl FnMut(CardId) -> Option<String>,
    ) {
        // Every open pane has a row, so gather each project's once rather
        // than scanning them all for every project.
        let mut projected: HashMap<Option<ProjectId>, Vec<&ProjectedCard>> = HashMap::new();
        for card in state
            .projected_cards()
            .iter()
            .filter(|card| projects.contains(&card.project))
        {
            projected.entry(card.project).or_default().push(card);
        }
        let mut rebuild = |rows: &mut Vec<SidebarCard>, project: Option<ProjectId>| {
            let mut previous: HashMap<_, _> = std::mem::take(rows)
                .into_iter()
                .map(|row| (row.id, row))
                .collect();
            *rows = projected
                .remove(&project)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|card| {
                    let title = title(card.card)?;
                    Some(match previous.remove(&card.card) {
                        Some(row) if row.shows(card, &title) => row,
                        _ => SidebarCard {
                            folder: card.folder.clone().map(PaneFolder::new),
                            ..SidebarCard::new(
                                card.card,
                                title,
                                card.terminal,
                                card.worktree,
                                card.summary,
                            )
                            .with_provider(card.provider)
                        },
                    })
                })
                .collect();
        };
        // Borrowing the projects to change them marks the whole list changed.
        if projects.iter().any(Option::is_some) {
            for project in self
                .projects
                .iter_mut()
                .filter(|project| projects.contains(&Some(project.id)))
            {
                rebuild(&mut project.panes, Some(project.id));
            }
        }
        if projects.contains(&None) {
            let rows = &mut *self.other_folders;
            rebuild(rows, None);
            PaneFolder::tell_apart(rows, &self.bots);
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
    /// Optional raw technical cause shown behind a collapsed Details disclosure.
    pub detail: Option<String>,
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

/// A request to schedule work in a project that waits for the user's approval
/// while no open pane shows the conversation that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRequest {
    pub id: uuid::Uuid,
    pub revision: u64,
    /// What the work would be called.
    pub name: String,
    /// Who asked, for the tooltip and the accessible name.
    pub origin: String,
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
        /// Nothing went wrong: what was there is no longer what the user
        /// confirmed, so it was kept, and trying again asks them first.
        review: bool,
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
    /// Shared, so changing anything else of a project copies none of them: a
    /// repository can have thousands, and its channels' rows change whenever
    /// an agent starts or stops. Borrow them mutably only to change one.
    pub worktrees: SharedRevisioned<Vec<SidebarWorktree>>,
    /// The main checkout, where the key can't be relied on to name it: a
    /// device's always, and here a submodule's or a `--separate-git-dir`
    /// checkout's. The project key when only linked worktrees could be found.
    /// Saved checkout rows have no Git order.
    pub primary: Option<PathBuf>,
    pub channels: Vec<SidebarChannel>,
    /// The open panes outside every channel, one per conversation, in
    /// workspace order: the rows the Attention list names, and the rows that
    /// stand in for checkouts while they are hidden. The application fills
    /// these with [`SidebarModel::set_panes`] after each attention projection.
    pub panes: Vec<SidebarCard>,
    pub pull_requests: Vec<SidebarPullRequest>,
    pub github_status: String,
    pub github_ready: bool,
    /// Why new pull requests can't be opened, where the project is on GitHub
    /// and the person can fix it or wait it out.
    pub github_refusal: Option<GitHubRefusal>,
    pub cached_display: Option<CachedDisplay>,
    pub operations: Vec<WorktreeOperationRow>,
    pub avatar: Option<cosmic::iced::advanced::image::Handle>,
    /// Why this project's checkout could not be read, set only by a failed
    /// load. A checkout that cannot be read is one unreadable project rather
    /// than an unreadable pane, so the reason travels on the project's own row
    /// and every other project stays listed beside it.
    pub unreachable: Option<String>,
    /// Optional raw technical cause behind `unreachable`, shown only when the
    /// user expands the row's Details disclosure.
    pub unreachable_detail: Option<String>,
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

impl SidebarProject {
    /// Whether the project list draws both alike. `checkout_status` is
    /// whether it shows what state checkouts are in.
    fn draws_as(&self, other: &Self, checkout_status: bool) -> bool {
        let Self {
            id,
            repository_id,
            name,
            repository,
            kind,
            navigation_order,
            worktrees,
            primary,
            channels,
            panes,
            github_ready,
            github_refusal,
            operations,
            avatar,
            unreachable,
            unreachable_detail,
            awaiting,
            reloading,
            chrome,
            // Listed by the pull request views. All that is drawn of them
            // here is how many wait for a review, compared below.
            pull_requests: _,
            github_status: _,
            cached_display: _,
            pull_requests_revision: _,
            pull_request_holds: _,
        } = self;
        *id == other.id
            && *repository_id == other.repository_id
            && *name == other.name
            && *repository == other.repository
            && *kind == other.kind
            && *navigation_order == other.navigation_order
            && *primary == other.primary
            && *github_ready == other.github_ready
            && *github_refusal == other.github_refusal
            && *reloading == other.reloading
            && *unreachable == other.unreachable
            && *unreachable_detail == other.unreachable_detail
            && *awaiting == other.awaiting
            && *avatar == other.avatar
            && *operations == other.operations
            && *channels == other.channels
            && *panes == other.panes
            && *chrome == other.chrome
            && self.reviews_requested() == other.reviews_requested()
            && (SharedRevisioned::same_revision_or_ptr(worktrees, &other.worktrees)
                || worktrees.len() == other.worktrees.len()
                    && worktrees
                        .iter()
                        .zip(&other.worktrees)
                        .all(|(one, other)| one.draws_as(other, checkout_status)))
    }
}

/// What a project's menus make of its GitHub commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubOffer {
    /// It isn't on GitHub, or nothing has said so yet.
    Absent,
    /// It is, but nothing can be opened there now, for this reason.
    Refused(GitHubRefusal),
    Ready,
}

impl GitHubOffer {
    /// The reason for a refusal, naming the `device` it is to be fixed on.
    pub fn refusal(self, device: Option<&str>) -> Option<String> {
        match self {
            Self::Refused(refusal) => Some(refusal.reason(device)),
            Self::Absent | Self::Ready => None,
        }
    }

    /// What the menu offers to put a refusal right, naming the `device` where
    /// that happens there.
    pub fn remedy(self, device: Option<&str>) -> Option<String> {
        match self {
            Self::Refused(refusal) => refusal.remedy(device),
            Self::Absent | Self::Ready => None,
        }
    }
}

/// Why nothing can be opened on GitHub for a project that is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubRefusal {
    /// The GitHub CLI is signed out.
    SignedOut,
    /// There is no GitHub CLI.
    NoCli,
    /// The GitHub CLI is older than cagents can use.
    OldCli,
    /// Something the menu has no remedy for, in these words.
    Because(&'static str),
}

impl GitHubRefusal {
    /// Why `availability` opens nothing, where the person can fix it or wait
    /// it out.
    pub fn of(availability: &GitHubAvailability) -> Option<Self> {
        match availability {
            GitHubAvailability::Unauthenticated => Some(Self::SignedOut),
            GitHubAvailability::MissingCli => Some(Self::NoCli),
            GitHubAvailability::UnsupportedCli => Some(Self::OldCli),
            other => other.refusal().map(Self::Because),
        }
    }

    /// The reason in words, naming the `device` it is to be fixed on.
    pub fn reason(self, device: Option<&str>) -> String {
        let on = device.map_or_else(String::new, |device| format!(" on {device}"));
        match self {
            Self::SignedOut => format!("Not signed in to GitHub{on}"),
            Self::NoCli => format!("GitHub CLI isn't installed{on}"),
            Self::OldCli => format!("GitHub CLI{on} is too old"),
            Self::Because(reason) => match device {
                Some(device) => format!("On {device}: {reason}"),
                None => reason.to_owned(),
            },
        }
    }

    fn remedy(self, device: Option<&str>) -> Option<String> {
        match (self, device) {
            (Self::SignedOut, Some(device)) => Some(format!("Sign in to GitHub on {device}")),
            (Self::SignedOut, None) => Some("Sign in to GitHub".to_owned()),
            // Its page, which opens on this computer whichever needs it.
            (Self::NoCli | Self::OldCli, _) => Some("Get GitHub CLI".to_owned()),
            (Self::Because(_), _) => None,
        }
    }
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

/// The kind of a [`Fact`](crate::chat::unfinished::Fact) a window tells its
/// rows of a chat whose account has no usage left. Such a chat goes on by
/// itself or waits for the person, so there is nothing to mark as done.
pub const OUT_OF_USAGE: &str = "out_of_usage";

/// Whether the person can say that `fact` left nothing to do. One without
/// usage goes on, and so does one that only lost its console; one that never
/// started has its message left.
pub fn can_be_settled(fact: &crate::chat::unfinished::Fact) -> bool {
    !matches!(
        fact.kind.as_str(),
        OUT_OF_USAGE
            | crate::chat::unfinished::START_REFUSED
            | crate::chat::unfinished::CONSOLE_DISCONNECTED
    )
}

/// What the stopped chats a row speaks for left unfinished, or that they have
/// no usage left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    /// Whether the person can mark any of it as done.
    pub settles: bool,
    /// Whether any of it is neither a failure nor a limit. Those have marks
    /// of their own, from the row's [`AttentionSummary`]; see
    /// [`Self::shows`] for the rest.
    unconfirmed: bool,
    /// What its tooltip and accessible name say.
    pub described: Arc<str>,
    /// The failures and limits `described` tells of, which a count beside it
    /// need not.
    counted: AttentionSummary,
}

impl Unfinished {
    /// `facts` as one row says them, failures before the rest and the worst
    /// first. `None` when there are none.
    pub fn of<'a>(
        facts: impl IntoIterator<Item = &'a crate::chat::unfinished::Fact>,
    ) -> Option<Self> {
        /// Chats described before the rest are only counted.
        const DESCRIBED: usize = 3;
        let mut facts: Vec<_> = facts
            .into_iter()
            .map(|fact| (Failure::of(fact), fact))
            .collect();
        if facts.is_empty() {
            return None;
        }
        facts.sort_by_key(|(failure, _)| std::cmp::Reverse(*failure));
        let mut counted = AttentionSummary::default();
        let mut described = String::new();
        let mut more = 0_usize;
        for (index, (failure, fact)) in facts.iter().enumerate() {
            counted.add(
                AttentionSummary::default()
                    .failing(*failure)
                    .limited(fact.kind == OUT_OF_USAGE),
            );
            if index >= DESCRIBED {
                more += 1;
                continue;
            }
            if index != 0 {
                described.push_str("; ");
            }
            let mut words = fact.words.chars();
            described.extend(words.next().into_iter().flat_map(char::to_uppercase));
            described.push_str(words.as_str());
            if let Some(detail) = &fact.detail {
                described.push_str(". ");
                described.push_str(detail);
            }
        }
        if more != 0 {
            described.push_str(&format!("; and {more} more"));
        }
        Some(Self {
            unconfirmed: facts
                .iter()
                .any(|(failure, fact)| failure.is_none() && fact.kind != OUT_OF_USAGE),
            described: described.into(),
            settles: facts.iter().any(|(_, fact)| can_be_settled(fact)),
            counted,
        })
    }

    /// Whether a row with `attention` marks what was left: not while anything
    /// asks for the user or goes on there, which its mark shows instead.
    fn shows(this: Option<&Self>, attention: AttentionSummary) -> bool {
        this.is_some_and(|left| left.unconfirmed)
            && matches!(
                attention.state(),
                None | Some(AttentionState::Unread | AttentionState::Background)
            )
    }

    /// `attention` in words, without what [`Self::described`] says more of
    /// beside it.
    fn news(this: Option<&Self>, attention: AttentionSummary) -> String {
        this.map_or(attention, |left| attention.without(left.counted))
            .description()
    }
}

/// What the resting agents a row speaks for left running, as its tooltip and
/// accessible name say it: "Waiting for a background command: cargo build".
/// `None` when there are none.
pub fn background_line<'a>(
    agents: impl IntoIterator<
        Item = (
            crate::agent::ActivityState,
            &'a crate::agent::background::Background,
        ),
    >,
    now: u64,
) -> Option<String> {
    /// Agents described before the rest are only counted.
    const DESCRIBED: usize = 3;
    let mut agents = agents.into_iter();
    let mut line = agents
        .by_ref()
        .take(DESCRIBED)
        .map(|(state, background)| background.sentence(state, now))
        .collect::<Vec<_>>();
    match agents.count() {
        0 => {}
        1 => line.push("and 1 more agent".into()),
        more => line.push(format!("and {more} more agents")),
    }
    (!line.is_empty()).then(|| line.join("; "))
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
    /// What the channel's stopped chats left unfinished.
    pub unfinished: Option<Unfinished>,
    /// What the channel's resting agents left running; see
    /// [`background_line`].
    pub background: Option<String>,
    /// When the channel's chats were last at work, in Unix milliseconds, once
    /// none is.
    pub last_active: Option<u64>,
    /// The Git branch of this channel's checkout, shown in the row's tooltip
    /// and accessible name when the channel's title does not already name it.
    pub branch: Option<String>,
    /// The live agents and plain terminals in the channel, which its glyph
    /// column draws as the lead's mark and a count. A fixed-size tally, so comparing rows stays
    /// as cheap as comparing their other fields.
    pub members: ChannelMembers,
    pub chats: usize,
    /// The chats that go on in the channel without a tab, beyond `chats`.
    pub without_a_tab: usize,
    pub has_panes: bool,
    /// The creation rank the shared registry assigned. Carried on the row
    /// because the row is what gets ordered, and the registry's rank is the
    /// only order two windows can agree on.
    pub ordinal: u32,
    pub deletion: Option<RowDeletion>,
    navigation_binding: Option<navigation::ChannelBinding>,
    folded_title: Box<str>,
    /// Names the row, and `open_id` the button in it.
    row_id: Id,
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

    /// What the channel's stopped chats left unfinished.
    pub fn with_unfinished(mut self, unfinished: Option<Unfinished>) -> Self {
        self.unfinished = unfinished;
        self.describe();
        self
    }

    /// What the channel's resting agents left running; see
    /// [`background_line`].
    pub fn with_background(mut self, background: Option<String>) -> Self {
        self.background = background;
        self.describe();
        self
    }

    /// When the channel's chats were last at work; see [`Self::last_active`].
    pub fn with_last_active(mut self, last_active: Option<u64>) -> Self {
        self.last_active = last_active;
        self
    }

    /// The Git branch of this channel's checkout; see [`Self::branch`].
    pub fn with_branch(mut self, branch: Option<String>) -> Self {
        self.branch = branch;
        self.describe();
        self
    }

    /// The live agents and plain terminals the row's glyph column shows.
    pub fn with_members(mut self, members: ChannelMembers) -> Self {
        self.members = members;
        self.describe();
        self
    }

    /// How many chats go on here without a tab; see [`Self::without_a_tab`].
    pub fn with_chats_without_a_tab(mut self, count: usize) -> Self {
        self.without_a_tab = count;
        self.describe();
        self
    }

    /// What the row's tooltip and accessible name say, rebuilt from the row's
    /// own fields whenever one of them is set, so no builder's text depends
    /// on which ran first.
    ///
    /// A channel with someone in it is described by who is there, the
    /// members its mark's badge counts, followed by any other chats (#3593).
    /// A channel with nobody in it says how many chats it holds, if any.
    /// Either says how many chats go on without a tab, which neither the mark
    /// nor the badge shows.
    fn describe(&mut self) {
        let chats = |count: usize| match count {
            1 => "1 chat".to_owned(),
            other => format!("{other} chats"),
        };
        let mut tooltip = self.title.clone();
        let mut name = format!("Open channel {}", self.title);
        let without_a_tab = (self.without_a_tab != 0)
            .then(|| format!("{} without a tab", chats(self.without_a_tab)));
        let members = if self.members.is_empty() {
            let shown = (self.chats != 0).then(|| chats(self.chats));
            for contents in shown.iter().chain(&without_a_tab) {
                tooltip.push_str(" · ");
                tooltip.push_str(contents);
                name.push_str(", ");
                name.push_str(contents);
            }
            String::new()
        } else {
            let mut members = self.members.description();
            // A chat can have no known activity while its provider reconnects.
            match self.chats.saturating_sub(self.members.agents()) {
                0 => {}
                1 => members.push_str("; 1 other chat"),
                count => members.push_str(&format!("; {count} other chats")),
            }
            if let Some(without_a_tab) = &without_a_tab {
                members.push_str("; ");
                members.push_str(without_a_tab);
            }
            members
        };
        if !self.has_panes {
            name.push_str(", no open panes");
        }
        // The members already say who is working, waiting, failed or out of
        // usage, so the attention line adds only what they don't: unread
        // news, or an agent the members leave out.
        // The line on what stopped them says some of the same again.
        let mut described = self.members.summary();
        if let Some(left) = &self.unfinished {
            described.union(left.counted);
        }
        let attention = self.attention.without(described).description();
        let scheduled = self.scheduled.as_deref().map(scheduled_line);
        let branch = self
            .branch
            .as_deref()
            .filter(|branch| {
                !branch.is_empty() && !self.title.split(" · ").any(|part| part == *branch)
            })
            .map(|branch| format!("Branch: {branch}"));
        for part in [
            Some(members.as_str()),
            branch.as_deref(),
            Some(attention.as_str()),
            self.unfinished.as_ref().map(|left| &*left.described),
            self.background.as_deref(),
        ]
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

    /// What the Attention filter lists a channel for: an agent waiting for
    /// input, a failure or a usage limit.
    fn needs_attention(&self) -> bool {
        self.attention.needs_attention()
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
            unfinished: None,
            background: None,
            last_active: None,
            branch: None,
            members: ChannelMembers::default(),
            chats,
            without_a_tab: 0,
            has_panes,
            ordinal,
            deletion: None,
            navigation_binding: None,
            folded_title: fold(&title),
            row_id: entity_id("channel.row", id),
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
    pub provider: Option<Provider>,
    pub worktree: Option<WorktreeId>,
    pub attention: AttentionSummary,
    /// The folder a pane outside every listed project runs in, which its row
    /// names in place of a checkout.
    folder: Option<PaneFolder>,
    folded_title: Box<str>,
    open_id: Id,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneFolder {
    path: PathBuf,
    name: String,
}

impl PaneFolder {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            name: String::new(),
        }
    }

    /// Names each row's folder by as much of its path as tells it from the
    /// other rows' folders, and a folder cagents made for a bot by that bot:
    /// its own name is only the bot's ID.
    fn tell_apart(rows: &mut [SidebarCard], bots: &[SidebarBot]) {
        let paths: Vec<_> = rows
            .iter()
            .filter_map(|row| Some(row.folder.as_ref()?.path.clone()))
            .collect();
        let names = cagents::folder_names::told_apart(paths.iter().map(PathBuf::as_path));
        for folder in rows.iter_mut().filter_map(|row| row.folder.as_mut()) {
            let bot = cagents::automations::folder_bot(&folder.path)
                .and_then(|id| bots.iter().find(|bot| bot.id == id));
            if let Some(name) = bot
                .map(|bot| &bot.name)
                .or_else(|| names.get(folder.path.as_path()))
            {
                folder.name.clone_from(name);
            }
        }
    }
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
            provider: None,
            worktree,
            attention,
            folder: None,
            folded_title: fold(&title),
            open_id: card_open_id(id),
            title,
        }
    }

    pub fn with_provider(mut self, provider: Option<Provider>) -> Self {
        self.provider = provider;
        self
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
            && self.provider == card.provider
            && self.worktree == card.worktree
            && self.folder.as_ref().map(|folder| &folder.path) == card.folder.as_ref()
            && self.attention == card.summary
    }

    /// How well the row matches a search: by its title, or by the checkout
    /// it runs in, as that checkout's own row would, or by its folder.
    fn search_rank(&self, project: Option<&SidebarProject>, query: &str) -> Option<usize> {
        let prepared = crate::search_match::PreparedQuery::new(query);
        self.search_rank_prepared(project, query, &prepared)
    }

    pub(super) fn search_rank_prepared(
        &self,
        project: Option<&SidebarProject>,
        query: &str,
        prepared: &crate::search_match::PreparedQuery<'_>,
    ) -> Option<usize> {
        prepared
            .score(&self.folded_title)
            .into_iter()
            .chain(
                project
                    .and_then(|project| self.checkout_row(project))
                    .and_then(|checkout| checkout.search_rank_prepared(query, prepared)),
            )
            .chain(
                self.folder_path()
                    .and_then(|path| prepared.score(&fold(&path))),
            )
            .min()
    }

    /// The bot whose own folder the pane runs in, outside every listed project.
    fn bot(&self) -> Option<uuid::Uuid> {
        cagents::automations::folder_bot(&self.folder.as_ref()?.path)
    }

    /// Where the pane runs, as its row says after its title: its checkout in
    /// `project`, or else its folder. A chat that goes by its bot has said it.
    fn place<'a>(&'a self, project: Option<&'a SidebarProject>) -> Option<&'a str> {
        match project {
            Some(project) => self.checkout(project),
            None => self
                .folder
                .as_ref()
                .map(|folder| folder.name.as_str())
                .filter(|name| self.bot().is_none() || *name != self.title),
        }
    }

    /// The whole path of the folder a pane outside every listed project runs
    /// in.
    fn folder_path(&self) -> Option<Cow<'_, str>> {
        self.folder
            .as_ref()
            .map(|folder| crate::ui_controls::display_path(&folder.path))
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
    ///
    /// Likewise a project that could not be read but still holds channels or
    /// open panes lists them, under its [`Self::read_failure`]: they are the
    /// person's work, whatever became of the folder. Its checkouts alone keep
    /// nothing worth listing, since they are what could not be read.
    pub fn stand_in(&self) -> Option<StandIn<'_>> {
        if let Some(device) = self.awaiting.as_deref() {
            let listed =
                !self.worktrees.is_empty() || !self.channels.is_empty() || !self.panes.is_empty();
            return (!listed).then_some(StandIn::Waiting(device));
        }
        if !self.channels.is_empty() || !self.panes.is_empty() {
            return None;
        }
        self.read_failure().map(StandIn::Unreadable)
    }

    /// Why the project's own read failed, which its row says with the way to
    /// read it again. `None` during an outage the window's banner names.
    pub fn read_failure(&self) -> Option<&str> {
        self.unreachable
            .as_deref()
            .filter(|_| self.awaiting.is_none())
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
            worktrees: worktrees.into(),
            primary: None,
            channels: Vec::new(),
            panes: Vec::new(),
            pull_requests,
            github_status: "GitHub has not been refreshed.".into(),
            github_ready: false,
            github_refusal: None,
            cached_display: None,
            operations: Vec::new(),
            avatar: None,
            unreachable: None,
            unreachable_detail: None,
            awaiting: None,
            reloading: false,
            pull_requests_revision: Revision::next(),
            pull_request_holds: crate::ui_controls::Holds::default(),
            chrome,
        }
    }

    /// Raw technical cause of [`Self::read_failure`], when one was captured.
    pub fn read_failure_detail(&self) -> Option<&str> {
        self.unreachable_detail
            .as_deref()
            .filter(|detail| !detail.is_empty() && self.read_failure().is_some())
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

    /// Whether a device has yet to say where this project's checkouts are. One
    /// that couldn't says so in `unreachable`.
    pub fn awaits_device_checkouts(&self) -> bool {
        self.kind == ProjectKind::Git && self.primary.is_none()
    }

    pub fn primary_worktree(&self) -> &Path {
        self.primary
            .as_deref()
            .unwrap_or_else(|| crate::workspace_model::primary_checkout(&self.repository))
    }

    pub fn is_primary_worktree(&self, path: &Path) -> bool {
        self.primary_worktree() == path
    }

    /// The main checkout's place among [`Self::worktrees`].
    fn primary_row(&self) -> Option<usize> {
        let is_primary = same_path_as(self.primary_worktree());
        self.worktrees.iter().position(|row| is_primary(&row.path))
    }

    /// How many of [`Self::worktrees`] are not the main checkout.
    fn linked_worktrees(&self) -> usize {
        self.worktrees.len() - usize::from(self.primary_row().is_some())
    }

    /// Whether the main checkout was found away from the Git directory that
    /// keys this project. Panes and rows saved before then name the key, which
    /// goes on standing for the main checkout.
    pub fn is_relocated(&self) -> bool {
        let repository = self.repository.as_path();
        self.primary
            .as_deref()
            .is_some_and(|primary| primary != repository)
            && crate::workspace_model::primary_checkout(repository) == repository
    }

    /// Whether this project's main checkout was looked for and not found, so
    /// all there is to name it is the directory holding Git's own data.
    pub fn lacks_main_checkout(&self) -> bool {
        self.kind == ProjectKind::Git && self.primary.as_ref() == Some(&self.repository)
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
        if self.primary.is_some() || self.kind == ProjectKind::Folder || checkout != self.repository
        {
            return checkout;
        }
        // Saved rows have no Git order, so one at the key itself, as of a
        // folder that became a repository, is looked for first.
        self.worktrees
            .iter()
            .find(|worktree| worktree.path == checkout)
            .or_else(|| self.worktrees.first())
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
                .map(|worktree| self.key_of(worktree))
        })
    }

    /// What names `worktree`, one of this project's.
    pub fn key_of(&self, worktree: &SidebarWorktree) -> ActiveWorktreeKey {
        ActiveWorktreeKey {
            project_id: self.id,
            worktree_id: worktree.id,
            canonical_path: worktree.path.clone(),
        }
    }

    /// Whether pull requests merge into `branch`: one is open or draft, or
    /// one merged lately, as with a branch that releases are gathered on. It
    /// goes by the last list read while GitHub gives no newer one, and nothing
    /// is known until a list names some pull request.
    pub fn pull_requests_target(&self, branch: &str) -> Option<bool> {
        let listed = self.display_pull_requests();
        (!listed.is_empty()).then(|| {
            listed.iter().any(|pull_request| {
                pull_request.base_ref == branch
                    && matches!(
                        pull_request.state,
                        Some(
                            WorktreePullRequestState::Open
                                | WorktreePullRequestState::Draft
                                | WorktreePullRequestState::Merged
                        )
                    )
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
        self.change_worktree_pull_requests(|row, _| {
            let flags = flags(row);
            (flags != (row.needs_review, row.review_requested_again)).then(|| {
                let mut row = row.clone();
                (row.needs_review, row.review_requested_again) = flags;
                row
            })
        });
    }

    /// Gives each worktree the pull request `change` makes of the one it
    /// has, told whether that is of its branch's past. Most passes find every
    /// one as it should be, and then the rows are neither borrowed to change
    /// them nor copied.
    fn change_worktree_pull_requests(
        &mut self,
        change: impl Fn(&SidebarPullRequest, bool) -> Option<SidebarPullRequest>,
    ) {
        let changed = self
            .worktrees
            .iter()
            .enumerate()
            .filter_map(|(row, worktree)| {
                let archived = worktree.archived_pull_request;
                Some((row, change(worktree.pull_request()?, archived)?, archived))
            })
            .collect::<Vec<_>>();
        for (row, pull_request, archived) in changed {
            self.worktrees[row].set_worktree_pull_request(pull_request, archived);
        }
    }

    /// Replace the listing. Worktree associations are reconciled with local Git separately.
    pub fn replace_pull_requests(&mut self, mut pull_requests: Vec<SidebarPullRequest>) {
        for row in &mut pull_requests {
            if row.read_at.is_none() && row.confirmed_at.is_none() {
                row.set_holds(
                    self.pull_request_holds,
                    self.pull_request_holds,
                    self.pull_request_holds,
                );
            }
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
        self.change_worktree_pull_requests(|row, _| {
            let mut row = row.clone();
            seen.show_sidebar(&mut row).then_some(row)
        });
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
        for row in rows
            .iter_mut()
            .filter(|row| !row.held_as(holds, holds, holds))
        {
            row.set_holds(holds, holds, holds);
            changed = true;
        }
        if changed {
            self.pull_requests_revision = Revision::next();
        }
        self.change_worktree_pull_requests(|row, _| {
            (!row.held_as(holds, holds, holds)).then(|| {
                let mut row = row.clone();
                row.set_holds(holds, holds, holds);
                row
            })
        });
    }

    /// Inspects whether every pull request the project shows already carries
    /// the holds determined at `now` by its own credential-scoped confirmation,
    /// its own checks evidence, the project's `listed_at` fallback, and the
    /// project's independent `review_confirmed_at`. Returns `(all_current,
    /// next_lapse_at)`.
    pub fn pull_requests_hold_plan(
        &self,
        now: u64,
        listed_at: Option<u64>,
        review_confirmed_at: Option<u64>,
    ) -> (bool, Option<u64>) {
        use crate::ui_controls::Holds;
        let project_holds = Holds::at(now, listed_at);
        let review_holds = Holds::at(now, review_confirmed_at);
        let mut lapse_at = Holds::next_lapse(now, listed_at);
        let mut current = self.pull_request_holds == project_holds;
        let mut inspect = |row: &SidebarPullRequest, fallback_listed_at: Option<u64>| {
            let (state_holds, checks_holds, row_review_holds, next) =
                row.hold_plan(now, fallback_listed_at, review_confirmed_at, review_holds);
            if let Some(at) = next {
                lapse_at = Some(lapse_at.map_or(at, |soonest| soonest.min(at)));
            }
            if !row.held_as(state_holds, checks_holds, row_review_holds) {
                current = false;
            }
        };
        for row in self.display_pull_requests() {
            inspect(row, listed_at);
        }
        for worktree in &self.worktrees {
            if let Some(row) = worktree.pull_request() {
                let fallback = (!worktree.archived_pull_request)
                    .then_some(listed_at)
                    .flatten();
                inspect(row, fallback);
            }
        }
        (current, lapse_at)
    }

    /// Stamps each pull request with its per-PR state hold, its own checks
    /// evidence hold, and the project's independent review-request hold at
    /// `now`.
    pub fn hold_pull_requests_at(
        &mut self,
        now: u64,
        listed_at: Option<u64>,
        review_confirmed_at: Option<u64>,
    ) {
        use crate::ui_controls::Holds;
        self.pull_request_holds = Holds::at(now, listed_at);
        let review_holds = Holds::at(now, review_confirmed_at);
        let cached = self.cached_display.as_mut().map(|cached| &mut cached.rows);
        let rows = cached.unwrap_or(&mut self.pull_requests);
        let mut changed = false;
        for row in rows.iter_mut() {
            let (state_holds, checks_holds, row_review_holds, _) =
                row.hold_plan(now, listed_at, review_confirmed_at, review_holds);
            if !row.held_as(state_holds, checks_holds, row_review_holds) {
                row.set_holds(state_holds, checks_holds, row_review_holds);
                changed = true;
            }
        }
        if changed {
            self.pull_requests_revision = Revision::next();
        }
        self.change_worktree_pull_requests(|row, archived| {
            let fallback = (!archived).then_some(listed_at).flatten();
            let (state_holds, checks_holds, row_review_holds, _) =
                row.hold_plan(now, fallback, review_confirmed_at, review_holds);
            (!row.held_as(state_holds, checks_holds, row_review_holds)).then(|| {
                let mut row = row.clone();
                row.set_holds(state_holds, checks_holds, row_review_holds);
                row
            })
        });
    }

    /// Whether the project offers its pull requests as a list: a Git project
    /// connected to GitHub whose folder can be read.
    pub fn lists_pull_requests(&self) -> bool {
        self.kind == ProjectKind::Git && self.github_ready && self.unreachable.is_none()
    }

    /// Whether its menus offer its GitHub commands, and why not.
    pub fn github_offer(&self) -> GitHubOffer {
        match self.github_refusal {
            _ if self.github_ready => GitHubOffer::Ready,
            Some(reason) => GitHubOffer::Refused(reason),
            None => GitHubOffer::Absent,
        }
    }

    /// How many of the pull requests it lists wait for the user's review;
    /// none when it lists none, since nothing would lead the user to them.
    pub fn reviews_requested(&self) -> usize {
        self.reviews_to_give().count()
    }

    /// The pull requests [`Self::reviews_requested`] counts.
    pub fn reviews_to_give(&self) -> impl Iterator<Item = &SidebarPullRequest> {
        self.display_pull_requests()
            .iter()
            .filter(|pr| self.lists_pull_requests() && pr.review_requested())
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

    /// Whether a folded query finds this row.
    pub(crate) fn matches(&self, folded_query: &str) -> bool {
        self.search_rank(folded_query).is_some()
    }

    fn search_rank(&self, query: &str) -> Option<usize> {
        let prepared = crate::search_match::PreparedQuery::new(query);
        self.search_rank_prepared(query, &prepared)
    }

    pub(super) fn search_rank_prepared(
        &self,
        query: &str,
        prepared: &crate::search_match::PreparedQuery<'_>,
    ) -> Option<usize> {
        prepared.score(&self.chrome.folded_name).or_else(|| {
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
    new_channel_id: Id,
    retry_id: Id,
    close_panes_id: Id,
    error_details_id: Id,
    /// What its heading is called. Pressing it folds, opens or reads the
    /// project again, whichever its rows call for, so the name promises none
    /// of them.
    heading_name: Box<str>,
    collapse_name: Box<str>,
    expand_name: Box<str>,
    new_channel_name: Box<str>,
}

impl ProjectChrome {
    fn new(id: ProjectId, name: &str, repository: &Path) -> Self {
        Self {
            folded_name: fold(name),
            folded_repository: fold(&repository.to_string_lossy()),
            open_id: entity_id("project.open", id),
            toggle_id: entity_id("project.toggle", id),
            new_channel_id: entity_id("project.new_channel", id),
            retry_id: entity_id("project.retry", id),
            close_panes_id: entity_id("project.close_panes", id),
            error_details_id: entity_id("project.error_details", id),
            heading_name: format!("Project {name}").into_boxed_str(),
            collapse_name: format!("Collapse {name} project").into_boxed_str(),
            expand_name: format!("Expand {name} project").into_boxed_str(),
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

impl SidebarEditor {
    /// How a menu offers the editor among other commands, where its name
    /// alone wouldn't say what choosing it does.
    pub fn open_label(&self) -> String {
        format!("Open in {}", self.name)
    }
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
    /// Confirmed unborn `HEAD` (zero commits on the checked-out branch), set
    /// only from an observed [`HeadState::Unborn`] status snapshot.
    pub unborn: bool,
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

/// How many commits a branch is ahead of its upstream and behind it, once
/// they were counted.
fn compared(tracking: &TrackingState) -> (Option<u64>, Option<u64>) {
    match tracking {
        TrackingState::Compared { ahead, behind, .. } => (Some(*ahead), Some(*behind)),
        TrackingState::NoUpstream | TrackingState::Unknown { .. } => (None, None),
    }
}

impl SidebarWorktree {
    /// See [`SidebarProject::draws_as`]. Without `status`, only what places,
    /// finds and names a pane by its checkout counts.
    fn draws_as(&self, other: &Self, status: bool) -> bool {
        let Self {
            id,
            path,
            branch,
            detached,
            unborn,
            locked,
            dirty,
            untracked_omitted,
            ahead,
            behind,
            created_at_unix_ms,
            checkout_birth_time,
            deletion,
            chrome,
            // Drawn through `chrome.pull_request`.
            head_repository: _,
            pull_request_state: _,
            archived_pull_request: _,
        } = self;
        let WorktreeChrome {
            label,
            folded_pr_title,
            accessible_name,
            tooltip,
            dirty_badge,
            pull_request,
            // Derived from the fields compared here.
            folded_label: _,
            folded_branch: _,
            folded_path: _,
            delete_name: _,
            paneless_accessible_name: _,
            description: _,
        } = chrome;
        *id == other.id
            && *path == other.path
            && *branch == other.branch
            && *detached == other.detached
            && *unborn == other.unborn
            && *created_at_unix_ms == other.created_at_unix_ms
            && *checkout_birth_time == other.checkout_birth_time
            && *deletion == other.deletion
            && *label == other.chrome.label
            && *folded_pr_title == other.chrome.folded_pr_title
            && (!status
                || *locked == other.locked
                    && *dirty == other.dirty
                    && *untracked_omitted == other.untracked_omitted
                    && *ahead == other.ahead
                    && *behind == other.behind
                    && *accessible_name == other.chrome.accessible_name
                    && *tooltip == other.chrome.tooltip
                    && *dirty_badge == other.chrome.dirty_badge
                    && match (pull_request, &other.chrome.pull_request) {
                        (Some(one), Some(other)) => one.draws_as(other),
                        (one, other) => one.is_none() && other.is_none(),
                    })
    }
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
            // With no branch to name, the name has the path.
            description: branch
                .as_ref()
                .map_or_else(Box::default, |_| path_label.into_boxed_str()),
            label: label.into_boxed_str(),
            pull_request: None,
        };

        Self {
            id,
            path,
            branch,
            detached,
            unborn: false,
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
        let (ahead, behind) = status.map_or((None, None), |status| compared(&status.tracking));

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
        row.unborn = status.is_some_and(|status| matches!(status.head, HeadState::Unborn { .. }));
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
            // They were counted for the branch it was on.
            self.ahead = None;
            self.behind = None;
            self.branch = branch;
            self.detached = record.detached;
            self.unborn = false;
            self.chrome.folded_branch = self.branch.as_deref().map(fold);
        }
        if record.head_oid.is_some() {
            self.unborn = false;
        }
        self.locked = record.lock.locked;
        self.created_at_unix_ms = record.created_at_unix_ms;
        self.checkout_birth_time = record.created_at_unix_ms;
        if let Some(status) = status {
            let changes = inspected
                .filter(|inspected| !inspected.untracked_omitted)
                .unwrap_or(status);
            self.apply_status_parts(status, changes);
        }
        self.refresh_status_chrome();
    }

    /// Apply each authoritative read, including the transition back to clean.
    pub fn apply_status(&mut self, status: &StatusSnapshot) {
        self.apply_status_parts(status, status);
    }

    /// Whether the row already shows what [`Self::apply_status`] would.
    pub fn shows_status(&self, status: &StatusSnapshot) -> bool {
        let (ahead, behind) = compared(&status.tracking);
        self.shows(
            status,
            ahead,
            behind,
            matches!(status.head, HeadState::Unborn { .. }),
        )
    }

    fn shows(
        &self,
        changes: &StatusSnapshot,
        ahead: Option<u64>,
        behind: Option<u64>,
        unborn: bool,
    ) -> bool {
        self.untracked_omitted == changes.untracked_omitted
            && self.dirty.as_ref() == Some(&changes.dirty)
            && self.ahead == ahead
            && self.behind == behind
            && self.unborn == unborn
    }

    fn apply_status_parts(&mut self, status: &StatusSnapshot, changes: &StatusSnapshot) {
        let (ahead, behind) = compared(&status.tracking);
        let unborn = matches!(status.head, HeadState::Unborn { .. });
        if self.shows(changes, ahead, behind, unborn) {
            return;
        }
        self.dirty = Some(changes.dirty.clone());
        self.untracked_omitted = changes.untracked_omitted;
        self.ahead = ahead;
        self.behind = behind;
        self.unborn = unborn;
        self.refresh_status_chrome();
    }

    /// Whether a folded query finds this row.
    #[cfg(test)]
    pub(crate) fn matches(&self, folded_query: &str) -> bool {
        self.search_rank(folded_query).is_some()
    }

    /// How well a folded query finds this row, lower first; `None` when it
    /// does not.
    pub fn search_rank(&self, query: &str) -> Option<usize> {
        let prepared = crate::search_match::PreparedQuery::new(query);
        self.search_rank_prepared(query, &prepared)
    }

    pub(super) fn search_rank_prepared(
        &self,
        query: &str,
        prepared: &crate::search_match::PreparedQuery<'_>,
    ) -> Option<usize> {
        let label = self.chrome.folded_label.as_ref();
        prepared
            .score(label)
            .into_iter()
            .chain(
                self.chrome
                    .folded_branch
                    .as_deref()
                    .filter(|branch| *branch != label)
                    .and_then(|branch| prepared.score(branch)),
            )
            .chain(
                self.chrome
                    .folded_pr_title
                    .as_deref()
                    .and_then(|title| prepared.score(title)),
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

    /// Its row's name while its project can't be read. The changes and pull
    /// request it had then may be long out of date, so it states neither.
    fn unavailable_name(&self, has_panes: bool) -> String {
        let branch = self.branch.as_deref().unwrap_or("Detached HEAD");
        let name = format!("Open worktree {}, {branch}, unavailable", self.chrome.label);
        if has_panes {
            name
        } else {
            paneless_name(&name).into_string()
        }
    }

    /// Its row's tooltip meanwhile, as [`Self::unavailable_name`] is its name.
    fn unavailable_tooltip(&self) -> String {
        format!(
            "{}\nBranch: {}\n{}",
            self.chrome.label,
            self.branch.as_deref().unwrap_or("Detached HEAD"),
            self.path.display()
        )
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
                    pr.state_words_in_sentence()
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
        let mut description = self.path.display().to_string();
        if let Some(pr) = &self.chrome.pull_request {
            let line = format!("\nPull request #{}: {}", pr.number, pr.title);
            tooltip.push_str(&line);
            description.push_str(&line);
        }
        self.chrome.tooltip = tooltip.into_boxed_str();
        self.chrome.description = description.into_boxed_str();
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

/// Presentation strings a worktree determines, built once in `SidebarWorktree::new`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeChrome {
    folded_label: Box<str>,
    folded_branch: Option<Box<str>>,
    folded_path: Box<str>,
    folded_pr_title: Option<Box<str>>,
    delete_name: Box<str>,
    label: Box<str>,
    accessible_name: Box<str>,
    /// `accessible_name` for the row with nothing open, which is most rows in
    /// a long list, built once so naming them allocates nothing per frame.
    paneless_accessible_name: Box<str>,
    tooltip: Box<str>,
    /// What `tooltip` says that `accessible_name` doesn't: where the worktree
    /// is and what its pull request is called.
    description: Box<str>,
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
    /// What a pull request's checks come to, as the board counts them. A row
    /// has no words for one that was cancelled, which has not passed, or for
    /// checks that were all skipped, which hold nothing back.
    pub fn of(pull_request: &PullRequest) -> Self {
        match pull_request.check_outcome() {
            Some(CheckOutcome::Failing | CheckOutcome::Cancelled) => Self::Failing,
            Some(CheckOutcome::Pending) => Self::Pending,
            Some(CheckOutcome::Passing | CheckOutcome::Skipped) => Self::Passing,
            None => Self::Unknown,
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

/// Cached formatted status text for an expired pull request, computed once
/// outside the render path when its hold or state transitions.
#[derive(Debug, Clone)]
struct LapsedText {
    state: Option<WorktreePullRequestState>,
    holds: crate::ui_controls::Holds,
    words: Box<str>,
    in_sentence: Box<str>,
}

/// Pure cache wrapper ignored by structural equality.
#[derive(Debug, Clone, Default)]
struct CachedLapsedText(Option<Arc<LapsedText>>);

impl PartialEq for CachedLapsedText {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CachedLapsedText {}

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
    /// When this row's own GitHub read occurred (Unix ms), which vouches for
    /// the checks and review details this row carries. Its checks can come
    /// from an earlier read than the rest, which this is then.
    pub read_at: Option<u64>,
    /// When any credential-scoped read last confirmed this pull request's
    /// lifecycle state (Unix ms), which may be newer than `read_at`.
    pub confirmed_at: Option<u64>,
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
    /// What the latest credential-scoped read still vouches for of this pull
    /// request's lifecycle state. See [`SidebarProject::hold_pull_requests_at`].
    pub holds: crate::ui_controls::Holds,
    /// What this row's own read still vouches for of its checks.
    pub checks_holds: crate::ui_controls::Holds,
    /// What the review-request scanner's last successful read still vouches
    /// for of its review-request indicator.
    pub review_holds: crate::ui_controls::Holds,
    lapsed_text: CachedLapsedText,
}

/// How much a pull request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullRequestSize {
    pub additions: u64,
    pub deletions: u64,
    pub files: Option<u64>,
}

impl SidebarPullRequest {
    /// Whether a worktree row draws both alike. When each was read is not
    /// drawn; that a read has lapsed is, through the holds.
    fn draws_as(&self, other: &Self) -> bool {
        let Self {
            number,
            title,
            url,
            draft,
            checks,
            state,
            needs_review,
            review_requested_again,
            holds,
            checks_holds,
            review_holds,
            head_ref: _,
            head_repository: _,
            author: _,
            head_oid: _,
            reader: _,
            read_at: _,
            confirmed_at: _,
            base_ref: _,
            updated_at_unix_ms: _,
            review: _,
            merges_cleanly: _,
            size: _,
            lapsed_text: _,
        } = self;
        *number == other.number
            && *title == other.title
            && *url == other.url
            && *draft == other.draft
            && *checks == other.checks
            && *state == other.state
            && *needs_review == other.needs_review
            && *review_requested_again == other.review_requested_again
            && *holds == other.holds
            && *checks_holds == other.checks_holds
            && *review_holds == other.review_holds
    }
}

impl SidebarPullRequest {
    /// Read with the credentials and timestamp of `read`.
    pub fn read_by(self, read: Option<crate::work::Read>) -> Self {
        let confirmed_at = read.map(|read| read.at_unix_ms);
        Self {
            reader: read.map(|read| read.reader),
            read_at: confirmed_at.map(|at| self.read_at.map_or(at, |checks| checks.min(at))),
            confirmed_at,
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
            read_at: None,
            confirmed_at: None,
            base_ref: String::new(),
            updated_at_unix_ms: None,
            review: None,
            merges_cleanly: None,
            size: None,
            holds: crate::ui_controls::Holds::default(),
            checks_holds: crate::ui_controls::Holds::default(),
            review_holds: crate::ui_controls::Holds::default(),
            lapsed_text: CachedLapsedText::default(),
        }
    }

    pub fn from_github(project_id: ProjectId, pull_request: &PullRequest) -> Self {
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
            CheckStatus::of(pull_request),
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
        row.read_at = pull_request.checks_read_at;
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

    /// When this pull request's lifecycle state was last confirmed, falling
    /// back to `project_listed_at` only when the row has no per-read timestamp.
    pub fn state_confirmed_at(&self, project_listed_at: Option<u64>) -> Option<u64> {
        self.confirmed_at.or(self.read_at).or(project_listed_at)
    }

    /// When this pull request's own checks and review evidence were last read,
    /// falling back to `project_listed_at` only when the row has no per-read
    /// timestamp.
    pub fn checks_confirmed_at(&self, project_listed_at: Option<u64>) -> Option<u64> {
        self.read_at.or(project_listed_at)
    }

    fn held_as(
        &self,
        holds: crate::ui_controls::Holds,
        checks_holds: crate::ui_controls::Holds,
        review_holds: crate::ui_controls::Holds,
    ) -> bool {
        self.holds == holds
            && self.checks_holds == checks_holds
            && self.review_holds == review_holds
            && (!self.state_lapsed()
                || self
                    .lapsed_text
                    .0
                    .as_ref()
                    .is_some_and(|cached| cached.state == self.state && cached.holds == self.holds))
    }

    fn set_holds(
        &mut self,
        holds: crate::ui_controls::Holds,
        checks_holds: crate::ui_controls::Holds,
        review_holds: crate::ui_controls::Holds,
    ) {
        self.holds = holds;
        self.checks_holds = checks_holds;
        self.review_holds = review_holds;
        self.refresh_lapsed_text();
    }

    pub(crate) fn refresh_lapsed_text(&mut self) {
        if self.state_lapsed() {
            let current = self
                .lapsed_text
                .0
                .as_ref()
                .is_some_and(|cached| cached.state == self.state && cached.holds == self.holds);
            if !current {
                self.lapsed_text.0 = Some(Arc::new(LapsedText {
                    state: self.state,
                    holds: self.holds,
                    words: self.holds.lapsed_words(self.state).into_boxed_str(),
                    in_sentence: self
                        .holds
                        .lapsed_words_in_sentence(self.state)
                        .into_boxed_str(),
                }));
            }
        } else {
            self.lapsed_text.0 = None;
        }
    }

    fn hold_plan(
        &self,
        now: u64,
        fallback_listed_at: Option<u64>,
        review_confirmed_at: Option<u64>,
        review_holds: crate::ui_controls::Holds,
    ) -> (
        crate::ui_controls::Holds,
        crate::ui_controls::Holds,
        crate::ui_controls::Holds,
        Option<u64>,
    ) {
        use crate::ui_controls::Holds;
        let state_at = self.state_confirmed_at(fallback_listed_at);
        let checks_at = self.checks_confirmed_at(fallback_listed_at);
        let state_holds = Holds::at(now, state_at);
        let checks_holds = Holds::at(now, checks_at);
        let row_review_holds = if self.needs_review {
            review_holds
        } else {
            state_holds
        };
        let next_for = |at: Option<u64>| match self.state {
            Some(state) => {
                let until = state.holds_until(at);
                (until > now && until != u64::MAX).then_some(until)
            }
            None => Holds::next_lapse(now, at),
        };
        let mut next = next_for(state_at);
        if !self.is_terminal()
            && self.checks != CheckStatus::Unknown
            && let Some(at) = next_for(checks_at)
        {
            next = Some(next.map_or(at, |soonest| soonest.min(at)));
        }
        if self.needs_review
            && !self.is_terminal()
            && let Some(at) = next_for(review_confirmed_at)
        {
            next = Some(next.map_or(at, |soonest| soonest.min(at)));
        }
        (state_holds, checks_holds, row_review_holds, next)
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
    /// what it was and when GitHub last said so. Cached outside the render
    /// path so expired rows do not format timestamps on every frame.
    pub fn state_words(&self) -> Cow<'_, str> {
        match self.shown_state() {
            Some(WorktreePullRequestState::Open) => Cow::Borrowed("Open pull request"),
            Some(WorktreePullRequestState::Draft) => Cow::Borrowed("Draft pull request"),
            Some(WorktreePullRequestState::Merged) => Cow::Borrowed("Merged pull request"),
            Some(WorktreePullRequestState::Closed) => Cow::Borrowed("Closed pull request"),
            None if self.state_lapsed() => match &self.lapsed_text.0 {
                Some(cached) if cached.state == self.state && cached.holds == self.holds => {
                    Cow::Borrowed(&cached.words)
                }
                _ => Cow::Owned(self.holds.lapsed_words(self.state)),
            },
            None => Cow::Borrowed("Pull request status"),
        }
    }

    /// The same status phrased in lowercase for an accessible sentence, such as
    /// `open as of Dec 9 at 14:05, not confirmed since`. Cached outside the
    /// render path.
    pub fn state_words_in_sentence(&self) -> Cow<'_, str> {
        match self.shown_state() {
            Some(state) => Cow::Borrowed(state.label_in_sentence()),
            None if self.state_lapsed() => match &self.lapsed_text.0 {
                Some(cached) if cached.state == self.state && cached.holds == self.holds => {
                    Cow::Borrowed(&cached.in_sentence)
                }
                _ => Cow::Owned(self.holds.lapsed_words_in_sentence(self.state)),
            },
            None => Cow::Borrowed("unknown state"),
        }
    }

    // Keep the last remote facts for a later refresh or reopening, but do not
    // present them as outstanding work after the pull request has finished,
    // or as current once no recent read confirms them.
    pub fn review_requested(&self) -> bool {
        let state = self.state.unwrap_or(WorktreePullRequestState::Open);
        self.needs_review
            && !self.is_terminal()
            && !self.state_lapsed()
            && self.review_holds.shows(state)
    }

    pub fn active_checks(&self) -> Option<CheckStatus> {
        let state = self.state.unwrap_or(WorktreePullRequestState::Open);
        (!self.is_terminal() && !self.state_lapsed() && self.checks_holds.shows(state))
            .then_some(self.checks)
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
    at_least: bool,
}

impl RowCount {
    /// A count of rows this application holds all of.
    const fn exact(value: usize) -> Self {
        Self {
            value,
            at_least: false,
        }
    }

    /// A lower-bound count when streaming stopped at an output cap (`N+`).
    const fn at_least(value: usize) -> Self {
        Self {
            value,
            at_least: true,
        }
    }
}

impl From<usize> for RowCount {
    fn from(value: usize) -> Self {
        Self::exact(value)
    }
}

impl std::fmt::Display for RowCount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.at_least {
            write!(formatter, "{}+", self.value)
        } else {
            write!(formatter, "{}", self.value)
        }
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

impl ActiveWorktreeKey {
    /// The project no folder outside Projects has.
    const NO_PROJECT: ProjectId = ProjectId::from_uuid(uuid::Uuid::nil());

    /// What names `folder`, which Projects doesn't list, so that its files
    /// are read and shown as a folder project's are. It is this run's alone:
    /// never save it.
    pub fn outside_projects(folder: PathBuf) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        // Rows are told apart by their worktree's id, so two such folders
        // open at once need one each.
        let mut hasher = DefaultHasher::new();
        folder.hash(&mut hasher);
        Self {
            project_id: Self::NO_PROJECT,
            worktree_id: WorktreeId::from_uuid(uuid::Uuid::from_u64_pair(0, hasher.finish())),
            canonical_path: folder,
        }
    }

    /// Whether this names a folder Projects doesn't list; see
    /// [`Self::outside_projects`].
    pub fn is_outside_projects(&self) -> bool {
        self.project_id == Self::NO_PROJECT
    }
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
    pub fn path(&self) -> Option<&Path> {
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
    /// What was put aside, which every worktree of the repository shares.
    Stashes,
}

impl PanelSection {
    pub const ALL: [Self; 5] = [
        Self::Conflicts,
        Self::Staged,
        Self::Unstaged,
        Self::Untracked,
        Self::Stashes,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Conflicts => "Conflicts",
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
            Self::Stashes => "Stashes",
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
    /// Stashes are no change of this worktree, so they wait to be asked for.
    fn expanded_by_default(self) -> bool {
        self != Self::Stashes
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
            Self::Changes => "Changes",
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
    /// Undoing a discard, or the choice of a conflict's side.
    RestoreDiscarded,
    /// Keeping one side of a conflicted file.
    ResolveConflict,
    Commit,
    Push,
    /// Reading what the remote holds, without changing the branch.
    Fetch,
    /// Fetching, then joining the branch with its upstream.
    Pull,
    /// Abandoning a merge, rebase, cherry-pick or revert.
    Abort,
    /// Resuming a rebase, cherry-pick or revert sequence.
    Continue,
    /// Dropping a cherry-pick, revert or rebase step with nothing to commit.
    Skip,
    /// Putting every change aside.
    Stash,
    /// Taking a stash back.
    RestoreStash,
    /// Deleting a stash.
    DropStash,
    /// Adding a path to `.gitignore`.
    AddToGitignore,
}

impl MutationKind {
    fn progress_label(self) -> &'static str {
        match self {
            Self::Stage => "Staging…",
            Self::Unstage => "Unstaging…",
            Self::Discard => "Discarding…",
            Self::RestoreDiscarded => "Restoring…",
            Self::ResolveConflict => "Resolving…",
            Self::Commit => "Committing…",
            Self::Push => "Pushing…",
            Self::Fetch => "Fetching…",
            Self::Pull => "Pulling…",
            Self::Abort => "Aborting…",
            Self::Continue => "Continuing…",
            Self::Skip => "Skipping…",
            Self::Stash => "Stashing…",
            Self::RestoreStash => "Restoring…",
            Self::DropStash => "Deleting…",
            Self::AddToGitignore => "Adding to .gitignore…",
        }
    }
}

impl MutationKind {
    /// Whether stage and unstage clicks can wait behind it: it leaves the
    /// rows they were made on as they are.
    pub fn queues_index_changes(self) -> bool {
        matches!(self, Self::Stage | Self::Unstage | Self::Push | Self::Fetch)
    }

    /// Whether it replaces files in the worktree, which must not be edited
    /// meanwhile and are read again afterwards. A pull is not one: it can wait
    /// minutes on its remote, and an open file it changes is read again when
    /// that happens.
    pub fn rewrites_files(self) -> bool {
        matches!(
            self,
            Self::Discard
                | Self::RestoreDiscarded
                | Self::ResolveConflict
                | Self::Stash
                | Self::RestoreStash
        )
    }

    /// Whether it runs the repository's hooks or filters, or waits on a
    /// remote, so that it has no time limit and can be cancelled instead.
    pub fn runs_long(self) -> bool {
        matches!(
            self,
            Self::Commit
                | Self::Push
                | Self::Fetch
                | Self::Pull
                | Self::Continue
                | Self::Skip
                | Self::Stash
                | Self::RestoreStash
        )
    }
}

/// How long the running mutation has kept the user waiting, which decides
/// whether the panel spells out what it is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MutationWait {
    /// Most finish before anything could be read or pressed.
    #[default]
    Brief,
    /// `cancellable` where this window can stop it: Git on another device
    /// runs to its end.
    Long { cancellable: bool },
    /// The user cancelled it, and Git has not stopped yet.
    Cancelling,
}

/// What went wrong with the last mutation, as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationProblem {
    pub headline: String,
    /// Why, in a few lines; empty when the headline says everything.
    pub cause: String,
    /// Everything Git printed, when `cause` leaves some out.
    pub output: Option<String>,
    /// The remote refused a push because it has commits the branch doesn't,
    /// so pulling them in is the way on.
    pub behind: bool,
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
        extra_changed_files: u32,
    },
    /// Deleting a stash and the changes in it.
    DropStash {
        key: ActiveWorktreeKey,
        stash: Stash,
    },
}

impl GitConfirmation {
    pub fn key(&self) -> &ActiveWorktreeKey {
        match self {
            Self::StageConflictMarkers { key, .. }
            | Self::AbortOperation { key, .. }
            | Self::DropStash { key, .. } => key,
        }
    }

    /// The question that asks it, which decides where the keyboard starts.
    pub fn question(&self) -> crate::question::Question {
        match self {
            Self::StageConflictMarkers { .. } => crate::question::Question::StageConflictMarkers,
            Self::AbortOperation { .. } => crate::question::Question::AbortGitOperation,
            Self::DropStash { .. } => crate::question::Question::DeleteStash,
        }
    }

    /// The control it opens with keyboard focus on.
    pub fn initial_focus(&self) -> widget::Id {
        self.question()
            .initial_focus(git_confirmation_cancel_id(), git_confirmation_confirm_id())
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
            Self::AbortOperation { key, kind, .. } => SidebarAction::ConfirmAbortOperation {
                key: key.clone(),
                kind: *kind,
            },
            Self::DropStash { key, stash } => SidebarAction::ConfirmDropStash {
                key: key.clone(),
                stash: stash.oid.clone(),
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

mod source_control_model;
#[allow(unused_imports)]
use source_control_model::*;
#[allow(unused_imports)]
pub use source_control_model::{
    BranchChangeRow, BranchChanges, BranchChangesModel, ChangeGroup, ChangeRow, CommitChanges,
    CommitRow, FileRow, FileSearch, FileTree, FolderListing, PublishDraft, ReviewEntry, ReviewFile,
    ReviewPosition, ReviewScope, SourceControlModel, TreeGitStatus,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum FileListMode {
    #[default]
    Tree,
    Flat,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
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
    /// Whether the user opened the Attention list's Working section. Views
    /// saved while it started open hold `in_progress_collapsed`, which says
    /// `false` whether or not anyone chose it, so it is not read.
    #[serde(default)]
    in_progress_open: bool,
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
    /// What this draft amends, while Amend is ticked.
    amended: Option<AmendedCommit>,
}

impl CommitDraft {
    /// Whether it holds the person's own words, rather than nothing or a
    /// message still as it was read from Git.
    fn is_written(&self) -> bool {
        let read_from_git = self
            .adopted
            .as_ref()
            .is_some_and(|(_, revision)| *revision == self.revision)
            || self
                .amended
                .as_ref()
                .is_some_and(|amended| amended.revision == Some(self.revision));
        !self.message.is_empty() && !read_from_git
    }
}

/// The commit an amending draft replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AmendedCommit {
    /// The last commit when the draft was begun for it. A message written for
    /// this one must not end up on another.
    head: String,
    /// The revision the draft took this commit's own message at: a draft
    /// still there holds Git's text rather than the user's.
    revision: Option<u64>,
    /// Its message couldn't be read, and is worth asking for again.
    unread: bool,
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
    /// The listed project the pane is in, if exactly one holds it.
    project: Option<ProjectId>,
    worktree: Option<WorktreeId>,
    /// Where a pane outside every listed project runs.
    folder: Option<PathBuf>,
    terminal: bool,
    provider: Option<Provider>,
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
    /// The checkouts the fold placed cards in. Other attention folds over the
    /// same ones, so the next fold keeps them.
    roots: ListedRoots,
    /// Specific cards whose attention changed since the last fold, or `None`
    /// when a global invalidation requires a full refold.
    dirty_cards: Option<Vec<CardId>>,
    /// The previous [`ProjectedAttention`] preserved across single-card
    /// invalidations so [`SidebarState::refresh_attention_projection`] can
    /// patch channeled cards in O(1) without refolding the entire workspace.
    stale_projected: Option<ProjectedAttention>,
    /// Open cards that live in exactly one listed project's channel and whose
    /// conversation appears in no other open card. Changes to only these cards
    /// can be patched into `owners` and `ProjectedAttention` without refolding.
    channeled_unique: HashMap<CardId, (attention_inputs::Conversation, ProjectId, ChannelId)>,
}
impl PartialEq for AttentionProjection {
    fn eq(&self, other: &Self) -> bool {
        self.dirty == other.dirty
            && self.owners == other.owners
            && self.cards == other.cards
            && self.card_rows == other.card_rows
            && self.roots == other.roots
    }
}
impl Eq for AttentionProjection {}

impl AttentionProjection {
    fn reuse_workspace_inputs(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        bots: &attention_inputs::BotPlaces,
    ) -> bool {
        if self.source.as_ptr() == Arc::as_ptr(durable) {
            return true;
        }
        if !self.inputs.describes(durable, bots) {
            return false;
        }
        self.source = Arc::downgrade(durable);
        true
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
    /// Whether the main sidebar is switched into Bot Mode (replacing the
    /// Projects list in place with the full filterable Bots list).
    bot_mode: bool,
    /// Whether the Bots section above Projects is collapsed in normal mode.
    bots_collapsed: bool,
    /// Filter query inside Bot Mode.
    bot_query: String,
    bot_search_open: bool,
    collapsed_projects: BTreeSet<ProjectId>,
    sidebar_worktrees: crate::settings::SidebarWorktrees,
    worktree_display_overrides: BTreeMap<ProjectId, crate::settings::SidebarWorktrees>,
    /// Whether the sidebar's checkouts are withheld, as they are while their
    /// experiment is off: every project lists its panes, whatever mode the
    /// settings hold, and nothing offers to show checkouts.
    checkouts_withheld: bool,
    expanded_worktree_groups: BTreeSet<ProjectId>,
    /// Whether the Attention list's Working section is unfolded. It starts
    /// folded.
    in_progress_open: bool,
    /// Whether the window shows its workspace of slots, so a row can be
    /// opened in a new one.
    workspace_slots: bool,
    /// The channels some of whose chats go on without a tab in this window.
    closed_tabs: BTreeSet<ChannelId>,
    selection: Option<SidebarSelection>,
    /// The worktree focus names, which the list draws as current. It is the
    /// panel's worktree unless [`SidebarState::pin_panel_worktree`] binds the
    /// panel to another one.
    followed_worktree: Option<ActiveWorktreeKey>,
    channel_selected: bool,
    /// Whether the window is among the bots, whose own row says so. None of
    /// the projects' does.
    among_bots: bool,
    worktree_sort: crate::settings::WorktreeSort,
    hide_worktree_changes_icons: bool,
    worktree_attention: BTreeMap<(ProjectId, WorktreeId), AttentionSummary>,
    raw_project_attention: BTreeMap<ProjectId, AttentionSummary>,
    /// The requests of each project that wait for the user's approval with no
    /// open pane to show them, oldest first.
    project_requests: BTreeMap<ProjectId, Vec<ProjectRequest>>,
    /// The bots of each listed project that has any, in the order their rows
    /// take.
    project_bots: Arc<BTreeMap<ProjectId, Vec<SidebarBot>>>,
    /// Clean display maps from the latest [`AttentionProjection`]; `None`
    /// while no clean projection is available.
    projected_attention: Option<ProjectedAttention>,
    /// Rows read, or whose waiting agent or bot carried on, while the
    /// Attention filter listed them, with how each was dealt with. They stay listed,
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
    row_schedules: BTreeMap<ChatRow, Arc<str>>,
    /// What each row outside the channels says its stopped chats left
    /// unfinished. A row reads it with one lookup.
    row_unfinished: BTreeMap<ChatRow, Unfinished>,
    /// What each row outside the channels says its resting chats left
    /// running; see [`background_line`].
    row_backgrounds: BTreeMap<ChatRow, Arc<str>>,
    /// When the chats of each row outside the channels were last at work, in
    /// Unix milliseconds, once none is.
    row_last_active: BTreeMap<ChatRow, u64>,
    /// Which pane's row a menu is about; see [`SidebarState::pane_menu`].
    pane_menu: crate::interaction::MenuSubject<CardId>,
    /// Worktrees holding at least one open pane. Derived by the application
    /// after its updates, never while drawing, so each row's read is one
    /// lookup however many cards are open.
    worktrees_with_panes: BTreeSet<(ProjectId, WorktreeId)>,
    /// Projects that can't be read and have panes open, which they offer to
    /// close.
    unreadable_with_panes: BTreeSet<ProjectId>,
    /// Unreadable projects whose raw technical-error details disclosure is open.
    expanded_error_details: BTreeSet<ProjectId>,
    /// Unavailable shared projects whose technical-error details disclosure is open.
    expanded_unavailable_details: BTreeSet<PathBuf>,
}

impl NavigationListState {
    fn project_error_details_open(&self, project: ProjectId) -> bool {
        self.expanded_error_details.contains(&project)
    }

    fn unavailable_error_details_open(&self, repository: &Path) -> bool {
        self.expanded_unavailable_details.contains(repository)
    }

    fn project_has_open_panes(&self, project: &SidebarProject) -> bool {
        self.unreadable_with_panes.contains(&project.id)
    }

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
    /// list one needing the user, kept there, or at work under Working.
    fn draws_pane(&self, project: &SidebarProject, card: &SidebarCard) -> bool {
        self.lists_panes(project)
            || (self.filter == SidebarFilter::Attention
                && (self.lists_card(card)
                    || card.attention.only_in_progress()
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

    /// How many selected checkouts a deletion of the selection leaves out: a
    /// project's main one, and every one of a project that could not be read.
    fn selected_undeletable(&self, projects: &[SidebarProject]) -> usize {
        self.rows.worktrees_where(|id, worktree| {
            projects
                .iter()
                .find(|project| project.id == id)
                .is_some_and(|project| {
                    project.read_failure().is_some()
                        || primary_worktree_id(project) == Some(worktree)
                })
        })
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

    /// The checkouts whose rows the list draws, scrolled into view or not,
    /// found without asking of each one where a folded group draws two of a
    /// thousand. The compact rail counts the rows it leaves out for having no
    /// news. Hidden checkouts stay hidden even when selected: the row of the
    /// pane in focus, or else the project's, says where the user is.
    fn drawn_worktrees<'a>(
        &self,
        project: &'a SidebarProject,
        compact: bool,
    ) -> Vec<&'a SidebarWorktree> {
        let query = project_filter_query(self, compact);
        if !query.is_empty() {
            let prepared = crate::search_match::PreparedQuery::new(&query);
            let whole = project.search_rank_prepared(&query, &prepared).is_some();
            return self
                .drawn_worktrees_ranked_sorted(project, &query, &prepared, whole)
                .0;
        }
        self.drawn_unfiltered_worktrees(project)
    }

    fn drawn_unfiltered_worktrees<'a>(
        &self,
        project: &'a SidebarProject,
    ) -> Vec<&'a SidebarWorktree> {
        use crate::settings::SidebarWorktrees;
        if self.filter != SidebarFilter::All
            || !self.shows_checkouts(project.id)
            || project.stand_in().is_some()
            || !self.project_expanded(project.id)
        {
            return Vec::new();
        }
        if self.worktree_display(project.id) == SidebarWorktrees::Expanded
            || self.worktree_group_expanded(project)
        {
            return project.worktrees.iter().collect();
        }
        let primary = project.primary_row();
        let selected = self
            .selected_worktree(project)
            .and_then(|id| project.worktrees.iter().position(|row| row.id == id))
            .filter(|selected| primary != Some(*selected));
        [primary, selected]
            .into_iter()
            .flatten()
            .map(|row| &project.worktrees[row])
            .collect()
    }

    fn drawn_unfiltered_worktrees_in_display_order<'a>(
        &self,
        project: &'a SidebarProject,
    ) -> Vec<&'a SidebarWorktree> {
        use crate::settings::SidebarWorktrees;
        if self.filter != SidebarFilter::All
            || !self.shows_checkouts(project.id)
            || project.stand_in().is_some()
            || !self.project_expanded(project.id)
        {
            return Vec::new();
        }
        if self.worktree_display(project.id) == SidebarWorktrees::Expanded
            || self.worktree_group_expanded(project)
        {
            return chrome::all_worktrees_in_display_order(project, self.worktree_sort);
        }
        // Collapsed group draws at most `[primary, selected]`, which is already
        // in display order because the primary checkout is pinned first.
        let primary = project.primary_row();
        let selected = self
            .selected_worktree(project)
            .and_then(|id| project.worktrees.iter().position(|row| row.id == id))
            .filter(|selected| primary != Some(*selected));
        [primary, selected]
            .into_iter()
            .flatten()
            .map(|row| &project.worktrees[row])
            .collect()
    }

    fn drawn_worktrees_ranked_sorted<'a>(
        &self,
        project: &'a SidebarProject,
        query: &str,
        prepared: &crate::search_match::PreparedQuery<'_>,
        project_matches: bool,
    ) -> (Vec<&'a SidebarWorktree>, Vec<usize>) {
        if self.filter != SidebarFilter::All
            || !self.shows_checkouts(project.id)
            || project.stand_in().is_some()
        {
            return (Vec::new(), Vec::new());
        }
        let selected = self.selected_worktree(project);
        // What a search finds shows even in a folded project.
        chrome::rank_worktrees_in_display_order(
            project,
            self.worktree_sort,
            query,
            prepared,
            selected,
            project_matches,
        )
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

    /// What the project's linked worktrees ask for together.
    ///
    /// A repository can list thousands of worktrees and only a few have
    /// anything to say, so each is looked up among those few.
    fn grouped_attention(&self, project: &SidebarProject) -> AttentionSummary {
        let primary = primary_worktree_id(project);
        let first = WorktreeId::from_uuid(uuid::Uuid::nil());
        let speaking: Vec<(WorktreeId, AttentionSummary)> = self
            .worktree_attention_map()
            .range((project.id, first)..)
            .take_while(|((owner, _), _)| *owner == project.id)
            .filter(|((_, worktree), _)| Some(*worktree) != primary)
            .map(|((_, worktree), summary)| (*worktree, *summary))
            .collect();
        let mut summary = AttentionSummary::default();
        if speaking.is_empty() {
            return summary;
        }
        for worktree in &project.worktrees {
            if let Ok(at) = speaking.binary_search_by_key(&worktree.id, |(id, _)| *id) {
                summary.add(speaking[at].1);
            }
        }
        summary
    }

    /// Whether a search query narrows the list. Attention is not counted;
    /// its toggle stays in the header whether or not the search shows.
    fn has_search_query(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Whether the held list kept `row` in its Working section.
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
                .get(&ChatRow::Worktree(project, worktree))
                .cloned(),
            unfinished: self
                .row_unfinished
                .get(&ChatRow::Worktree(project, worktree))
                .cloned(),
            background: self
                .row_backgrounds
                .get(&ChatRow::Worktree(project, worktree))
                .cloned(),
            last_active: self.row_last_active(ChatRow::Worktree(project, worktree)),
            picked: self
                .rows
                .contains(SelectionRow::Worktree(project, worktree)),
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
    /// news to show, so its work still shows: it never moves to Working.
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

    /// How the Attention filter lists the row of a project's bot.
    fn bot_listing(&self, bot: &SidebarBot) -> Listing {
        match self.kept_in_attention(SelectionRow::Bot(bot.id)) {
            Some(kept) if !bot.needs_attention() => kept,
            _ => Listing::Live,
        }
    }

    /// Whether the Attention list names `bot` under its project.
    fn lists_bot(&self, bot: &SidebarBot) -> bool {
        let row = SelectionRow::Bot(bot.id);
        self.held_in_list(
            row,
            bot.needs_attention() || self.retained_in_attention(row),
            bot.asks(),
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
    /// stays, and one held in Working keeps its slot there, whatever its
    /// agent has done since. A row whose agent `asks` the user for something
    /// joins at once: a new approval or question must not wait for the
    /// pointer. Other news, such as an unread reply, waits for the pointer to
    /// leave, since the list is ordered by place rather than arrival and it
    /// would otherwise land above the row under the pointer and push it down
    /// (#4770); the header's attention control counts it meanwhile.
    fn held_in_list(&self, row: SelectionRow, live: bool, asks: bool) -> bool {
        match self.list_hold.get() {
            // A folded Working section shows no slot to keep.
            Some(hold) => {
                hold.listed.contains(&row)
                    || (live
                        && asks
                        && (!self.in_progress_open || !hold.in_progress.contains(&row)))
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

    fn row_schedule(&self, row: ChatRow) -> Option<&str> {
        self.row_schedules.get(&row).map(AsRef::as_ref)
    }

    /// What `row`'s stopped chats left unfinished, if anything.
    fn row_unfinished(&self, row: ChatRow) -> Option<&Unfinished> {
        self.row_unfinished.get(&row)
    }

    /// When `row`'s chats were last at work, once none is.
    fn row_last_active(&self, row: ChatRow) -> Option<u64> {
        self.row_last_active.get(&row).copied()
    }

    /// What `row`'s resting chats left running, if anything.
    fn row_background(&self, row: ChatRow) -> Option<&str> {
        self.row_backgrounds.get(&row).map(AsRef::as_ref)
    }

    /// Whether `row` can be opened in a new slot now: a channel or pane,
    /// each of which names the pane the slot would show, while the
    /// workspace shows.
    fn opens_in_new_slot(&self, row: SelectionRow) -> bool {
        self.workspace_slots && matches!(row, SelectionRow::Channel(_) | SelectionRow::Card(_))
    }

    /// What the row of `channel` shows and offers now.
    fn channel_offers(&self, channel: ChannelId) -> ChannelOffers {
        ChannelOffers {
            new_slot: self.opens_in_new_slot(SelectionRow::Channel(channel)),
            closed_tabs: self.closed_tabs.contains(&channel),
            picked: self.rows.contains(SelectionRow::Channel(channel)),
        }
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

    /// The project's requests that no open pane shows, each a row under its
    /// header whether or not the project is folded.
    fn project_requests(&self, project: ProjectId) -> &[ProjectRequest] {
        self.project_requests
            .get(&project)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The bots that work in `project`.
    fn project_bots(&self, project: ProjectId) -> &[SidebarBot] {
        self.project_bots
            .get(&project)
            .map(Vec::as_slice)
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
        if self.among_bots {
            return None;
        }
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

/// What the strip above the list counts, each conversation once: those that
/// ask the person something, those that did when their connection dropped and
/// need refreshing, and those that failed and were not dealt with since.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecisionSummary {
    pub pending: usize,
    pub needs_refresh: usize,
    pub failed: usize,
}

impl DecisionSummary {
    fn bar(self) -> HeldDecisionBar {
        HeldDecisionBar {
            decisions: self.pending > 0 || self.needs_refresh > 0,
            failed: self.failed > 0,
            has_caption: self.needs_refresh > 0,
        }
    }
}

/// What the strip above the list lays out; see
/// [`SidebarState::decision_bar`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct HeldDecisionBar {
    pub(super) decisions: bool,
    pub(super) failed: bool,
    pub(super) has_caption: bool,
}

impl HeldDecisionBar {
    pub(super) fn shown(self) -> bool {
        self.decisions || self.failed
    }
}

/// What the user opened, folded and picked in the panel for one worktree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct WorktreeView {
    /// Sections toggled away from their default. Storing the toggles rather
    /// than the open set keeps `default()` meaningful: `Changes` starts open
    /// and the rest start closed.
    toggled_sections: BTreeSet<PanelSection>,
    files_query: String,
    files_filter_open: bool,
    files_page: usize,
    /// File-tree folders the user opened. Everything else renders collapsed,
    /// so a fresh worktree shows its top level and loading a whole project
    /// tree stays cheap.
    expanded_directories: BTreeSet<RepoPath>,
    /// Which view of the Git panel is showing.
    changes_tab: ChangesTab,
    /// Whether `changes_tab` is settled: chosen by the user, or picked once
    /// from the first read. Until then the first read picks it; see
    /// [`SidebarState::settle_changes_tab`].
    changes_tab_settled: bool,
    /// Whether the user chose `changes_tab`, which is the only pick kept.
    changes_tab_chosen: bool,
    /// Change review starts open; only folders the user folded are stored.
    collapsed_change_directories: BTreeMap<ChangeTreeScope, BTreeSet<RepoPath>>,
    panel_selection: Option<PanelSelection>,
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
    /// Chats whose last run went wrong, until they are tried again, carry
    /// on or are marked as done. The background service keeps them, so they
    /// outlast reading, this window and a restart.
    failures: BTreeMap<CardId, Failure>,
    /// Cards whose agent asked for scheduled work the user has not decided.
    approval_requests: BTreeSet<CardId>,
    /// Browser panes out of view whose page waits for an answer.
    page_dialogs: BTreeSet<CardId>,
    /// Cards whose agent goes on by itself once its account has usage again.
    /// The background service keeps the wait, so it outlasts the process that
    /// met the limit.
    usage_waits: BTreeSet<CardId>,
    /// Cards whose agent was asked to stop the turn it works on.
    stopping: BTreeSet<CardId>,
    agent_activity: BTreeMap<CardId, PaneActivity>,
    decisions: DecisionSummary,
    /// Whether the pointer is over the list, as the list last heard. Outside
    /// `nav`, so its coming and going alone draws no row again.
    list_hovered: bool,
    /// Keeps the strip's parts and height frozen while the pointer rests on
    /// the list so rows below never shift.
    held_decision_bar: Option<HeldDecisionBar>,
    /// How many automations the system paused until the user acts on them,
    /// such as when their project closed or a precheck stopped them, and how
    /// many of their runs failed out of sight. Automations counts them, since
    /// no channel row can, and its list and Run history say which.
    automation_attention: usize,
    /// A press asked to fold Working, and the fold waits on a probe of
    /// where keyboard focus is; see [`Self::toggle_in_progress`].
    in_progress_fold_pending: bool,
    /// The pane workspace focus names, as the application last reported it.
    focused_card: Option<CardId>,
    /// The pane row the Attention list draws as current: the row of the
    /// focused pane's conversation, when the last projection gave it one.
    followed_card: Option<CardId>,
    active_worktree: Option<ActiveWorktreeKey>,
    /// How the panel shows `active_worktree`.
    worktree_view: WorktreeView,
    /// How the worktrees shown before it were left, latest last, so going
    /// back to one finds it the same.
    parked_views: VecDeque<(PathBuf, WorktreeView)>,
    /// A worktree the panel shows in place of the one focus names, such as
    /// the one chosen in the context inspector.
    panel_pin: Option<ActiveWorktreeKey>,
    /// Compact mode only: whether the source-control popover is showing.
    panel_open: bool,
    /// Whether a failed Git command's whole output is spelled out beneath it.
    git_output_shown: bool,
    /// The tree/flat arrangement the user chose for changed files; read
    /// through [`Self::change_list_mode`], which is flat until they choose.
    change_list_mode: FileListMode,
    change_list_mode_chosen: bool,
    attention_projection: Option<AttentionProjection>,
    /// Where the bots' own panes are, which their rows speak for.
    bot_places: attention_inputs::BotPlaces,
    #[cfg(any(test, feature = "test-support"))]
    attention_projection_rebuilds: usize,
    /// What each pane's provider will run by itself, as its outline; see
    /// [`Self::set_card_schedule`]. Never holds an empty schedule.
    card_schedules: BTreeMap<CardId, crate::chat::Schedule>,
    /// What each pane's agent left going when it last reported that it does
    /// nothing itself; see [`Self::card_background`].
    card_backgrounds: BTreeMap<CardId, crate::agent::background::Background>,
    /// Counts changes to [`Self::card_schedules`] and
    /// [`Self::card_backgrounds`], so a caller can tell whether any changed
    /// without comparing them.
    resting_revision: u64,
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
    publish: Option<PublishDraft>,
    /// The worktree whose panel asks how to pull.
    pull_choice: Option<ActiveWorktreeKey>,
    discard: Option<DiscardConfirmation>,
    /// Each worktree's discards that can be undone, latest last. Kept for the
    /// window's life, so moving between worktrees does not lose the offer.
    discard_undos: HashMap<ActiveWorktreeKey, Vec<SavedDiscard>>,
    /// Each worktree's discards from before this window that can't be undone
    /// there, though their copies are still kept, latest last.
    stranded_discards: HashMap<ActiveWorktreeKey, Vec<StrandedDiscard>>,
    /// What each worktree's stash held when it was last read. A worktree
    /// without an entry offers no stashing: its device may not know how.
    stashes: HashMap<ActiveWorktreeKey, Vec<Stash>>,
    /// The stash currently expanded in each worktree's panel, with its files.
    expanded_stash: HashMap<ActiveWorktreeKey, StashFiles>,
    git_confirmation: Option<GitConfirmation>,
    /// The changed files picked for one command on them all; read through
    /// [`Self::picked_changes`].
    change_selection: Option<ChangeSelection>,
}

/// File operations offered by hosts that enable file management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCommand {
    /// Renames a file or a folder in place.
    Rename,
    CopyFile,
    CopyPath,
    CopyRelativePath,
    RevealInFileManager,
    /// Removes a file or a folder, to the trash where the desktop has one,
    /// once the host has asked.
    Delete,
    /// Adds an untracked change to the checkout's `.gitignore`. Only the
    /// Changes list offers it.
    AddToGitignore,
}

/// What a commit's menu in History offers besides opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitCommand {
    CopyId,
    /// Copies the whole message, which the row shows only the subject of.
    CopyMessage,
    /// Asks for a new worktree that starts at the commit.
    NewWorktree,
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
    /// A click or a key on a changed file's row picks files; see
    /// [`SidebarState::select_changes`].
    SelectChanges {
        key: ActiveWorktreeKey,
        area: ChangeArea,
        path: RepoPath,
        gesture: ChangeGesture,
        /// The file drawn as open when it was made, for
        /// [`ChangeGesture::Join`].
        open: Option<RepoPath>,
    },
    /// Picks none.
    ClearPickedChanges {
        key: ActiveWorktreeKey,
    },
    /// A command on every picked file the list shows.
    ChangePicked {
        key: ActiveWorktreeKey,
        command: ChangeGroupCommand,
    },
    ActivateRow(navigation::Activation),
    ActivatePaletteWorkspace(navigation::Activation),
    NavigateRow {
        row: SelectionRow,
        key: cosmic::iced::keyboard::key::Named,
    },
    OpenFirstSearchResult,
    FocusFirstSearchResult,
    /// Shows a project's own page.
    OpenProjectPage(ProjectId),
    /// Gives a project's grip the keyboard, where its row is now.
    FocusProjectGrip(ProjectId),
    ScrollProjects(f32),
    ToggleProjects,
    /// Folds the pane to its rail or unfolds it, as dragging its edge does.
    SetProjectsCollapsed(bool),
    RenameChannel(ChannelId),
    NewChannelChat(ChannelId),
    NewChannelTerminal(ChannelId),
    MarkChannelRead(ChannelId),
    /// Puts back the tabs of the channel's chats that go on without one.
    ReopenTabs(ChannelId),
    /// Reads the news a worktree's row, or a Folder's header, shows.
    MarkWorktreeRead(ProjectId, WorktreeId),
    MarkAllRead,
    /// The person says the row's stopped chats left nothing to do, whatever
    /// the row says of them; see [`Unfinished`].
    MarkDone(SelectionRow),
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
    /// Opens the review of a request to schedule work.
    ReviewRequest {
        id: uuid::Uuid,
        revision: u64,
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
    /// Jumps to the next distinct current-host conversation awaiting a decision.
    NextDecision,
    /// Opens the next chat whose last run went wrong and was not dealt with.
    NextFailed,
    /// The pointer came over the project list, or left it. See
    /// [`SidebarState::hover_list`].
    ListHover(bool),
    /// Folds or unfolds the Attention list's "Working" section.
    ToggleInProgress,
    /// Opens or focuses a bot's conversation pane (or its Bots view).
    OpenBot(uuid::Uuid),
    /// Pins or unpins a bot from the main sidebar's Bots section.
    TogglePinBot {
        id: uuid::Uuid,
        pinned: bool,
    },
    /// Switches the main sidebar in place into Bot Mode.
    EnterBotMode,
    /// Returns the main sidebar from Bot Mode to Bots + Projects.
    ExitBotMode,
    /// Collapses or expands the Bots section in normal sidebar mode.
    ToggleBotsSection,
    /// Filters bots and triggers while in Bot Mode.
    BotSearchChanged(String),
    Bots(BotsAction),
    /// Starts creating a new bot.
    NewBot {
        /// The one it is to work in, chosen in its form otherwise.
        project: Option<ProjectId>,
    },
    /// Adds a built-in bot template by key.
    AddBuiltinBot(&'static str),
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
    /// Closes every open pane belonging to an unreadable or missing project
    /// without removing the project itself.
    CloseProjectPanes {
        project_id: ProjectId,
    },
    /// Shows or hides technical error details on an unreadable project row.
    ToggleProjectErrorDetails(ProjectId),
    /// Shows or hides technical error details on an unavailable shared project row.
    ToggleUnavailableErrorDetails(PathBuf),
    CreatePullRequest {
        project_id: ProjectId,
        worktree: Option<PathBuf>,
    },
    OpenSettings,

    OpenCommit {
        key: ActiveWorktreeKey,
        oid: Oid,
    },
    CommitCommand {
        key: ActiveWorktreeKey,
        oid: Oid,
        command: CommitCommand,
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
    /// Asks for the name of a new file, or with `directory` a new folder,
    /// in `parent`, or at the top of the worktree for `None`. Offered only
    /// by hosts that enable file management.
    NewEntry {
        key: ActiveWorktreeKey,
        parent: Option<RepoPath>,
        directory: bool,
    },
    ToggleDirectory {
        key: ActiveWorktreeKey,
        path: RepoPath,
    },
    ToggleChangeDirectory {
        key: ActiveWorktreeKey,
        scope: ChangeTreeScope,
        path: RepoPath,
        /// The last of the folders that share its row.
        innermost: RepoPath,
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
    /// Puts back what the latest discard in this worktree took away.
    UndoDiscard {
        key: ActiveWorktreeKey,
    },
    /// Stops offering to undo the discard `recovery` names, or saying that
    /// it can't be undone.
    DismissDiscardUndo {
        key: ActiveWorktreeKey,
        recovery: String,
    },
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
        extra_changed_files: u32,
    },
    ConfirmAbortOperation {
        key: ActiveWorktreeKey,
        kind: OperationKind,
    },
    /// Dismisses whichever [`GitConfirmation`] is showing.
    CancelGitConfirmation,
    /// What a read of the repository's stash found; `None` when it failed, as
    /// it does on a device whose cagents doesn't know how.
    StashesRead {
        key: ActiveWorktreeKey,
        stashes: Option<Vec<Stash>>,
    },
    /// Expands or collapses a stash row to inspect its files.
    ToggleStash {
        key: ActiveWorktreeKey,
        stash: Stash,
    },
    /// Loaded file list for an expanded stash row.
    StashFilesRead {
        key: ActiveWorktreeKey,
        oid: Oid,
        result: Result<Vec<StashFileEntry>, String>,
    },
    /// Opens a file diff from an expanded stash row.
    OpenStashFile {
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        oid: Oid,
        parent: Option<Oid>,
    },
    /// Puts every change of the worktree aside.
    Stash {
        key: ActiveWorktreeKey,
    },
    /// Takes a stash back into the worktree and off the list.
    RestoreStash {
        key: ActiveWorktreeKey,
        stash: Oid,
    },
    /// Raises the confirmation for deleting a stash.
    RequestDropStash {
        key: ActiveWorktreeKey,
        stash: Stash,
    },
    ConfirmDropStash {
        key: ActiveWorktreeKey,
        stash: Oid,
    },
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
    /// The message of `head`, the last commit, read for a draft that amends
    /// it.
    AmendedMessageRead {
        key: ActiveWorktreeKey,
        head: String,
        /// `None` when it couldn't be read.
        message: Option<String>,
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
    /// Stages everything [`SourceControlModel::commit_all_selection`] lists
    /// when this is handled, then commits it.
    CommitAll {
        key: ActiveWorktreeKey,
        message: String,
    },
    Push {
        key: ActiveWorktreeKey,
        branch: ValidatedBranchName,
        target: PushTarget,
    },
    /// Reads what the branch's remote holds now.
    Fetch {
        key: ActiveWorktreeKey,
        remote: String,
    },
    /// Asks how to join a branch and an upstream that have both moved on, or
    /// puts the question away.
    TogglePullChoice {
        key: ActiveWorktreeKey,
    },
    Pull {
        key: ActiveWorktreeKey,
        branch: ValidatedBranchName,
        remote: String,
        how: PullHow,
    },
    /// Stops the commit, push, pull or continued operation running in `key`.
    CancelMutation {
        key: ActiveWorktreeKey,
    },
    /// Shows or hides everything Git printed about the last failure.
    ToggleGitOutput {
        key: ActiveWorktreeKey,
    },
    CopyGitOutput {
        key: ActiveWorktreeKey,
    },
    /// Copies a command the panel gives to run in a terminal.
    CopyCommand {
        key: ActiveWorktreeKey,
        command: String,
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
    CancelPublish {
        key: ActiveWorktreeKey,
    },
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

impl SidebarAction {
    /// Whether this reports something rather than asks for it, so that it is
    /// taken whatever dialog or menu is open: the pointer's coming and going,
    /// which must not leave a hold behind, and a message read for a draft.
    pub fn is_report(&self) -> bool {
        matches!(
            self,
            Self::ListHover(_)
                | Self::AmendedMessageRead { .. }
                | Self::StashesRead { .. }
                | Self::StashFilesRead { .. }
        )
    }

    /// Whether this action answers one of the sidebar's own confirmation
    /// dialogs (discard or destructive Git confirmation).
    ///
    /// Those dialogs are mounted as modals by the host application, so their
    /// Confirm and Cancel actions must survive the modal guard; refusing them
    /// would strand the dialog with no way out.
    pub fn answers_confirmation(&self) -> bool {
        matches!(
            self,
            Self::ConfirmDiscard { .. }
                | Self::CancelDiscard
                | Self::ConfirmStageConflictMarkers { .. }
                | Self::ConfirmAbortOperation { .. }
                | Self::ConfirmDropStash { .. }
                | Self::CancelGitConfirmation
        )
    }
}

/// One file inside an expanded stash, with the commit pair needed to diff it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashFileEntry {
    pub entry: crate::repository::DiffEntry,
    pub basis_oid: Oid,
    pub basis_parent: Option<Oid>,
}

/// The currently expanded stash in a worktree's Source Control panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashFiles {
    pub oid: Oid,
    pub result: Option<Result<Vec<StashFileEntry>, String>>,
}

/// One position in a row or column that may be empty.
///
mod chrome;
#[allow(unused_imports)]
pub use chrome::*;
#[allow(unused_imports)]
use chrome::*;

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

/// Focuses and reveals the row `next` as the rows `leaving` go, while one of
/// them has the keyboard or nothing does any more. A control elsewhere that
/// has it by then, such as the message being typed, keeps it.
pub fn hand_on_from_rows<T: Send + 'static>(
    leaving: impl IntoIterator<Item = SelectionRow>,
    next: SelectionRow,
) -> cosmic::iced::Task<T> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Holder {
        leaving: Vec<Id>,
        next: Id,
        on_a_row: bool,
        elsewhere: bool,
    }
    impl<T: Send + 'static> Operation<T> for Holder {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                if id.is_some_and(|id| self.leaving.contains(id)) {
                    self.on_a_row = true;
                } else {
                    self.elsewhere = true;
                }
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            // A dialog that asked first may still be up with the keyboard,
            // over the row that keeps it beneath.
            if self.on_a_row || !self.elsewhere {
                operation::Outcome::Chain(navigation_row(self.next.clone(), true))
            } else {
                operation::Outcome::None
            }
        }
    }
    cosmic::iced::advanced::widget::operate(Holder {
        // A row's own Delete button stays up, disabled, while its sessions
        // close.
        leaving: leaving
            .into_iter()
            .flat_map(|row| {
                let delete = match row {
                    SelectionRow::Channel(id) => Some(entity_id("channel.delete", id)),
                    SelectionRow::Worktree(project, id) => {
                        Some(worktree_row_id("worktree.delete", project, id))
                    }
                    SelectionRow::Project(_) | SelectionRow::Card(_) | SelectionRow::Bot(_) => None,
                };
                std::iter::once(selection_row_focus_id(row)).chain(delete)
            })
            .collect(),
        next: selection_row_focus_id(next),
        on_a_row: false,
        elsewhere: false,
    })
}

fn reveal_navigation_row<T: Send + 'static>(id: Id, focus: bool) -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(navigation_row(id, focus))
}

fn navigation_row<T: Send + 'static>(
    id: Id,
    focus: bool,
) -> Box<dyn cosmic::iced::advanced::widget::Operation<T>> {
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
                Some(row_interaction::RevealInset::Pinned) => self.insets.push(0.0),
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
    Box::new(FocusRow {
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
    &'a crate::pull_request_observations::ReviewRequestsSnapshot,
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
