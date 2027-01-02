//! Project, worktree, and file context-menu command definitions and builders.

use super::project_list::{MARK_DONE_LABEL, MARK_READ_LABEL, folder_root_of};
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCommand {
    CopyPath,
    CopyBranch,
    PullRequest,
    /// The project's open pull requests, to review.
    PullRequests,
    NewWorktreeFromBranch,
    Rename,
    MoveUp,
    MoveDown,
    ResetSidebarOrder,
    Reveal,
    NewTerminal,
    NewChannel,
    NewWorktree,
    /// A bot that works in the project.
    NewBot,
    RepositoryUrl,
    /// Put right what keeps the project from GitHub: sign its CLI in, or get
    /// one.
    SetUpGitHub,
    OpenEditor(String),
    /// Queue the worktree's work for the automations that steward it.
    Steward(crate::candidates::steward::Mode),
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
    MarkRead(ProjectId, WorktreeId),
    MarkDone(SelectionRow),
    Fold(ProjectId),
}

/// What a worktree's chats leave its row to offer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RowOffers {
    /// Marking their news as read.
    pub(super) unread: bool,
    /// Marking what they left unfinished as done.
    pub(super) unfinished: bool,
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
            Self::MarkRead(project, worktree) => {
                SidebarAction::MarkWorktreeRead(*project, *worktree)
            }
            Self::MarkDone(row) => SidebarAction::MarkDone(*row),
            Self::Fold(project) => SidebarAction::ToggleProject(*project),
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
        "New chat"
    } else {
        "New channel"
    }
}

fn project_menu_group(command: &ProjectCommand) -> u8 {
    match command {
        ProjectCommand::NewTerminal
        | ProjectCommand::NewChannel
        | ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch
        | ProjectCommand::NewBot => 0,
        ProjectCommand::CopyPath | ProjectCommand::CopyBranch => 1,
        ProjectCommand::Reveal
        | ProjectCommand::OpenEditor(_)
        | ProjectCommand::RepositoryUrl
        | ProjectCommand::SetUpGitHub
        | ProjectCommand::PullRequest
        | ProjectCommand::PullRequests => 2,
        ProjectCommand::Rename
        | ProjectCommand::MoveUp
        | ProjectCommand::MoveDown
        | ProjectCommand::ResetSidebarOrder => 3,
        ProjectCommand::Steward(_) => 4,
        ProjectCommand::Delete | ProjectCommand::Remove => 5,
    }
}

fn project_menu_icon(command: &ProjectCommand) -> Icon {
    match command {
        ProjectCommand::NewTerminal => Icon::Terminal,
        ProjectCommand::NewChannel => Icon::ChannelAdd,
        ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch
        | ProjectCommand::CopyBranch => Icon::Branch,
        ProjectCommand::NewBot => Icon::Alarm,
        ProjectCommand::CopyPath => Icon::CopyPath,
        ProjectCommand::Reveal | ProjectCommand::OpenEditor(_) => Icon::OpenFolder,
        ProjectCommand::RepositoryUrl => Icon::Browser,
        ProjectCommand::SetUpGitHub => Icon::Terminal,
        ProjectCommand::PullRequest => Icon::Changes,
        ProjectCommand::PullRequests => Icon::PullRequest,
        ProjectCommand::Rename => Icon::Rename,
        ProjectCommand::MoveUp => Icon::ChevronUp,
        ProjectCommand::MoveDown => Icon::ChevronDown,
        ProjectCommand::ResetSidebarOrder => Icon::History,
        ProjectCommand::Steward(mode) => crate::steward_ui::mode_icon(*mode),
        ProjectCommand::Delete | ProjectCommand::Remove => Icon::Delete,
    }
}

