use super::{
    context_menus::{ChangeEntry, ChangeKey, change_context_controls, file_commands},
    *,
};
use crate::design::list;
use crate::interaction::{
    Passing, RowKind, RowMark, focus_row, mark_hash, marked_control, passing_control,
};
use crate::ui_controls::{among_rows, row_button};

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
    let header = source_control_header(
        state,
        source,
        worktree,
        modal_open,
        view,
        FileMenus::of(model).file_management,
    );
    let tab = selected_tab_id(source, view, navigation);
    let navigation = panel_navigation(
        source,
        modal_open,
        view,
        navigation,
        sidebar_pane_width(width),
    );
    let notices: Element<'a, SidebarAction> =
        source_control_notices(state, source, modal_open, PanelScope::Standalone).into();
    // The body sits between the sidebar's own header and footer, so each of
    // those maps on its own; the mapper is shared rather than cloned.
    let map = std::rc::Rc::new(map);
    let map_header = map.clone();
    let map_navigation = map.clone();
    let map_notices = map.clone();
    let pane = widget::column::with_children(vec![
        widget::container(crate::interaction::retain_row_focus(
            worktree_panel_chrome(
                header.map(move |action| map_header(action)),
                navigation.map(|navigation| navigation.map(move |action| map_navigation(action))),
                notices.map(move |action| map_notices(action)),
                Some(body),
            ),
            !modal_open,
            tab,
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
    pub(super) const ALL: [Self; 3] = [Self::Files, Self::Changes, Self::PullRequests];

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

    pub(super) fn description(self, folder: bool) -> &'static str {
        match self {
            Self::Files if folder => "Files in this folder",
            Self::Files => "Files in this worktree",
            Self::Changes => "Uncommitted changes in this worktree",
            Self::PullRequests => "Pull requests for this repository",
        }
    }
}

/// A count as a tab states it. Past three digits the exact figure stops
/// telling the reader anything the section headers do not, and a wider figure
/// would push the tab row past a narrow pane.
pub(super) fn tab_count_label(count: usize) -> Box<str> {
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
pub(super) enum PanelView {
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
                PanelNavigation::GitViews => state.worktree_view.changes_tab,
                PanelNavigation::None | PanelNavigation::Panels => ChangesTab::Changes,
            }),
        }
    }

    /// The view `source` can show: the Branch view isn't offered on the
    /// branch it would compare with, so a Branch choice saved elsewhere opens
    /// what is uncommitted there, or its history when nothing is.
    pub(super) fn shown(self, source: &SourceControlModel) -> Self {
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
        None => widget::container(unbound_placeholder(model, state, modal_open))
            .padding([0.0, list::GUTTER])
            .into(),
    };
    let pane = if settings_footer {
        widget::column::with_children(vec![
            widget::container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            crate::design::horizontal_rule(),
            footer(modal_open),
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
                (false, _) => "No project selected",
            })
            .into(),
            design::caption(match (loading, folder) {
                (true, true) => "Reading its files.",
                (true, false) => "Reading files, working-tree changes, and branch history.",
                (false, _) => "Choose a folder or worktree in Projects, or open a folder.",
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
    .padding([space::M, list::INSET])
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
pub(super) struct HeaderParts<'a> {
    pub(super) activity: Option<&'static str>,
    pub(super) title: &'a str,
    pub(super) tooltip: &'a str,
    /// Push or publish, which leads the controls where the header draws it.
    pub(super) upload: Option<Element<'a, SidebarAction>>,
    /// Pull, or Fetch when nothing is known to pull. A dense header keeps
    /// Fetch in `commands`.
    pub(super) download: Option<Element<'a, SidebarAction>>,
    /// Copy branch, which follows it.
    pub(super) copy_branch: Option<PanelCommand>,
    pub(super) controls: Vec<Element<'a, SidebarAction>>,
    /// What a dense header leaves to its menu.
    pub(super) commands: Vec<PanelCommand>,
}

/// Something the panel does now and then: an icon in a header with room for
/// it, an item of the inspector's menu.
pub struct PanelCommand {
    pub icon: Icon,
    pub label: Cow<'static, str>,
    /// What it runs, or why it can't run now. `Ok(None)` waits for a dialog
    /// or the operation under way, which says so itself.
    pub press: Result<Option<SidebarAction>, Cow<'static, str>>,
    id: Id,
}

impl PanelCommand {
    /// The command as an icon in a header.
    pub(super) fn into_button<'a>(self) -> Element<'a, SidebarAction> {
        let button = crate::ui_controls::icon_button(self.icon, self.label).id(self.id);
        match self.press {
            Ok(action) => button.on_press_maybe(action),
            Err(reason) => button.disabled_reason(reason),
        }
        .into()
    }
}

/// The worktree's identity, then the options of the view on screen - the
/// file filter for Files, the tree/flat switch for a list of changed files -
/// and nothing else. Navigation lives in its own row beneath, so an option
/// never sits beside a peer it does not belong to.
///
#[cfg(test)]
pub(super) fn source_control_header_parts<'a>(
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

/// Glyph and label for the files-list filter toggle. Uses [`Icon::Filter`]
/// so it stays distinct from the full-text search tab's [`Icon::Search`] on
/// the same toolbar row.
pub(super) const fn files_filter_toggle_look(open: bool) -> (Icon, &'static str) {
    (
        Icon::Filter,
        if open {
            "Hide file filter"
        } else {
            "Filter files"
        },
    )
}

/// `dense` sizes the controls for the inspector's dense header row (`28x28`,
/// `14px` glyphs), keeps push as a quiet icon button without divergence
/// counts beside it, and leaves what is wanted now and then to a menu.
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
    let mut commands = Vec::new();
    // Pushing belongs to the branch the header names, not to the commit box:
    // committed work is pushed from whichever Git view is open, and the
    // commit box is gone while there is nothing to commit. Files and Pull
    // requests have no place for the publish form it may open.
    let remote =
        matches!(view, PanelView::Git(_)) && matches!(source.data_state, SidebarDataState::Ready);
    let upload = remote
        .then(|| upload_control_scoped(source, modal_open, dense, scope))
        .flatten();
    let mut download = None;
    if remote {
        // What there is to pull is worth a control; asking whether there is
        // anything isn't, beside the rest of an inspector's header. It stays
        // in the menu meanwhile, so the menu is there whatever a fetch finds.
        if dense {
            commands.extend(fetch_command(source, modal_open, scope));
        }
        if !dense || offers_pull(source) {
            download = download_control(state, source, modal_open, dense, scope);
        }
    }
    let copy_branch = worktree
        .and_then(|row| row.branch.as_deref())
        .filter(|_| !worktree.is_some_and(|row| row.detached))
        .map(|branch| PanelCommand {
            icon: if dense { Icon::Branch } else { Icon::CopyPath },
            // A menu hangs from the header that names the branch.
            label: if dense {
                "Copy branch".into()
            } else {
                format!("Copy branch {branch}").into()
            },
            press: Ok(gated(
                SidebarAction::ProjectCommand {
                    project_id: key.project_id,
                    worktree_id: Some(key.worktree_id),
                    command: ProjectCommand::CopyBranch,
                },
                modal_open,
            )),
            id: scope.entity("source.copy-branch", key.worktree_id),
        });
    match view {
        PanelView::Files => {
            let (icon, label) = files_filter_toggle_look(state.worktree_view.files_filter_open);
            controls.push(
                scale(crate::ui_controls::icon_button(icon, label))
                    .selected(state.worktree_view.files_filter_open)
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
            if tab == ChangesTab::Changes && state.stashes(key).is_some() {
                let refusal = source.stash_refusal().or_else(|| {
                    // It would take files along that nobody was shown.
                    if source.untracked_overflow {
                        Some(
                            "Too many untracked files to stash. Add their folder to .gitignore."
                                .into(),
                        )
                    } else if source.totals.untracked_omitted {
                        Some("Open Untracked to see which new files a stash would take.".into())
                    } else {
                        None
                    }
                });
                commands.push(PanelCommand {
                    icon: Icon::Inbox,
                    label: "Stash changes".into(),
                    press: match refusal {
                        Some(reason) => Err(reason),
                        None => Ok(gated(SidebarAction::Stash { key: key.clone() }, modal_open)),
                    },
                    id: scope.entity("panel.stash", key.worktree_id),
                });
            }
            commands.push(list_mode_command(
                key,
                chrome,
                state.change_list_mode(),
                modal_open,
                scope,
            ));
        }
        PanelView::Git(_) | PanelView::PullRequests => {}
    }
    if !dense {
        controls.extend(commands.drain(..).map(PanelCommand::into_button));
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
        download,
        copy_branch,
        controls,
        commands,
    }
}

/// The worktree title row of the standalone and full-height panels. Where
/// the host manages files, Files leads its controls with New file and New
/// folder, which create at the top of the tree; a folder's own menu creates
/// inside it.
pub(super) fn source_control_header<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    worktree: Option<&'a SidebarWorktree>,
    modal_open: bool,
    view: PanelView,
    file_management: bool,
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
    let glyph = crate::interaction::tooltip(
        if parts.activity.is_some() {
            crate::ui_controls::activity_spinner(14.0, design::muted_icon_color)
        } else if source.folder {
            crate::file_icon::folder(false)
                .size(design::ROW_ICON_SIZE)
                .into()
        } else {
            worktree_icon().icon().size(design::ROW_ICON_SIZE).into()
        },
        parts
            .activity
            .unwrap_or(if source.folder { "Folder" } else { "Worktree" }),
    );
    let title = widget::container(crate::interaction::tooltip(
        crate::ui_controls::FadeText::heading(parts.title).width(Length::Fill),
        parts.tooltip,
    ))
    .width(Length::Fill);
    let mut header = widget::row::with_children(vec![
        crate::ui_controls::leading(Some(glyph), title)
            .width(Length::Fill)
            .into(),
    ]);
    let creates = (file_management
        && view == PanelView::Files
        && matches!(source.data_state, SidebarDataState::Ready))
    .then(|| new_entry_controls(&source.key, modal_open))
    .into_iter()
    .flatten();
    for control in parts
        .download
        .into_iter()
        .chain(parts.upload)
        .chain(parts.copy_branch.map(PanelCommand::into_button))
        .chain(creates)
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

/// New file and New folder, at the top of the worktree `key` names.
fn new_entry_controls<'a>(
    key: &ActiveWorktreeKey,
    modal_open: bool,
) -> [Element<'a, SidebarAction>; 2] {
    [
        (Icon::AddedFile, "New file", false),
        (Icon::FolderAdd, "New folder", true),
    ]
    .map(|(icon, label, directory)| {
        crate::ui_controls::icon_button(icon, label)
            .on_press_maybe(gated(
                SidebarAction::NewEntry {
                    key: key.clone(),
                    parent: None,
                    directory,
                },
                modal_open,
            ))
            .id(new_entry_control_id(key, directory))
            .into()
    })
}

/// The header's New file control, or with `directory` its New folder
/// control, for the worktree `key` names.
pub fn new_entry_control_id(key: &ActiveWorktreeKey, directory: bool) -> Id {
    Id::new(format!(
        "sidebar.files.new-{}.{}",
        if directory { "folder" } else { "file" },
        key.worktree_id
    ))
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

/// Notices beneath the header: the last command's error, and the offer to
/// undo a discard. Activity stays in the header's fixed
/// icon slot so a background read or mutation cannot move the body. Why a
/// branch can't be pushed is not one: the push control says so, disabled,
/// in the views that offer pushing.
///
/// A mutation that is taking a while is one, with its Cancel: it is what the
/// user is waiting for, and its outcome takes the same place.
pub(super) fn source_control_notices<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> cosmic::iced::widget::Column<'a, SidebarAction, cosmic::Theme, cosmic::Renderer> {
    let refused = source.error.as_ref().is_some_and(|problem| problem.behind);
    widget::column::with_capacity(5)
        .spacing(space::XS)
        .push(slot(running_mutation(source, modal_open, scope)))
        .push(slot(source.error.as_ref().map(|problem| {
            mutation_problem(state, source, problem, modal_open, scope)
        })))
        .push(slot(
            (refused || state.asks_how_to_pull(&source.key))
                .then(|| pull_choice(source, refused, modal_open, scope))
                .flatten(),
        ))
        .push(slot(match state.discard_undo(&source.key) {
            Some(undo) => Some(discard_undo_offer(undo, source, modal_open, scope)),
            None => state
                .stranded_discard(&source.key)
                .map(|stranded| stranded_discard_notice(stranded, source, modal_open, scope)),
        }))
}

/// The offer stays until it is used or dismissed, since a mistaken discard is
/// often noticed only later. A window that opens later makes it again.
fn discard_undo_offer<'a>(
    undo: &SavedDiscard,
    source: &SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    let (done, undoes) = if undo.conflict {
        ("Resolved", "Undo resolving the conflict")
    } else {
        ("Discarded", "Undo discard")
    };
    let said = if undo.paths.is_empty() {
        if undo.conflict {
            "A file in conflict was replaced.".to_owned()
        } else {
            "Some files were discarded.".to_owned()
        }
    } else {
        format!("{done} {}.", discarded_files(undo))
    };
    // Each offer has controls of its own, though they share their IDs, so the
    // keyboard doesn't go on to the offer behind this one.
    let about = mark_hash(&undo.recovery);
    widget::row::with_children(vec![
        design::caption(said)
            .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .into(),
        passing_control(
            crate::ui_controls::button::secondary("Undo")
                .compact()
                .name(undoes)
                .id(discard_undo_id(scope, key))
                .focus_stop(!modal_open)
                .on_press_maybe(
                    (!source.busy())
                        .then(|| SidebarAction::UndoDiscard { key: key.clone() })
                        .and_then(|action| gated(action, modal_open)),
                ),
            Passing {
                about,
                scope: mark_hash(key),
                wanted: undo
                    .paths
                    .first()
                    .map(|path| restored_rows(key, path))
                    .unwrap_or_default(),
            },
        ),
        dismiss_discard(undo, key, modal_open, scope),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .into()
}

/// Names one file, and counts more.
fn discarded_files(discard: &SavedDiscard) -> String {
    match discard.paths.as_slice() {
        [path] => path
            .as_path()
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
        paths => format!("{} files", paths.len()),
    }
}

/// How many copies [`stranded_discard_notice`] names one by one.
const NAMED_COPIES: usize = 4;

/// Says where the copies of a discard are that can't be undone here.
fn stranded_discard_notice<'a>(
    stranded: &StrandedDiscard,
    source: &SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let files = discarded_files(&stranded.saved);
    let folder = stranded.folder.display();
    let kept = match stranded.copies.as_slice() {
        [copy] => format!("A copy is kept at {}", stranded.folder.join(copy).display()),
        copies if copies.len() <= NAMED_COPIES => {
            let named = copies
                .iter()
                .zip(&stranded.saved.paths)
                .map(|(copy, path)| format!("{copy} is {}", path.as_path().display()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Copies are kept in {folder}: {named}")
        }
        // The record starts with what identifies the worktree and its path.
        _ => format!(
            "Copies are kept in {folder}, numbered from 0 in the order of the entries in its \
             original-paths after the first two"
        ),
    };
    let what = if stranded.saved.conflict {
        "resolving"
    } else {
        "discarding"
    };
    widget::row::with_children(vec![
        widget::selectable_text(format!(
            "Can’t undo {what} {files} here: this folder may have been moved or replaced \
             since. {kept}"
        ))
        .size(design::text_caption())
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into(),
        dismiss_discard(&stranded.saved, &source.key, modal_open, scope),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .into()
}

fn dismiss_discard<'a>(
    discard: &SavedDiscard,
    key: &ActiveWorktreeKey,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    passing_control(
        icon_action(
            Icon::Close,
            "Dismiss",
            gated(
                SidebarAction::DismissDiscardUndo {
                    key: key.clone(),
                    recovery: discard.recovery.clone(),
                },
                modal_open,
            ),
            scope.id(
                &Id::new(format!("panel.discard-undo.dismiss.{}", key.worktree_id)),
                "panel.discard-undo.dismiss",
                key.worktree_id,
            ),
        ),
        Passing {
            about: mark_hash(&discard.recovery),
            scope: mark_hash(key),
            wanted: Vec::new(),
        },
    )
}

pub fn discard_undo_id(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.id(
        &Id::new(format!("panel.discard-undo.{}", key.worktree_id)),
        "panel.discard-undo",
        key.worktree_id,
    )
}

/// The running mutation and its Cancel, once it has kept the user waiting.
fn running_mutation<'a>(
    source: &'a SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Option<Element<'a, SidebarAction>> {
    let kind = source.mutation?;
    let cancelling = source.mutation_wait == MutationWait::Cancelling;
    let cancellable = match source.mutation_wait {
        MutationWait::Brief => return None,
        MutationWait::Long { cancellable } => cancellable,
        MutationWait::Cancelling => true,
    };
    let label = if cancelling {
        "Cancelling…"
    } else {
        kind.progress_label()
    };
    let key = &source.key;
    Some(
        widget::row::with_capacity(2)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .push(design::caption(label).width(Length::Fill))
            .push_maybe(cancellable.then(|| {
                let cancel = crate::ui_controls::button::secondary("Cancel")
                    .compact()
                    .name(match kind {
                        MutationKind::Push => "Cancel the push",
                        MutationKind::Commit => "Cancel the commit",
                        MutationKind::Fetch => "Cancel the fetch",
                        MutationKind::Pull => "Cancel the pull",
                        _ => "Cancel the Git operation",
                    })
                    .id(scope.entity("panel.mutation.cancel", key.worktree_id))
                    .focus_stop(!modal_open)
                    .on_press_maybe(gated(
                        SidebarAction::CancelMutation { key: key.clone() },
                        modal_open || cancelling,
                    ));
                passing_to_rows(key, cancel)
            }))
            .into(),
    )
}

/// The tallest the whole of Git's output is drawn before it scrolls.
const GIT_OUTPUT_HEIGHT: f32 = 240.0;

/// What went wrong and why, with everything Git printed one press away.
fn mutation_problem<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    problem: &'a MutationProblem,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    use cosmic::iced::widget::text::Wrapping;
    let key = &source.key;
    let mut column = widget::column::with_capacity(4)
        .spacing(space::XXS)
        .width(Length::Fill)
        .push(
            design::caption(&*problem.headline)
                .font(design::title_font())
                .wrapping(Wrapping::Word),
        );
    if !problem.cause.is_empty() {
        column = column.push(
            widget::selectable_text(&*problem.cause)
                // With more output than this, Copy takes all of it.
                .focus_stop(problem.output.is_none())
                .size(design::text_caption())
                .wrapping(Wrapping::WordOrGlyph)
                .width(Length::Fill),
        );
    }
    if let Some(output) = &problem.output {
        let shown = state.git_output_shown;
        column = column.push(
            widget::row::with_capacity(3)
                .align_y(Alignment::Center)
                .push(
                    crate::ui_controls::button::disclosure(
                        "Show Git output",
                        "Hide Git output",
                        shown,
                    )
                    .compact()
                    .id(scope.entity("panel.git-output", key.worktree_id))
                    .on_press_maybe(gated(
                        SidebarAction::ToggleGitOutput { key: key.clone() },
                        modal_open,
                    )),
                )
                .push(widget::Space::new().width(Length::Fill))
                .push(
                    crate::ui_controls::icon_button(Icon::Copy, "Copy Git output")
                        .dense()
                        .id(scope.entity("panel.git-output.copy", key.worktree_id))
                        .on_press_maybe(gated(
                            SidebarAction::CopyGitOutput { key: key.clone() },
                            modal_open,
                        )),
                ),
        );
        if shown {
            column = column.push(
                widget::container(widget::scrollable(
                    widget::container(
                        widget::selectable_text(&**output)
                            .size(design::text_caption())
                            .font(cosmic::iced::Font::MONOSPACE)
                            .wrapping(Wrapping::WordOrGlyph)
                            .width(Length::Fill),
                    )
                    .padding(space::S)
                    .width(Length::Fill),
                ))
                .max_height(GIT_OUTPUT_HEIGHT)
                .width(Length::Fill)
                .class(theme::Container::custom(|theme| {
                    cosmic::iced::widget::container::Style {
                        background: Some(cosmic::iced::Background::Color(design::raised(theme))),
                        border: cosmic::iced::Border {
                            radius: design::RADIUS_S.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                })),
            );
        }
    }
    column.into()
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
    scope: PanelScope,
) -> PanelParts<'a> {
    let chrome = &source.chrome;
    let key = &source.key;
    let mut notices = source_control_notices(state, source, modal_open, scope);
    let has_notices = source.error.is_some()
        || (state.asks_how_to_pull(key) && source.can_ask_how_to_pull())
        || state.discard_undo(key).is_some()
        || state.stranded_discard(key).is_some()
        || (source.busy() && source.mutation_wait != MutationWait::Brief)
        || source.failure().is_some();
    if let Some(message) = source.failure() {
        let what = if source.folder { "folder" } else { "worktree" };
        let stale = matches!(source.data_state, SidebarDataState::Ready);
        notices = notices
            .push(
                design::caption(if stale {
                    format!("Couldn’t refresh this {what}, so it may have changed. {message}")
                } else {
                    format!("Couldn’t read this {what}. {message}")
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
    }
    let content = match (&source.data_state, view) {
        // A read usually finishes within a frame or two, and a caption that
        // says "loading" for that long is a flash of text where the files
        // are about to be. The panel stays blank under its header; the
        // header's own busy spinner is what says a read is running.
        (SidebarDataState::Loading | SidebarDataState::Error(_), _) => PanelContent::None,
        (SidebarDataState::Ready, PanelView::PullRequests) => PanelContent::None,
        (SidebarDataState::Ready, PanelView::Files) => {
            PanelContent::Files(files_section_parts(state, source, modal_open, menus, scope))
        }
        (SidebarDataState::Ready, PanelView::Git(tab)) => {
            let body = match tab {
                ChangesTab::Changes => changes_section(state, source, menus, modal_open, scope),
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
    let header = source_control_header(
        state,
        source,
        worktree,
        modal_open,
        view,
        menus.file_management,
    );
    let tabs = panel_navigation(source, modal_open, view, navigation, width);
    let parts = panel_parts(
        state,
        source,
        menus,
        modal_open,
        view,
        PanelScope::Standalone,
    );
    let notices = parts.notices.into();
    let panel = match parts.content {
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
                            .padding(design::list::scroll_padding(0.0))
                            .width(Length::Fill),
                    )
                    .direction(sidebar_scroll_direction())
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
    };
    // Around the notices too, whose controls hand the keyboard to the rows.
    crate::interaction::retain_row_focus(
        panel,
        !modal_open,
        selected_tab_id(source, view, navigation),
    )
}

/// A source-control section of the context inspector, in pieces the inspector
/// lays out itself. Everything is at its natural height: the inspector scrolls
/// as one region once it runs out of room, so nothing here scrolls, fades at an edge or fills its height.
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
    /// Push or publish.
    pub upload: Option<Element<'a, SidebarAction>>,
    /// Pull, while there is something to pull, which comes before it.
    pub download: Option<Element<'a, SidebarAction>>,
    /// Copy branch, which follows it.
    pub copy_branch: Option<PanelCommand>,
    /// The controls that arrange the body: the files filter. Compact icon
    /// buttons, sized for a dense header row.
    pub controls: Vec<Element<'a, SidebarAction>>,
    /// What the inspector's menu offers for the view: Fetch, Stash changes
    /// and how the changes are listed.
    pub commands: Vec<PanelCommand>,
    /// Git's Changes, Branch and History views, for the app to draw above the
    /// notices and the body beside its own; empty for a folder.
    pub tabs: Vec<crate::ui_controls::ViewTab<'a, SidebarAction>>,
    /// What went wrong or needs an answer, such as a failed push, for the
    /// app to draw above the body; `None` while there is nothing to say.
    pub notices: Option<Element<'a, SidebarAction>>,
    /// For Git the commit box while the Changes view has something to commit
    /// and the view's rows (and the publish form when open); for Files the filter,
    /// the file rows and their pager. Arrow keys move between its rows; a
    /// row moved to is revealed only by a scrollable inside the
    /// [`keyboard_list`](crate::interaction::keyboard_list) that moves it,
    /// so the card wraps its own scrollable in one too.
    pub body: Element<'a, SidebarAction>,
}

/// The Git section of the context inspector; see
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
    )
}

/// The Files section of the context inspector; see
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
    )
}

fn inspector_panel<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    source: Option<&'a SourceControlModel>,
    scope: PanelScope,
    modal_open: bool,
    panel: WorktreePanel,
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
            download: None,
            copy_branch: None,
            controls: Vec::new(),
            commands: Vec::new(),
            tabs: Vec::new(),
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
    let parts = panel_parts(state, source, FileMenus::of(model), modal_open, view, scope);
    let notices = parts.has_notices.then(|| {
        among_rows(parts.notices)
            .padding(Padding::from([0.0, list::INSET]).bottom(space::XS))
            .width(Length::Fill)
            .into()
    });
    let body = inspector_body(source, parts.content, parts.footer, modal_open, scope);
    let tabs = if source.folder {
        Vec::new()
    } else {
        git_view_tabs(source, modal_open, view, scope)
    };
    InspectorPanel {
        title: Some((header.title.to_owned(), header.tooltip.to_owned())),
        busy: header.activity,
        upload: header.upload,
        download: header.download,
        copy_branch: header.copy_branch,
        controls: header.controls,
        commands: header.commands,
        tabs,
        notices,
        body,
    }
}

/// The inspector panel's commit box and rows.
fn inspector_body<'a>(
    source: &'a SourceControlModel,
    content: PanelContent<'a>,
    footer: Option<Element<'a, SidebarAction>>,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let mut body = widget::column::with_capacity(2);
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

/// [`InspectorPanel::tabs`] while the section shows none of them, as while it
/// searches the files.
pub fn inspector_git_tabs<'a>(
    source: &'a SourceControlModel,
    scope: PanelScope,
    modal_open: bool,
) -> Vec<crate::ui_controls::ViewTab<'a, SidebarAction>> {
    if source.folder {
        return Vec::new();
    }
    git_view_tabs(source, modal_open, PanelView::Files, scope)
}

/// The Git panel's Changes, Branch and History views as tabs. Changes counts
/// the files it lists, which wait for someone to commit them; how many a
/// branch changed asks nothing of anyone, so Branch says it only by name.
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
            description: match (tab, &source.branch_changes) {
                (ChangesTab::Branch, BranchChanges::Ready(branch)) if !branch.rows.is_empty() => {
                    format!("{}: {}", tab.description(), branch.count_label).into()
                }
                _ => Cow::Borrowed(tab.description()),
            },
            count: match tab {
                ChangesTab::Changes => source
                    .change_count_label
                    .as_deref()
                    .map(|count| (Cow::Borrowed(count), crate::ui_controls::CountTone::Neutral)),
                ChangesTab::Branch | ChangesTab::History => None,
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

/// The tab of [`panel_navigation`] that is open.
fn selected_tab_id(
    source: &SourceControlModel,
    view: PanelView,
    navigation: PanelNavigation,
) -> Option<Id> {
    match (navigation, view) {
        (PanelNavigation::GitViews, PanelView::Git(tab)) => {
            Some(source.chrome.changes_tab_id(tab).clone())
        }
        (PanelNavigation::Panels, view) => Some(source.chrome.panel_tab_id(view.panel()).clone()),
        (PanelNavigation::GitViews | PanelNavigation::None, _) => None,
    }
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
                    description: Cow::Borrowed(panel.description(source.folder)),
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
            .padding(
                list::edge_padding(0.0, 0.0)
                    .left(list::icon_x())
                    .right(list::GUTTER + list::BUTTON_INSET),
            )
            .width(Length::Fill),
    );
    chrome = chrome.push(crate::design::horizontal_rule());
    // Always a child, so the notices below keep their index as the row
    // comes and goes; see `source_control_notices`.
    chrome = chrome.push(widget::column::with_children(tabs).width(Length::Fill));
    chrome = chrome.push(
        widget::container(notices)
            .padding([0.0, list::icon_x()])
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
    /// The tooltip, which names what a press does. The accessible name is the
    /// title: the row says whether the section is open itself.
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
    let row = row_button(
        widget::row::with_children(vec![
            crate::ui_controls::FadeText::heading(parts.title).into(),
            parts.count.map_or_else(
                || widget::Space::new().into(),
                |count| crate::ui_controls::count_badge(count.to_string(), Default::default()),
            ),
            widget::Space::new().width(Length::Fill).into(),
            crate::ui_controls::icon_slot(parts.icon.handle().icon().size(design::ROW_ICON_SIZE)),
        ])
        .align_y(Alignment::Center)
        .spacing(space::XS),
    )
    .id(id)
    .name(parts.title)
    .on_press_maybe(parts.toggle);
    let header = RowInteraction::listed(
        // Its name and whether it is open say what the tip does.
        crate::interaction::keyboard_list_row(crate::interaction::tooltip_described(
            crate::interaction::expanded(row, expanded),
            parts.action_name,
            "",
        )),
        change_row_mark(key, section, RowKind::Heading, ()),
        None,
    );
    let header: Element<'a, SidebarAction> = if let Some(actions) = actions {
        RowInteraction::actions(
            header,
            widget::container(actions)
                .padding(Padding::ZERO.right(list::label_offset()))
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
    let filter = crate::ui_controls::field::clearable(
        filter,
        state.files_query(),
        (!modal_open).then(|| SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: String::new(),
        }),
    );
    let folded = fold(state.files_query().trim());
    // File browsing is always a tree: the flat list exists only for
    // diff/change review. A text filter still flattens to matching files.
    let flat = !folded.is_empty();
    let collect_indices = |rows: &[FileRow], is_flat: bool| -> Vec<usize> {
        if is_flat {
            return rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.directory && row.chrome.folded.contains(folded.as_ref()))
                .map(|(index, _)| index)
                .collect();
        }
        let mut out = Vec::new();
        let mut skip_below: Option<usize> = None;
        for (index, row) in rows.iter().enumerate() {
            if let Some(depth) = skip_below {
                if row.depth > depth {
                    continue;
                }
                skip_below = None;
            }
            out.push(index);
            if row.directory && !state.worktree_view.expanded_directories.contains(&row.path) {
                skip_below = Some(row.depth);
            }
        }
        out
    };
    let build_files_index = |rows: &[FileRow], indices: &[usize], is_flat: bool| {
        if is_flat {
            crate::sticky_tree::TreeIndex::flat(
                indices
                    .iter()
                    .map(|&idx| source_control_model::change_tree_row_key(false, &rows[idx].path))
                    .collect(),
            )
        } else {
            crate::sticky_tree::TreeIndex::from_entries(indices.iter().map(|&idx| {
                let row = &rows[idx];
                crate::sticky_tree::TreeEntry {
                    key: source_control_model::change_tree_row_key(row.directory, &row.path),
                    depth: row.depth,
                    directory: row.directory,
                }
            }))
        }
    };
    let (source_rows, visible_indices, index, hidden, notice): (
        &'a [FileRow],
        Arc<[usize]>,
        Arc<crate::sticky_tree::TreeIndex>,
        usize,
        Option<Cow<'_, str>>,
    ) = match &source.file_search {
        FileSearch::Pending { query }
            if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() =>
        {
            let rows = source.files.as_slice();
            let (indices, index) = source.files_tree_cache.get_or_build(
                rows,
                true,
                false,
                folded.as_ref(),
                &state.worktree_view.expanded_directories,
                || {
                    let indices = collect_indices(rows, true);
                    let index = build_files_index(rows, &indices, true);
                    (indices, index)
                },
            );
            (rows, indices, index, 0, None)
        }
        FileSearch::Ready {
            query,
            files,
            hidden,
            coverage,
        } if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() => {
            let rows = files.as_slice();
            let (indices, index) = source.files_tree_cache.get_or_build(
                rows,
                true,
                true,
                folded.as_ref(),
                &state.worktree_view.expanded_directories,
                || {
                    let indices: Vec<usize> = (0..rows.len()).collect();
                    let index = build_files_index(rows, &indices, true);
                    (indices, index)
                },
            );
            (
                rows,
                indices,
                index,
                *hidden,
                search_notice(!files.is_empty(), *coverage),
            )
        }
        FileSearch::Failed { query, message }
            if fold(query.trim()).as_ref() == folded.as_ref() && !folded.is_empty() =>
        {
            (
                &[],
                Arc::default(),
                Arc::default(),
                0,
                Some(Cow::Borrowed(message.as_str())),
            )
        }
        _ => {
            let rows = source.files.as_slice();
            let (indices, index) = source.files_tree_cache.get_or_build(
                rows,
                flat,
                false,
                folded.as_ref(),
                &state.worktree_view.expanded_directories,
                || {
                    let indices = collect_indices(rows, flat);
                    let index = build_files_index(rows, &indices, flat);
                    (indices, index)
                },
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
            } else if indices.is_empty() {
                Some("No files match this filter.")
            } else {
                None
            }
            .map(Cow::Borrowed);
            (rows, indices, index, 0, notice)
        }
    };
    let mut ignored_errors: Vec<Element<'a, SidebarAction>> = Vec::new();
    if !flat && !source.ignored_directory_errors.is_empty() {
        for &idx in visible_indices.iter() {
            let row = &source_rows[idx];
            if !row.directory || !state.worktree_view.expanded_directories.contains(&row.path) {
                continue;
            }
            if let Some(error) = source.ignored_directory_errors.get(&row.path) {
                ignored_errors.push(
                    among_rows(
                        design::caption(format!(
                            "Could not list {}: {error} Collapse and expand the folder to retry.",
                            row.path.display()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word),
                    )
                    .width(Length::Fill)
                    .into(),
                );
            }
        }
    }
    let build_visible = Arc::clone(&visible_indices);
    let disabled_context = modal_open || source.reloading || source.busy();
    let build_row = move |at: usize| -> Element<'a, SidebarAction> {
        let row = &source_rows[build_visible[at]];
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
        let expanded = state.worktree_view.expanded_directories.contains(&row.path);
        let file_icon = if row.directory {
            crate::file_icon::folder(expanded)
        } else {
            crate::file_icon::icon(row.path.as_path())
        }
        .opacity(if row.ignored { 0.5 } else { 1.0 });
        let selected = matches!(
            state.worktree_view.panel_selection.as_ref(),
            Some(PanelSelection { path, basis: None }) if !row.directory && *path == row.path
        );
        let row_button = panel_row(
            &*chrome.accessible_name,
            if flat { 0 } else { row.depth },
            file_icon,
            vec![
                if flat {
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
                slot(
                    row.git_status
                        .map(|status| tree_git_mark(status, row.directory)),
                ),
            ],
            Some(action),
            selected,
            modal_open,
            None,
        );
        let row_button = if row.directory {
            crate::interaction::expanded(row_button, expanded)
        } else {
            row_button
        };
        let identity = if menus.file_management {
            file_row_target(key.worktree_id, row.path.clone(), row_button)
        } else {
            row_button
        };
        file_context_controls(identity, key, row, menus, disabled_context)
    };
    let rows: Element<'a, SidebarAction> = if menus.file_management {
        let find_visible = Arc::clone(&visible_indices);
        let emit_visible = Arc::clone(&visible_indices);
        let worktree_id = key.worktree_id;
        crate::sticky_tree::culled_rows_with_custom_target(
            index,
            PANEL_ROW_HEIGHT,
            crate::sticky_tree::CustomTarget {
                find: Box::new(move |operation| {
                    let mut lookup = FileRowLookup {
                        worktree_id,
                        target: None,
                    };
                    operation.custom(None, cosmic::iced::Rectangle::default(), &mut lookup);
                    let target = lookup.target?;
                    find_visible
                        .iter()
                        .position(|&idx| source_rows[idx].path == target)
                }),
                enter: Box::new(move |at, bounds, operation| {
                    let mut enter = FileRowMarker::Enter {
                        worktree_id,
                        path: source_rows[emit_visible[at]].path.clone(),
                    };
                    operation.custom(None, bounds, &mut enter);
                }),
                exit: Box::new(|_, bounds, operation| {
                    let mut exit = FileRowMarker::Exit;
                    operation.custom(None, bounds, &mut exit);
                }),
            },
            build_row,
        )
    } else {
        crate::sticky_tree::culled_rows(
            index,
            PANEL_ROW_HEIGHT,
            None::<fn(usize) -> crate::interaction::RowMark>,
            build_row,
        )
    };
    let mut list_children = Vec::with_capacity(ignored_errors.len() + 2);
    list_children.extend(ignored_errors);
    list_children.push(rows);
    list_children.push(slot((flat && hidden > 0).then(|| {
        among_rows(
            design::caption(format!(
                "{} more {} not shown — narrow the filter.",
                grouped_count(hidden as u64),
                if hidden == 1 { "file" } else { "files" }
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word),
        )
        .into()
    })));
    let list = widget::column::with_children(list_children);
    FilesParts {
        filter: state.worktree_view.files_filter_open.then_some(filter),
        notice: notice.map(|notice| {
            among_rows(design::caption(notice).wrapping(cosmic::iced::widget::text::Wrapping::Word))
                .into()
        }),
        list: list.into(),
    }
}

/// A Files row's Git status: the mark and color Changes gives the file, or for
/// a folder a dot in the color of what it holds. A folder that holds a conflict
/// has the conflict's letter instead: it is what has to be found, and a dot
/// tells it apart by color alone. Changes tells an added file
/// from an untracked one by the section it is in, which the tree lacks, so
/// here the added one has its letter.
pub(super) fn tree_git_mark<'a>(
    status: TreeGitStatus,
    directory: bool,
) -> Element<'a, SidebarAction> {
    let tone = status.tone();
    let dot = directory && status != TreeGitStatus::Conflicted;
    let mark: Element<'a, SidebarAction> = if dot {
        widget::container(widget::Space::new())
            .width(FOLDER_MARK_SIZE)
            .height(FOLDER_MARK_SIZE)
            .class(theme::Container::custom(move |theme| {
                let cosmic = theme.cosmic();
                let color: cosmic::iced::Color = match tone {
                    BadgeTone::Success => cosmic.success.base.into(),
                    BadgeTone::Warning => cosmic.warning.base.into(),
                    BadgeTone::Danger => cosmic.destructive.base.into(),
                    BadgeTone::Neutral => design::muted_icon_color(theme),
                };
                cosmic::iced::widget::container::Style {
                    background: Some(cosmic::iced::Background::Color(color)),
                    border: cosmic::iced::Border {
                        radius: (FOLDER_MARK_SIZE / 2.0).into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }))
            .into()
    } else {
        match status {
            TreeGitStatus::Untracked => super::chrome::toned_icon(Icon::AddedFile, tone),
            TreeGitStatus::Modified => semantic_caption("M", tone),
            TreeGitStatus::TypeChanged => semantic_caption("T", tone),
            TreeGitStatus::Renamed => semantic_caption("R", tone),
            TreeGitStatus::Copied => semantic_caption("C", tone),
            TreeGitStatus::Added => semantic_caption("A", tone),
            TreeGitStatus::Deleted => semantic_caption("D", tone),
            TreeGitStatus::Conflicted => semantic_caption("U", tone),
        }
    };
    crate::interaction::tooltip(
        // As tall as the row, so its meaning isn't hidden behind a tiny dot.
        widget::container(mark)
            .center_x(Length::Fixed(list::ICON))
            .center_y(Length::Fixed(PANEL_ROW_HEIGHT)),
        crate::interaction::TipBody::Text(status.describe(directory).into()),
    )
}

const FOLDER_MARK_SIZE: f32 = 6.0;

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
/// rows scrolling beneath the filter and notice, or at natural height for a
/// region that scrolls as a whole.
struct FilesParts<'a> {
    /// The filter, while it is open.
    filter: Option<Element<'a, SidebarAction>>,
    /// Why results are empty, incomplete, or still loading.
    notice: Option<Element<'a, SidebarAction>>,
    /// The virtualized rows, then what a capped folder search left out.
    list: Element<'a, SidebarAction>,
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
                        .padding(design::list::scroll_padding(space::XS))
                        .width(Length::Fill),
                )
                .id(files_scroll_id(key))
                .direction(sidebar_scroll_direction())
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
        ])
        .height(Length::Fill)
        .into()
    }

    /// At its natural height, with no scrollable of its own. What is absent
    /// leaves no gap; each part keeps its slot, so the rows' state survives
    /// the filter opening.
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

