//! Project, worktree, and file context-menu command definitions and builders.

use super::*;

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
pub(super) enum ContextCommand<'a> {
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

pub(super) fn project_channel_command_label(worktree: Option<WorktreeId>) -> &'static str {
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
pub(super) struct ProjectMenus<'a> {
    pub(super) editors: &'a [SidebarEditor],
    pub(super) device: Option<&'a str>,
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
pub(super) fn project_menu_commands(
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

pub(super) fn context_controls<'a>(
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

pub(super) fn context_controls_with_display<'a>(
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
pub(super) struct FileMenus<'a> {
    pub(super) editors: &'a [SidebarEditor],
    pub(super) file_management: bool,
    pub(super) device: Option<&'a str>,
}

impl<'a> FileMenus<'a> {
    pub(super) fn of(model: &'a SidebarModel) -> Self {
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
pub(super) fn file_commands(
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
pub(super) fn file_context_controls<'a>(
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