/// What a window's project and checkout menus can offer beyond the row
/// itself: the external editors that open its files, and the device the
/// window works on, if it isn't this computer.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ProjectMenus<'a> {
    pub(super) editors: &'a [SidebarEditor],
    pub(super) device: Option<&'a str>,
    /// The row is the project's main checkout, which can't be deleted.
    pub(super) primary: bool,
    /// The row is a checkout of a project that could not be read, so nothing
    /// that works in the checkout or on its repository can run.
    pub(super) unreadable: bool,
    /// How many of the selected rows are such checkouts or main ones, which a
    /// deletion of the selection leaves out.
    pub(super) selected_undeletable: usize,
    /// The row's worktree has a pull request, which opens though GitHub refuses
    /// new ones.
    pub(super) known_pull_request: bool,
    /// The row's branch has no commits yet (an unborn `HEAD`), so no new
    /// worktree can start from it.
    pub(super) unborn: bool,
    /// The projects whose work a bot takes off the steward queue.
    pub(super) stewarded: Option<&'a Taken>,
    /// The project is one of them, so a worktree's work can be put there.
    pub(super) steward: bool,
    /// How many of the project's pull requests wait for the person's review,
    /// or `None` where the project has no list of them to open.
    pub(super) pull_requests: Option<usize>,
    /// Whether the project is unfolded, where its row has no chevron to fold
    /// it with.
    pub(super) fold: Option<bool>,
    /// Whether another project is listed above this one, and below it.
    pub(super) between: (bool, bool),
    /// The person arranged the project's channels and worktrees themselves.
    pub(super) arranged: bool,
}

impl ProjectMenus<'_> {
    /// For the rows of `project`.
    pub(super) fn of(self, project: &SidebarProject) -> Self {
        Self {
            steward: self
                .stewarded
                .is_some_and(|taken| taken.includes(&project.repository)),
            ..self
        }
    }
}

/// How many rows Delete in a row's menu deletes, or `None` where it has
/// nothing to delete.
fn deletion_count(
    worktree_id: Option<WorktreeId>,
    menus: &ProjectMenus<'_>,
    selection_count: usize,
) -> Option<usize> {
    match selection_count {
        1 => (!menus.primary && !menus.unreadable).then_some(1),
        count if worktree_id.is_some() => {
            Some(count.saturating_sub(menus.selected_undeletable)).filter(|count| *count > 0)
        }
        count => Some(count),
    }
}

/// The commands a project or checkout row's menu lists, before grouping.
/// A device window lists only what runs on the device, and says where: its
/// files open in cagents' own browser, and its GitHub commands use the
/// device's gh.
pub(super) fn project_menu_commands(
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    git: bool,
    github: GitHubOffer,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
) -> Vec<(String, Option<icon::Handle>, ProjectCommand)> {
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
    // Like the project, it is on the computer this window works with.
    if worktree_id.is_none() {
        commands.push(("New bot".to_owned(), None, ProjectCommand::NewBot));
    }
    commands.push(("Copy path".into(), None, ProjectCommand::CopyPath));
    if worktree_id.is_some() {
        if git {
            commands.push(("Copy branch".into(), None, ProjectCommand::CopyBranch));
            commands.push((
                "New worktree from this branch".into(),
                None,
                ProjectCommand::NewWorktreeFromBranch,
            ));
            if github != GitHubOffer::Absent {
                commands.push((
                    "Open or create pull request".into(),
                    None,
                    ProjectCommand::PullRequest,
                ));
            }
            // The main checkout is where work lands, not work to take further.
            if menus.steward && !menus.primary {
                use crate::candidates::steward::Mode;
                for mode in [Mode::Soft, Mode::Merge] {
                    commands.push((mode.label().to_owned(), None, ProjectCommand::Steward(mode)));
                }
            }
        }
    } else {
        commands.push(("Rename project".into(), None, ProjectCommand::Rename));
        let (above, below) = menus.between;
        if above {
            commands.push(("Move project up".into(), None, ProjectCommand::MoveUp));
        }
        if below {
            commands.push(("Move project down".into(), None, ProjectCommand::MoveDown));
        }
        if menus.arranged {
            commands.push((
                "Reset this project's order".into(),
                None,
                ProjectCommand::ResetSidebarOrder,
            ));
        }
    }
    commands.extend(menus.editors.iter().map(|editor| {
        (
            editor.open_label(),
            Some(crate::external_editor::icon(editor)),
            ProjectCommand::OpenEditor(editor.id.clone()),
        )
    }));
    // Without GitHub they stay, and say what keeps them from it.
    let refused = git && matches!(github, GitHubOffer::Refused(_));
    if worktree_id.is_none() && (menus.pull_requests.is_some() || refused) {
        commands.push((
            match menus.pull_requests {
                None | Some(0) => "Pull requests".to_owned(),
                Some(reviews) => format!("Pull requests, {reviews} to review"),
            },
            None,
            ProjectCommand::PullRequests,
        ));
    }
    if github == GitHubOffer::Ready || refused {
        commands.push((
            "Open repository on GitHub".to_owned(),
            None,
            ProjectCommand::RepositoryUrl,
        ));
    }
    if let Some(remedy) = github.remedy(menus.device).filter(|_| git) {
        // Without a CLI to run, it opens the page to get one from.
        let icon = (github != GitHubOffer::Refused(GitHubRefusal::SignedOut))
            .then(|| Icon::Browser.handle());
        commands.push((remedy, icon, ProjectCommand::SetUpGitHub));
    }
    if menus.unreadable {
        // What the row itself says is all there is left to act on.
        commands.retain(|(_, _, command)| {
            matches!(
                command,
                ProjectCommand::CopyPath | ProjectCommand::CopyBranch
            )
        });
    }
    if selection_count != Some(1) {
        commands.clear();
    }
    // A selection may hold rows of other projects, which can still go.
    if let Some(selected) = selection_count
        && let Some(count) = deletion_count(worktree_id, &menus, selected)
    {
        // Every row names its own kind, so one label covers both counts.
        let (row, command) = match worktree_id {
            Some(worktree_id) => (
                SelectionRow::Worktree(project_id, worktree_id),
                ProjectCommand::Delete,
            ),
            None => (SelectionRow::Project(project_id), ProjectCommand::Remove),
        };
        let label = if selected > 1 {
            row.deletion_label(count)
        } else {
            format!("{} {}", row.deletion_verb(), row.noun(1))
        };
        commands.push((label, None, command));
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
    github: GitHubOffer,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
    offers: RowOffers,
) -> Element<'a, SidebarAction> {
    context_controls_with_display(
        content,
        project_id,
        worktree_id,
        modal_open,
        git,
        has_branch,
        github,
        menus,
        selection_count,
        None,
        offers,
    )
}