/// One bounded page of browsable file rows and the total visible row count.
#[cfg(test)]
pub(super) fn visible_file_rows<'a>(
    rows: &'a [FileRow],
    expanded: &BTreeSet<RepoPath>,
    folded_query: &str,
    flat: bool,
    expand_all: bool,
) -> (Vec<&'a FileRow>, usize) {
    file_row_page(rows, expanded, folded_query, flat, expand_all, 0)
}

#[cfg(test)]
pub(super) fn file_row_page<'a>(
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

/// Whether a row of folders from `outermost` to `innermost` is folded: any of
/// them may be the one that was, while each had a row of its own.
pub fn is_folded(folded: &BTreeSet<RepoPath>, outermost: &RepoPath, innermost: &RepoPath) -> bool {
    // A path sorts after those it begins with, so the run lies between its ends.
    folded
        .range::<RepoPath, _>(outermost..=innermost)
        .any(|folder| in_run(folder, outermost, innermost))
}

/// Unfolds the row, or folds its innermost folder: should the others get more
/// changes, those show.
pub fn toggle_folded(folded: &mut BTreeSet<RepoPath>, outermost: &RepoPath, innermost: &RepoPath) {
    let before = folded.len();
    folded.retain(|folder| !in_run(folder, outermost, innermost));
    if folded.len() == before {
        folded.insert(innermost.clone());
    }
}

fn in_run(folder: &RepoPath, outermost: &RepoPath, innermost: &RepoPath) -> bool {
    folder.as_path().starts_with(outermost.as_path())
        && innermost.as_path().starts_with(folder.as_path())
}

/// Change trees start expanded. A folded directory hides its descendants
/// without allocating a second copy of the tree.
pub(super) fn visible_change_rows<'a>(
    rows: &'a [FileRow],
    collapsed: Option<&BTreeSet<RepoPath>>,
    flat: bool,
) -> (Vec<&'a FileRow>, usize) {
    let mut visible = Vec::new();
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
        visible.push(row);
        if !flat
            && row.directory
            && collapsed.is_some_and(|paths| is_folded(paths, &row.path, &row.innermost))
        {
            skip_below = Some(row.depth);
        }
    }
    let total = visible.len();
    (visible, total)
}

/// View over a change or branch tree's visible rows. Borrows precomputed
/// indices when nothing is folded or in flat mode, and reuses cached filtered
/// indices when folders are folded so `view()` allocates nothing on steady
/// frames.
enum VisibleChangeTree<'a> {
    All(&'a [FileRow]),
    Flat {
        tree: &'a [FileRow],
        indices: &'a [usize],
    },
    Cached {
        tree: &'a [FileRow],
        indices: Arc<[usize]>,
    },
}

impl<'a> VisibleChangeTree<'a> {
    fn select(
        tree: &'a [FileRow],
        tree_index: &'a crate::sticky_tree::TreeIndex,
        flat_indices: &'a [usize],
        flat_index: &'a crate::sticky_tree::TreeIndex,
        cache: &'a source_control_model::FilteredTreeCache,
        collapsed: Option<&BTreeSet<RepoPath>>,
        flat: bool,
    ) -> (Self, crate::sticky_tree::TreeIndexRef<'a>) {
        if flat {
            return (
                Self::Flat {
                    tree,
                    indices: flat_indices,
                },
                crate::sticky_tree::TreeIndexRef::Borrowed(flat_index),
            );
        }
        let Some(collapsed) = collapsed.filter(|paths| !paths.is_empty()) else {
            return (
                Self::All(tree),
                crate::sticky_tree::TreeIndexRef::Borrowed(tree_index),
            );
        };
        let (indices, index) = cache.get_or_build(collapsed, || {
            let mut indices = Vec::with_capacity(tree.len());
            let mut skip_below = None;
            for (idx, row) in tree.iter().enumerate() {
                if let Some(depth) = skip_below {
                    if row.depth > depth {
                        continue;
                    }
                    skip_below = None;
                }
                indices.push(idx);
                if row.directory && is_folded(collapsed, &row.path, &row.innermost) {
                    skip_below = Some(row.depth);
                }
            }
            let index = crate::sticky_tree::TreeIndex::from_entries(indices.iter().map(|&idx| {
                let row = &tree[idx];
                crate::sticky_tree::TreeEntry {
                    key: source_control_model::change_tree_row_key(row.directory, &row.path),
                    depth: row.depth,
                    directory: row.directory,
                }
            }));
            (indices, index)
        });
        (
            Self::Cached { tree, indices },
            crate::sticky_tree::TreeIndexRef::Shared(index),
        )
    }

    fn get(&self, position: usize) -> &'a FileRow {
        match self {
            Self::All(tree) => &tree[position],
            Self::Flat { tree, indices } => &tree[indices[position]],
            Self::Cached { tree, indices } => &tree[indices[position]],
        }
    }
}

/// The tree/flat switch for a list of changed files, as one action that
/// names the arrangement it switches to. Two segments for a two-state choice
/// drew a second selector beside the panel's navigation.
fn list_mode_command(
    key: &ActiveWorktreeKey,
    chrome: &SourceControlChrome,
    current: FileListMode,
    modal_open: bool,
    scope: PanelScope,
) -> PanelCommand {
    let (label, icon, mode) = match current {
        FileListMode::Tree => ("View as list", Icon::List, FileListMode::Flat),
        FileListMode::Flat => ("View as tree", Icon::Tree, FileListMode::Tree),
    };
    PanelCommand {
        icon,
        label: label.into(),
        press: Ok(gated(
            SidebarAction::SetChangeListMode {
                key: key.clone(),
                mode,
            },
            modal_open,
        )),
        id: scope.id(&chrome.list_mode_id, "panel.list-mode", key.worktree_id),
    }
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
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    // A rebase of a detached HEAD has no branch to name.
    let subject = operation
        .subject
        .as_deref()
        .filter(|subject| *subject != "detached HEAD");
    let mut title = match (operation.kind, subject) {
        (OperationKind::Rebase, Some(subject)) => format!("Rebasing {subject}"),
        (OperationKind::CherryPick, Some(subject)) => format!("Cherry-picking “{subject}”"),
        (OperationKind::Revert, Some(subject)) => format!("Reverting “{subject}”"),
        (kind, _) => kind.in_progress().to_owned(),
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
    let id = |kind| scope.entity(kind, key.worktree_id);
    let abort = crate::ui_controls::button::secondary("Abort")
        .name(format!("Abort the {noun}"))
        .id(id("panel.operation.abort"))
        .on_press_maybe(gated(
            SidebarAction::RequestAbortOperation {
                key: key.clone(),
                kind: operation.kind,
                extra_changed_files: operation.extra_changed_files,
            },
            gate,
        ));
    let mut actions = widget::row::with_capacity(4)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .push(widget::Space::new().width(Length::Fill))
        .push(passing_step(key, "abort", abort));
    if skips {
        let skip = crate::ui_controls::button::secondary("Skip")
            .name(format!("Skip this {noun} step"))
            .id(id("panel.operation.skip"))
            .on_press_maybe(gated(
                SidebarAction::SkipOperation {
                    key: key.clone(),
                    kind: operation.kind,
                },
                gate,
            ));
        actions = actions.push(passing_step(key, "skip", skip));
    }
    if continues {
        let proceed = crate::ui_controls::button::primary("Continue")
            .name(format!("Continue the {noun}"))
            .id(id("panel.operation.continue"))
            .on_press_maybe(gated(
                SidebarAction::ContinueOperation {
                    key: key.clone(),
                    kind: operation.kind,
                },
                gate || conflicts > 0,
            ));
        actions = actions.push(passing_step(key, "continue", proceed));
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
                width: design::BORDER_WIDTH,
                color: design::hairline(theme),
            },
            // It goes on only once the person says how. The mark says so.
            icon_color: Some(design::warning_color(theme)),
            ..Default::default()
        }
    }))
    .into()
}

fn changes_section<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    menus: FileMenus<'a>,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let mut column = widget::column::with_capacity(source.groups().len() + 2)
        .spacing(space::XS)
        // A slot, so the banner coming and going moves no row's state.
        .push(slot(source.operation.as_ref().map(|operation| {
            operation_banner(source, operation, modal_open, scope)
        })));
    if source.groups().iter().all(ChangeGroup::is_empty) {
        column = column.push(among_rows(design::caption(
            if source.totals.untracked_omitted {
                "No tracked changes."
            } else if source.operation.is_some() {
                // Under a banner that asks for a commit, "clean" would read
                // as nothing left to do.
                "No changes in the working tree."
            } else {
                "Nothing to commit."
            },
        )));
        // With nothing to commit the commit box is gone, but the last commit
        // can still be reworded: amending brings the box back for it. Not
        // once it is pushed, where amending would split the branch from its
        // upstream so that a plain push could no longer send it.
        if source.head_oid.is_some()
            && source.operation.is_none()
            && !source.head_is_pushed()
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
    let picked = state.count_picked_changes(source);
    for group in source.groups() {
        // A collapsed untracked group remains discoverable because its
        // snapshot omits the walk. Hide a measured empty group instead of
        // spending two rows announcing that there are no files.
        let overflow = group.area == ChangeArea::Untracked && source.untracked_overflow;
        if group.is_empty()
            && !overflow
            && (group.area != ChangeArea::Untracked
                || state.section_expanded(PanelSection::Untracked))
        {
            continue;
        }
        let section = PanelSection::for_area(group.area);
        let expanded = state.section_expanded(section);
        let actions = (expanded && !overflow).then(|| {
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
        let section_count = if overflow && expanded && !group.is_empty() {
            let shown = group.rows().len();
            let omitted = usize::try_from(source.untracked_overflow_count).unwrap_or(usize::MAX);
            let total = shown.saturating_add(omitted);
            Some(if source.untracked_overflow_at_least {
                RowCount::at_least(total)
            } else {
                RowCount::exact(total)
            })
        } else {
            (group.area != ChangeArea::Untracked || expanded && !overflow)
                .then(|| RowCount::exact(group.rows().len()))
        };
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
            section_count,
            expanded,
            modal_open,
            actions,
            || {
                if overflow && group.is_empty() {
                    among_rows(design::caption(
                        "Too many files to list. If they don't belong in the repository, add their folder to .gitignore.",
                    ))
                    .into()
                } else if overflow {
                    let plus = if source.untracked_overflow_at_least {
                        "+"
                    } else {
                        ""
                    };
                    let notice = format!(
                        "Showing first {} untracked files ({}{} more). If they don't belong in the repository, add their folder to .gitignore.",
                        group.rows().len(),
                        source.untracked_overflow_count,
                        plus,
                    );
                    widget::column::with_children(vec![
                        change_group_view(state, source, group, picked, menus, modal_open, scope),
                        among_rows(design::caption(notice)).into(),
                    ])
                    .spacing(space::XS)
                    .into()
                } else if group.is_empty() {
                    let noun = match group.area {
                        ChangeArea::Conflict => "conflicted files",
                        ChangeArea::Staged => "staged changes",
                        ChangeArea::Unstaged => "unstaged changes",
                        ChangeArea::Untracked => "untracked files",
                    };
                    among_rows(design::caption(format!("No {noun}."))).into()
                } else {
                    change_group_view(state, source, group, picked, menus, modal_open, scope)
                }
            },
        ));
    }
    if let Some(stashes) = state
        .stashes(&source.key)
        .filter(|stashes| !stashes.is_empty())
    {
        let section = PanelSection::Stashes;
        let expanded = state.section_expanded(section);
        column = column.push(panel_section(
            &source.key,
            section,
            scope.id(
                source.chrome.section_id(section),
                "panel.section",
                format!("{}.{section:?}", source.key.worktree_id),
            ),
            Some(RowCount::exact(stashes.len())),
            expanded,
            modal_open,
            None,
            || stashes_view(state, source, stashes, modal_open, scope),
        ));
    }
    column.into()
}