pub(super) fn context_controls_with_display<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    modal_open: bool,
    git: bool,
    has_branch: bool,
    github: GitHubOffer,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
    display: Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )>,
    offers: RowOffers,
) -> Element<'a, SidebarAction> {
    use widget::menu::{Item, items};
    let editors = menus.editors.to_vec();
    let device = menus.device.map(str::to_owned);
    let (primary, unreadable, steward) = (menus.primary, menus.unreadable, menus.steward);
    let known_pull_request = menus.known_pull_request;
    let selected_undeletable = menus.selected_undeletable;
    let unborn = menus.unborn;
    let (between, arranged) = (menus.between, menus.arranged);
    // A selection's menu only deletes, so one with nothing to delete has none.
    let offers_nothing = selection_count
        .is_none_or(|count| count > 1 && deletion_count(worktree_id, &menus, count).is_none());
    let pull_requests = menus.pull_requests;
    let fold = menus.fold.filter(|_| selection_count == Some(1));
    if modal_open || offers_nothing {
        return content.into();
    }
    crate::interaction::context_menu_lazy(content, move || {
        let mut commands = project_menu_commands(
            project_id,
            worktree_id,
            git,
            github,
            ProjectMenus {
                editors: &editors,
                device: device.as_deref(),
                primary,
                unreadable,
                selected_undeletable,
                known_pull_request,
                unborn,
                stewarded: None,
                steward,
                pull_requests,
                fold,
                between,
                arranged,
            },
            selection_count,
        );
        commands.sort_by_key(|(_, _, command)| project_menu_group(command));
        let mut previous_group = None;
        let mut entries = Vec::new();
        let mut refused: Vec<(usize, String, String, icon::Handle)> = Vec::new();
        if offers != RowOffers::default() && selection_count == Some(1) {
            // A header without a worktree speaks for its Folder's root.
            let worktree = worktree_id.unwrap_or_else(|| folder_root_of(project_id));
            if offers.unread {
                entries.push(Item::Button(
                    MARK_READ_LABEL.into(),
                    Some(Icon::Check.handle()),
                    ContextCommand::MarkRead(project_id, worktree),
                ));
            }
            if offers.unfinished {
                entries.push(Item::Button(
                    MARK_DONE_LABEL.into(),
                    Some(Icon::CompletedIssue.handle()),
                    ContextCommand::MarkDone(SelectionRow::Worktree(project_id, worktree)),
                ));
            }
            entries.push(Item::Divider);
        }
        if let Some(expanded) = fold {
            let (label, icon) = if expanded {
                ("Collapse", Icon::ChevronDown)
            } else {
                ("Expand", Icon::ChevronRight)
            };
            entries.push(Item::Button(
                label.into(),
                Some(icon.handle()),
                ContextCommand::Fold(project_id),
            ));
            entries.push(Item::Divider);
        }
        for (label, icon, command) in &commands {
            let group = project_menu_group(command);
            if previous_group.is_some_and(|previous| previous != group) {
                entries.push(Item::Divider);
            }
            previous_group = Some(group);
            let icon = icon
                .clone()
                .unwrap_or_else(|| project_menu_icon(command).handle());
            let detached = !has_branch
                && matches!(
                    command,
                    ProjectCommand::CopyBranch
                        | ProjectCommand::NewWorktreeFromBranch
                        | ProjectCommand::PullRequest
                );
            let refusal =
                if has_branch && unborn && *command == ProjectCommand::NewWorktreeFromBranch {
                    Some("Commit something first".to_owned())
                } else {
                    github.refusal(device.as_deref()).filter(|_| match command {
                        ProjectCommand::PullRequest => has_branch && !known_pull_request,
                        ProjectCommand::PullRequests | ProjectCommand::RepositoryUrl => true,
                        _ => false,
                    })
                };
            let item = if detached || refusal.is_some() {
                Item::ButtonDisabled
            } else {
                Item::Button
            };
            // One right below another that is refused for the same reason
            // doesn't repeat it.
            if let Some(refusal) = refusal
                && !refused
                    .last()
                    .is_some_and(|(at, _, said, _)| at + 1 == entries.len() && *said == refusal)
            {
                refused.push((entries.len(), label.clone(), refusal, icon.clone()));
            }
            entries.push(item(
                if detached {
                    format!("{label} (detached HEAD)")
                } else {
                    label.clone()
                },
                Some(icon),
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
                        "Show worktrees in every project".into(),
                        Some(worktree_icon()),
                        ContextCommand::ShowCheckouts(project_id, global),
                    ));
                } else if override_mode.is_some_and(|mode| !mode.shows_checkouts()) {
                    entries.push(Item::Button(
                        "Show worktrees".into(),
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
                    "Show worktrees in every project".into(),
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
            entries.push(Item::Folder("Worktrees in the sidebar".into(), choices));
        }
        let mut trees = items(&std::collections::HashMap::new(), entries);
        for (index, label, refusal, icon) in refused {
            trees[index] =
                crate::repository_widget::diff_menu::refused_entry(label, refusal, Some(icon));
        }
        trees
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileContextCommand<'a> {
    Manage {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        command: FileCommand,
    },
    /// A new file, or with `directory` a new folder, in the folder `path`.
    New {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        directory: bool,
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
            Self::New {
                key,
                path,
                directory,
            } => SidebarAction::NewEntry {
                key: (*key).clone(),
                parent: Some((*path).clone()),
                directory: *directory,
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
/// willingness to mutate the working tree, the external editors that open it,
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
            editors: &model.external_editors,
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
/// it gates Rename, Duplicate and Delete and nothing else: copying a path is
/// a clipboard write, and a row that offers no command at all reads as dead
/// chrome. Directories are copyable for the same reason, and renamed and
/// deleted like files; only Duplicate has nothing to do on one. A device's
/// file shows in its own folder in cagents' device browser, since this
/// computer's file manager can't reach it.
pub(super) fn file_commands(
    directory: bool,
    menus: FileMenus<'_>,
) -> impl Iterator<Item = (String, Icon, FileCommand)> {
    let reveal = match menus.device {
        Some(device) => format!("Browse folder on {device}"),
        None => "Show in file manager".to_owned(),
    };
    [
        ("Rename".to_owned(), Icon::Rename, FileCommand::Rename),
        (
            "Duplicate file".to_owned(),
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
        ("Delete".to_owned(), Icon::Delete, FileCommand::Delete),
    ]
    .into_iter()
    .filter(move |(_, _, command)| match command {
        FileCommand::Rename | FileCommand::Delete => menus.file_management,
        FileCommand::CopyFile => menus.file_management && !directory,
        FileCommand::CopyPath
        | FileCommand::CopyRelativePath
        | FileCommand::RevealInFileManager => true,
        FileCommand::AddToGitignore => false,
    })
}

/// What a folder row's menu creates in it, ahead of its other commands:
/// a new file and a new folder, where the host manages files.
pub(super) fn new_entry_commands(
    directory: bool,
    menus: FileMenus<'_>,
) -> impl Iterator<Item = (&'static str, Icon, bool)> {
    [
        ("New file", Icon::AddedFile, false),
        ("New folder", Icon::FolderAdd, true),
    ]
    .into_iter()
    .filter(move |_| directory && menus.file_management)
}

/// The command a key pressed on a focused file row asks for: F2 renames
/// it and Delete (or Cmd+Backspace on macOS) deletes it, as file managers
/// do, where the host manages files.
pub(super) fn file_row_key(
    event: &cosmic::iced::keyboard::Event,
    menus: FileMenus<'_>,
) -> Option<FileCommand> {
    file_row_key_for(event, menus, cfg!(target_os = "macos"))
}

fn file_row_key_for(
    event: &cosmic::iced::keyboard::Event,
    menus: FileMenus<'_>,
    macos: bool,
) -> Option<FileCommand> {
    use cosmic::iced::keyboard::{Event, Key, Modifiers, key::Named};
    let Event::KeyPressed {
        key: Key::Named(key),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if !menus.file_management {
        return None;
    }
    let held = modifiers.difference(Modifiers::CAPS_LOCK);
    if held.is_empty() {
        match key {
            Named::F2 => Some(FileCommand::Rename),
            Named::Delete => Some(FileCommand::Delete),
            _ => None,
        }
    } else if macos && held == Modifiers::LOGO && matches!(key, Named::Backspace) {
        Some(FileCommand::Delete)
    } else {
        None
    }
}

/// The right-click menu for one file-tree row. Every row has one: see
/// [`file_commands`]. Where the host manages files, F2 and Delete (and
/// Cmd+Backspace on macOS) on the focused row rename and delete it.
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
    let mut entries = Vec::with_capacity(8 + editors.len());
    for (label, icon, directory) in new_entry_commands(row.directory, menus) {
        entries.push(widget::menu::Item::Button(
            label.to_owned(),
            Some(icon.handle()),
            FileContextCommand::New {
                key,
                path,
                directory,
            },
        ));
    }
    let mut previous_group = (!entries.is_empty()).then_some(0);
    let mut delete = None;
    for (label, icon, command) in file_commands(row.directory, menus) {
        let group = match command {
            FileCommand::Rename | FileCommand::CopyFile => 1,
            FileCommand::CopyPath | FileCommand::CopyRelativePath => 2,
            FileCommand::RevealInFileManager => 3,
            // Last, apart, after the editors: the one command that
            // removes what the row names.
            FileCommand::Delete => {
                delete = Some((label, icon));
                continue;
            }
            // The Changes list's alone.
            FileCommand::AddToGitignore => continue,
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
                editor.open_label(),
                Some(crate::external_editor::icon(editor)),
                FileContextCommand::Editor {
                    key,
                    path,
                    editor_id: &editor.id,
                },
            )
        }));
    }
    if let Some((label, icon)) = delete {
        entries.push(widget::menu::Item::Divider);
        entries.push(widget::menu::Item::Button(
            label,
            Some(icon.handle()),
            FileContextCommand::Manage {
                key,
                path,
                command: FileCommand::Delete,
            },
        ));
    }
    let menu = crate::interaction::context_menu(
        content,
        widget::menu::items(&std::collections::HashMap::new(), entries),
    );
    if !menus.file_management {
        return menu;
    }
    let key = key.clone();
    let path = path.clone();
    crate::interaction::focused_key(menu, move |event| {
        file_row_key(event, menus).map(|command| SidebarAction::FileCommand {
            key: key.clone(),
            path: path.clone(),
            command,
        })
    })
}

/// A menu entry that does what a control elsewhere on its row does.
#[derive(Clone, Copy, Debug)]
pub(super) struct RunAction<'a>(pub(super) &'a SidebarAction);

impl PartialEq for RunAction<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for RunAction<'_> {}

impl widget::menu::Action for RunAction<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        self.0.clone()
    }
}

/// One entry of a changed file's menu; `None` between groups.
pub(super) type ChangeEntry = Option<(String, Icon, Option<SidebarAction>, Option<ChangeKey>)>;

/// The keys that do the same on the row, as its menu shows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChangeKey {
    Space,
    Delete,
    Escape,
    Select,
    SelectAll,
}