/// The repository's stashes, newest first, with this branch's before those
/// another branch or worktree put aside.
fn stashes_view<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    stashes: &'a [Stash],
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let calendar = crate::ui_controls::Calendar::now();
    let here = source.branch.as_ref().map(|branch| branch.as_str());
    let (ours, others): (Vec<_>, Vec<_>) = stashes
        .iter()
        .partition(|stash| here.is_some() && stash.branch.as_deref() == here);
    let listed: Vec<_> = ours.into_iter().chain(others).collect();
    let marks: Vec<_> = listed
        .iter()
        .map(|stash| stash_mark(&source.key, stash))
        .collect();
    let expanded_stash = state.expanded_stash(&source.key);
    let rows = listed
        .into_iter()
        .enumerate()
        .map(|(at, stash)| -> Element<'a, SidebarAction> {
            let command =
                |control, button| passing_to_stashes(&source.key, &marks, at, control, button);
            let when = jiff::Timestamp::from_second(stash.unix_seconds)
                .map(|at| calendar.recent(at).text)
                .unwrap_or_default();
            let detail = match stash.branch.as_deref() {
                Some(branch) if Some(branch) != here => format!("{branch} · {when}"),
                _ => when,
            };
            let suffix = format!("{}.{}", source.key.worktree_id, stash.oid.as_str());
            let expandable = stash.parent.is_some();
            let is_expanded =
                expandable && expanded_stash.is_some_and(|open| open.oid == stash.oid);
            let marked = |chevron, summary| {
                widget::container(crate::ui_controls::leading(chevron, summary))
                    .padding(Padding::from([space::XXS, 0.0]).left(list::INSET))
                    .width(Length::Fill)
            };
            let summary = widget::column::with_children(vec![
                crate::ui_controls::fade_text(&*stash.message)
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::FadeText::caption(detail)
                    .width(Length::Fill)
                    .into(),
            ])
            .width(Length::Fill);
            let heading: Element<'a, SidebarAction> = if expandable {
                let chevron = widget::icon(
                    if is_expanded {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }
                    .handle(),
                )
                .size(design::COMPACT_ICON_SIZE);
                button::custom(marked(Some(chevron.into()), summary))
                    .padding(0)
                    .width(Length::Fill)
                    .class(sidebar_button_style(false))
                    .name(format!(
                        "{} {}",
                        if is_expanded { "Collapse" } else { "Inspect" },
                        stash.message
                    ))
                    .id(scope.entity("panel.stash.toggle", &suffix))
                    .on_press_maybe(gated(
                        SidebarAction::ToggleStash {
                            key: source.key.clone(),
                            stash: stash.clone(),
                        },
                        modal_open,
                    ))
                    .into()
            } else {
                marked(None, summary).into()
            };
            let restore =
                crate::ui_controls::icon_button(Icon::Undo, format!("Restore {}", stash.message))
                    .dense()
                    .id(scope.entity("panel.stash.restore", &suffix));
            let header = widget::row::with_children(vec![
                heading,
                command(
                    STASH_RESTORE,
                    match source.stash_refusal() {
                        Some(reason) => restore.disabled_reason(reason),
                        None => restore.on_press_maybe(gated(
                            SidebarAction::RestoreStash {
                                key: source.key.clone(),
                                stash: stash.oid.clone(),
                            },
                            modal_open,
                        )),
                    }
                    .into(),
                ),
                command(
                    STASH_DELETE,
                    panel_icon_action(
                        Icon::Delete,
                        format!("Delete {}", stash.message),
                        gated(
                            SidebarAction::RequestDropStash {
                                key: source.key.clone(),
                                stash: stash.clone(),
                            },
                            modal_open || source.busy(),
                        ),
                        scope.entity("panel.stash.delete", &suffix),
                    ),
                ),
            ])
            .spacing(space::XS)
            .padding([space::XXS, 0.0])
            .align_y(Alignment::Center);
            if !is_expanded {
                return header.into();
            }
            let mut body: Vec<Element<'a, SidebarAction>> = vec![header.into()];
            match expanded_stash.and_then(|open| open.result.as_ref()) {
                None => {
                    body.push(beneath_stash(design::caption("Loading stashed files…")));
                }
                Some(Err(error)) => {
                    body.push(beneath_stash(
                        design::caption(error)
                            .class(theme::Text::Custom(design::warning_text))
                            .width(Length::Fill),
                    ));
                }
                Some(Ok(entries)) if entries.is_empty() => {
                    body.push(beneath_stash(design::caption(
                        "No file changes in this stash.",
                    )));
                }
                Some(Ok(entries)) => {
                    for file in entries {
                        let entry = &file.entry;
                        let label = entry.old_path.as_ref().map_or_else(
                            || entry.path.display().into_owned(),
                            |old| format!("{} → {}", old.display(), entry.path.display()),
                        );
                        let tone = match entry.kind {
                            ChangeKind::Added => BadgeTone::Success,
                            _ => BadgeTone::Neutral,
                        };
                        let selected = matches!(
                            &state.worktree_view.panel_selection,
                            Some(PanelSelection {
                                path,
                                basis: Some(DiffBasis::CommitToParent { oid, .. }),
                            }) if oid == &file.basis_oid && path == &entry.path
                        );
                        body.push(panel_row(
                            label.clone(),
                            1,
                            crate::file_icon::icon(entry.path.as_path()),
                            vec![
                                crate::ui_controls::file_label(label.clone())
                                    .width(Length::Fill)
                                    .into(),
                                semantic_caption(change_kind_label(entry.kind), tone),
                                design::caption(crate::repository::line_change_counts(
                                    entry.added_lines,
                                    entry.removed_lines,
                                ))
                                .into(),
                            ],
                            Some(SidebarAction::OpenStashFile {
                                key: source.key.clone(),
                                path: entry.path.clone(),
                                old_path: entry.old_path.clone(),
                                oid: file.basis_oid.clone(),
                                parent: file.basis_parent.clone(),
                            }),
                            selected,
                            modal_open,
                            Some(Cow::Owned(label)),
                        ));
                    }
                }
            }
            widget::column::with_children(body).into()
        });
    widget::column::with_children(rows.collect::<Vec<_>>()).into()
}

/// What an opened stash says instead of its files, under its message.
fn beneath_stash<'a>(words: impl Into<Element<'a, SidebarAction>>) -> Element<'a, SidebarAction> {
    among_rows(crate::ui_controls::on_label_column(words))
        .padding(Padding::from([space::XXS, list::INSET]))
        .into()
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
                BranchChanges::Unavailable(reason) => {
                    column.push(among_rows(design::caption(*reason))).into()
                }
                // The view isn't offered; see `PanelView::shown`.
                BranchChanges::OnBase => column.into(),
                BranchChanges::Loading(base_ref) => column
                    .push(among_rows(crate::ui_controls::leading(
                        Some(crate::ui_controls::activity_spinner(
                            14.0,
                            design::muted_icon_color,
                        )),
                        design::caption(format!("Comparing with {}…", base_ref.short_name())),
                    )))
                    .into(),
                BranchChanges::Error { base_ref, message } => column
                    .push(among_rows(
                        design::caption(format!(
                            "Could not compare with {}: {message}",
                            base_ref.short_name()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word),
                    ))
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
    if branch.rows.is_empty() {
        return column
            .push(among_rows(design::caption(format!(
                "No committed changes since branching from {}.",
                branch.base_ref.short_name()
            ))))
            .into();
    }
    // The tab above already names the view and counts its rows; the body
    // says only what the rows were measured against.
    column = column.push(among_rows(design::caption(&*branch.base_label)));
    let flat = state.change_list_mode() == FileListMode::Flat;
    let scope = ChangeTreeScope::Branch;
    let collapsed = state.worktree_view.collapsed_change_directories.get(&scope);
    let (visible, index) = VisibleChangeTree::select(
        &branch.tree,
        &branch.tree_index,
        &branch.flat_indices,
        &branch.flat_index,
        &branch.filtered_cache,
        collapsed,
        flat,
    );
    let visible = std::rc::Rc::new(visible);
    let mark_visible = std::rc::Rc::clone(&visible);
    let key = &source.key;
    let rows = crate::sticky_tree::culled_rows(
        index,
        PANEL_ROW_HEIGHT,
        Some(move |at| {
            let file = mark_visible.get(at);
            let kind = if file.directory {
                RowKind::Folder
            } else {
                RowKind::Item
            };
            review_row_mark(key, &ReviewScope::Branch, kind, &file.path)
        }),
        move |at| {
            let file = visible.get(at);
            if file.directory {
                let folded =
                    collapsed.is_some_and(|paths| is_folded(paths, &file.path, &file.innermost));
                return RowInteraction::listed(
                    panel_folder_row(
                        format!("Folder {}", file.innermost.display()),
                        file.depth,
                        crate::ui_controls::file_label(&*file.chrome.label).width(Length::Fill),
                        SidebarAction::ToggleChangeDirectory {
                            key: source.key.clone(),
                            scope,
                            path: file.path.clone(),
                            innermost: file.innermost.clone(),
                        },
                        !folded,
                        modal_open,
                        file.innermost.display(),
                    ),
                    review_row_mark(
                        &source.key,
                        &ReviewScope::Branch,
                        RowKind::Folder,
                        &file.path,
                    ),
                    None,
                );
            }
            let Ok(index) = branch
                .rows
                .binary_search_by(|row| row.entry.path.cmp(&file.path))
            else {
                return widget::Space::new()
                    .height(Length::Fixed(PANEL_ROW_HEIGHT))
                    .into();
            };
            let row = &branch.rows[index];
            let tone = match row.entry.kind {
                ChangeKind::Added => BadgeTone::Success,
                _ => BadgeTone::Neutral,
            };
            let button = panel_row(
                &*row.label,
                if flat { 0 } else { file.depth },
                crate::file_icon::icon(row.entry.path.as_path()),
                vec![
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
                ],
                Some(SidebarAction::OpenBranchFile {
                    key: source.key.clone(),
                    path: row.entry.path.clone(),
                    old_path: row.entry.old_path.clone(),
                    base_ref: branch.base_ref.clone(),
                    head: branch.head.clone(),
                    merge_base: branch.merge_base.clone(),
                }),
                matches!(&state.worktree_view.panel_selection,
                    Some(PanelSelection {
                        path, basis: Some(DiffBasis::MergeBaseToHead { base_ref, head, merge_base })
                    }) if path == &row.entry.path && base_ref == &branch.base_ref
                        && head == &branch.head && merge_base == &branch.merge_base
                ),
                modal_open,
                Some(Cow::Borrowed(&*row.label)),
            );
            RowInteraction::listed(
                button,
                review_row_mark(
                    &source.key,
                    &ReviewScope::Branch,
                    RowKind::Item,
                    &row.entry.path,
                ),
                None,
            )
        },
    );
    column.push(rows).into()
}

fn change_group_view<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    group: &'a ChangeGroup,
    picked: PickedChanges,
    menus: FileMenus<'a>,
    modal_open: bool,
    panel_scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let flat = state.change_list_mode() == FileListMode::Flat;
    let scope = ChangeTreeScope::Area(group.area);
    let collapsed = state.worktree_view.collapsed_change_directories.get(&scope);
    let (visible, index) = VisibleChangeTree::select(
        &group.tree,
        &group.tree_index,
        &group.flat_indices,
        &group.flat_index,
        &group.filtered_cache,
        collapsed,
        flat,
    );
    let visible = std::rc::Rc::new(visible);
    let mark_visible = std::rc::Rc::clone(&visible);
    let key = &source.key;
    let area = group.area;
    let section = PanelSection::for_area(area);
    // The disclosure header above this view already carries the group's name,
    // its count, and its commands; the body is only the virtualized rows.
    crate::sticky_tree::culled_rows(
        index,
        PANEL_ROW_HEIGHT,
        Some(move |at| {
            let file = mark_visible.get(at);
            let kind = if file.directory {
                RowKind::Folder
            } else {
                RowKind::Item
            };
            change_row_mark(key, section, kind, &file.path)
        }),
        move |at| {
            let file = visible.get(at);
            if file.directory {
                let folded =
                    collapsed.is_some_and(|paths| is_folded(paths, &file.path, &file.innermost));
                RowInteraction::listed(
                    panel_folder_row(
                        format!("Folder {}", file.innermost.display()),
                        file.depth,
                        crate::ui_controls::file_label(&*file.chrome.label).width(Length::Fill),
                        SidebarAction::ToggleChangeDirectory {
                            key: source.key.clone(),
                            scope,
                            path: file.path.clone(),
                            innermost: file.innermost.clone(),
                        },
                        !folded,
                        modal_open,
                        file.innermost.display(),
                    ),
                    change_row_mark(
                        &source.key,
                        PanelSection::for_area(group.area),
                        RowKind::Folder,
                        &file.path,
                    ),
                    None,
                )
            } else if let Some(row) = group.visible_path(&file.path) {
                change_row_view(
                    state,
                    source,
                    group.area,
                    row,
                    picked,
                    menus,
                    modal_open,
                    if flat { 0 } else { file.depth },
                    !flat,
                    panel_scope,
                )
            } else {
                widget::Space::new()
                    .height(Length::Fixed(PANEL_ROW_HEIGHT))
                    .into()
            }
        },
    )
}

fn change_row_view<'a>(
    state: &'a SidebarState,
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    picked: PickedChanges,
    menus: FileMenus<'a>,
    modal_open: bool,
    depth: usize,
    tree: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let chrome = &row.chrome;
    // Among picked files the one that is open would look picked too.
    let open = state
        .open_change(area)
        .filter(|_| picked == PickedChanges::default());
    let selected = open == Some(&row.entry.path);
    let tone = if row.entry.conflict.is_some() {
        BadgeTone::Danger
    } else {
        match row.entry.kind {
            ChangeKind::Added | ChangeKind::Untracked => BadgeTone::Success,
            ChangeKind::Unmerged => BadgeTone::Danger,
            _ => BadgeTone::Neutral,
        }
    };
    let mut status = widget::row::with_capacity(3)
        .align_y(Alignment::Center)
        .spacing(space::XS);
    if let Some(pending) = source.pending_index_change(area, &row.entry.path) {
        // It stays where it is until Git has settled every click, so the
        // next row to press doesn't move from under the pointer.
        status = status.push(semantic_caption(pending, BadgeTone::Neutral));
    } else {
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
    }
    let is_picked = state.change_is_picked(&source.key, area, row);
    // On a row that isn't picked, a command is about that row alone.
    let picked = if is_picked {
        picked
    } else {
        PickedChanges::default()
    };
    let identity = panel_row(
        &*chrome.accessible_name,
        depth,
        crate::file_icon::icon(row.entry.path.as_path()),
        vec![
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
        ],
        Some(SidebarAction::OpenChange {
            key: source.key.clone(),
            path: row.entry.path.clone(),
            area,
        }),
        selected,
        modal_open,
        Some(Cow::Borrowed(&*chrome.label)),
    );
    let identity = if modal_open {
        identity
    } else {
        change_context_controls(identity, move || {
            change_menu(source, area, row, is_picked, picked, menus)
        })
    };
    let commands = row_commands_scoped(source, area, row, picked, modal_open, scope);
    let on_key = |key| {
        commands
            .iter()
            .find(|command| command.key == Some(key))
            .and_then(|command| command.action.clone())
    };
    let (toggle, discard) = (on_key(TOGGLE_STAGED_KEY), on_key(DISCARD_KEY));
    let clear = (!modal_open && state.has_picked_changes(&source.key)).then(|| {
        SidebarAction::ClearPickedChanges {
            key: source.key.clone(),
        }
    });
    let undo =
        (!modal_open && !source.busy() && state.discard_undo(&source.key).is_some()).then(|| {
            SidebarAction::UndoDiscard {
                key: source.key.clone(),
            }
        });
    let mark = change_row_mark(
        &source.key,
        PanelSection::for_area(area),
        RowKind::Item,
        &row.entry.path,
    );
    let identity = RowInteraction::listed(
        identity,
        mark,
        Some(RowKeys {
            space: toggle.clone(),
            delete: discard.clone(),
            escape: clear.clone(),
            undo: undo.clone(),
            select: (!modal_open).then(|| RowSelect {
                key: source.key.clone(),
                area,
                path: row.entry.path.clone(),
                offered: area != ChangeArea::Conflict,
                picked: is_picked,
                open: open.cloned(),
            }),
            described: toggle.is_some().then(|| {
                let toggles = match picked.index {
                    0 | 1 => "it".to_owned(),
                    count => format!("the {count} selected files"),
                };
                let whose = if picked.discard > 1 { "their" } else { "its" };
                Cow::Owned(match (area, &discard) {
                    (ChangeArea::Staged, _) => format!("Space unstages {toggles}"),
                    (ChangeArea::Conflict, _) => "Space marks it resolved".to_owned(),
                    (_, None) => format!("Space stages {toggles}"),
                    (_, Some(_)) => {
                        format!("Space stages {toggles}, Delete discards {whose} changes")
                    }
                })
            }),
        }),
    );
    if commands.is_empty() {
        return identity;
    }
    // Each key does the same on the row's commands, whose tips name it. On a
    // command Space could mean only that command, so on Discard it discards.
    let commands = commands.into_iter().zip(1..).map(|(command, control)| {
        let space = if command.key == Some(DISCARD_KEY) {
            discard.clone()
        } else {
            toggle.clone()
        };
        RowInteraction::listed(
            command.into_element(),
            mark.control(control),
            Some(RowKeys {
                space,
                delete: discard.clone(),
                escape: clear.clone(),
                undo: undo.clone(),
                ..RowKeys::default()
            }),
        )
    });
    let commands = widget::row::with_children(commands).align_y(Alignment::Center);
    let actions = widget::container(commands)
        .align_right(CHANGE_STATUS_WIDTH + list::INSET)
        .height(PANEL_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .class(theme::Container::Custom(Box::new(move |theme| {
            let base: cosmic::iced::Color = theme.current_container().base.into();
            let fill = opaque_row_fill(theme, base, design::Pointer::Over, selected || is_picked);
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

/// What a changed file's menu offers: what its row's click, keys and buttons
/// do, with those keys, and its path. On a picked file it is about all of them.
pub(super) fn change_menu(
    source: &SourceControlModel,
    area: ChangeArea,
    row: &ChangeRow,
    is_picked: bool,
    picked: PickedChanges,
    menus: FileMenus<'_>,
) -> Vec<ChangeEntry> {
    let key = &source.key;
    let path = &row.entry.path;
    let several = picked.index.max(picked.discard) > 1;
    let mut entries = Vec::with_capacity(10);
    if !several {
        let open = SidebarAction::OpenChange {
            key: key.clone(),
            path: path.clone(),
            area,
        };
        entries.push(Some(("Open".to_owned(), Icon::OpenFile, Some(open), None)));
        entries.push(None);
    }
    for command in row_commands_scoped(source, area, row, picked, false, PanelScope::Standalone) {
        let (label, shown) = match (command.key, area) {
            (Some(DISCARD_KEY), _) if picked.discard > 1 => {
                (command.name.into_owned(), ChangeKey::Delete)
            }
            (Some(DISCARD_KEY), _) => ("Discard changes".to_owned(), ChangeKey::Delete),
            _ if picked.index > 1 => (command.name.into_owned(), ChangeKey::Space),
            (_, ChangeArea::Staged) => ("Unstage".to_owned(), ChangeKey::Space),
            (_, ChangeArea::Conflict) => ("Mark resolved".to_owned(), ChangeKey::Space),
            _ => ("Stage".to_owned(), ChangeKey::Space),
        };
        entries.push(Some((label, command.icon, command.action, Some(shown))));
    }
    // No line of a `.gitignore` can name a file with a line break in its name.
    if !several && row.entry.kind == ChangeKind::Untracked && !path.as_bytes().contains(&b'\n') {
        let ignore = SidebarAction::FileCommand {
            key: key.clone(),
            path: path.clone(),
            command: FileCommand::AddToGitignore,
        };
        entries.push(Some((
            "Add to .gitignore".to_owned(),
            Icon::Hide,
            gated(ignore, source.busy()),
            None,
        )));
    }
    if area != ChangeArea::Conflict {
        let gesture = |label: &str, gesture, shown| {
            let select = SidebarAction::SelectChanges {
                key: key.clone(),
                area,
                path: path.clone(),
                gesture,
                open: None,
            };
            Some((label.to_owned(), Icon::Check, Some(select), Some(shown)))
        };
        if entries.last().is_some_and(Option::is_some) {
            entries.push(None);
        }
        entries.push(gesture(
            if is_picked { "Deselect" } else { "Select" },
            ChangeGesture::Toggle,
            ChangeKey::Select,
        ));
        if !several {
            entries.push(gesture(
                "Select all",
                ChangeGesture::Group,
                ChangeKey::SelectAll,
            ));
        } else {
            let clear = SidebarAction::ClearPickedChanges { key: key.clone() };
            entries.push(Some((
                "Clear selection".to_owned(),
                Icon::Close,
                Some(clear),
                Some(ChangeKey::Escape),
            )));
        }
    }
    if !several {
        entries.push(None);
        let paths = file_commands(false, menus).filter(|(_, _, command)| match command {
            FileCommand::CopyPath | FileCommand::CopyRelativePath => true,
            // A deleted file is nowhere to show.
            FileCommand::RevealInFileManager => row.entry.kind != ChangeKind::Deleted,
            FileCommand::Rename
            | FileCommand::CopyFile
            | FileCommand::Delete
            | FileCommand::AddToGitignore => false,
        });
        entries.extend(paths.map(|(label, icon, command)| {
            let action = SidebarAction::FileCommand {
                key: key.clone(),
                path: path.clone(),
                command,
            };
            Some((label, icon, Some(action), None))
        }));
    }
    entries
}

const CHANGE_STATUS_WIDTH: f32 = 100.0;

/// Names a row of a section, so the keyboard stays on it as files are
/// staged around it; see [`crate::interaction::retain_row_focus`].
pub(super) fn change_row_mark(
    key: &ActiveWorktreeKey,
    section: PanelSection,
    kind: RowKind,
    path: impl std::hash::Hash,
) -> RowMark {
    RowMark {
        scope: mark_hash(key),
        list: section as u8,
        // Space stages from either of these.
        group: match section {
            PanelSection::Untracked => PanelSection::Unstaged,
            section => section,
        } as u8,
        kind,
        key: mark_hash(path),
        control: 0,
    }
}

/// The rows that may list a discarded file at `path` once it is back, the most
/// likely first, and then the folders around it, which may be collapsed.
fn restored_rows(key: &ActiveWorktreeKey, path: &RepoPath) -> Vec<RowMark> {
    let mut rows: Vec<RowMark> = [
        PanelSection::Unstaged,
        PanelSection::Untracked,
        PanelSection::Conflicts,
        PanelSection::Staged,
    ]
    .map(|section| change_row_mark(key, section, RowKind::Item, path))
    .into();
    rows.extend(
        path.as_path()
            .ancestors()
            .skip(1)
            .filter_map(|folder| RepoPath::parse(folder).ok())
            .flat_map(|folder| {
                [PanelSection::Unstaged, PanelSection::Untracked]
                    .map(|section| change_row_mark(key, section, RowKind::Folder, &folder))
            }),
    );
    rows
}

/// Marks one of the panel's controls that goes away once it has been used,
/// such as the commit box after the last commit, so that the keyboard goes on
/// to the rows, or to what stands in for them.
fn passing_to_rows<'a>(
    key: &ActiveWorktreeKey,
    control: impl Into<Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    passing_control(
        control,
        Passing {
            about: mark_hash(key),
            scope: mark_hash(key),
            wanted: Vec::new(),
        },
    )
}

/// [`passing_to_rows`] for a button of the operation's banner. The next step
/// may offer another in its place, which the same key pressed again must not
/// press.
fn passing_step<'a>(
    key: &ActiveWorktreeKey,
    step: &str,
    control: impl Into<Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    passing_control(
        control,
        Passing {
            about: mark_hash((key, step)),
            scope: mark_hash(key),
            wanted: Vec::new(),
        },
    )
}

/// The controls of a stash's row.
const STASH_RESTORE: u8 = 0;
const STASH_DELETE: u8 = 1;

/// Names a stash's Restore, the first control of its row. The scope is the
/// stashes' own, so that no file's row hands the keyboard to one.
fn stash_mark(key: &ActiveWorktreeKey, stash: &Stash) -> RowMark {
    let list = PanelSection::Stashes as u8;
    RowMark {
        scope: mark_hash((key, list)),
        list,
        group: list,
        kind: RowKind::Item,
        key: mark_hash(stash.oid.as_str()),
        control: STASH_RESTORE,
    }
}

/// Marks `button`, control `control` of the stash `at` in `stashes`, so that
/// the keyboard stays with that stash as others come and go. Once it has gone,
/// Delete hands on to the next one's, or to that of the one before it, and from
/// the last to the files. Restore goes to the files it brought back at once,
/// where the same key pressed again restores no other stash over them.
fn passing_to_stashes<'a>(
    key: &ActiveWorktreeKey,
    stashes: &[RowMark],
    at: usize,
    control: u8,
    button: Element<'a, SidebarAction>,
) -> Element<'a, SidebarAction> {
    let own = stashes[at].control(control);
    let mut wanted = vec![own];
    if control == STASH_DELETE {
        let next = stashes.get(at + 1);
        let before = at.checked_sub(1).map(|before| &stashes[before]);
        wanted.extend(
            next.into_iter()
                .chain(before)
                .map(|mark| mark.control(control)),
        );
    }
    passing_control(
        marked_control(button, own),
        Passing {
            about: mark_hash((own.key, control)),
            scope: mark_hash(key),
            wanted,
        },
    )
}

/// [`change_row_mark`] for a row of any list a diff steps through.
fn review_row_mark(
    key: &ActiveWorktreeKey,
    scope: &ReviewScope,
    kind: RowKind,
    path: impl std::hash::Hash,
) -> RowMark {
    // Apart from every section's own number.
    const BRANCH: u8 = u8::MAX;
    const COMMIT: u8 = u8::MAX - 1;
    let (scope, list) = match scope {
        ReviewScope::Changes(area) => {
            return change_row_mark(key, PanelSection::for_area(*area), kind, path);
        }
        ReviewScope::Branch => (mark_hash(key), BRANCH),
        ReviewScope::Commit(oid) => (mark_hash((key, oid)), COMMIT),
    };
    RowMark {
        scope,
        list,
        group: list,
        kind,
        key: mark_hash(path),
        control: 0,
    }
}

/// Gives the keyboard to the row of `path` in the list named by `scope`, in
/// the panel whose scrollable is `within`, and brings it into view. While the
/// row isn't drawn, as in a collapsed folder or on another page, the nearest
/// folder around it takes the keyboard, or else its list's heading.
pub fn focus_review_row<T: Send + 'static>(
    within: Id,
    key: &ActiveWorktreeKey,
    scope: &ReviewScope,
    path: &RepoPath,
) -> cosmic::iced::Task<T> {
    let folders = path
        .as_path()
        .ancestors()
        .skip(1)
        .filter_map(|folder| RepoPath::parse(folder).ok())
        .map(|folder| review_row_mark(key, scope, RowKind::Folder, folder));
    let wanted = std::iter::once(review_row_mark(key, scope, RowKind::Item, path))
        .chain(folders)
        .chain([review_row_mark(key, scope, RowKind::Heading, ())])
        .collect();
    focus_row(Some(within), wanted)
}

/// Gives the keyboard to the row of `path` in `area`, in the panel whose
/// scrollable is `within` or else the first that draws it.
pub(super) fn focus_change_row<T: Send + 'static>(
    within: Option<Id>,
    key: &ActiveWorktreeKey,
    area: ChangeArea,
    path: &RepoPath,
) -> cosmic::iced::Task<T> {
    let row = change_row_mark(key, PanelSection::for_area(area), RowKind::Item, path);
    focus_row(within, vec![row])
}

/// The keys a changed file's row answers, as its commands' tips name them.
const TOGGLE_STAGED_KEY: &str = "Space";
const DISCARD_KEY: &str = "Delete";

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
pub(super) struct IconCommand<'a> {
    pub(super) icon: Icon,
    pub(super) name: Cow<'a, str>,
    /// `None` while a dialog is on screen; see [`gated`].
    pub(super) action: Option<SidebarAction>,
    /// The key that does the same while the row has the keyboard.
    pub(super) key: Option<&'static str>,
    pub(super) id: Id,
}

impl<'a> IconCommand<'a> {
    fn into_element(self) -> Element<'a, SidebarAction> {
        let tip = crate::interaction::TipBody::from(self.name).shortcut(self.key);
        panel_icon_action(self.icon, tip, self.action, self.id)
    }
}

/// The commands one change group's header offers, in the order it draws them.
///
/// Which commands exist is a fact about the area: conflicts are staged to mark
/// them resolved, there is no unstage for an unmerged path, and untracked paths
/// have nothing to unstage from. An in-flight Git command disables the actions
/// in place, because a second mutation against the same index would race the first.
#[cfg(test)]
pub(super) fn group_commands<'a>(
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
    // With every file clicked there is nothing left for a command to do,
    // though Git may have finished and only the panel has yet to read it.
    let idle = |command| {
        !group
            .rows()
            .iter()
            .any(|row| takes_group_command(source, group.area, command, row))
    };
    let mut commands = Vec::with_capacity(2);
    if group.area == ChangeArea::Staged {
        commands.push(IconCommand {
            icon: Icon::Minus,
            name: (&*chrome.unstage_all_name).into(),
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Unstage,
                },
                modal_open || !source.accepts_index_changes() || idle(ChangeGroupCommand::Unstage),
            ),
            key: None,
            id: scope.id(&chrome.unstage_all_id, "panel.group.unstage", &suffix),
        });
    } else {
        commands.push(IconCommand {
            icon: Icon::Plus,
            name: (&*chrome.stage_all_name).into(),
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Stage,
                },
                modal_open || !source.accepts_index_changes() || idle(ChangeGroupCommand::Stage),
            ),
            key: None,
            id: scope.id(&chrome.stage_all_id, "panel.group.stage", &suffix),
        });
    }
    if matches!(group.area, ChangeArea::Unstaged | ChangeArea::Untracked) {
        commands.push(IconCommand {
            icon: Icon::Undo,
            name: (&*chrome.discard_all_name).into(),
            action: gated(
                SidebarAction::ChangeGroup {
                    key: key.clone(),
                    area: group.area,
                    command: ChangeGroupCommand::Discard,
                },
                modal_open || source.busy() || idle(ChangeGroupCommand::Discard),
            ),
            key: None,
            id: scope.id(&chrome.discard_all_id, "panel.group.discard", &suffix),
        });
    }
    commands
}

/// Whether a command on the whole group in `area` includes `row`.
///
/// Git would refuse to stage or unstage some of those already clicked a
/// second time, and the rest with them. A discard would lose the work the
/// person had just asked to stage, or what they unstaged and can't see in
/// this group yet.
pub(super) fn takes_group_command(
    source: &SourceControlModel,
    area: ChangeArea,
    command: ChangeGroupCommand,
    row: &ChangeRow,
) -> bool {
    let clicked = |area| source.pending_index_change(area, &row.entry.path).is_some();
    !clicked(area) && !(command == ChangeGroupCommand::Discard && clicked(ChangeArea::Staged))
}

/// Resolve against the current fenced model, rather than cloning every path
/// into every redraw's button message.
pub fn resolve_group_command(
    state: &SidebarState,
    source: &SourceControlModel,
    action: &SidebarAction,
) -> Option<SidebarAction> {
    let (SidebarAction::ChangeGroup { key, command, .. }
    | SidebarAction::ChangePicked { key, command }) = action
    else {
        return None;
    };
    let refused = match command {
        ChangeGroupCommand::Discard => source.busy(),
        _ => !source.accepts_index_changes(),
    };
    if key != &source.key || refused {
        return None;
    }
    let SidebarAction::ChangeGroup { area, .. } = action else {
        return picked_command(state, source, *command);
    };
    let group = source.group(*area)?;
    if group.is_empty() {
        return None;
    }
    let unclicked = || {
        let selection: Vec<_> = group
            .rows()
            .iter()
            .filter(|row| takes_group_command(source, *area, *command, row))
            .map(ChangeRow::selection)
            .collect();
        (!selection.is_empty()).then_some(selection)
    };
    match command {
        ChangeGroupCommand::Stage if *area != ChangeArea::Staged => Some(SidebarAction::Stage {
            key: key.clone(),
            selection: unclicked()?,
        }),
        ChangeGroupCommand::Unstage if *area == ChangeArea::Staged => {
            Some(SidebarAction::Unstage {
                key: key.clone(),
                selection: unclicked()?,
            })
        }
        ChangeGroupCommand::Discard
            if matches!(area, ChangeArea::Unstaged | ChangeArea::Untracked) =>
        {
            Some(SidebarAction::RequestDiscard {
                key: key.clone(),
                request: discard_request(key, *area, unclicked()?),
            })
        }
        _ => None,
    }
}

/// `command` on the picked files the list shows, in one request.
fn picked_command(
    state: &SidebarState,
    source: &SourceControlModel,
    command: ChangeGroupCommand,
) -> Option<SidebarAction> {
    let (untracked, tracked): (Vec<_>, Vec<_>) = state
        .picked_changes(source)
        .into_iter()
        .filter(|(area, row)| {
            command.applies_to(*area) && takes_group_command(source, *area, command, row)
        })
        .partition(|(area, _)| *area == ChangeArea::Untracked);
    if tracked.is_empty() && untracked.is_empty() {
        return None;
    }
    let key = source.key.clone();
    let tracked = tracked.into_iter().map(|(_, row)| row.selection());
    let untracked = untracked.into_iter().map(|(_, row)| row);
    Some(match command {
        ChangeGroupCommand::Stage => SidebarAction::Stage {
            key,
            selection: tracked.chain(untracked.map(ChangeRow::selection)).collect(),
        },
        ChangeGroupCommand::Unstage => SidebarAction::Unstage {
            key,
            selection: tracked.collect(),
        },
        ChangeGroupCommand::Discard => SidebarAction::RequestDiscard {
            request: DiscardRequest {
                worktree: key.canonical_path.clone(),
                tracked: tracked.collect(),
                untracked: untracked.map(|row| row.entry.path.clone()).collect(),
                confirmed: false,
            },
            key,
        },
    })
}