impl ChangeKey {
    fn bind(self) -> widget::menu::KeyBind {
        use cosmic::iced::keyboard::{Key, key::Named};
        use widget::menu::key_bind::Modifier;
        widget::menu::KeyBind {
            modifiers: match self {
                Self::Space | Self::Delete | Self::Escape => Vec::new(),
                Self::Select => vec![Modifier::Shift],
                Self::SelectAll if cfg!(target_os = "macos") => vec![Modifier::Super],
                Self::SelectAll => vec![Modifier::Ctrl],
            },
            key: match self {
                Self::Space | Self::Select => Key::Character(" ".into()),
                Self::SelectAll => Key::Character("a".into()),
                Self::Delete => Key::Named(Named::Delete),
                Self::Escape => Key::Named(Named::Escape),
            },
        }
    }
}

/// The right-click menu of a changed file's row, whose `entries` are read as
/// it opens. An entry without an action is shown as unavailable.
pub(super) fn change_context_controls<'a>(
    content: Element<'a, SidebarAction>,
    entries: impl Fn() -> Vec<ChangeEntry> + 'a,
) -> Element<'a, SidebarAction> {
    use widget::menu::Item;
    crate::interaction::context_menu_lazy(content, move || {
        let entries = entries();
        let keys = entries
            .iter()
            .flatten()
            .filter_map(|(_, _, action, key)| Some(((*key)?.bind(), RunAction(action.as_ref()?))))
            .collect();
        // Shown, never run: a disabled entry still needs an action.
        let unavailable = SidebarAction::Refresh;
        let items = entries
            .iter()
            .map(|entry| match entry {
                None => Item::Divider,
                Some((label, icon, Some(action), _)) => {
                    Item::Button(label.clone(), Some(icon.handle()), RunAction(action))
                }
                Some((label, icon, None, _)) => Item::ButtonDisabled(
                    label.clone(),
                    Some(icon.handle()),
                    RunAction(&unavailable),
                ),
            })
            .collect();
        widget::menu::items(&keys, items)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};

    fn press(named: Named, modifiers: Modifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    fn menus(file_management: bool) -> FileMenus<'static> {
        FileMenus {
            editors: &[],
            file_management,
            device: None,
        }
    }

    #[test]
    fn macos_cmd_backspace_deletes_managed_file_rows_without_affecting_linux() {
        // macOS: Cmd+Backspace deletes in addition to plain Delete; extra
        // modifiers, plain Backspace, and unmanaged hosts do not.
        assert_eq!(
            file_row_key_for(&press(Named::Backspace, Modifiers::LOGO), menus(true), true),
            Some(FileCommand::Delete),
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::LOGO | Modifiers::CAPS_LOCK),
                menus(true),
                true,
            ),
            Some(FileCommand::Delete),
        );
        assert_eq!(
            file_row_key_for(&press(Named::Delete, Modifiers::empty()), menus(true), true),
            Some(FileCommand::Delete),
        );
        assert_eq!(
            file_row_key_for(&press(Named::F2, Modifiers::empty()), menus(true), true),
            Some(FileCommand::Rename),
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::empty()),
                menus(true),
                true
            ),
            None,
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::LOGO | Modifiers::SHIFT),
                menus(true),
                true,
            ),
            None,
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::LOGO | Modifiers::ALT),
                menus(true),
                true,
            ),
            None,
        );
        assert_eq!(
            file_row_key_for(&press(Named::Backspace, Modifiers::CTRL), menus(true), true),
            None,
        );
        assert_eq!(
            file_row_key_for(&press(Named::Delete, Modifiers::LOGO), menus(true), true),
            None,
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::LOGO),
                menus(false),
                true
            ),
            None,
        );

        // Non-macOS: plain Delete and F2 work; Super+Backspace and Ctrl+Backspace do not.
        assert_eq!(
            file_row_key_for(
                &press(Named::Delete, Modifiers::empty()),
                menus(true),
                false
            ),
            Some(FileCommand::Delete),
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::LOGO),
                menus(true),
                false
            ),
            None,
        );
        assert_eq!(
            file_row_key_for(
                &press(Named::Backspace, Modifiers::CTRL),
                menus(true),
                false
            ),
            None,
        );
    }
}