/// The same three commands for one row, against that row alone.
#[cfg(test)]
pub(super) fn row_commands<'a>(
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    modal_open: bool,
) -> Vec<IconCommand<'a>> {
    row_commands_scoped(
        source,
        area,
        row,
        PickedChanges::default(),
        modal_open,
        PanelScope::Standalone,
    )
}

/// One row's commands. Where it is one of several `picked`, they are about all
/// of those.
fn row_commands_scoped<'a>(
    source: &'a SourceControlModel,
    area: ChangeArea,
    row: &'a ChangeRow,
    picked: PickedChanges,
    modal_open: bool,
    scope: PanelScope,
) -> Vec<IconCommand<'a>> {
    let key = &source.key;
    let chrome = &row.chrome;
    let suffix = format!(
        "{}.{:?}.{}",
        key.worktree_id,
        area,
        path_key(&row.entry.path)
    );
    if source.pending_index_change(area, &row.entry.path).is_some() {
        return Vec::new();
    }
    let on_picked = |command| SidebarAction::ChangePicked {
        key: key.clone(),
        command,
    };
    let mut commands = Vec::with_capacity(2);
    if area == ChangeArea::Staged {
        let (name, action) = if picked.index > 1 {
            (
                format!("Unstage {} files", picked.index).into(),
                on_picked(ChangeGroupCommand::Unstage),
            )
        } else {
            (
                (&*chrome.unstage_name).into(),
                SidebarAction::Unstage {
                    key: key.clone(),
                    selection: vec![row.selection()],
                },
            )
        };
        commands.push(IconCommand {
            icon: Icon::Minus,
            name,
            action: gated(action, modal_open || !source.accepts_index_changes()),
            key: Some(TOGGLE_STAGED_KEY),
            id: scope.id(&chrome.unstage_id, "panel.change.unstage", &suffix),
        });
    } else {
        let (name, action) = if picked.index > 1 {
            (
                format!("Stage {} files", picked.index).into(),
                on_picked(ChangeGroupCommand::Stage),
            )
        } else {
            (
                (&*chrome.stage_name).into(),
                SidebarAction::Stage {
                    key: key.clone(),
                    selection: vec![row.selection()],
                },
            )
        };
        commands.push(IconCommand {
            icon: Icon::Plus,
            name,
            action: gated(action, modal_open || !source.accepts_index_changes()),
            key: Some(TOGGLE_STAGED_KEY),
            id: scope.id(&chrome.stage_id, "panel.change.stage", &suffix),
        });
    }
    if matches!(area, ChangeArea::Unstaged | ChangeArea::Untracked) {
        let (name, action) = if picked.discard > 1 {
            (
                format!("Discard {} files", picked.discard).into(),
                on_picked(ChangeGroupCommand::Discard),
            )
        } else {
            (
                (&*chrome.discard_name).into(),
                SidebarAction::RequestDiscard {
                    key: key.clone(),
                    request: single_discard_request(key, area, row),
                },
            )
        };
        commands.push(IconCommand {
            icon: Icon::Undo,
            name,
            action: gated(
                action,
                // Work being unstaged comes back to this row, unseen as yet.
                modal_open
                    || source.busy()
                    || source
                        .pending_index_change(ChangeArea::Staged, &row.entry.path)
                        .is_some(),
            ),
            key: Some(DISCARD_KEY),
            id: scope.id(&chrome.discard_id, "panel.change.discard", &suffix),
        });
    }
    commands
}

/// An unconfirmed discard of a group's rows in `selection`.
fn discard_request(
    key: &ActiveWorktreeKey,
    area: ChangeArea,
    selection: Vec<PathSelection>,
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

pub(super) fn compose_commit_message(subject: &str, description: &str) -> String {
    if description.trim().is_empty() {
        subject.to_owned()
    } else {
        format!("{subject}\n\n{description}")
    }
}

fn commit_input_border(theme: &cosmic::Theme, focused: bool) -> cosmic::iced::Border {
    let rest = design::hairline(theme);
    cosmic::iced::Border {
        radius: design::RADIUS_S.into(),
        width: design::BORDER_WIDTH,
        color: if focused {
            design::focused_edge(theme, rest)
        } else {
            rest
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
pub fn offers_commit(state: &SidebarState, source: &SourceControlModel) -> bool {
    let draft = state.commit_draft_for(&source.key);
    source.has_uncommitted_changes()
        || source.concludes_operation()
        || source.commits_by_continuing()
        || (draft.amend && source.operation.is_none())
        || !draft.message.trim().is_empty()
}

pub(super) fn fill_commit_draft_entry(draft: &mut CommitDraft, message: &str) {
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
pub(super) fn upload_control<'a>(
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
            // Pushing leaves nothing to push.
            let push = passing_to_rows(key, push);
            if let Some(counts) = counts {
                Some(
                    widget::row::with_children(vec![push, design::caption(counts).into()])
                        .spacing(space::XXS)
                        .align_y(cosmic::iced::Alignment::Center)
                        .into(),
                )
            } else {
                Some(push)
            }
        }
        // A repository with no remote has nowhere to publish to.
        None if source.remotes.is_empty() => None,
        None if !source.upstream_reported() => Some(
            scale(crate::ui_controls::icon_button(
                Icon::Push,
                format!("Publish {}: choose a remote and upstream", branch.as_str()),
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

/// Whether the last fetch found commits to pull. Those the branch replaced
/// are not for pulling.
fn offers_pull(source: &SourceControlModel) -> bool {
    matches!(source.tracking, TrackingState::Compared { behind, .. } if behind > 0)
        && source.upstream_replaced == 0
}

/// Fetch, for a branch with an upstream to ask, in the inspector's menu.
fn fetch_command(
    source: &SourceControlModel,
    modal_open: bool,
    scope: PanelScope,
) -> Option<PanelCommand> {
    source.branch.as_ref().filter(|_| !source.detached)?;
    let remote = source.upstream.as_ref()?.remote();
    let key = &source.key;
    Some(PanelCommand {
        icon: Icon::Fetch,
        label: format!("Fetch from {remote}").into(),
        press: if source.busy() {
            Err("Git operation in progress".into())
        } else {
            Ok(gated(
                SidebarAction::Fetch {
                    key: key.clone(),
                    remote: remote.to_owned(),
                },
                modal_open,
            ))
        },
        id: scope.entity("panel.fetch", key.worktree_id),
    })
}

/// Pull when the last fetch found commits to pull, else Fetch, which finds
/// them. Commits the branch replaced are not for pulling. `None` for a branch with no upstream to pull from.
fn download_control<'a>(
    state: &SidebarState,
    source: &'a SourceControlModel,
    modal_open: bool,
    dense: bool,
    scope: PanelScope,
) -> Option<Element<'a, SidebarAction>> {
    let key = &source.key;
    let branch = source.branch.as_ref().filter(|_| !source.detached)?;
    let target = source.upstream.as_ref()?;
    let remote = || target.remote().to_owned();
    let idle = !modal_open && !source.busy();
    let (icon, label, action) = match source.tracking {
        TrackingState::Compared { ahead, behind, .. }
            if behind > 0 && source.upstream_replaced == 0 =>
        {
            let label = format!(
                "Pull {} from {}",
                digest::commits(behind),
                digest::destination(target)
            );
            if ahead > 0 {
                (
                    Icon::Download,
                    label,
                    SidebarAction::TogglePullChoice { key: key.clone() },
                )
            } else {
                (
                    Icon::Download,
                    label,
                    SidebarAction::Pull {
                        key: key.clone(),
                        branch: branch.clone(),
                        remote: remote(),
                        how: PullHow::FastForward,
                    },
                )
            }
        }
        _ => (
            Icon::Fetch,
            format!("Fetch from {}", target.remote()),
            SidebarAction::Fetch {
                key: key.clone(),
                remote: remote(),
            },
        ),
    };
    let pulls = icon == Icon::Download;
    let mut control = crate::ui_controls::icon_button(icon, label)
        .selected(pulls && state.asks_how_to_pull(key))
        .id(pull_focus_id(scope, key));
    if dense {
        control = control.dense();
    }
    Some(
        match source.operation.as_ref().filter(|_| pulls) {
            Some(operation) => control.disabled_reason(format!(
                "Finish or abort the {} first",
                operation.kind.noun()
            )),
            None => control.on_press_maybe(idle.then_some(action)),
        }
        .into(),
    )
}

/// How to join a branch and its upstream when each has commits the other
/// doesn't. Beneath a push the remote `refused`, whose reason already says
/// so, only the choice is drawn, and it goes with the reason. Where the branch
/// replaced what the remote has, that is said instead: either choice would
/// bring it back.
fn pull_choice<'a>(
    source: &'a SourceControlModel,
    refused: bool,
    modal_open: bool,
    scope: PanelScope,
) -> Option<Element<'a, SidebarAction>> {
    let key = &source.key;
    let branch = source.branch.as_ref().filter(|_| !source.detached)?;
    if source.operation.is_some() {
        return None;
    }
    let caption = |text: String| {
        design::caption(text).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
    };
    let Some(target) = source.upstream.as_ref() else {
        // It was being published, to a name the remote already has.
        return refused.then(|| {
            caption(
                "Publish it under another name, or merge or rebase onto those commits in a terminal first.".to_owned(),
            )
            .into()
        });
    };
    if source.upstream_replaced > 0 {
        return refused.then(|| replace_upstream(source, branch, target, modal_open, scope));
    }
    let destination = digest::destination(target);
    let standing = match source.tracking {
        _ if refused => None,
        TrackingState::Compared { ahead, behind, .. } if ahead > 0 && behind > 0 => Some(format!(
            "{} has {} that {destination} doesn’t, and is missing {}.",
            branch.as_str(),
            digest::commits(ahead),
            digest::commits(behind),
        )),
        // It was answered some other way, as by an agent.
        _ => return None,
    };
    let uncommitted = source.has_tracked_changes();
    let choice = |label: &'static str, tip: String, how: PullHow| {
        let button = crate::ui_controls::button::secondary(label)
            .compact()
            .name(tip.clone())
            .id(pull_how_focus_id(scope, key, how));
        if uncommitted && how == PullHow::Rebase {
            return button
                .disabled_reason("Commit or stash your changes to rebase")
                .into();
        }
        crate::interaction::tooltip(
            button.on_press_maybe(gated(
                SidebarAction::Pull {
                    key: key.clone(),
                    branch: branch.clone(),
                    remote: target.remote().to_owned(),
                    how,
                },
                modal_open || source.busy(),
            )),
            tip,
        )
    };
    let choices = widget::row::with_capacity(4)
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .push(passing_to_rows(
            key,
            choice(
                "Rebase",
                format!("Rebase this branch’s commits onto {destination}"),
                PullHow::Rebase,
            ),
        ))
        .push(passing_to_rows(
            key,
            choice(
                "Merge",
                format!("Merge {destination} into this branch"),
                PullHow::Merge,
            ),
        ))
        .push_maybe((!refused).then(|| widget::Space::new().width(Length::Fill)))
        .push_maybe((!refused).then(|| {
            crate::ui_controls::button::quiet("Cancel")
                .compact()
                .on_press_maybe(gated(
                    SidebarAction::TogglePullChoice { key: key.clone() },
                    modal_open,
                ))
        }));
    Some(
        widget::column::with_capacity(3)
            .spacing(space::XS)
            .push_maybe(standing.map(caption))
            .push_maybe(
                uncommitted.then(|| caption("Commit or stash your changes to rebase.".to_owned())),
            )
            .push(choices)
            .into(),
    )
}

/// How to replace what the upstream has with a branch that dropped commits of
/// it, by a command to copy into a terminal. While commits from elsewhere have
/// to be brought over, the push is given only as the end of that: on its own
/// it would delete them after a copy that failed.
fn replace_upstream<'a>(
    source: &'a SourceControlModel,
    branch: &ValidatedBranchName,
    target: &PushTarget,
    modal_open: bool,
    scope: PanelScope,
) -> Element<'a, SidebarAction> {
    let key = &source.key;
    let name = branch.as_str();
    let destination = digest::destination(target);
    let replaced = source.upstream_replaced;
    let behind = match source.tracking {
        TrackingState::Compared { behind, .. } => behind.max(replaced),
        _ => replaced,
    };
    let new = behind - replaced;
    let them = |count: u64| if count == 1 { "it" } else { "them" };
    let caption = |text: String| {
        design::caption(text).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
    };
    let command_row = |command: String, control: &str| -> Element<'a, SidebarAction> {
        let copy = crate::ui_controls::icon_button(Icon::Copy, "Copy command")
            .dense()
            .name(format!("Copy the command {command}"))
            .id(scope.entity(control, key.worktree_id))
            .on_press_maybe(gated(
                SidebarAction::CopyCommand {
                    key: key.clone(),
                    command: command.clone(),
                },
                modal_open,
            ));
        crate::command_text::command_row(command, copy.into(), design::base)
    };
    let elsewhere = || {
        format!(
            "{destination} also has {} from elsewhere.",
            digest::commits(new)
        )
    };
    // It doesn't tell whose they were: a pull that was reset away counts too.
    let dropped = || {
        format!(
            "{name} dropped {} of {destination}. Pulling would bring {} back.",
            digest::commits(replaced),
            them(replaced)
        )
    };
    let column = widget::column::with_capacity(3).spacing(space::XS);
    let others = source.upstream_others.as_ref();
    let commands = source.upstream_oid.as_ref().and_then(|seen| {
        let command = match others {
            Some(others) if new > 0 && !others.missing.is_empty() => {
                bring_over_command(branch, &others.missing, target, seen)
            }
            _ => force_push_command(branch, target, seen),
        };
        command.ok().map(|command| (seen, command))
    });
    let Some((seen, command)) = commands else {
        let advice = if new > 0 {
            format!(
                "{} Bring {} over to {name} in a terminal before you replace {destination} with it.",
                elsewhere(),
                them(new)
            )
        } else {
            format!(
                "{} Replacing {destination} in a terminal deletes {}, whoever made {}.",
                dropped(),
                them(replaced),
                them(replaced)
            )
        };
        return caption(advice).into();
    };
    match others {
        _ if new == 0 => column
            .push(caption(format!(
                "{} In a terminal, this deletes {}, whoever made {}:",
                dropped(),
                them(replaced),
                them(replaced)
            )))
            .push(command_row(command, "panel.replace.copy")),
        Some(others) if others.missing.is_empty() && others.noted => column
            .push(caption(format!(
                "{name} dropped {} of {destination} and has commits marked as copies of the rest. Check those first: a marked copy can lack changes. In a terminal, this replaces them all:",
                digest::commits(replaced)
            )))
            .push(command_row(command, "panel.replace.copy")),
        Some(others) if others.missing.is_empty() => column
            .push(caption(format!(
                "{name} dropped {} of {destination} and has the changes of the rest. In a terminal, this replaces them all:",
                digest::commits(replaced)
            )))
            .push(command_row(command, "panel.replace.copy")),
        Some(others) => {
            let count = others.missing.len() as u64;
            let drop = if count == 1 {
                "To drop the commit instead, take the cherry-pick out of the command."
            } else {
                "To drop one of them instead, take its number out of the command."
            };
            let check = if others.noted {
                format!(" {name} has commits marked as copies of others there. Check those first.")
            } else {
                String::new()
            };
            column
                .push(caption(format!(
                    "{destination} also has {} from elsewhere. In a terminal, this copies {} to {name}, then replaces {destination}:",
                    digest::commits(count),
                    them(count)
                )))
                .push(command_row(command, "panel.replace.copy"))
                .push(caption(format!(
                    "If Git stops, nothing was pushed. Finish the cherry-pick and copy the new command here. {drop}{check}"
                )))
        }
        // No push to copy: it would read as the next step, and nothing here
        // can tell whether what the list shows was brought over.
        None => column
            .push(caption(format!(
                "{} In a terminal, this lists what {name} doesn’t have:",
                elsewhere()
            )))
            .push(command_row(
                upstream_log_command(branch, seen),
                "panel.log.copy",
            ))
            .push(caption(format!(
                "Bring over what should stay. A force push of {name} deletes the rest of the list from {destination}, whoever made it."
            ))),
    }
    .into()
}

/// What the push control says it does, in the reader's terms: how many
/// commits go where, as `origin/main` rather than a refspec.
pub(super) fn push_label(branch: &str, target: &PushTarget, tracking: &TrackingState) -> String {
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
pub(super) fn grouped_count(count: u64) -> String {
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
    let amends_another = amending && state.amends_another_commit(source);
    let continuing = source.commits_by_continuing();
    // With nothing staged, Continue commits nothing for the step and the
    // message is not used, so it needs none.
    let continues_without_commit = continuing && source.staged_count == 0;
    // With nothing chosen, the commit takes everything the view lists.
    let commits_all = !amending && source.commits_all();
    let (commit_all_files, leaves_out_repository) = source.commit_all_extent();
    let can_commit = !modal_open
        && !source.busy()
        && (continues_without_commit || !draft.subject.trim().is_empty())
        && (if continuing {
            source.conflict_count() == 0 && !source.has_unstaged_changes()
        } else if amending {
            source.head_oid.is_some() && source.conflict_count() == 0 && !amends_another
        } else {
            source.has_commit_content() || commits_all
        });
    let commit_action = if continuing {
        SidebarAction::ContinueOperation {
            key: key.clone(),
            kind: OperationKind::Rebase,
        }
    } else if commits_all {
        SidebarAction::CommitAll {
            key: key.clone(),
            message: message.to_owned(),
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
    let subject_selected = draft
        .subject_composer
        .0
        .selection_span()
        .selection
        .is_some();
    let mut subject_input =
        crate::ui_controls::field::editor("Commit subject", &draft.subject_composer.0)
            .placeholder("Commit subject")
            .id(scope.id(
                &chrome.commit_input_id,
                "panel.commit.message",
                key.worktree_id,
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .height(Length::Fixed(design::text_body() * 1.3 + 16.0))
            .size(design::text_body())
            .padding([space::S, 10.0])
            .style(commit_description_style)
            .key_binding(move |press| {
                commit_subject_key_binding_for(
                    press,
                    can_commit,
                    &subject_submit,
                    subject_selected,
                    cfg!(target_os = "macos"),
                )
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
        .push(passing_to_rows(key, subject_input));
    let has_subject = !draft.subject.trim().is_empty();

    let description_selected = draft.composer.0.selection_span().selection.is_some();
    let mut commit_input =
        crate::ui_controls::field::editor("Commit description", &draft.composer.0)
            .placeholder("Description (optional)")
            .id(scope.id(
                &chrome.commit_description_id,
                "panel.commit.description",
                key.worktree_id,
            ))
            .height(Length::Fixed(
                (draft.composer.0.line_count().clamp(2, 4) as f32) * design::text_body() * 1.3
                    + 16.0,
            ))
            .style(commit_description_style)
            .size(design::text_body())
            .padding([space::XS, space::S])
            .key_binding(move |press| {
                commit_description_key_binding_for(
                    press,
                    can_commit,
                    &submit,
                    description_selected,
                    cfg!(target_os = "macos"),
                )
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

    let commit_all_label = match commit_all_files {
        1 => "Commit 1 file".to_owned(),
        files => format!("Commit {files} files"),
    };
    let commit_label: Cow<'static, str> = if continuing {
        "Continue rebase".into()
    } else if amending {
        "Amend commit".into()
    } else if commits_all {
        commit_all_label.clone().into()
    } else {
        "Commit".into()
    };
    let kind = source.operation.as_ref().map(|operation| operation.kind);
    let commit_hint = if !has_subject && !continues_without_commit {
        "Enter a commit subject"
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
    } else if commits_all {
        if leaves_out_repository {
            "Nothing is staged; commit every changed file except the repositories inside this one"
        } else {
            "Nothing is staged; commit every changed file"
        }
    } else if !source.has_commit_content() && !amending {
        if source.operation.is_none()
            && source.totals.untracked_omitted
            && !source.untracked_overflow
        {
            "Stage changes, or open Untracked to commit every file"
        } else {
            "Stage changes to commit"
        }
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
    } else if amends_another {
        "The last commit has changed"
    } else if !can_commit && amending && source.head_oid.is_none() {
        "No commit to amend"
    } else if amending {
        "Amend commit"
    } else {
        "Commit"
    };
    // The subject and description fields commit on the platform's command
    // modifier with Enter.
    let commit_chord = crate::interaction::KeyChord::new(format!(
        "{}+Enter",
        cagents::settings::ModifierNames::CURRENT.primary
    ));
    // Ticking Amend relabels Commit in place, as a rebase does.
    let commit = crate::ui_controls::button::primary(if continuing {
        "Continue rebase"
    } else {
        "Commit"
    })
    .instead("Amend commit", amending)
    .instead(commit_all_label, commits_all)
    .icon(Icon::Commit)
    .name(commit_label.clone())
    .id(scope.id(&chrome.commit_id, "panel.commit", key.worktree_id))
    .on_press_maybe(can_commit.then_some(commit_action));
    // Greyed out, it says what it waits for, except beneath a dialog, which
    // greys out everything.
    let commit = if can_commit || modal_open {
        crate::interaction::tooltip(
            commit,
            crate::interaction::RichTip::new(commit_hint).shortcut(commit_chord),
        )
    } else {
        crate::interaction::disabled_tooltip(commit, commit_hint)
    };

    column = column.push(passing_to_rows(key, commit_input));
    let warning = if amends_another {
        Some(
            "The last commit has changed since you began this message. To amend the new one, untick Amend and tick it again.",
        )
    } else {
        (amending && source.head_is_pushed()).then_some(
            "The last commit is already pushed. After amending it, a normal push will be refused.",
        )
    };
    if let Some(warning) = warning {
        column = column.push(among_rows(
            design::caption(warning)
                .class(theme::Text::Custom(design::warning_text))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
        ));
    }
    // Amending needs a commit; an unborn branch has none to offer, and Git
    // will not amend while an operation is stopped.
    let amend = (source.head_oid.is_some() && source.operation.is_none()).then(|| {
        crate::ui_controls::field::checkbox(draft.amend)
            .label("Amend")
            .caption()
            .id(scope.entity("panel.commit.amend", key.worktree_id))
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
        .push(passing_to_rows(key, commit));
    let mut buttons = buttons.push(widget::Space::new().width(Length::Fill));
    if let Some(amend) = amend {
        // With nothing to commit, unticking it takes the commit box away.
        buttons = buttons.push(passing_to_rows(
            key,
            crate::interaction::tooltip(amend, "Replace the last commit instead of adding one"),
        ));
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
        let chosen = publish.remote == *remote;
        remotes = remotes.push(crate::interaction::radio(
            button::custom(design::caption(remote.as_str()))
                .class(sidebar_button_style(chosen))
                .id(id)
                .name(name)
                .selected(chosen)
                .on_press_maybe(gated(
                    SidebarAction::PublishRemoteChanged {
                        key: key.clone(),
                        remote: remote.clone(),
                    },
                    modal_open,
                )),
            chosen,
        ));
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
        among_rows(design::caption("Publish to")).into(),
        remotes.into(),
        passing_to_rows(key, branch_input),
        // A permanent slot: the reason comes and goes as the picker is filled
        // in, and the named controls below it must not move when it does.
        slot(blocked.map(|reason| {
            among_rows(design::caption(reason).wrapping(cosmic::iced::widget::text::Wrapping::Word))
                .into()
        })),
        widget::row::with_children(vec![
            crate::ui_controls::button::secondary("Cancel")
                .id(scope.id(
                    &chrome.publish_cancel_id,
                    "panel.publish.cancel",
                    key.worktree_id,
                ))
                .on_press_maybe(gated(
                    SidebarAction::CancelPublish { key: key.clone() },
                    modal_open,
                ))
                .into(),
            passing_to_rows(key, confirm),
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
        .push(among_rows(
            design::heading(&*commit.chrome.subject).width(Length::Fill),
        ))
        .push(among_rows(commit.chrome.byline()))
        .push(among_rows(design::caption(if commit.parent.is_some() {
            "Changes against first parent"
        } else {
            "Initial commit"
        })));
    match &changes.result {
        None => column = column.push(among_rows(design::caption("Loading changed files…"))),
        Some(Err(error)) => {
            column = column
                .push(among_rows(design::caption(error).width(Length::Fill)))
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
            column = column.push(among_rows(design::caption(format!(
                "{} changed files",
                entries.len()
            ))));
            let scope = ReviewScope::Commit(commit.oid.clone());
            for entry in entries.iter().take(changes.visible_files) {
                let label = entry.old_path.as_ref().map_or_else(
                    || entry.path.display().into_owned(),
                    |old| format!("{} → {}", old.display(), entry.path.display()),
                );
                let tone = match entry.kind {
                    ChangeKind::Added => BadgeTone::Success,
                    _ => BadgeTone::Neutral,
                };
                let button = panel_row(
                    label.clone(),
                    0,
                    crate::file_icon::icon(entry.path.as_path()),
                    vec![
                        crate::ui_controls::file_label(label.clone())
                            .width(Length::Fill)
                            .into(),
                        semantic_caption(change_kind_label(entry.kind), tone),
                        design::caption(crate::repository::line_change_counts(
                            entry.added_lines,
                            entry.removed_lines,
                        ))
                        .into(),
                    ],
                    Some(SidebarAction::OpenCommitFile {
                        key: key.clone(),
                        oid: commit.oid.clone(),
                        path: entry.path.clone(),
                    }),
                    matches!(&state.worktree_view.panel_selection, Some(PanelSelection { path, basis: Some(DiffBasis::CommitToParent { oid, .. }) }) if oid == &commit.oid && path == &entry.path),
                    modal_open,
                    Some(Cow::Owned(label)),
                );
                column = column.push(RowInteraction::listed(
                    button,
                    review_row_mark(key, &scope, RowKind::Item, &entry.path),
                    None,
                ));
            }
            if entries.len() > changes.visible_files {
                let more = row_button(design::caption(format!(
                    "Show more files ({} remaining)",
                    entries.len() - changes.visible_files
                )))
                .on_press_maybe(gated(
                    SidebarAction::ShowMoreCommitFiles {
                        key: key.clone(),
                        oid: commit.oid.clone(),
                    },
                    modal_open,
                ));
                // Where the keyboard returns to from a file not listed yet.
                column = column.push(RowInteraction::listed(
                    more.into(),
                    review_row_mark(key, &scope, RowKind::Heading, ()),
                    None,
                ));
            }
        }
    }
    column.into()
}

#[cfg(test)]
pub(super) fn history_section<'a>(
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
                among_rows(
                    design::caption(notice).wrapping(cosmic::iced::widget::text::Wrapping::Word),
                )
                .into()
            }),
    ));
    let mut rows = widget::column::with_capacity(source.history.len());
    for row in &source.history {
        let chrome = &row.chrome;
        let commit = crate::interaction::keyboard_list_row(
            button::custom(crate::ui_controls::leading(
                Some(
                    Icon::Commit
                        .handle()
                        .icon()
                        .size(design::ROW_ICON_SIZE)
                        .into(),
                ),
                widget::column::with_children(vec![
                    crate::ui_controls::fade_text(&*chrome.subject)
                        .width(Length::Fill)
                        .into(),
                    chrome.byline(),
                ])
                .width(Length::Fill),
            ))
            .padding([space::XS, list::INSET])
            .class(sidebar_button_style(false))
            .on_press_maybe(gated(
                SidebarAction::OpenCommit {
                    key: key.clone(),
                    oid: row.oid.clone(),
                },
                modal_open,
            ))
            .width(Length::Fill),
        );
        rows = rows.push(if modal_open {
            commit
        } else {
            change_context_controls(commit, move || commit_menu(key, &row.oid))
        });
    }
    column = column.push(rows);
    column = column.push(slot((!source.history_complete && !source.unborn).then(
        || {
            // The first page is not "more": labelling it that way while the list is
            // empty hides that nothing has been asked for yet.
            row_button(design::caption(if source.history.is_empty() {
                format!("Load {HISTORY_PAGE_SIZE} commits")
            } else {
                format!("Load {HISTORY_PAGE_SIZE} more commits")
            }))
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

/// The entries of a commit's menu in `History`.
pub(super) fn commit_menu(key: &ActiveWorktreeKey, oid: &Oid) -> Vec<ChangeEntry> {
    let entry = |label: &str, icon, command| {
        let action = SidebarAction::CommitCommand {
            key: key.clone(),
            oid: oid.clone(),
            command,
        };
        Some((label.to_owned(), icon, Some(action), None))
    };
    let open = SidebarAction::OpenCommit {
        key: key.clone(),
        oid: oid.clone(),
    };
    vec![
        Some(("Open".to_owned(), Icon::Commit, Some(open), None)),
        None,
        entry("Copy commit ID", Icon::Copy, CommitCommand::CopyId),
        entry("Copy message", Icon::Copy, CommitCommand::CopyMessage),
        None,
        entry(
            "New worktree from here",
            Icon::WorktreeAdd,
            CommitCommand::NewWorktree,
        ),
    ]
}

/// What the `History` section says instead of, or above, its commit rows.
///
/// Returns `None` only when there are rows to show. "No commits yet." is
/// reserved for an unborn `HEAD`, because a branch whose commits nobody has
/// asked for yet is a different fact: reporting it as an empty repository is
/// how this section came to contradict the commits the repository card beside
/// it was listing at the same moment.
pub(super) fn history_notice(source: &SourceControlModel) -> Option<&'static str> {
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

/// One selectable panel row, indented by tree depth: `icon` in the list
/// grid's icon column, and `parts`, its label then its marks, after it.
///
/// Rows use positional widget state. Their accessible name labels them, and
/// no command addresses an individual row through a widget [`Id`]. Keeping
/// these rows nameless also avoids retaining state for every filtered entry.
fn panel_row<'a>(
    name: impl Into<Cow<'a, str>>,
    depth: usize,
    icon: widget::Icon,
    parts: Vec<Element<'a, SidebarAction>>,
    action: Option<SidebarAction>,
    selected: bool,
    modal_open: bool,
    tooltip: Option<Cow<'a, str>>,
) -> Element<'a, SidebarAction> {
    styled_panel_row(
        name,
        depth,
        icon,
        parts,
        action,
        sidebar_button_style(selected),
        selected,
        modal_open,
        tooltip,
    )
}

/// A folder's [`panel_row`] in a tree that pins the folders it is scrolled
/// into to its top, saying whether it is `open`.
fn panel_folder_row<'a>(
    name: impl Into<Cow<'a, str>>,
    depth: usize,
    label: impl Into<Element<'a, SidebarAction>>,
    action: SidebarAction,
    open: bool,
    modal_open: bool,
    tooltip: impl Into<Cow<'a, str>>,
) -> Element<'a, SidebarAction> {
    let row = styled_panel_row(
        name,
        depth,
        crate::file_icon::folder(open),
        vec![label.into()],
        Some(action),
        pinning_row_style(false),
        false,
        modal_open,
        Some(tooltip.into()),
    );
    crate::interaction::expanded(row, open)
}

fn styled_panel_row<'a>(
    name: impl Into<Cow<'a, str>>,
    depth: usize,
    icon: widget::Icon,
    parts: Vec<Element<'a, SidebarAction>>,
    // `None` renders an inert hierarchy label.
    action: Option<SidebarAction>,
    style: theme::Button,
    selected: bool,
    modal_open: bool,
    tooltip: Option<Cow<'a, str>>,
) -> Element<'a, SidebarAction> {
    let row: Element<'a, SidebarAction> = row_button(crate::ui_controls::file_line(
        depth,
        icon,
        widget::row::with_children(parts)
            .spacing(space::XS)
            .align_y(Alignment::Center),
    ))
    .class(style)
    .name(name)
    .selected(selected)
    .current(selected)
    .on_press_maybe(action.and_then(|action| gated(action, modal_open)))
    .into();
    // Each row's accessible name already states the path, so the tooltip's
    // spoken description stays empty instead of reading it twice.
    let row = match tooltip {
        Some(tip) => crate::interaction::tooltip_described(row, tip, ""),
        None => row,
    };
    crate::interaction::keyboard_list_row(row)
}

/// Names the first few of `paths` and counts the rest.
fn name_files<'a>(paths: impl ExactSizeIterator<Item = &'a RepoPath>) -> String {
    const NAMED: usize = 5;
    let more = paths.len().saturating_sub(NAMED);
    let named = paths
        .take(NAMED)
        .map(|path| path.display().into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    if more > 0 {
        format!("{named} and {more} more")
    } else {
        named
    }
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
    // The files are named: they may be hard to tell behind the dialog, or
    // scrolled out of view.
    if let ([file], []) = (&*pending.request.tracked, &*pending.request.untracked) {
        detail.push(format!(
            "{} will be restored from the index",
            file.path.as_path().display()
        ));
    } else if tracked > 0 {
        detail.push(format!(
            "{tracked} tracked {} will be restored from the index: {}",
            if tracked == 1 { "path" } else { "paths" },
            name_files(pending.request.tracked.iter().map(|file| &file.path)),
        ));
    }
    if let ([], [file]) = (&*pending.request.tracked, &*pending.request.untracked) {
        detail.push(format!(
            "{} will be removed from the worktree",
            file.as_path().display()
        ));
    } else if untracked > 0 {
        detail.push(format!(
            "{untracked} untracked {} will be removed from the worktree: {}",
            if untracked == 1 { "file" } else { "files" },
            name_files(pending.request.untracked.iter()),
        ));
    }
    crate::dialog_ui::confirmation_surface(
        surface_id,
        widget::column::with_children(vec![
            design::title("Discard changes?").into(),
            design::body(detail.join(". "))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            design::caption("You can undo this afterwards.").into(),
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
                    let list = name_files(paths.iter());
                    format!(
                        "{list} in {worktree} still contain conflict markers (<<<<<<< and >>>>>>>)."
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
        GitConfirmation::AbortOperation {
            kind,
            extra_changed_files,
            ..
        } => {
            let noun = kind.noun();
            let files = match *extra_changed_files {
                0 => None,
                1 => Some("1 file".to_owned()),
                count => Some(format!("{count} files")),
            };
            let (body, note) = match files {
                None => (
                    format!(
                        "The {noun} ends unfinished. Conflicts you resolved and changes \
                         you staged for it can be lost."
                    ),
                    "A Git snapshot of the files as they are now is kept.",
                ),
                Some(files) => (
                    format!(
                        "The {noun} ends unfinished. Aborting can discard the conflicts you \
                         resolved and the other changes you made, in {files}."
                    ),
                    "They are saved first, so you can get them back afterwards.",
                ),
            };
            (
                format!("Abort the {noun} in {worktree}?"),
                body,
                note,
                "Abort",
            )
        }
        GitConfirmation::DropStash { stash, .. } => (
            "Delete this stash?".to_owned(),
            match stash.branch.as_deref() {
                Some(branch) => format!(
                    "“{}”, stashed on {branch}, and the changes in it are lost.",
                    stash.message
                ),
                None => format!("“{}” and the changes in it are lost.", stash.message),
            },
            "There is no undo for this.",
            "Delete",
        ),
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

/// Probe handed to widget operations by a virtualized Files tree so
/// [`focus_and_reveal_file_row`] can locate and focus an unmounted file row.
struct FileRowLookup {
    worktree_id: WorktreeId,
    target: Option<RepoPath>,
}

/// Marker emitted around each rendered file-tree row during widget operations
/// so focus can return to a specific path without assigning every row a named
/// [`Id`] (which would make `Tree::take_all_named` sweep hundreds of rows).
pub(super) enum FileRowMarker {
    Enter {
        worktree_id: WorktreeId,
        path: RepoPath,
    },
    Exit,
}

fn file_row_target<'a, Message: 'a>(
    worktree_id: WorktreeId,
    path: RepoPath,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(FileRowTarget {
        enter: FileRowMarker::Enter { worktree_id, path },
        content,
    })
}

struct FileRowTarget<'a, Message> {
    enter: FileRowMarker,
    content: Element<'a, Message>,
}

impl<Message> cosmic::iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for FileRowTarget<'_, Message>
{
    fn size(&self) -> cosmic::iced::Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> cosmic::iced::Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn children(&self) -> Vec<cosmic::iced::advanced::widget::Tree> {
        vec![cosmic::iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut cosmic::iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &cosmic::iced::advanced::layout::Limits,
    ) -> cosmic::iced::advanced::layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        layout: cosmic::iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn cosmic::iced::advanced::widget::Operation,
    ) {
        let bounds = layout.bounds();
        operation.custom(None, bounds, &mut self.enter);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        let mut exit = FileRowMarker::Exit;
        operation.custom(None, bounds, &mut exit);
    }

    fn update(
        &mut self,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        event: &cosmic::iced::Event,
        layout: cosmic::iced::advanced::Layout<'_>,
        cursor: cosmic::iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn cosmic::iced::advanced::Clipboard,
        shell: &mut cosmic::iced::advanced::Shell<'_, Message>,
        viewport: &cosmic::iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &cosmic::iced::advanced::widget::Tree,
        layout: cosmic::iced::advanced::Layout<'_>,
        cursor: cosmic::iced::mouse::Cursor,
        viewport: &cosmic::iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> cosmic::iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &cosmic::iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &cosmic::iced::advanced::renderer::Style,
        layout: cosmic::iced::advanced::Layout<'_>,
        cursor: cosmic::iced::mouse::Cursor,
        viewport: &cosmic::iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut cosmic::iced::advanced::widget::Tree,
        layout: cosmic::iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &cosmic::iced::Rectangle,
        translation: cosmic::iced::Vector,
    ) -> Option<
        cosmic::iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: cosmic::iced::advanced::Layout<'_>,
        tree: &cosmic::iced::advanced::widget::Tree,
        cursor: cosmic::iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// All visible file rows across all pages for `source` under `state`'s filter
/// and expanded folders, matching [`files_section_parts`], paired with whether
/// the list is flattened by a filter query.
fn all_visible_file_rows<'a>(
    state: &SidebarState,
    source: &'a SourceControlModel,
) -> (Vec<&'a FileRow>, bool) {
    if !matches!(source.data_state, SidebarDataState::Ready) {
        return (Vec::new(), false);
    }
    let folded = fold(state.files_query().trim());
    let flat = !folded.is_empty();
    match &source.file_search {
        FileSearch::Ready { query, files, .. }
            if flat && fold(query.trim()).as_ref() == folded.as_ref() =>
        {
            return (files.iter().collect(), true);
        }
        FileSearch::Failed { query, .. }
            if flat && fold(query.trim()).as_ref() == folded.as_ref() =>
        {
            return (Vec::new(), true);
        }
        _ => {}
    }
    if flat {
        let rows = source
            .files
            .iter()
            .filter(|row| !row.directory && row.chrome.folded.contains(folded.as_ref()))
            .collect();
        return (rows, true);
    }
    let mut visible = Vec::new();
    let mut skip_below: Option<usize> = None;
    for row in &source.files {
        if let Some(depth) = skip_below {
            if row.depth > depth {
                continue;
            }
            skip_below = None;
        }
        visible.push(row);
        if row.directory && !state.worktree_view.expanded_directories.contains(&row.path) {
            skip_below = Some(row.depth);
        }
    }
    (visible, false)
}

/// Returns `Some(0)` when `target` is visible in the virtualized Files tree
/// under `state`'s current filter and expanded directories, or `None` when
/// `target` is absent, collapsed beneath a closed folder, or filtered out.
pub fn file_row_page_for(
    state: &SidebarState,
    source: &SourceControlModel,
    target: &RepoPath,
) -> Option<usize> {
    let (visible, _) = all_visible_file_rows(state, source);
    visible.iter().any(|row| &row.path == target).then_some(0)
}

/// Surviving neighbor rows to focus after `deleted` (and any descendants of it)
/// is removed from the Files panel, ordered from highest to lowest priority:
/// next sibling, previous sibling, parent folder, then next/previous remaining
/// visible row.
pub fn delete_focus_candidates(
    state: &SidebarState,
    source: &SourceControlModel,
    deleted: &RepoPath,
) -> Vec<RepoPath> {
    let (visible, flat) = all_visible_file_rows(state, source);
    let Some(position) = visible.iter().position(|row| &row.path == deleted) else {
        return Vec::new();
    };
    let deleted_path = deleted.as_path();
    let survives = |row: &FileRow| !row.path.as_path().starts_with(deleted_path);
    let mut candidates = Vec::with_capacity(5);
    let mut push = |path: RepoPath| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if !flat {
        let parent = deleted_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let same_parent = |row: &FileRow| {
            row.path
                .as_path()
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                == parent
        };
        if let Some(next_sibling) = visible[position + 1..]
            .iter()
            .find(|row| survives(row) && same_parent(row))
        {
            push(next_sibling.path.clone());
        }
        if let Some(previous_sibling) = visible[..position]
            .iter()
            .rev()
            .find(|row| survives(row) && same_parent(row))
        {
            push(previous_sibling.path.clone());
        }
        if let Some(parent_path) = parent
            && let Some(parent_row) = visible[..position]
                .iter()
                .rev()
                .find(|row| row.path.as_path() == parent_path)
        {
            push(parent_row.path.clone());
        }
    }
    if let Some(next_row) = visible[position + 1..].iter().find(|row| survives(row)) {
        push(next_row.path.clone());
    }
    if let Some(previous_row) = visible[..position].iter().rev().find(|row| survives(row)) {
        push(previous_row.path.clone());
    }
    candidates
}

/// Focus the file-tree row at `path` for `key` and scroll it into view inside
/// the Files scrollable. When `path` is not mounted, focuses `fallback` if one
/// is supplied.
pub fn focus_and_reveal_file_row<T: Send + 'static>(
    key: &ActiveWorktreeKey,
    path: RepoPath,
    fallback: Option<Id>,
) -> cosmic::iced::Task<T> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct FocusFileRow {
        worktree_id: WorktreeId,
        path: RepoPath,
        scroll_id: Id,
        fallback: Option<Id>,
        in_target: bool,
        bounds: Option<cosmic::iced::Rectangle>,
        inset_stack: Vec<f32>,
        top_inset: f32,
    }
    impl<T: 'static> Operation<T> for FocusFileRow {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn custom(
            &mut self,
            _: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(lookup) = state.downcast_mut::<FileRowLookup>() {
                if lookup.worktree_id == self.worktree_id {
                    lookup.target = Some(self.path.clone());
                }
                return;
            }
            if let Some(inset) = state.downcast_ref::<crate::sticky_tree::RevealInset>() {
                match *inset {
                    crate::sticky_tree::RevealInset::Enter(height) => {
                        self.inset_stack.push(height);
                    }
                    crate::sticky_tree::RevealInset::Pinned => {
                        self.inset_stack.push(0.0);
                    }
                    crate::sticky_tree::RevealInset::Exit => {
                        self.inset_stack.pop();
                    }
                }
                return;
            }
            match state.downcast_ref::<FileRowMarker>() {
                Some(FileRowMarker::Enter { worktree_id, path }) => {
                    self.in_target = *worktree_id == self.worktree_id && *path == self.path;
                }
                Some(FileRowMarker::Exit) => {
                    self.in_target = false;
                }
                None => {}
            }
        }
        fn focusable(
            &mut self,
            _: Option<&Id>,
            bounds: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if self.in_target && self.bounds.is_none() {
                state.focus();
                self.bounds = Some(bounds);
                self.top_inset = self.inset_stack.iter().copied().sum();
            } else {
                state.unfocus();
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            if let Some(bounds) = self.bounds {
                operation::Outcome::Chain(Box::new(RevealFileRow {
                    scroll_id: self.scroll_id.clone(),
                    bounds,
                    top_inset: self.top_inset,
                }))
            } else if let Some(fallback) = &self.fallback {
                operation::Outcome::Chain(Box::new(FocusFallback {
                    id: fallback.clone(),
                }))
            } else {
                operation::Outcome::None
            }
        }
    }
    struct RevealFileRow {
        scroll_id: Id,
        bounds: cosmic::iced::Rectangle,
        top_inset: f32,
    }
    impl<T> Operation<T> for RevealFileRow {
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
            if id != Some(&self.scroll_id) {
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
    struct FocusFallback {
        id: Id,
    }
    impl<T> Operation<T> for FocusFallback {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.id) {
                state.focus();
            } else {
                state.unfocus();
            }
        }
    }
    cosmic::iced::advanced::widget::operate(FocusFileRow {
        worktree_id: key.worktree_id,
        path,
        scroll_id: files_scroll_id(key),
        fallback,
        in_target: false,
        bounds: None,
        inset_stack: Vec::new(),
        top_inset: 0.0,
    })
}

fn commit_subject_key_binding_for(
    press: cosmic::iced::widget::text_editor::KeyPress,
    can_commit: bool,
    submit: &SidebarAction,
    selected: bool,
    macos: bool,
) -> Option<cosmic::iced::widget::text_editor::Binding<SidebarAction>> {
    if matches!(
        press.key,
        cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Enter)
    ) {
        if press.modifiers.command() && can_commit {
            Some(cosmic::iced::widget::text_editor::Binding::Custom(
                submit.clone(),
            ))
        } else {
            None
        }
    } else {
        crate::repository_widget::text_editor::deletion_for(&press, selected, macos)
            .or_else(|| cosmic::iced::widget::text_editor::Binding::from_key_press(press))
    }
}

fn commit_description_key_binding_for(
    press: cosmic::iced::widget::text_editor::KeyPress,
    can_commit: bool,
    submit: &SidebarAction,
    selected: bool,
    macos: bool,
) -> Option<cosmic::iced::widget::text_editor::Binding<SidebarAction>> {
    if press.modifiers.command()
        && matches!(
            press.key,
            cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Enter)
        )
    {
        can_commit.then(|| cosmic::iced::widget::text_editor::Binding::Custom(submit.clone()))
    } else {
        crate::repository_widget::text_editor::deletion_for(&press, selected, macos)
            .or_else(|| cosmic::iced::widget::text_editor::Binding::from_key_press(press))
    }
}

#[cfg(test)]
mod commit_editor_key_binding_tests {
    use super::*;
    use cosmic::iced::{
        keyboard::{Key, Modifiers, key::Named},
        widget::text_editor::{Binding, KeyPress, Status},
    };

    fn focused(named: Named, modifiers: Modifiers) -> KeyPress {
        KeyPress {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: cosmic::iced::keyboard::key::Physical::Unidentified(
                cosmic::iced::keyboard::key::NativeCode::Unidentified,
            ),
            modifiers,
            text: None,
            status: Status::Focused { is_hovered: false },
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn commit_subject_and_description_wire_platform_deletions() {
        let submit = SidebarAction::Refresh;

        for binding in [
            commit_subject_key_binding_for(
                focused(Named::Backspace, Modifiers::ALT),
                true,
                &submit,
                false,
                true,
            ),
            commit_description_key_binding_for(
                focused(Named::Backspace, Modifiers::ALT),
                true,
                &submit,
                false,
                true,
            ),
        ] {
            assert_eq!(binding, Some(Binding::DeleteWordBackward));
        }

        for binding in [
            commit_subject_key_binding_for(
                focused(Named::Backspace, Modifiers::LOGO),
                true,
                &submit,
                false,
                true,
            ),
            commit_description_key_binding_for(
                focused(Named::Backspace, Modifiers::LOGO),
                true,
                &submit,
                false,
                true,
            ),
        ] {
            assert_eq!(binding, Some(Binding::DeleteLineBackward));
        }

        for binding in [
            commit_subject_key_binding_for(
                focused(Named::Delete, Modifiers::LOGO),
                true,
                &submit,
                false,
                true,
            ),
            commit_description_key_binding_for(
                focused(Named::Delete, Modifiers::LOGO),
                true,
                &submit,
                false,
                true,
            ),
        ] {
            assert_eq!(binding, Some(Binding::DeleteLineForward));
        }

        assert_eq!(
            commit_subject_key_binding_for(
                focused(Named::Backspace, Modifiers::ALT),
                true,
                &submit,
                true,
                true,
            ),
            Some(Binding::DeleteWordBackward),
        );
        assert_eq!(
            commit_description_key_binding_for(
                focused(Named::Backspace, Modifiers::CTRL),
                true,
                &submit,
                false,
                false,
            ),
            Some(Binding::DeleteWordBackward),
        );
        assert_eq!(
            commit_subject_key_binding_for(
                focused(Named::Enter, Modifiers::empty()),
                true,
                &submit,
                false,
                true,
            ),
            None,
        );
        assert_eq!(
            commit_subject_key_binding_for(
                focused(Named::Enter, Modifiers::COMMAND),
                true,
                &submit,
                false,
                cfg!(target_os = "macos"),
            ),
            Some(Binding::Custom(submit.clone())),
        );
        assert_eq!(
            commit_description_key_binding_for(
                focused(Named::Enter, Modifiers::COMMAND),
                true,
                &submit,
                false,
                cfg!(target_os = "macos"),
            ),
            Some(Binding::Custom(submit)),
        );
    }

    #[test]
    fn files_tree_and_collapsed_change_tree_cache_across_frames() {
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: WorktreeId::new(),
            canonical_path: PathBuf::from("/tmp/repo"),
        };
        let paths = [
            RepoPath::parse("src/a.rs").unwrap(),
            RepoPath::parse("src/b.rs").unwrap(),
            RepoPath::parse("tests/t.rs").unwrap(),
        ];
        let mut source = SourceControlModel::directory(key, &paths);
        let mut state = SidebarState::default();
        let menus = FileMenus {
            editors: &[],
            file_management: false,
            device: None,
        };

        // Repeated Files views reuse the cached visible indices and TreeIndex.
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 1);
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 1);

        // Expanding a folder invalidates and rebuilds once.
        state
            .worktree_view
            .expanded_directories
            .insert(RepoPath::parse("src").unwrap());
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 2);
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 2);

        // Changing the search query invalidates and rebuilds once.
        state.worktree_view.files_query = "a.rs".into();
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 3);
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 3);

        // Mutating files in place invalidates the cache.
        source.files.clear();
        let _ = files_section_parts(&state, &source, false, menus, PanelScope::Standalone);
        assert_eq!(source.files_tree_cache.builds(), 4);

        // Collapsed ChangeGroup reuses its filtered index across repeated frames.
        let rows = paths
            .iter()
            .map(|path| {
                source_control_model::ChangeRow::new(
                    source.key.worktree_id,
                    &ChangedPath {
                        path: path.clone(),
                        old_path: None,
                        area: ChangeArea::Unstaged,
                        kind: ChangeKind::Modified,
                        conflict: None,
                        submodule: false,
                        added_lines: Some(1),
                        removed_lines: Some(0),
                        index_oid: None,
                        link: Some(false),
                    },
                )
            })
            .collect();
        let group = ChangeGroup::new(source.key.worktree_id, ChangeArea::Unstaged, rows);
        let mut collapsed = BTreeSet::new();
        collapsed.insert(RepoPath::parse("src").unwrap());
        let (_, first_index) = VisibleChangeTree::select(
            &group.tree,
            &group.tree_index,
            &group.flat_indices,
            &group.flat_index,
            &group.filtered_cache,
            Some(&collapsed),
            false,
        );
        assert_eq!(group.filtered_cache.builds(), 1);
        let (_, second_index) = VisibleChangeTree::select(
            &group.tree,
            &group.tree_index,
            &group.flat_indices,
            &group.flat_index,
            &group.filtered_cache,
            Some(&collapsed),
            false,
        );
        assert_eq!(group.filtered_cache.builds(), 1);
        assert_eq!(first_index.len(), second_index.len());

        collapsed.insert(RepoPath::parse("tests").unwrap());
        let _ = VisibleChangeTree::select(
            &group.tree,
            &group.tree_index,
            &group.flat_indices,
            &group.flat_index,
            &group.filtered_cache,
            Some(&collapsed),
            false,
        );
        assert_eq!(group.filtered_cache.builds(), 2);
    }
}
