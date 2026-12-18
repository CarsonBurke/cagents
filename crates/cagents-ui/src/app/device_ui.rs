//! Native tools for remote files and source control. They never resolve a
//! selected device's path through the local filesystem.
use super::*;
use crate::device_service::{FileSaveFailure, GitOperation, Operation, ReadFailure, Reply, editor};
use crate::fs_safety::FileRevision;
use cosmic::widget::text_editor;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};

const FILE_LIST_SCROLL: &str = "device.files.scroll";
const FILE_ROW_PADDING_Y: f32 = 6.0;
const FILE_DIALOG_MAX_HEIGHT: f32 = 820.0;
const FILE_ROWS: crate::interaction::UniformRows = crate::interaction::UniformRows {
    // A single body line next to a 16 px file icon, with the button's padding.
    height: design::LINE_BODY + 2.0 * FILE_ROW_PADDING_Y,
    gap: space::XXS,
    padding: 0.0,
    rail_in_padding: false,
};

fn content_matches_str(content: &text_editor::Content<cosmic::Renderer>, expected: &str) -> bool {
    let line_count = content.line_count();
    let mut rest = expected;
    for index in 0..line_count {
        let is_last = index + 1 == line_count;
        let matched = content.with_line(index, |line| {
            let Some(after_text) = rest.strip_prefix(line.text.as_ref()) else {
                return false;
            };
            rest = after_text;
            if !is_last {
                let ending = if line.ending == text_editor::LineEnding::None {
                    text_editor::LineEnding::default().as_str()
                } else {
                    line.ending.as_str()
                };
                let Some(after_ending) = rest.strip_prefix(ending) else {
                    return false;
                };
                rest = after_ending;
            }
            true
        });
        if matched != Some(true) {
            return false;
        }
    }
    rest.is_empty()
}

fn can_open_entry(entry: &crate::device_service::Entry) -> bool {
    entry.directory || !entry.symlink
}

fn scroll_file_list(offset: f32) -> Task<Message> {
    iced::widget::scrollable::scroll_to(
        widget::Id::new(FILE_LIST_SCROLL),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(offset),
        },
    )
    .map(cosmic::Action::App)
}

/// The listed file `name`'s row in the Files dialog.
fn entry_id(name: &str) -> widget::Id {
    widget::Id::new(format!("device.entry.{name}"))
}

/// The region around [`entry_id`]'s row, which a scroll brings into view.
fn entry_row_id(name: &str) -> widget::Id {
    widget::Id::new(format!("device.entry-row.{name}"))
}

/// How a device is named to the person: this computer is "This device",
/// a saved one goes by its own name.
pub(super) fn device_label(name: &str) -> &str {
    if name == "local" { "This device" } else { name }
}

pub(super) fn file_editor_id() -> widget::Id {
    widget::Id::new("device-file-editor")
}

/// What a device window does instead of a sidebar action's local handling.
/// Actions with no route here need nothing from this computer's files or Git
/// and run as they do locally: channels, panes and projects live in the
/// device's registry, and terminals and chats start on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SidebarRoute {
    /// The device's file browser stands in for this computer's file manager.
    BrowseOnDevice {
        project_id: ProjectId,
        worktree_id: Option<crate::model::WorktreeId>,
    },
    /// The device's worktree tools stand in for the worktree creation
    /// dialogs, which run Git on this computer (#688).
    DeviceWorktrees {
        project_id: ProjectId,
        from: Option<crate::model::WorktreeId>,
    },
    /// A checkout's pull request opens on its forge, or one is created by
    /// the device's gh.
    PullRequest {
        project_id: ProjectId,
        worktree_id: Option<crate::model::WorktreeId>,
    },
    /// The project's repository opens on GitHub.
    GitHub { project_id: ProjectId },
    /// Not available on a device yet. The reason is shown as it is.
    Unavailable(&'static str),
}

/// Routes a sidebar action in a device window, or `None` to run it as
/// locally. Nothing here opens the device tools for an action that has
/// nothing to do with them: a command either runs, uses its device
/// equivalent, or says why it can't.
pub(super) fn sidebar_route(action: &SidebarAction) -> Option<SidebarRoute> {
    use crate::sidebar::ProjectCommand;
    // Exhaustive, so a new action has to be classified here.
    Some(match action {
        SidebarAction::ReorderMember { .. }
        | SidebarAction::ReorderProject { .. }
        | SidebarAction::SearchChanged(_)
        | SidebarAction::SetFilter(_)
        | SidebarAction::HideReadAttention
        | SidebarAction::ToggleInProgress
        | SidebarAction::ListHover(_)
        | SidebarAction::ToggleControls
        | SidebarAction::CloseControls
        | SidebarAction::OpenFirstSearchResult
        | SidebarAction::FocusFirstSearchResult
        | SidebarAction::Resize { .. }
        | SidebarAction::ResizeFinished
        | SidebarAction::ScrollProjects(_)
        | SidebarAction::NavigateRow { .. }
        | SidebarAction::ActivateRow(_)
        | SidebarAction::ActivatePaletteWorkspace(_)
        | SidebarAction::OpenChannel { .. }
        | SidebarAction::OpenCard { .. }
        | SidebarAction::OpenInNewSlot(_)
        | SidebarAction::OpenPaletteResultInNewSlot(_)
        | SidebarAction::SelectRows { .. }
        | SidebarAction::ClearRowSelection
        | SidebarAction::OpenRepository { .. }
        | SidebarAction::OpenWorktree { .. }
        | SidebarAction::Refresh
        | SidebarAction::RefreshProject { .. }
        // Only this computer's windows adopt shared checkouts, so a device
        // window never draws an unavailable one.
        | SidebarAction::RetryUnavailableProject(_)
        | SidebarAction::RemoveUnavailableProject(_)
        | SidebarAction::ToggleProjects
        | SidebarAction::ToggleProject(_)
        | SidebarAction::ToggleWorktrees(_)
        | SidebarAction::SetWorktreeDisplay { .. }
        | SidebarAction::ToggleCheckouts
        | SidebarAction::DragWindow
        | SidebarAction::MaximizeWindow
        | SidebarAction::WindowMenu
        | SidebarAction::OpenSettings
        | SidebarAction::OpenAutomations
        | SidebarAction::OpenWork
        | SidebarAction::OpenRepositoryPicker
        | SidebarAction::NewChannel { .. }
        | SidebarAction::RenameChannel(_)
        | SidebarAction::MarkChannelRead(_)
        | SidebarAction::DeleteChannel { .. }
        | SidebarAction::RetryChannelDeletion { .. }
        | SidebarAction::DismissChannelDeletion { .. }
        // A project leaves the device daemon's registry as it leaves this
        // computer's: its sessions close and its files stay on the device.
        // A worktree is deleted through the same confirmation and cleanup as
        // a local one, by the device's Git.
        | SidebarAction::DeleteRow(_)
        | SidebarAction::DeleteSelectedRows
        | SidebarAction::RetryWorktreeDeletion { .. }
        | SidebarAction::DismissWorktreeDeletion { .. }
        // Only a local worktree operation can be dismissed, and dismissing or
        // cancelling a confirmation changes nothing outside this window.
        | SidebarAction::DismissWorktreeOperation(_)
        | SidebarAction::CancelDiscard
        | SidebarAction::CancelGitConfirmation
        | SidebarAction::CancelPublish
        // Source control asks the device's Git through the device's daemon,
        // and a change opens in an editor pane on the device's checkout, so
        // the Changes panel works as a local one does.
        | SidebarAction::ChangeGroup { .. }
        | SidebarAction::ChangePage { .. }
        | SidebarAction::OpenCommit { .. }
        | SidebarAction::CloseCommit { .. }
        | SidebarAction::ShowMoreCommitFiles { .. }
        | SidebarAction::OpenCommitFile { .. }
        | SidebarAction::ToggleSection { .. }
        | SidebarAction::ToggleSourceControlPanel { .. }
        | SidebarAction::RefreshWorktree { .. }
        | SidebarAction::SetChangeListMode { .. }
        | SidebarAction::SetChangesTab { .. }
        | SidebarAction::SetWorktreePanel { .. }
        | SidebarAction::ToggleChangeDirectory { .. }
        | SidebarAction::OpenChange { .. }
        | SidebarAction::Stage { .. }
        | SidebarAction::Unstage { .. }
        | SidebarAction::RequestDiscard { .. }
        | SidebarAction::ConfirmDiscard { .. }
        | SidebarAction::CommitMessageChanged { .. }
        | SidebarAction::CommitSubjectEditorCursor { .. }
        | SidebarAction::CommitEditorCursor { .. }
        | SidebarAction::CommitSubjectEditorAction { .. }
        | SidebarAction::CommitEditorAction { .. }
        | SidebarAction::AmendChanged { .. }
        | SidebarAction::Commit { .. }
        | SidebarAction::Push { .. }
        | SidebarAction::OpenPublish { .. }
        | SidebarAction::PublishRemoteChanged { .. }
        | SidebarAction::PublishBranchChanged { .. }
        | SidebarAction::LoadMoreHistory { .. }
        | SidebarAction::RequestStageConflictMarkers { .. }
        | SidebarAction::ConfirmStageConflictMarkers { .. }
        | SidebarAction::RequestAbortOperation { .. }
        | SidebarAction::ConfirmAbortOperation { .. }
        | SidebarAction::ContinueOperation { .. }
        | SidebarAction::SkipOperation { .. }
        | SidebarAction::OpenBranchFile { .. } => {
            return None;
        }
        SidebarAction::ProjectCommand {
            project_id,
            worktree_id,
            command,
        } => match command {
            ProjectCommand::NewTerminal
            | ProjectCommand::NewChannel
            | ProjectCommand::CopyPath
            | ProjectCommand::CopyBranch
            | ProjectCommand::MoveUp
            | ProjectCommand::MoveDown
            | ProjectCommand::ResetSidebarOrder
            | ProjectCommand::Remove
            | ProjectCommand::Delete => return None,
            ProjectCommand::Reveal => SidebarRoute::BrowseOnDevice {
                project_id: *project_id,
                worktree_id: *worktree_id,
            },
            ProjectCommand::NewWorktree => SidebarRoute::DeviceWorktrees {
                project_id: *project_id,
                from: None,
            },
            ProjectCommand::NewWorktreeFromBranch => SidebarRoute::DeviceWorktrees {
                project_id: *project_id,
                from: Some((*worktree_id)?),
            },
            ProjectCommand::PullRequest => SidebarRoute::PullRequest {
                project_id: *project_id,
                worktree_id: *worktree_id,
            },
            ProjectCommand::RepositoryUrl => SidebarRoute::GitHub {
                project_id: *project_id,
            },
            ProjectCommand::OpenEditor(_) => SidebarRoute::Unavailable(EXTERNAL_EDITORS_ARE_LOCAL),
        },
        SidebarAction::NewWorktree { project_id, .. } => SidebarRoute::DeviceWorktrees {
            project_id: *project_id,
            from: None,
        },
        // Pull requests are reviewed here with the device's gh and Git, and
        // the dialog is this window's while the device's gh creates one.
        SidebarAction::OpenPullRequest { .. }
        | SidebarAction::BrowsePullRequests { .. }
        | SidebarAction::CreatePullRequest { .. } => return None,
        // A device's worktrees are created in Device worktrees, so there is
        // no local creation to resume.
        SidebarAction::CancelWorktreeOperation(_)
        | SidebarAction::EditWorktreeOperation(_)
        | SidebarAction::RetryWorktreeOperation(_) => SidebarRoute::Unavailable(
            "A device's worktrees are managed in Device worktrees, in the device menu.",
        ),
        // Files lists the device's checkout as Changes does. A file opens
        // in a pane that reads it on the device; Reveal shows its folder in
        // Device files.
        SidebarAction::FileCommand { .. }
        | SidebarAction::ToggleFilesFilter { .. }
        | SidebarAction::FilesPage { .. }
        | SidebarAction::FilesQueryChanged { .. }
        | SidebarAction::ToggleDirectory { .. }
        | SidebarAction::OpenFile { .. } => return None,
        SidebarAction::OpenFileInEditor { .. } => SidebarRoute::Unavailable(
            EXTERNAL_EDITORS_ARE_LOCAL,
        ),
    })
}

const CHECKOUT_NOT_LOADED: &str =
    "That checkout hasn't loaded from the device yet. Try again in a moment.";

/// Why a device window opens no external editor.
pub(super) const EXTERNAL_EDITORS_ARE_LOCAL: &str = "External editors open files on this computer. \
     Open a file from Files or Changes to edit it on the device here.";

/// The status bar's device chooser control.
pub(super) const MENU_CONTROL_ID: &str = "device.menu";
/// The device chooser's width.
pub(super) const POPOVER_WIDTH: f32 = 304.0;

#[derive(Debug, Clone)]
pub enum Action {
    /// Opens or closes the device chooser, a chrome popup.
    Menu(bool),
    Open,
    OpenAt(PathBuf),
    OpenIn {
        path: Option<PathBuf>,
        panel: Panel,
    },
    OpenFile {
        path: PathBuf,
        fragment: Option<String>,
    },
    Configure,
    ConfigName(String),
    ConfigHost(String),
    ConfigExecutable(String),
    ConfigSave,
    ConfigSaved(Result<(), String>),
    Close,
    BackToFile,
    Panel(Panel),
    DiscardChanges,
    /// Opens the open file's saved copy with this computer's app.
    OpenInSystemApp,
    /// Opens a file of the listed folder, by its name there, with this
    /// computer's app, whether or not Files can show it.
    OpenListedInSystemApp(PathBuf),
    Path(String),
    Browse,
    Visit(PathBuf),
    Read(PathBuf),
    Edit(text_editor::Action),
    /// Shows the open Markdown file rendered, or its text to edit.
    Preview(bool),
    FilesScrolled {
        offset: f32,
        height: f32,
    },
    /// A link pressed in the rendered Markdown.
    Link(String),
    Save,
    Git(GitOperation),
    Pathspec(String),
    WorktreeName(String),
    WorktreeBranch(String),
    CreateWorktreeFromBranch,
    CommitMessage(String),
    OpenProject,
    /// Opens the dialog as a chooser for a project folder on the device,
    /// which is what Open repository means in a device window.
    ChooseProject,
    Loaded {
        generation: u64,
        result: Result<Reply, String>,
    },
    EditorLoaded {
        generation: u64,
        result: Result<editor::Reply, String>,
    },
    SaveFailed {
        generation: u64,
        failure: FileSaveFailure,
    },
    SaveVerified {
        generation: u64,
        result: Result<editor::Loaded, String>,
    },
    /// The device's answer to a channel's Recreate of the worktree at `path`.
    Recreated {
        path: PathBuf,
        result: Result<Reply, crate::device_service::Unanswered>,
    },
    ImageLoaded {
        generation: u64,
        result: Result<iced::widget::image::Handle, String>,
    },
    Device(usize),
    OpenDeviceWindow(usize),
    DeviceOpened {
        device: String,
        result: Result<Option<OpenedSwitch>, OpenFailure>,
        replace: bool,
        source_token: Option<String>,
    },
    FinishSwitch,
    KeepBothWindows,
    SwitchDestinationChecked {
        slot: String,
        result: Result<bool, String>,
        source_token: Option<String>,
    },
}

/// The exact window the opener found ready, including for a slotless source.
#[derive(Debug, Clone)]
pub struct OpenedSwitch {
    device: String,
    slot: String,
    origin: Option<String>,
}

impl OpenedSwitch {
    fn target(device: &str, origin: Option<String>) -> (String, Self) {
        // A switch from an independently opened device window has no saved
        // placement. Still give its destination a name so Finish can reach
        // that exact window without running the launcher again.
        let name = origin.clone().unwrap_or_else(|| {
            let id = uuid::Uuid::new_v4().simple().to_string();
            format!("switch-{}", &id[..20])
        });
        let slot = if device == "local" {
            name.clone()
        } else {
            crate::device::scoped_window_slot(device, &name)
        };
        (
            name,
            Self {
                device: device.to_owned(),
                slot,
                origin,
            },
        )
    }

    fn placement(self) -> Option<SwitchPlacement> {
        self.origin.map(|origin| SwitchPlacement {
            origin,
            device: self.device,
        })
    }
}

/// The local slot whose saved device changes if the source commits to closing.
#[derive(Debug, Clone)]
pub struct SwitchPlacement {
    origin: String,
    device: String,
}

impl SwitchPlacement {
    pub(super) async fn record(self) {
        let result = tokio::task::spawn_blocking(move || {
            crate::device::placement::record(&self.origin, Some(&self.device))
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not record which device this window shows")
            }
            Err(error) => tracing::warn!(%error, "window placement writer failed"),
        }
    }
}

/// Where the installer links the CLI on a device, read by the device's own
/// shell. SSH commands often run without the PATH a login shell has, so a
/// bare `cagents` can miss it.
const DEFAULT_EXECUTABLE: &str = "~/.local/bin/cagents";

/// Why a device window did not open.
#[derive(Debug, Clone)]
pub enum OpenFailure {
    /// Its cagents is not one this computer can use. `blocked` says why this
    /// computer cannot send its own, when it cannot.
    Needs {
        need: device_update_ui::Need,
        blocked: Option<String>,
    },
    Other(String),
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    #[default]
    Files,
    Changes,
    Worktrees,
}

impl Panel {
    fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Changes => "Changes",
            Self::Worktrees => "Worktrees",
        }
    }
}

struct UnconfirmedFileSave {
    root: PathBuf,
    path: PathBuf,
    submissions: HashSet<blake3::Hash>,
}

#[derive(Default)]
struct FileList {
    /// Where the list is scrolled, and how tall its view is.
    scroll: crate::interaction::ListScroll,
    focused: Cell<Option<usize>>,
    /// Rows native Tab traversal can stop on, in directory order.
    focus_stops: Vec<usize>,
}

impl FileList {
    fn viewport(&self) -> f32 {
        if self.scroll.view() > 0.0 {
            self.scroll.view()
        } else {
            // The scrollable only reports a viewport when its contents overflow.
            FILE_DIALOG_MAX_HEIGHT
        }
    }

    fn built(&self, count: usize) -> std::ops::Range<usize> {
        // A resize that makes every row fit stops the scrollable reporting
        // its size. Keep short lists whole even under the previous viewport.
        if FILE_ROWS.content(count) <= FILE_DIALOG_MAX_HEIGHT {
            0..count
        } else {
            FILE_ROWS.built(self.scroll.offset(), self.viewport(), count)
        }
    }

    fn keyboard_rows(&self, busy: bool) -> impl Iterator<Item = usize> {
        let stops = if busy {
            &[]
        } else {
            self.focus_stops.as_slice()
        };
        let focused = self.focused.get();
        // The stops at either end connect the list to the dialog's other
        // controls. Keep the focused row and its neighbors even if the wheel
        // moves it out of view, so Tab can still take the next logical step.
        let before = focused.map_or(0, |index| stops.partition_point(|stop| *stop < index));
        let after = focused.map_or(stops.len(), |index| {
            before + usize::from(stops.get(before) == Some(&index))
        });
        [
            stops.first().copied(),
            stops.last().copied(),
            before.checked_sub(1).map(|index| stops[index]),
            focused,
            stops.get(after).copied(),
        ]
        .into_iter()
        .flatten()
    }

    fn reset_view(&mut self) {
        self.scroll.reset();
        self.focused.set(None);
    }
}

pub(super) struct State {
    pub open: bool,
    configure: bool,
    config_name: String,
    config_host: String,
    config_executable: String,
    pub path: String,
    directory: PathBuf,
    entries: Vec<crate::device_service::Entry>,
    file_list: FileList,
    file: Option<PathBuf>,
    /// A file of the listed folder that Read refused to show as text, shown
    /// in the open file's place with a way to open it in this computer's
    /// app. Never set with `file`.
    refused: Option<RefusedFile>,
    original: String,
    file_revision: Option<FileRevision>,
    unconfirmed_save: Option<UnconfirmedFileSave>,
    content: text_editor::Content<cosmic::Renderer>,
    /// Whether `content` currently differs from `original`, maintained on
    /// edits and baseline changes so `dirty()` stays O(1) on every frame.
    content_dirty: bool,
    #[cfg(test)]
    dirty_recomputes: usize,
    /// The open Markdown file rendered, while it is read rather than edited.
    preview: Option<Preview>,
    output: String,
    worktree_output: String,
    panel: Panel,
    pathspec: String,
    pathspec_auto: bool,
    worktree_name: String,
    worktree_branch: String,
    worktree_source: Option<WorktreeSource>,
    /// A channel's Recreate worktree that the device is carrying out.
    recreating: Option<Recreating>,
    commit_message: String,
    commit_message_edited: bool,
    busy: bool,
    /// The device this window is switching to, until the switch settles.
    switching: Option<String>,
    ready_switch: Option<OpenedSwitch>,
    /// How loaded this window's device is, for the status bar.
    pub load: super::device_load_ui::SharedDeviceLoad,
    pub(super) load_watch: Option<super::device_load_ui::LoadWatch>,
    generation: u64,
    pending: Option<Operation>,
    directory_read: Option<DirectoryRead>,
    image: Option<ImageRequest>,
    /// The listed file the image open over the window was chosen from, whose
    /// row takes the keyboard back when the image closes.
    viewed_entry: Option<PathBuf>,
    /// A device file copy's two versions in conflict, shown in place of the
    /// dialog's tools.
    pub(super) comparison: Option<super::device_copy::Comparison>,
    linked_file: Option<PathBuf>,
    linked_fragment: Option<String>,
    pub(super) notice: Option<String>,
    pub devices: Vec<String>,
    device_hosts: BTreeMap<String, String>,
    /// The dialog is choosing a project folder rather than browsing.
    choosing: bool,
    /// A chosen project's key and folder, entered once its checkouts load.
    entering: Option<ProjectEntry>,
    pending_project_pick: Option<PendingProjectPick>,
    held_project_discovery: Option<HeldProjectDiscovery>,
    project_discovery: Option<ProjectDiscovery>,
    /// Repositories whose initial device read has been scheduled.
    pub(super) repositories_read: HashSet<PathBuf>,
    /// Projects whose last read lost the connection to the device. Unlike a
    /// checkout that cannot be read, these are read again by `probe`, so
    /// they come back by themselves within seconds of the connection.
    pub(super) disconnected: HashSet<ProjectId>,
    pub(super) probe: LostProbe,
}

/// The notice a project's read raises when it loses the connection.
fn lost_read_notice(project: &str, reason: &str) -> String {
    format!("Couldn’t read project {project}: {reason}")
}

/// The first wait before a project that lost the connection is read again;
/// each later wait is twice as long.
const LOST_PROBE_FIRST: Duration = Duration::from_secs(2);
/// The longest a lost project waits to be read again while the outage is
/// recent: how long the window may take to notice the device is back.
const LOST_PROBE_CAP: Duration = Duration::from_secs(5);
/// Lost connections in a row, a couple of minutes' worth, after which the
/// device is taken to be off for a while and is asked less often. Its daemon
/// answering, or the window regaining focus, still reads at once.
const LOST_PROBE_PATIENCE: u32 = 24;
const LOST_PROBE_IDLE: Duration = Duration::from_secs(30);
/// A project that loses the connection again while the device answers other
/// reads is the cause rather than the device, and waits this long, doubling,
/// up to the most a failed project waits.
const LOST_PROJECT_FIRST: Duration = Duration::from_secs(30);
const LOST_PROJECT_CAP: Duration = Duration::from_secs(30 * 60);

/// While projects have lost their connection to the device, one of them at a
/// time is read every few seconds, in turn. Its answer means the device is
/// back, and the rest are then read one after another at once.
#[derive(Default)]
pub(super) struct LostProbe {
    /// When the next lost project is read.
    at: Option<Instant>,
    /// Lost connections since the device last answered.
    failures: u32,
    /// The project read last, so the next read goes to another.
    last: Option<ProjectId>,
    /// When the device last answered a read.
    answered: Option<Instant>,
    /// When each project's read out now started.
    reading: HashMap<ProjectId, Instant>,
    /// Projects that lost the connection while the device answered others:
    /// how often in a row, and until when they wait.
    benched: HashMap<ProjectId, (u32, Instant)>,
    /// When the device last answered after the window could not reach it.
    /// A read sent before then went out on the connection that was lost.
    returned: Option<Instant>,
}

impl LostProbe {
    /// A read of `project` started at `now`.
    pub(super) fn reading(&mut self, project: ProjectId, now: Instant) {
        self.reading.insert(project, now);
    }

    /// A read of `project` lost the connection at `now`.
    pub(super) fn lost(&mut self, project: ProjectId, now: Instant) {
        let started = self.reading.remove(&project);
        if started
            .zip(self.returned)
            .is_some_and(|(started, returned)| started < returned)
        {
            // Sent on the connection the outage took, before the device came
            // back: it says nothing of the project, which is read again now.
            self.at = Some(now);
            return;
        }
        if self
            .answered
            .is_some_and(|answered| started.is_none_or(|started| answered > started))
        {
            // The device answered while this read was out: this project, not
            // the connection, is what fails, so it waits on its own.
            let (strikes, until) = self.benched.entry(project).or_insert((0, now));
            *strikes = strikes.saturating_add(1);
            // Once could be the device coming back as it was read.
            *until = now
                + match *strikes {
                    1 => LOST_PROBE_CAP,
                    strikes => LOST_PROJECT_FIRST
                        .saturating_mul(1 << (strikes - 2).min(10))
                        .min(LOST_PROJECT_CAP),
                };
            self.at.get_or_insert(now + LOST_PROBE_CAP);
            return;
        }
        self.failures = self.failures.saturating_add(1);
        let delay = if self.failures > LOST_PROBE_PATIENCE {
            LOST_PROBE_IDLE
        } else {
            LOST_PROBE_FIRST
                .saturating_mul(1 << (self.failures - 1).min(8))
                .min(LOST_PROBE_CAP)
        };
        self.at = Some(now + delay);
    }

    /// The device answered at `now`: any project still lost is read now.
    pub(super) fn answered(&mut self, now: Instant) {
        self.failures = 0;
        self.answered = Some(now);
        self.at = Some(now);
    }

    /// The device answers again at `now` after the window could not reach
    /// it. Any project still lost is read now, and none waits on failures
    /// counted against the connection that is gone.
    pub(super) fn returned(&mut self, now: Instant) {
        self.answered(now);
        self.returned = Some(now);
        self.benched.clear();
    }

    /// Whether the read of `project` out now was sent before the device last
    /// came back, on the connection the outage took.
    pub(super) fn predates_return(&self, project: ProjectId) -> bool {
        self.reading
            .get(&project)
            .zip(self.returned)
            .is_some_and(|(&started, returned)| started < returned)
    }

    /// A read of `project` succeeded at `now`.
    pub(super) fn recovered(&mut self, project: ProjectId, now: Instant) {
        self.reading.remove(&project);
        self.benched.remove(&project);
        self.answered(now);
    }

    /// A read of `project` ended other than by losing the connection or
    /// succeeding, so nothing is kept for it.
    pub(super) fn forget(&mut self, project: ProjectId) {
        self.reading.remove(&project);
        self.benched.remove(&project);
    }

    /// Someone is looking again: read a lost project now, whatever the wait.
    /// Projects waiting on their own failures start over too, since a
    /// connection that dropped and returned repeatedly may have benched
    /// projects that were never at fault; it costs a read each per focus.
    pub(super) fn wake(&mut self, now: Instant) {
        self.benched.clear();
        if self.at.is_some() {
            self.at = Some(now);
        }
    }

    /// Whether `project` may be read at `now`, or waits for its own failures.
    fn eligible(&self, project: ProjectId, now: Instant) -> bool {
        self.benched
            .get(&project)
            .is_none_or(|&(_, until)| now >= until)
    }

    /// A probe of `project` started at `now`. Its result sets the next read;
    /// should none arrive, as when the project closes meanwhile, the next is
    /// read after the longest wait.
    fn started(&mut self, project: ProjectId, now: Instant) {
        self.last = Some(project);
        self.at = Some(now + LOST_PROBE_CAP);
    }

    /// Forgets what is kept for projects no longer lost.
    fn retain(&mut self, lost: &HashSet<ProjectId>) {
        self.benched.retain(|project, _| lost.contains(project));
        if lost.is_empty() {
            self.at = None;
            self.failures = 0;
        }
    }

    pub(super) fn due_at(&self) -> Option<Instant> {
        self.at
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectEntryKind {
    Choose,
    Browse,
    CreatedWorktree,
}

struct ProjectEntry {
    repository: PathBuf,
    path: PathBuf,
    kind: ProjectEntryKind,
    held_registry: Option<uuid::Uuid>,
}

struct ProjectDiscovery {
    registry: Option<uuid::Uuid>,
    closes: super::project_ui::ProjectCloseObservations,
}

struct HeldProjectDiscovery {
    registry: uuid::Uuid,
    generation: u64,
    reply: Reply,
}

struct PendingProjectPick {
    request: Arc<workspace_model_sync::DeviceProjectPick>,
    path: PathBuf,
    kind: ProjectKind,
}

#[derive(Default)]
struct DirectoryRead {
    path_edited: bool,
    pathspec_edited: bool,
    queued_browse: Option<PathBuf>,
}

struct WorktreeSource {
    project_id: ProjectId,
    repository: PathBuf,
    main: PathBuf,
    base: String,
    branch: String,
    folder: String,
    /// The removed worktree this makes again, when it is a channel's
    /// Recreate.
    recreates: Option<Recreation>,
}

/// What a device channel's Recreate makes again.
struct Recreation {
    /// Where the removed worktree was, which its channel still names.
    path: PathBuf,
    /// The main checkout's branch, to start from instead once the device
    /// says the worktree's own branch, the first start, is gone. The new
    /// branch can then take that branch's name.
    fallback: Option<String>,
}

impl Recreation {
    /// The removed worktree's folder name, which the dialog calls it by.
    fn name(&self) -> std::borrow::Cow<'_, str> {
        self.path.file_name().map_or_else(
            || self.path.to_string_lossy(),
            |name| name.to_string_lossy(),
        )
    }
}

/// A channel's removed worktree that the device is checking out again, on
/// its own branch where it was.
#[derive(Clone)]
struct Recreating {
    project_id: ProjectId,
    /// The branch the window last listed it on, else Git's record of it on
    /// the device.
    branch: Option<String>,
    path: PathBuf,
    /// The device made it; the project is being read again to show it.
    reloading: bool,
}

/// Whether a device refused to create a worktree because its starting branch
/// is gone, in the words `device_service` gives that refusal.
fn starting_branch_gone(error: &str) -> bool {
    error.starts_with("The starting branch ")
        && error.ends_with(" no longer exists on this device.")
}

impl WorktreeSource {
    fn folder_name(&self) -> String {
        let folder = self.folder.trim();
        if folder.is_empty() {
            self.branch.trim().replace('/', "-")
        } else {
            folder.to_owned()
        }
    }

    /// Whether the worktree this creates is where a Recreate's removed one
    /// was, so that its channel has it again. The device makes worktrees
    /// only in the project's managed folder.
    fn restores_channel(&self) -> bool {
        self.recreates.as_ref().is_some_and(|recreation| {
            self.main
                .join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY)
                .join(self.folder_name())
                == recreation.path
        })
    }

    /// After the device refused `error`, starts from the main checkout's
    /// branch when the refusal says the worktree's own branch is gone, and
    /// says so; the new branch takes the gone one's name unless one was
    /// typed. `None` when the refusal is anything else.
    fn fall_back(&mut self, error: &str) -> Option<String> {
        if !starting_branch_gone(error) {
            return None;
        }
        let fallback = self.recreates.as_mut()?.fallback.take()?;
        let gone = std::mem::replace(&mut self.base, fallback);
        if self.branch.trim().is_empty() {
            self.branch.clone_from(&gone);
        }
        Some(format!(
            "{gone} no longer exists on the device, so the worktree starts from {} instead.",
            self.base
        ))
    }
}

struct ImageRequest {
    path: PathBuf,
    device: Option<String>,
    /// The listed file it was chosen from, when it was.
    entry: Option<PathBuf>,
    // Abort queued/waiting work when the dialog closes. Blocking work retains
    // its worker permit until it actually finishes, even after cancellation.
    task: iced::task::Handle,
}
impl Default for State {
    fn default() -> Self {
        let devices = crate::device::list().unwrap_or_default();
        Self {
            open: false,
            configure: false,
            config_name: String::new(),
            config_host: String::new(),
            config_executable: DEFAULT_EXECUTABLE.into(),
            path: String::new(),
            directory: PathBuf::new(),
            entries: Vec::new(),
            file_list: FileList::default(),
            file: None,
            refused: None,
            original: String::new(),
            file_revision: None,
            unconfirmed_save: None,
            content: text_editor::Content::new(),
            content_dirty: false,
            #[cfg(test)]
            dirty_recomputes: 0,
            preview: None,
            output: String::new(),
            worktree_output: String::new(),
            panel: Panel::Files,
            pathspec: String::new(),
            pathspec_auto: true,
            worktree_name: String::new(),
            worktree_branch: String::new(),
            worktree_source: None,
            recreating: None,
            commit_message: String::new(),
            commit_message_edited: false,
            busy: false,
            switching: None,
            ready_switch: None,
            load: Default::default(),
            load_watch: None,
            generation: 0,
            pending: None,
            directory_read: None,
            image: None,
            viewed_entry: None,
            comparison: None,
            linked_file: None,
            linked_fragment: None,
            notice: None,
            devices: std::iter::once("local".to_owned())
                .chain(devices.iter().map(|device| device.name.clone()))
                .collect(),
            device_hosts: devices
                .into_iter()
                .map(|device| (device.name, device.host))
                .collect(),
            choosing: false,
            entering: None,
            held_project_discovery: None,
            pending_project_pick: None,
            project_discovery: None,
            repositories_read: HashSet::new(),
            disconnected: HashSet::new(),
            probe: LostProbe::default(),
        }
    }
}
/// A listed file's menu entry, which opens it in this computer's app.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ListedFileMenu<'a>(&'a str);

impl widget::menu::Action for ListedFileMenu<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        Message::Device(Action::OpenListedInSystemApp(self.0.into()))
    }
}

/// A file Files can't show: its name in the listed folder, and why.
pub(super) struct RefusedFile {
    name: PathBuf,
    refusal: crate::device_service::ReadRefusal,
}

/// An open Markdown file as the repository pane's preview renders it: its
/// items, parsed once from the text it shows, and their highlighted fences.
pub(super) struct Preview {
    items: std::sync::Arc<[cosmic::widget::markdown::Item]>,
    fences: crate::code_fence::Fences,
}

impl Preview {
    fn of(text: &str, theme: crate::settings::SyntaxTheme) -> Self {
        let items = crate::code_fence::parse(text);
        let mut fences = crate::code_fence::Fences::default();
        fences.sync(theme, [&items]);
        Self { items, fences }
    }
}

/// The first wait before a project read that lost its device connection is
/// sent again; each later wait is twice as long.
const LOST_READ_FIRST_RETRY: Duration = Duration::from_millis(250);
/// How long a project read keeps retrying a lost connection before the row
/// says so. A dropped stream or SSH session is back well within it; a device
/// still unreachable then is left to background refresh.
pub(super) const LOST_READ_RETRY_BUDGET: Duration = Duration::from_secs(8);

/// Lists a device project's checkouts, sending the read again with backoff
/// while the connection to the device is lost, unless a newer read of the
/// project cancels it.
async fn read_device_project(
    repository: PathBuf,
    kind: ProjectKind,
    checkout_hint: Option<PathBuf>,
    saved_checkouts: Vec<PathBuf>,
    budget: Duration,
    cancellation: &CancellationToken,
) -> Result<crate::device_service::Navigation, ReadFailure> {
    read_with_retry(cancellation, LOST_READ_FIRST_RETRY, budget, || {
        read_device_checkouts(
            &repository,
            checkout_hint.as_deref(),
            &saved_checkouts,
            |directory| async move {
                let operation = Operation::ProjectNavigation {
                    repository: directory,
                    kind,
                };
                match tokio::task::spawn_blocking(move || {
                    crate::device_service::request_read(operation)
                })
                .await
                .map_err(|error| ReadFailure::Failed(error.to_string()))??
                {
                    Reply::ProjectNavigation(navigation) => Ok(navigation),
                    _ => Err(ReadFailure::Failed(
                        "Unexpected project navigation reply".into(),
                    )),
                }
            },
        )
    })
    .await
}

async fn read_device_checkouts<
    F: std::future::Future<Output = Result<crate::device_service::Navigation, ReadFailure>>,
>(
    repository: &Path,
    checkout_hint: Option<&Path>,
    saved_checkouts: &[PathBuf],
    read: impl Fn(PathBuf) -> F,
) -> Result<crate::device_service::Navigation, ReadFailure> {
    let navigation = if let Some(hint) = checkout_hint {
        match read(hint.to_owned()).await {
            Ok(navigation) if navigation.repository == repository => navigation,
            Err(failure @ ReadFailure::Disconnected { .. }) => return Err(failure),
            // Older daemons echo the invocation directory as the key. A
            // cached hint may also have moved, or now name a different repo.
            _ => read(repository.to_owned()).await?,
        }
    } else {
        read(repository.to_owned()).await?
    };
    let mut rows = navigation.worktrees.iter();
    let primary_confirmed = rows.next().is_some_and(|primary| {
        primary.bare
            || (primary.path != repository
                && checkout_hint.is_some_and(|hint| {
                    hint.starts_with(&primary.path)
                        && !rows.any(|linked| {
                            linked.path.starts_with(&primary.path) && hint.starts_with(&linked.path)
                        })
                }))
    });
    if navigation.repository == repository && !saved_checkouts.is_empty() && !primary_confirmed {
        // Saved rows have no Git order. A single checkout absent from the
        // device's listing can be the primary that Git listed as metadata.
        // Let the daemon verify it before replacing the keyed listing.
        let listed: HashSet<_> = navigation
            .worktrees
            .iter()
            .map(|row| row.path.as_path())
            .collect();
        let mut candidates = saved_checkouts
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| *path != repository && !listed.contains(path));
        if let (Some(candidate), None) = (candidates.next(), candidates.next())
            && Some(candidate) != checkout_hint
        {
            match read(candidate.to_owned()).await {
                Ok(verified)
                    if verified.repository == repository
                        && verified
                            .worktrees
                            .first()
                            .is_some_and(|row| !row.bare && row.path == candidate) =>
                {
                    return Ok(verified);
                }
                Err(failure @ ReadFailure::Disconnected { .. }) => return Err(failure),
                _ => {}
            }
        }
    }
    Ok(navigation)
}

async fn read_with_retry<T, F: std::future::Future<Output = Result<T, ReadFailure>>>(
    cancellation: &CancellationToken,
    first: Duration,
    budget: Duration,
    mut read: impl FnMut() -> F,
) -> Result<T, ReadFailure> {
    let started = tokio::time::Instant::now();
    let mut delay = first;
    loop {
        let failure = match read().await {
            Err(failure @ ReadFailure::Disconnected { .. }) => failure,
            result => return result,
        };
        if cancellation.is_cancelled() || started.elapsed() + delay > budget {
            return Err(failure);
        }
        if let ReadFailure::Disconnected { detail, .. } = &failure {
            tracing::debug!(%detail, ?delay, "device read lost its connection; retrying");
        }
        tokio::time::sleep(delay).await;
        // A newer read may have superseded this one during the wait.
        if cancellation.is_cancelled() {
            return Err(failure);
        }
        delay *= 2;
    }
}

impl Cagents {
    /// Reads `repository` on the device as a new generation of
    /// `project_id`, superseding any read of it still in flight.
    pub(super) fn device_project_load_task(
        &mut self,
        repository: PathBuf,
        project_id: ProjectId,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        self.repository_load_sequence = self.repository_load_sequence.wrapping_add(1);
        let generation = self.repository_load_sequence;
        self.repository_generations.insert(project_id, generation);
        self.device_project_read_task(
            repository,
            project_id,
            generation,
            kind,
            LOST_READ_RETRY_BUDGET,
        )
    }

    /// Reads one project that lost the connection, in turn, when its probe is
    /// due and no other read is out: once, since the probe itself comes
    /// round again within seconds.
    pub(super) fn probe_lost_projects(&mut self, now: Instant) -> Option<Task<Message>> {
        let (projects, closed) = (&self.sidebar_model.projects, &self.project_ui.closed);
        // A project closing keeps its row until its channels settle, but is
        // not read again.
        self.device_ui.disconnected.retain(|id| {
            projects
                .iter()
                .any(|project| project.id == *id && !closed.contains(&project.repository))
        });
        self.device_ui.probe.retain(&self.device_ui.disconnected);
        if self.device_ui.probe.at.is_none_or(|at| now < at) || self.read_in_flight() {
            return None;
        }
        let probe = &self.device_ui.probe;
        let lost = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| self.device_ui.disconnected.contains(&project.id))
            .collect::<Vec<_>>();
        let after = probe
            .last
            .and_then(|last| lost.iter().position(|project| project.id == last))
            .map_or(0, |index| index + 1);
        let Some(project) = lost[after..]
            .iter()
            .chain(&lost[..after])
            .find(|project| probe.eligible(project.id, now))
        else {
            // Every lost project waits on its own failures: the next is read
            // when the first of them may be.
            self.device_ui.probe.at = probe.benched.values().map(|&(_, until)| until).min();
            return None;
        };
        let (id, repository, kind) = (project.id, project.repository.clone(), project.kind);
        self.device_ui.probe.started(id, now);
        self.repository_load_sequence = self.repository_load_sequence.wrapping_add(1);
        let generation = self.repository_load_sequence;
        self.repository_generations.insert(id, generation);
        Some(self.device_project_read_task(repository, id, generation, Some(kind), Duration::ZERO))
    }

    pub(super) fn device_project_read_task(
        &mut self,
        repository: PathBuf,
        project_id: ProjectId,
        generation: u64,
        kind: Option<ProjectKind>,
        retry_budget: Duration,
    ) -> Task<Message> {
        self.device_ui.repositories_read.insert(repository.clone());
        self.refresh_ui.schedule_remote_started(project_id);
        self.device_ui.probe.reading(project_id, Instant::now());
        let cancellation = CancellationToken::new();
        // A newer read of the project supersedes this one's retries.
        if let Some(previous) = self
            .refresh_ui
            .projects
            .insert(project_id, cancellation.clone())
        {
            previous.cancel();
        }
        let project = self.sidebar_model.project(project_id);
        let kind = kind
            .or_else(|| project.map(|project| project.kind))
            .unwrap_or_default();
        let checkout_hint = self
            .device_ui
            .entering
            .as_ref()
            .filter(|entry| {
                entry.repository == repository && entry.kind != ProjectEntryKind::CreatedWorktree
            })
            .map(|entry| &entry.path)
            .or_else(|| project.and_then(|project| project.device_primary.as_ref()))
            .filter(|path| kind == ProjectKind::Git && **path != repository)
            .cloned();
        let saved_checkouts = project
            .filter(|_| kind == ProjectKind::Git)
            .map(|project| {
                if let Some(path) = &project.device_primary {
                    vec![path.clone()]
                } else {
                    project
                        .worktrees
                        .iter()
                        .map(|row| row.path.clone())
                        .collect()
                }
            })
            .unwrap_or_default();
        cosmic::task::future(async move {
            let result = read_device_project(
                repository,
                kind,
                checkout_hint,
                saved_checkouts,
                retry_budget,
                &cancellation,
            )
            .await;
            Message::DeviceProjectLoaded {
                project_id,
                generation,
                result,
            }
        })
    }

    pub(super) fn device_project_loaded(
        &mut self,
        project_id: ProjectId,
        generation: u64,
        result: Result<crate::device_service::Navigation, ReadFailure>,
    ) -> Task<Message> {
        if self.repository_generations.get(&project_id) != Some(&generation) {
            return Task::none();
        }
        self.refresh_ui.projects.remove(&project_id);
        self.device_project_reread(project_id);
        let stale = self.device_ui.probe.predates_return(project_id);
        let task = self.device_project_read_settled(project_id, result);
        // Whatever this read found, its row says what it waits for, or
        // stops saying so. A read sent before the device came back, on the
        // connection the outage took, leaves it waiting for the probe's next
        // read rather than flashing a failure.
        let Some(index) = self
            .sidebar_model
            .projects
            .iter()
            .position(|project| project.id == project_id)
        else {
            return task;
        };
        let previous = &self.sidebar_model.projects[index].awaiting;
        let awaiting = if self.device_ui.disconnected.contains(&project_id) {
            self.awaited_device()
                .or_else(|| previous.clone().filter(|_| stale))
        } else {
            None
        };
        if *previous != awaiting {
            self.sidebar_model.projects[index].awaiting = awaiting;
        }
        task
    }

    /// The device a lost read waits for, by name, while the window's banner
    /// says it cannot be reached.
    fn awaited_device(&self) -> Option<String> {
        self.sidebar_model
            .device
            .clone()
            .filter(|_| self.daemon_out_of_reach())
    }

    /// Shows each project whose read lost its connection as waiting on the
    /// device, once the window's banner says it cannot be reached.
    ///
    /// A loss while the device answers is the project's own failure, with its
    /// reason and Try again, as one that loses the connection again and again
    /// while others read is. During the outage the row keeps what it last
    /// listed, or says it loads once the device is back, as the window's
    /// chats and terminals wait. The probe reads it by itself the moment the
    /// device answers (see [`LostProbe::answered`]), and only that read's
    /// answer ends the wait, so a row the probe has not come to yet doesn't
    /// flash a failure between the banner going and its listing returning.
    pub(super) fn show_projects_awaiting_device(&mut self) {
        let Some(device) = self.awaited_device() else {
            return;
        };
        let disconnected = &self.device_ui.disconnected;
        let newly = |project: &SidebarProject| {
            disconnected.contains(&project.id) && project.awaiting.as_ref() != Some(&device)
        };
        // Only a row that changes is touched, so the sidebar's revision moves
        // only for one.
        if !self.sidebar_model.projects.iter().any(newly) {
            return;
        }
        for project in self.sidebar_model.projects.iter_mut() {
            if newly(project) {
                // A notice the read raised before the banner came says what
                // the banner and the row now say.
                if let Some(reason) = &project.unreachable
                    && self.status.as_ref().is_some_and(|notice| {
                        notice.message == lost_read_notice(&project.name, reason)
                    })
                {
                    self.status = None;
                }
                project.awaiting = Some(device.clone());
            }
        }
    }

    fn device_project_read_settled(
        &mut self,
        project_id: ProjectId,
        result: Result<crate::device_service::Navigation, ReadFailure>,
    ) -> Task<Message> {
        let out_of_reach = self.daemon_out_of_reach();
        let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        else {
            self.device_ui.probe.forget(project_id);
            return Task::none();
        };
        if self.project_ui.closed.contains(&project.repository) {
            self.device_ui.probe.forget(project_id);
            if self
                .device_ui
                .entering
                .as_ref()
                .is_some_and(|entry| entry.repository == project.repository)
            {
                self.device_ui.entering = None;
            }
            return Task::none();
        }
        let navigation = match result.and_then(|navigation| {
            if navigation.repository == project.repository {
                Ok(navigation)
            } else {
                Err(ReadFailure::Failed(
                    "The device returned a different project identity".into(),
                ))
            }
        }) {
            Ok(navigation) => navigation,
            Err(failure) => {
                if self
                    .device_ui
                    .entering
                    .as_ref()
                    .is_some_and(|entry| entry.repository == project.repository)
                {
                    // Not entered later, by a reload the user didn't ask for.
                    self.device_ui.entering = None;
                }
                let reason = failure.to_string();
                // The transport's own words are kept for a bug report,
                // beneath the notice, rather than given as the reason.
                let notice = match &failure {
                    ReadFailure::Disconnected { detail, .. } => {
                        // The probe reads it again while the device stays
                        // away; only the first loss, or a read someone asked
                        // for with Try again, says so.
                        let newly = self.device_ui.disconnected.insert(project_id);
                        self.device_ui.probe.lost(project_id, Instant::now());
                        if newly {
                            tracing::warn!(
                                project = %project.repository.display(),
                                %detail,
                                "a device project read kept losing its connection"
                            );
                        } else {
                            tracing::debug!(
                                project = %project.repository.display(),
                                %detail,
                                "a device project is still out of reach"
                            );
                        }
                        // The window's banner already names an outage,
                        // which the row then waits on quietly.
                        ((newly && !out_of_reach) || project.reloading).then(|| {
                            TransientNotice::warning(lost_read_notice(&project.name, &reason))
                                .with_details(detail.clone())
                        })
                    }
                    ReadFailure::Failed(_) => {
                        self.device_ui.disconnected.remove(&project_id);
                        self.device_ui.probe.forget(project_id);
                        Some(TransientNotice::warning(reason.clone()))
                    }
                };
                project.unreachable = Some(reason);
                project.reloading = false;
                self.refresh_ui.finished(project_id, false);
                if notice.is_some() {
                    self.status = notice;
                }
                return Task::none();
            }
        };
        project.device_primary = navigation.worktrees.first().map(|row| row.path.clone());
        // An unresolved read must leave a previously learned name in place.
        let name = navigation
            .separate_primary_checkout()
            .filter(|_| project.kind == ProjectKind::Git)
            .map(|primary| {
                crate::workspace_model::repository_display_name(&project.repository, Some(primary))
            })
            .filter(|name| name != &project.name);
        let records = navigation
            .worktrees
            .into_iter()
            // A non-bare main row still naming the common directory means
            // Git had no checkout location to report. Keep its place in
            // device_primary so a linked row cannot take over as main.
            .filter(|row| {
                project.kind == ProjectKind::Folder || row.bare || row.path != project.repository
            })
            .map(|record| WorktreeRecord {
                id: crate::repository::stable_worktree_id(&record.path),
                path: record.path,
                branch: record.branch,
                head_oid: record.head_oid,
                detached: record.detached,
                bare: record.bare,
                lock: crate::repository::WorktreeLock {
                    locked: record.locked,
                    reason: record.lock_reason,
                },
                prunable_reason: record.prunable_reason,
                created_at_unix_ms: None,
            })
            .collect::<Vec<_>>();
        if let Some(session) = &self.session {
            session.save_worktrees(records.iter().map(|record| WorktreeState {
                id: record.id,
                project_id,
                generation: 0,
                path: record.path.clone(),
                branch: record.branch.as_deref().map(|branch| {
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_owned()
                }),
                existence: Existence::Open,
            }));
        }
        project.worktrees = records
            .iter()
            .map(|record| SidebarWorktree::from_repository(record, None))
            .collect();
        project.unreachable = None;
        let asked = std::mem::take(&mut project.reloading);
        if let Some(name) = name {
            project.set_name(name);
            if let Some(session) = &self.session {
                session.save_project(ProjectState {
                    id: project_id,
                    generation: 0,
                    name: project.name.clone(),
                    repository: project.repository.clone(),
                    kind: project.kind,
                    existence: Existence::Open,
                });
            }
            let shared = &self.workspace_model;
            if !shared.closed_projects.contains(&project.repository)
                && shared
                    .project(&project.repository)
                    .is_none_or(|held| held.name != project.name)
            {
                self.publish_loaded_workspace_project(project_id);
            }
        }
        self.device_ui.disconnected.remove(&project_id);
        // The device answered: any project still lost is read now.
        self.device_ui.probe.recovered(project_id, Instant::now());
        self.refresh_ui.finished(project_id, true);
        // The branch each worktree is on, for its channel's Recreate once it
        // is removed: the device's Git records, not this computer's, say.
        self.remember_worktree_branches(project_id);
        let github = self.device_checkouts_listed(project_id, records, asked);
        self.refresh_sidebar_channels();
        let reconciled = self.reconcile_shared_views();
        Task::batch([reconciled, github, self.enter_chosen_device_project()])
    }

    /// Enters the project just chosen on the device once its checkouts are
    /// known, as a local Open repository does: the checkout holding the chosen
    /// folder opens in its channel, with a pane when the channel is new.
    fn enter_chosen_device_project(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            if let Some(entry) = self.device_ui.entering.as_mut() {
                entry
                    .held_registry
                    .get_or_insert(self.workspace_model.identity);
            }
            return Task::none();
        }
        let Some(entry) = &self.device_ui.entering else {
            return Task::none();
        };
        if entry
            .held_registry
            .is_some_and(|registry| registry != self.workspace_model.identity)
        {
            self.device_ui.entering = None;
            self.status = Some(TransientNotice::warning(
                "The workspace changed. Open the project again.",
            ));
            return Task::none();
        }
        let Some(project) = self.sidebar_model.projects.iter().find(|project| {
            project.repository == entry.repository
                && !project.reloading
                && (entry.kind == ProjectEntryKind::CreatedWorktree
                    || project.device_primary.is_some())
        }) else {
            return Task::none();
        };
        let checkout_available = project.worktrees.iter().any(|worktree| {
            if entry.kind == ProjectEntryKind::CreatedWorktree {
                worktree.path == entry.path
            } else {
                entry.path.starts_with(&worktree.path)
            }
        });
        if entry.kind != ProjectEntryKind::Browse && self.navigation_completion_blocked() {
            // The checkouts are listed already. Only the entry waits, so a
            // dialog opened since the choice keeps the window, and the
            // project opens once it goes, as a local open does.
            let registry = self.workspace_model.identity;
            if let Some(entry) = self.device_ui.entering.as_mut() {
                entry.held_registry.get_or_insert(registry);
            }
            if !self
                .deferred_navigation
                .iter()
                .any(|message| matches!(message, Message::EnterDeviceProject))
            {
                self.deferred_navigation
                    .push_back(Message::EnterDeviceProject);
            }
            return Task::none();
        }
        let Some(entry) = self.device_ui.entering.take() else {
            return Task::none();
        };
        if entry.kind == ProjectEntryKind::Browse {
            return Task::none();
        }
        if !checkout_available {
            self.status = Some(TransientNotice::warning(
                if entry.kind == ProjectEntryKind::CreatedWorktree {
                    "The device created the worktree but it is no longer in the checkout list."
                } else {
                    "The device could not find a checkout for the selected folder."
                },
            ));
            return Task::none();
        }
        if self.refuse_in_deleting_worktree(&entry.path) {
            return Task::none();
        }
        self.open_checkout(entry.path, true, DurableChange::Content)
            .1
    }

    /// Enters the device project held back by a dialog or a save, now that
    /// the window is free. Its checkouts were listed before it waited, so a
    /// project no longer open by now takes its entry with it.
    pub(super) fn replay_device_project_entry(&mut self) -> Task<Message> {
        let gone = self.device_ui.entering.as_ref().is_some_and(|entry| {
            self.project_ui.closed.contains(&entry.repository)
                || !self
                    .sidebar_model
                    .projects
                    .iter()
                    .any(|project| project.repository == entry.repository)
        });
        if gone {
            self.device_ui.entering = None;
            return Task::none();
        }
        self.enter_chosen_device_project()
    }

    pub(super) fn resume_device_workspace_open(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        if let Some(held) = self.device_ui.held_project_discovery.take() {
            let result = if held.registry == self.workspace_model.identity {
                Ok(held.reply)
            } else {
                Err("The workspace changed. Open the project again.".into())
            };
            return self.update_device(Action::Loaded {
                generation: held.generation,
                result,
            });
        }
        self.enter_chosen_device_project()
    }

    /// The sidebar checkout Device worktrees names `name` in the project
    /// whose main checkout it is browsing, if the window shows one.
    fn device_checkout_named(&self, name: &str) -> Option<(ProjectId, crate::model::WorktreeId)> {
        let directory = &self.device_ui.directory;
        self.sidebar_model.projects.iter().find_map(|project| {
            if project.kind == ProjectKind::Folder
                || worktree_ui::project_main_checkout(project) != *directory
            {
                return None;
            }
            project.worktrees.iter().find_map(|worktree| {
                (project_ui::device_worktree_name(directory, &worktree.path).as_deref()
                    == Some(name.trim()))
                .then_some((project.id, worktree.id))
            })
        })
    }

    /// Opens the device's dialog for a worktree on a new branch from `source`.
    fn open_device_branch_worktree(&mut self, source: WorktreeSource) -> Task<Message> {
        self.device_ui.open = true;
        self.device_ui.configure = false;
        self.device_ui.choosing = false;
        self.device_ui.notice = None;
        self.device_ui.worktree_source = Some(source);
        iced::widget::operation::focus(widget::Id::new(WORKTREE_BRANCH_ID))
    }

    /// Recreate for a device channel whose worktree is gone. Its disk and Git
    /// are the device's, so the device checks the worktree's own branch out
    /// again where it was, as a local window does: the branch the device last
    /// listed the worktree on, else the one Git still records for it there.
    pub(super) fn recreate_device_worktree(
        &mut self,
        missing: channel_ui::missing_checkout::Missing,
    ) -> Task<Message> {
        // One made a moment ago is still being read back.
        let reading_back = self
            .device_ui
            .recreating
            .as_ref()
            .is_some_and(|recreating| self.recreating_device_worktree(&recreating.path));
        if self.device_ui.busy || reading_back {
            self.status = Some(TransientNotice::warning(
                "Wait for the current device operation to finish, then try again.",
            ));
            return Task::none();
        }
        let Some(project) = self
            .sidebar_model
            .project(missing.project_id)
            .filter(|project| project.kind != ProjectKind::Folder)
        else {
            return Task::none();
        };
        let operation = Operation::Git {
            root: worktree_ui::project_main_checkout(project),
            operation: GitOperation::RecreateWorktree {
                repository: project.repository.clone(),
                path: missing.path.clone(),
                branch: missing.branch.clone(),
            },
        };
        self.device_ui.recreating = Some(Recreating {
            project_id: project.id,
            branch: missing.branch,
            path: missing.path,
            reloading: false,
        });
        self.start_device_operation(operation, DirectoryRead::default())
    }

    /// Whether the device is recreating the worktree at `path`: asked to, or
    /// made it and its project is being read again. A project closed since
    /// is read no more, so its Recreate is over.
    pub(super) fn recreating_device_worktree(&self, path: &Path) -> bool {
        self.device_ui
            .recreating
            .as_ref()
            .is_some_and(|recreating| {
                recreating.path == path
                    && (!recreating.reloading
                        || self
                            .repository_generations
                            .contains_key(&recreating.project_id))
            })
    }

    /// What the device made of a channel's Recreate worktree. One made is
    /// still being recreated until the project's reload lists it, so the
    /// channel doesn't offer Recreate again in between. A worktree the device
    /// refused to check out where it was can still be made on a new branch
    /// in the project's managed folder, so that dialog opens, saying why. A
    /// device that didn't answer leaves Recreate to be tried again.
    fn device_worktree_recreated(
        &mut self,
        mut recreating: Recreating,
        result: Result<Reply, crate::device_service::Unanswered>,
    ) -> Task<Message> {
        use crate::device_service::Unanswered;
        let name = recreating
            .path
            .file_name()
            .map_or_else(
                || recreating.path.to_string_lossy(),
                |name| name.to_string_lossy(),
            )
            .into_owned();
        let device = crate::device::selected().map(|device| device.name.as_str());
        let error = match result {
            Ok(Reply::WorktreeCreated { .. }) => {
                self.status = Some(TransientNotice::success(match &recreating.branch {
                    Some(branch) => format!("Recreated the {name} worktree on {branch}."),
                    None => format!("Recreated the {name} worktree."),
                }));
                let Some(project) = self.sidebar_model.project(recreating.project_id) else {
                    return Task::none();
                };
                let (repository, project_id) = (project.repository.clone(), project.id);
                recreating.reloading = true;
                self.device_ui.recreating = Some(recreating);
                return self.repository_load_task(repository, Some(project_id), false);
            }
            Ok(_) => {
                self.status = Some(TransientNotice::warning(format!(
                    "{} gave an unexpected answer to recreating {name}. Try again.",
                    device.unwrap_or("The device")
                )));
                return Task::none();
            }
            Err(Unanswered::Unreached(error)) => {
                self.status = Some(TransientNotice::warning(format!(
                    "Couldn't recreate {name}: {}",
                    error.trim()
                )));
                return Task::none();
            }
            Err(Unanswered::Outdated(notice)) => {
                // It says to update the device, or make it on a new branch.
                let own = recreating.branch.clone();
                return self.offer_new_branch_recreation(recreating, own, None, None, notice);
            }
            Err(Unanswered::Refused(error)) => error,
        };
        let device_name = device.unwrap_or("the device");
        // Why it can't be made where it was; the branch the new one starts
        // from when the worktree's own is still there; and the name it
        // begins with when that is gone.
        let asked = recreating.branch.as_deref().unwrap_or_default();
        let (reason, own, prefill) =
            if let Some(gone) = crate::device_service::recreated_branch_gone(&error) {
                (
                    format!("{name}'s branch {gone} no longer exists on {device_name}."),
                    None,
                    Some(gone.to_owned()),
                )
            } else if error == crate::device_service::RECREATED_BRANCH_UNKNOWN {
                (
                    format!("{device_name} no longer records which branch {name} was on."),
                    None,
                    None,
                )
            } else {
                // A branch Git records the worktree on, other than the one
                // this window knew, is the one to start from.
                let own = crate::device_service::recreated_branch_recorded(&error, asked)
                    .map(str::to_owned)
                    .or_else(|| recreating.branch.clone());
                (
                    format!(
                        "{device_name} couldn't recreate {name} where it was: {}",
                        error.trim()
                    ),
                    own,
                    None,
                )
            };
        let notice = format!("{reason} Make it on a new branch below.");
        self.offer_new_branch_recreation(recreating, own, prefill, Some(reason), notice)
    }

    /// Ends a Recreate whose worktree the device made, now that `project_id`
    /// has been read again, whether or not the read reached the device.
    fn device_project_reread(&mut self, project_id: ProjectId) {
        if self
            .device_ui
            .recreating
            .as_ref()
            .is_some_and(|recreating| recreating.reloading && recreating.project_id == project_id)
        {
            self.device_ui.recreating = None;
        }
    }

    /// The device's new-branch worktree dialog for a removed worktree, in a
    /// folder of its name, starting from its own branch `own` when that is
    /// still there, else the main checkout's. A gone branch's name,
    /// `prefill` or else the one the window knew, is the new branch's to
    /// begin with. `notice` says why, in the dialog; `reason` says it when
    /// there is no branch to start from and so no dialog.
    fn offer_new_branch_recreation(
        &mut self,
        recreating: Recreating,
        own: Option<String>,
        prefill: Option<String>,
        reason: Option<String>,
        notice: String,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(recreating.project_id) else {
            return Task::none();
        };
        let main = worktree_ui::project_main_checkout(project);
        let main_branch = project
            .worktrees
            .iter()
            .find(|worktree| worktree.path == main)
            .and_then(|worktree| worktree.branch.clone());
        let (base, fallback) = match (own, main_branch) {
            (Some(own), main) => {
                let fallback = main.filter(|main| *main != own);
                (own, fallback)
            }
            (None, Some(main)) => (main, None),
            (None, None) => {
                // Only reached without the worktree's own branch, which an
                // outdated device's notice never lacks.
                let lacking = "The project's main checkout isn't on a branch, so a new worktree \
                               has none to start from.";
                self.status = Some(TransientNotice::warning(match reason {
                    Some(reason) => format!("{reason} {lacking}"),
                    None => lacking.to_owned(),
                }));
                return Task::none();
            }
        };
        let branch = if fallback.is_none() {
            prefill
                .or(recreating.branch)
                .filter(|gone| *gone != base)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let recreation = Recreation {
            path: recreating.path,
            fallback,
        };
        let source = WorktreeSource {
            project_id: project.id,
            repository: project.repository.clone(),
            main,
            base,
            branch,
            folder: recreation.name().into_owned(),
            recreates: Some(recreation),
        };
        let focus = self.open_device_branch_worktree(source);
        self.device_ui.notice = Some(notice);
        focus
    }

    /// Shows device folder `path` in the device's files, which stand in for
    /// this computer's file manager in a device window.
    pub(super) fn browse_device_folder(&mut self, path: PathBuf) -> Task<Message> {
        self.update_device(Action::OpenIn {
            path: Some(path),
            panel: Panel::Files,
        })
    }

    /// Carries out a device window's [`SidebarRoute`] for a sidebar action.
    pub(super) fn route_device_sidebar_action(&mut self, route: SidebarRoute) -> Task<Message> {
        match route {
            SidebarRoute::BrowseOnDevice {
                project_id,
                worktree_id,
            } => {
                let Some(project) = self.sidebar_model.project(project_id) else {
                    return Task::none();
                };
                let path = match worktree_id {
                    Some(id) => match project.worktrees.iter().find(|worktree| worktree.id == id) {
                        Some(worktree) => worktree.path.clone(),
                        None => {
                            self.status = Some(TransientNotice::warning(CHECKOUT_NOT_LOADED));
                            return Task::none();
                        }
                    },
                    None => worktree_ui::project_main_checkout(project),
                };
                self.browse_device_folder(path)
            }
            SidebarRoute::DeviceWorktrees { project_id, from } => {
                let Some(project) = self.sidebar_model.project(project_id) else {
                    return Task::none();
                };
                if project.kind == ProjectKind::Folder {
                    self.status = Some(TransientNotice::warning(
                        "This project is a folder, not a Git repository, so it has no worktrees.",
                    ));
                    return Task::none();
                }
                let main = worktree_ui::project_main_checkout(project);
                let Some(from) = from else {
                    return self.update_device(Action::OpenIn {
                        path: Some(main),
                        panel: Panel::Worktrees,
                    });
                };
                let Some(checkout) = project.worktrees.iter().find(|row| row.id == from) else {
                    self.status = Some(TransientNotice::warning(CHECKOUT_NOT_LOADED));
                    return Task::none();
                };
                let Some(branch) = checkout.branch.clone() else {
                    self.status = Some(TransientNotice::warning(
                        "This checkout is detached and has no starting branch.",
                    ));
                    return Task::none();
                };
                let source_path = checkout.path.clone();
                let repository = project.repository.clone();
                if self.refuse_in_deleting_worktree(&source_path) {
                    return Task::none();
                }
                self.open_device_branch_worktree(WorktreeSource {
                    project_id,
                    repository,
                    main,
                    base: branch,
                    branch: String::new(),
                    folder: String::new(),
                    recreates: None,
                })
            }
            SidebarRoute::PullRequest {
                project_id,
                worktree_id,
            } => {
                let Some(row) = self.sidebar_model.project(project_id).and_then(|project| {
                    project
                        .worktrees
                        .iter()
                        .find(|worktree| Some(worktree.id) == worktree_id)
                }) else {
                    self.status = Some(TransientNotice::warning(CHECKOUT_NOT_LOADED));
                    return Task::none();
                };
                match row.pull_request() {
                    Some(pr) => self.open_clicked_link(pr.url.clone()),
                    None => {
                        let worktree = Some(row.path.clone());
                        self.dispatch(Message::Sidebar(SidebarAction::CreatePullRequest {
                            project_id,
                            worktree,
                        }))
                    }
                }
            }
            SidebarRoute::GitHub { project_id } => self.open_device_github(project_id),
            SidebarRoute::Unavailable(reason) => {
                self.status = Some(TransientNotice::warning(reason));
                Task::none()
            }
        }
    }

    fn device_switch_blocker(&self) -> Option<&'static str> {
        self.window_close_transient_blocker().or_else(|| {
            self.cards
                .values()
                .any(|runtime| {
                    matches!(runtime, CardRuntime::Repository(editor) if editor.blocks_navigation())
                })
                .then_some("Finish saving or resolve your editor changes.")
        })
    }

    fn switch_activation_token(window: Option<window::Id>) -> iced::Task<Option<String>> {
        #[cfg(target_os = "linux")]
        if cosmic::app::cosmic::windowing_system()
            == Some(cosmic::app::cosmic::WindowingSystem::Wayland)
            && window.is_some()
        {
            use iced::runtime::{Action as RuntimeAction, platform_specific};
            use platform_specific::wayland::{Action as WaylandAction, activation};

            return iced::runtime::task::oneshot(move |channel| {
                RuntimeAction::PlatformSpecific(platform_specific::Action::Wayland(
                    WaylandAction::Activation(activation::Action::RequestToken {
                        app_id: Some(crate::instance::APPLICATION_ID.to_owned()),
                        window,
                        channel,
                    }),
                ))
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = window;
        iced::Task::done(None)
    }

    fn return_to_switch_source(&self, token: Option<String>) -> Task<Message> {
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        Task::batch([
            self.activate_main_window(token),
            iced::window::request_user_attention(
                window,
                Some(window::UserAttention::Informational),
            ),
        ])
    }

    fn finish_device_switch(&mut self) -> Task<Message> {
        let Some(opened) = &self.device_ui.ready_switch else {
            return Task::none();
        };
        if let Some(reason) = self.device_switch_blocker() {
            self.status = Some(
                TransientNotice::warning("This window can't switch devices yet")
                    .with_details(reason),
            );
            self.report_status_notice();
            return self.open_chrome_popup(chrome_ui::Popup::Notices);
        }
        let slot = opened.slot.clone();
        let window = self.core.main_window_id();
        self.device_ui.busy = true;
        Self::switch_activation_token(window).then(move |source_token| {
            let slot = slot.clone();
            // The destination consumes its own token. Keep the source token
            // for a veto caused by work that changes during the local check.
            Self::switch_activation_token(window).then(move |token| {
                let slot = slot.clone();
                let source_token = source_token.clone();
                cosmic::task::future(async move {
                    // This local acknowledgement comes from the existing window.
                    let destination = slot.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        crate::instance::activate_window_with_token(&destination, token.as_deref())
                            .map_err(|error| error.to_string())
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::Device(Action::SwitchDestinationChecked {
                        slot,
                        result,
                        source_token,
                    })
                })
            })
        })
    }

    pub(super) fn update_device(&mut self, action: Action) -> Task<Message> {
        if let Action::FilesScrolled { offset, height } = action {
            self.device_ui.file_list.scroll.reported(offset, height);
            return Task::none();
        }
        if matches!(action, Action::OpenProject) && self.refuse_workspace_write() {
            return Task::none();
        }
        if let Action::Menu(open) = action {
            if !(open && self.settings.show_status_bar && !self.modal_is_open()) {
                self.chrome_ui.close_popup(chrome_ui::Popup::Device);
                return Task::none();
            }
            self.dismiss_chat_picker();
            match crate::device::list() {
                Ok(devices) => {
                    self.device_ui.set_devices(devices);
                    // Another process may have saved or removed one since.
                    self.device_mirrors.relist();
                }
                Err(error) => self.status = Some(TransientNotice::warning(error.to_string())),
            }
            return self.open_chrome_popup(chrome_ui::Popup::Device);
        }
        self.chrome_ui.close_popup(chrome_ui::Popup::Device);
        if self.device_ui.busy
            && matches!(
                action,
                Action::Device(_) | Action::OpenDeviceWindow(_) | Action::FinishSwitch
            )
        {
            let reason = "Wait for the current device operation to finish, then try again.";
            if self.device_ui.open {
                self.device_ui.notice = Some(reason.into());
            }
            self.status = Some(TransientNotice::warning(reason));
            return Task::none();
        }
        if self.device_ui.busy
            && !matches!(
                &action,
                Action::Loaded { .. }
                    | Action::EditorLoaded { .. }
                    | Action::SaveFailed { .. }
                    | Action::SaveVerified { .. }
                    | Action::Recreated { .. }
                    | Action::ImageLoaded { .. }
                    | Action::Path(_)
                    | Action::Pathspec(_)
                    | Action::CommitMessage(_)
                    | Action::WorktreeName(_)
                    | Action::WorktreeBranch(_)
                    | Action::DeviceOpened { .. }
                    | Action::SwitchDestinationChecked { .. }
                    | Action::ConfigSaved(_)
            )
            && !matches!(
                (&action, &self.device_ui.pending),
                (
                    Action::Edit(_) | Action::Preview(_),
                    Some(Operation::Write { .. })
                )
            )
            && !(matches!(&action, Action::Close) && self.device_ui.can_close())
            && !(matches!(&action, Action::Browse) && self.device_ui.can_browse())
        {
            return Task::none();
        }
        if matches!(
            &action,
            Action::Close
                | Action::Open
                | Action::OpenAt(_)
                | Action::OpenIn { .. }
                | Action::OpenFile { .. }
                | Action::Configure
                | Action::Browse
                | Action::Visit(_)
                | Action::Read(_)
                | Action::OpenProject
                | Action::ChooseProject
        ) && self.device_ui.dirty()
        {
            self.device_ui.notice = Some(
                "Unsaved changes: return to the file and save, or discard changes before continuing.".into(),
            );
            return Task::none();
        }
        // Closing the dialog, or showing anything else in it, closes a
        // comparison.
        if matches!(
            &action,
            Action::Close
                | Action::Open
                | Action::OpenAt(_)
                | Action::OpenIn { .. }
                | Action::OpenFile { .. }
                | Action::Configure
                | Action::ChooseProject
        ) {
            self.device_ui.comparison = None;
        }
        let operation = match action {
            Action::Menu(_) => unreachable!("device menu handled above"),
            Action::FilesScrolled { .. } => unreachable!("file viewport handled above"),
            Action::FinishSwitch => return self.finish_device_switch(),
            Action::KeepBothWindows => {
                self.device_ui.ready_switch = None;
                return Task::none();
            }
            Action::SwitchDestinationChecked {
                slot,
                result,
                source_token,
            } => {
                let Some(opened) = self
                    .device_ui
                    .ready_switch
                    .take_if(|opened| opened.slot == slot)
                else {
                    return Task::none();
                };
                self.device_ui.busy = false;
                match result {
                    Ok(true) => {
                        if let Some(reason) = self.device_switch_blocker() {
                            self.device_ui.ready_switch = Some(opened);
                            self.status = Some(
                                TransientNotice::warning("This window is still open")
                                    .with_details(reason),
                            );
                            return self.return_to_switch_source(source_token);
                        }
                        return self.commit_application_exit(opened.placement());
                    }
                    Ok(false) => {
                        self.status = Some(TransientNotice::warning(format!(
                            "The window on {} closed. Choose the device to start a new switch.",
                            device_label(&opened.device),
                        )));
                    }
                    Err(error) => {
                        self.device_ui.ready_switch = Some(opened);
                        self.status = Some(
                            TransientNotice::warning("Could not reach the open device window")
                                .with_details(error),
                        );
                    }
                }
                self.report_status_notice();
                return self.open_chrome_popup(chrome_ui::Popup::Notices);
            }
            Action::Configure => {
                self.device_ui.open = true;
                self.device_ui.configure = true;
                self.device_ui.notice = None;
                self.device_ui.config_name.clear();
                self.device_ui.config_host.clear();
                self.device_ui.config_executable = DEFAULT_EXECUTABLE.into();
                return Task::none();
            }
            Action::ConfigName(value) => {
                self.device_ui.config_name = value;
                return Task::none();
            }
            Action::ConfigHost(value) => {
                self.device_ui.config_host = value;
                return Task::none();
            }
            Action::ConfigExecutable(value) => {
                self.device_ui.config_executable = value;
                return Task::none();
            }
            Action::ConfigSave => {
                if let Some(current) = crate::device::selected()
                    && current.name == self.device_ui.config_name
                    && (current.host != self.device_ui.config_host
                        || current.executable != self.device_ui.config_executable)
                {
                    self.device_ui.notice = Some("This device is already open. Use a different device name for another connection.".into());
                    return Task::none();
                }
                let device = crate::device::Device {
                    name: self.device_ui.config_name.clone(),
                    host: self.device_ui.config_host.clone(),
                    executable: self.device_ui.config_executable.clone(),
                };
                self.device_ui.busy = true;
                return cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::device::save(device).map_err(|error| error.to_string())
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::Device(Action::ConfigSaved(result))
                });
            }
            Action::ConfigSaved(result) => {
                self.device_ui.busy = self.device_ui.pending.is_some();
                match result {
                    Ok(()) => {
                        self.device_mirrors.relist();
                        match crate::device::list() {
                            Ok(devices) => self.device_ui.set_devices(devices),
                            Err(error) => {
                                self.device_ui.notice = Some(format!(
                                    "Saved, but the device list could not be read: {error}"
                                ));
                                return Task::none();
                            }
                        }
                        self.device_ui.open = false;
                        if let Some(index) = self
                            .device_ui
                            .devices
                            .iter()
                            .position(|name| name == &self.device_ui.config_name)
                        {
                            return self.update_device(Action::Device(index));
                        }
                    }
                    Err(error) => self.device_ui.notice = Some(error),
                }
                return Task::none();
            }
            Action::DeviceOpened {
                device,
                result,
                replace,
                source_token,
            } => {
                self.device_ui.busy = self.device_ui.pending.is_some();
                self.device_ui.switching = None;
                if result.is_ok() {
                    self.device_window_opened(&device);
                }
                match result {
                    Ok(Some(opened)) => {
                        if let Some(reason) = self.device_switch_blocker() {
                            self.device_ui.ready_switch = Some(opened);
                            self.status = Some(
                                TransientNotice::warning(format!(
                                    "Opened {} in a separate window",
                                    device_label(&device)
                                ))
                                .with_details(reason),
                            );
                            return self.return_to_switch_source(source_token);
                        }
                        return self.commit_application_exit(opened.placement());
                    }
                    Ok(None) => {}
                    Err(OpenFailure::Needs { need, blocked }) => {
                        return self.update_device_update(device_update_ui::Action::Offer {
                            device,
                            need,
                            blocked,
                            replace,
                        });
                    }
                    Err(OpenFailure::Other(error)) => {
                        self.status = Some(TransientNotice::warning(error))
                    }
                }
                return Task::none();
            }
            Action::Device(index) | Action::OpenDeviceWindow(index) => {
                let replace = matches!(action, Action::Device(_));
                let Some(name) = self.device_ui.devices.get(index).cloned() else {
                    return Task::none();
                };
                if replace
                    && name
                        == crate::device::selected()
                            .map(|device| device.name.as_str())
                            .unwrap_or("local")
                {
                    return Task::none();
                }
                if replace && let Some(opened) = &self.device_ui.ready_switch {
                    if opened.device == name {
                        return self.finish_device_switch();
                    }
                    self.status = Some(TransientNotice::warning(
                        "Finish switching or keep both windows before choosing another device.",
                    ));
                    return Task::none();
                }
                if replace && let Some(reason) = self.device_switch_blocker() {
                    self.status = Some(
                        TransientNotice::warning("This window can't switch devices yet")
                            .with_details(reason),
                    );
                    return Task::none();
                }
                let source = (name
                    == crate::device::selected()
                        .map(|device| device.name.as_str())
                        .unwrap_or("local"))
                .then(|| crate::instance::window_slot().to_owned());
                self.persist();
                self.device_ui.busy = true;
                if replace {
                    self.device_ui.switching = Some(name.clone());
                }
                let token = if replace {
                    Self::switch_activation_token(self.core.main_window_id())
                } else {
                    iced::Task::done(None)
                };
                return token.then(move |source_token| {
                    let device = name.clone();
                    let name = name.clone();
                    let source = source.clone();
                    cosmic::task::future(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let target = if replace {
                                Target::Switch(window_origin())
                            } else {
                                Target::NewWindow { source }
                            };
                            open_device_window(&name, target)
                        })
                        .await
                        .unwrap_or_else(|error| Err(OpenFailure::Other(error.to_string())));
                        Message::Device(Action::DeviceOpened {
                            device,
                            result,
                            replace,
                            source_token,
                        })
                    })
                });
            }
            Action::OpenFile { path, fragment } => {
                let Some((directory, file)) = path.parent().zip(path.file_name()) else {
                    self.status = Some(TransientNotice::warning(
                        "The link does not name a device file",
                    ));
                    return Task::none();
                };
                if crate::chat::is_image_path(&path) {
                    if self.refuse_in_deleting_worktree(&path) {
                        return Task::none();
                    }
                    return self.open_device_image(path, None);
                }
                self.device_ui.panel = Panel::Files;
                self.device_ui.choosing = false;
                self.device_ui.linked_file = Some(file.into());
                self.device_ui.linked_fragment = fragment;
                self.device_ui.path = directory.display().to_string();
                self.device_ui.open = true;
                self.device_ui.configure = false;
                Some(Operation::List {
                    path: directory.to_owned(),
                })
            }
            Action::OpenIn { path, panel } => {
                if let Some(path) = path {
                    self.device_ui.path = path.display().to_string();
                }
                self.device_ui.panel = panel;
                return self.update_device(Action::Open);
            }
            Action::OpenAt(path) => {
                self.device_ui.path = path.display().to_string();
                return self.update_device(Action::Open);
            }
            Action::ChooseProject => {
                self.device_ui.panel = Panel::Files;
                self.device_ui.unconfirmed_save = None;
                self.device_ui.file = None;
                self.device_ui.refused = None;
                self.device_ui.entries.clear();
                self.device_ui.file_list = FileList::default();
                // Start at home with no previously loaded folder.
                self.device_ui.directory.clear();
                self.device_ui.path.clear();
                self.device_ui.entering = None;
                let task = self.update_device(Action::Open);
                // Set after Open, which starts every other use as browsing.
                self.device_ui.choosing = self.device_ui.open;
                if !self.device_ui.choosing {
                    return task;
                }
                return Task::batch([
                    task,
                    iced::widget::operation::focus(widget::Id::new(CHOOSER_FOLDER_ID)),
                ]);
            }
            Action::Open => {
                self.device_ui.worktree_source = None;
                if !self.device_ui.open {
                    self.device_ui.file_list.reset_view();
                }
                self.device_ui.open = true;
                self.device_ui.choosing = false;
                self.device_ui.configure = false;
                self.device_ui.notice = None;
                if self.device_ui.path.is_empty() {
                    self.device_ui.path = crate::device::home()
                        .unwrap_or(&STARTING_DIRECTORY)
                        .display()
                        .to_string();
                }
                Some(Operation::List {
                    path: self.device_ui.path.clone().into(),
                })
            }
            Action::Panel(panel) => {
                if panel == Panel::Changes
                    && self.device_ui.pathspec_auto
                    && let Some(file) = &self.device_ui.file
                {
                    self.device_ui.pathspec = file.display().to_string();
                }
                let previous = std::mem::replace(&mut self.device_ui.panel, panel);
                match panel {
                    Panel::Files if previous != panel => {
                        return scroll_file_list(self.device_ui.file_list.scroll.current());
                    }
                    Panel::Files => return Task::none(),
                    Panel::Changes => {
                        return self.update_device(Action::Git(GitOperation::Status));
                    }
                    Panel::Worktrees => {
                        return self.update_device(Action::Git(GitOperation::Worktrees));
                    }
                }
            }
            Action::BackToFile => {
                self.device_ui.panel = Panel::Files;
                return scroll_file_list(self.device_ui.file_list.scroll.current());
            }
            Action::DiscardChanges => {
                self.device_ui.unconfirmed_save = None;
                self.device_ui.discard_content_changes();
                self.device_ui.refresh_preview(self.settings.syntax_theme());
                self.device_ui.notice = Some("Unsaved changes discarded".into());
                return Task::none();
            }
            Action::OpenInSystemApp => {
                // Only the open dialog's own button asks, never through
                // a dialog above it.
                if !self.device_ui.open || self.modal_over_form_dialogs() {
                    return Task::none();
                }
                let Some(file) = &self.device_ui.file else {
                    return Task::none();
                };
                // Save writes `file` beneath `directory`, the folder the
                // device listed it in; the file is one of that listing's
                // entries and not a link, since a linked file stays unread.
                // The device's copy joins its root and path as Read and Save
                // do, so the absolute path names the file Save writes.
                let path = self.device_ui.directory.join(file);
                // What the dialog says once it has opened depends on
                // whether its saves can go back to the device.
                let dialog = super::file_ui::DialogOpen {
                    saved: Some(blake3::hash(self.device_ui.original.as_bytes())),
                    unsaved: self.device_ui.dirty(),
                };
                return self.copy_device_file_to_system(path, Some(dialog));
            }
            Action::OpenListedInSystemApp(name) => {
                if !self.device_ui.open || self.modal_over_form_dialogs() {
                    return Task::none();
                }
                // The open file opens as saved, saying so when it has
                // unsaved edits.
                if self.device_ui.file.as_ref() == Some(&name) {
                    return self.update_device(Action::OpenInSystemApp);
                }
                // A file the listing shows, or the one shown as refused. A
                // linked file stays unopened, as it stays unread: the device
                // reads files only beneath the folder shown.
                let listed = self.device_ui.entries.iter().any(|entry| {
                    !entry.directory && !entry.symlink && Path::new(&entry.name) == name
                });
                let refused = self
                    .device_ui
                    .refused
                    .as_ref()
                    .is_some_and(|refused| refused.name == name);
                if !listed && !refused {
                    return Task::none();
                }
                let path = self.device_ui.directory.join(&name);
                if self.refuse_in_deleting_worktree(&path) {
                    return Task::none();
                }
                // What the dialog says once it has opened depends on
                // whether its saves can go back to the device.
                let dialog = super::file_ui::DialogOpen {
                    saved: None,
                    unsaved: false,
                };
                return self.copy_device_file_to_system(path, Some(dialog));
            }
            Action::Close => {
                let was_open = self.device_ui.open;
                self.device_ui.choosing = false;
                let abandon = self.device_ui.busy && self.device_ui.can_close();
                if let Some(image) = self.device_ui.image.take() {
                    image.task.abort();
                }
                if abandon {
                    if let Some(pick) = self.device_ui.pending_project_pick.take() {
                        pick.request.withdraw();
                    }
                    // A late answer to an abandoned read changes nothing.
                    self.device_ui.generation = self.device_ui.generation.wrapping_add(1);
                    self.device_ui.pending = None;
                    self.device_ui.directory_read = None;
                    self.device_ui.busy = false;
                    self.device_ui.held_project_discovery = None;
                    self.device_ui.project_discovery = None;
                    // Nor does the file a link was opening.
                    self.device_ui.linked_file = None;
                    self.device_ui.linked_fragment = None;
                }
                if !self.device_ui.busy {
                    self.device_ui.worktree_source = None;
                    self.device_ui.open = false;
                    self.device_ui.file_list.reset_view();
                    if was_open && self.daemon_health_ui.confirmation {
                        return self.focus_daemon_health_after_cover();
                    }
                }
                return Task::none();
            }
            Action::Path(path) => {
                self.device_ui.path = path;
                if let Some(read) = &mut self.device_ui.directory_read {
                    read.path_edited = true;
                }
                return Task::none();
            }
            Action::WorktreeName(value) => {
                if let Some(source) = &mut self.device_ui.worktree_source {
                    source.folder = value;
                } else {
                    self.device_ui.worktree_name = value;
                }
                return Task::none();
            }
            Action::WorktreeBranch(value) => {
                if let Some(source) = &mut self.device_ui.worktree_source {
                    source.branch = value;
                } else {
                    self.device_ui.worktree_branch = value;
                }
                return Task::none();
            }
            Action::Pathspec(value) => {
                self.device_ui.pathspec_auto = false;
                self.device_ui.pathspec = value;
                if let Some(read) = &mut self.device_ui.directory_read {
                    read.pathspec_edited = true;
                }
                return Task::none();
            }
            Action::CommitMessage(value) => {
                self.device_ui.commit_message = value;
                self.device_ui.commit_message_edited = true;
                return Task::none();
            }
            Action::Edit(action) => {
                let is_edit = action.is_edit();
                if !is_edit || self.device_ui.file_revision.is_some() {
                    self.device_ui.content.perform(action);
                    if is_edit {
                        self.device_ui.sync_content_dirty();
                    }
                }
                return Task::none();
            }
            Action::Preview(preview) => {
                if !preview {
                    self.device_ui.preview = None;
                    return iced::widget::operation::focus(file_editor_id())
                        .map(cosmic::Action::App);
                }
                if self.device_ui.markdown() {
                    self.device_ui.preview = Some(Preview::of(
                        &self.device_ui.content.text(),
                        self.settings.syntax_theme(),
                    ));
                }
                return Task::none();
            }
            Action::Link(uri) => {
                let Some(file) = &self.device_ui.file else {
                    return Task::none();
                };
                let document = self.device_ui.directory.join(file);
                return self.open_document_link_from(None, Some(&document), &uri);
            }
            Action::Browse => {
                if !self.device_ui.can_browse() {
                    return Task::none();
                }
                let path = PathBuf::from(&self.device_ui.path);
                if let Some(read) = &mut self.device_ui.directory_read {
                    // Remember the submitted folder and leave the field editable while it waits.
                    let already_loading = matches!(&self.device_ui.pending,
                        Some(Operation::List { path: loading }) if loading == &path);
                    read.path_edited = false;
                    read.queued_browse = (!already_loading).then_some(path);
                    return Task::none();
                }
                Some(Operation::List { path })
            }
            Action::Visit(path) => Some(Operation::List { path }),
            Action::Read(path) => {
                if crate::chat::is_image_path(&path) {
                    let entry = path.clone();
                    let path = self.device_ui.directory.join(path);
                    if self.refuse_in_deleting_worktree(&path) {
                        return Task::none();
                    }
                    return self.open_device_image(path, Some(entry));
                }
                Some(Operation::Read {
                    root: self.device_ui.directory.clone(),
                    path,
                })
            }
            Action::Save => {
                if self.device_ui.file_revision.is_none() {
                    return Task::none();
                }
                self.device_ui.file.as_ref().map(|path| Operation::Write {
                    root: self.device_ui.directory.clone(),
                    path: path.clone(),
                    expected: self.device_ui.original.clone(),
                    content: self.device_ui.content.text(),
                })
            }
            Action::CreateWorktreeFromBranch => {
                let Some(source) = &self.device_ui.worktree_source else {
                    return Task::none();
                };
                if self.sidebar_model.project(source.project_id).is_none()
                    || self.project_ui.closed.contains(&source.repository)
                    || self.project_ui.removing.contains_key(&source.repository)
                {
                    self.device_ui.notice =
                        Some("The project is closing or has been removed.".into());
                    return Task::none();
                }
                let branch = source.branch.trim();
                if branch.is_empty() || self.device_ui.busy {
                    return Task::none();
                }
                let name = source.folder_name();
                if let Err(error) = crate::device_service::worktree_name(&name) {
                    self.device_ui.notice = Some(error);
                    return Task::none();
                }
                Some(Operation::Git {
                    root: source.main.clone(),
                    operation: GitOperation::CreateWorktreeFromBranch {
                        repository: source.repository.clone(),
                        name,
                        branch: branch.to_owned(),
                        base: source.base.clone(),
                    },
                })
            }
            Action::Git(GitOperation::RemoveWorktree { ref name })
                if self.device_checkout_named(name).is_some() =>
            {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let (project_id, worktree_id) =
                    self.device_checkout_named(name).expect("checked above");
                // A checkout this window shows is deleted as its row's Delete
                // does it, so its panes and sessions close with it.
                if self.device_ui.dirty() {
                    self.device_ui.notice =
                        Some("Save or discard the open file before deleting a worktree.".into());
                    return Task::none();
                }
                drop(self.update_device(Action::Close));
                return self.handle_project_action(project_ui::Action::Command {
                    project_id,
                    worktree_id: Some(worktree_id),
                    command: sidebar::ProjectCommand::Delete,
                });
            }
            Action::Git(operation) => Some(Operation::Git {
                root: self.device_ui.directory.clone(),
                operation,
            }),
            Action::OpenProject => Some(Operation::Discover {
                // The chooser names the trimmed folder on its button.
                path: if self.device_ui.choosing {
                    self.device_ui.path.trim().into()
                } else {
                    self.device_ui.path.clone().into()
                },
            }),
            Action::Recreated { path, result } => {
                // Its own answer, whatever the dialog has shown since.
                if matches!(
                    &self.device_ui.pending,
                    Some(Operation::Git {
                        operation: GitOperation::RecreateWorktree { path: pending, .. },
                        ..
                    }) if *pending == path
                ) {
                    self.device_ui.busy = false;
                    self.device_ui.pending = None;
                }
                return match self
                    .device_ui
                    .recreating
                    .take_if(|recreating| recreating.path == path && !recreating.reloading)
                {
                    Some(recreating) => self.device_worktree_recreated(recreating, result),
                    None => Task::none(),
                };
            }
            Action::SaveFailed {
                generation,
                failure,
            } => {
                if generation != self.device_ui.generation {
                    return Task::none();
                }
                let Some(Operation::Write {
                    root,
                    path,
                    content,
                    ..
                }) = self
                    .device_ui
                    .pending
                    .take_if(|operation| matches!(operation, Operation::Write { .. }))
                else {
                    return Task::none();
                };
                self.device_ui.busy = false;
                if failure.outcome_unknown {
                    let save = self.device_ui.unconfirmed_save.get_or_insert_with(|| {
                        UnconfirmedFileSave {
                            root,
                            path,
                            submissions: HashSet::new(),
                        }
                    });
                    save.submissions.insert(blake3::hash(content.as_bytes()));
                }
                self.device_ui.notice = Some(failure.message);
                return Task::none();
            }
            Action::SaveVerified { generation, result } => {
                return self.finish_device_save_verification(generation, result);
            }
            loaded @ (Action::Loaded { .. } | Action::EditorLoaded { .. }) => {
                let (generation, result, file_revision) = match loaded {
                    Action::Loaded { generation, result } => (generation, result, None),
                    Action::EditorLoaded { generation, result } => match result {
                        Ok(editor::Reply::Read(loaded)) => {
                            (generation, Ok(Reply::Text(loaded.text)), loaded.revision)
                        }
                        Ok(editor::Reply::Saved(saved)) => {
                            let reply = saved
                                .durability_error
                                .map_or(Reply::Saved, |error| Reply::SavedUnconfirmed { error });
                            (generation, Ok(reply), saved.revision)
                        }
                        Err(error) => (generation, Err(error), None),
                    },
                    _ => unreachable!(),
                };
                if generation != self.device_ui.generation
                    || self.device_ui.image.is_some()
                    || self.device_ui.pending_project_pick.is_some()
                {
                    return Task::none();
                }
                let stale_discovery = self
                    .device_ui
                    .project_discovery
                    .as_ref()
                    .and_then(|discovery| discovery.registry)
                    .is_some_and(|registry| registry != self.workspace_model.identity);
                let result = match result {
                    Ok(Reply::Project { .. }) if stale_discovery => {
                        Err("The workspace changed. Open the project again.".into())
                    }
                    Ok(reply @ Reply::Project { .. }) if self.workspace_write_held() => {
                        self.device_ui.held_project_discovery = Some(HeldProjectDiscovery {
                            registry: self.workspace_model.identity,
                            generation,
                            reply,
                        });
                        self.device_ui.notice =
                            self.workspace_write_hold_reason().map(str::to_owned);
                        return Task::none();
                    }
                    result => result,
                };
                self.device_ui.busy = false;
                let pending = self.device_ui.pending.take();
                let closes = self
                    .device_ui
                    .project_discovery
                    .take()
                    .map(|discovery| discovery.closes)
                    .unwrap_or_default();
                let mut read = self.device_ui.directory_read.take().unwrap_or_default();
                let queued_browse = read.queued_browse.take();
                if !matches!(result, Ok(Reply::Project { .. }))
                    && let Some(path) = queued_browse
                {
                    // A file link belongs to the directory read this browse supersedes.
                    self.device_ui.linked_file = None;
                    self.device_ui.linked_fragment = None;
                    let task = self.start_device_operation(Operation::List { path }, read);
                    if let (Some(Operation::Discover { .. }), Err(error)) = (pending, result) {
                        self.device_ui.notice = Some(error);
                    }
                    return task;
                }
                // A file Read can't show as text takes the open file's place,
                // offering this computer's app, which can.
                if let (Some(Operation::Read { root, path }), Err(error)) = (&pending, &result)
                    && let Some(refusal) = crate::device_service::ReadRefusal::recognize(error)
                {
                    self.device_ui.linked_file = None;
                    self.device_ui.linked_fragment = None;
                    self.device_ui.directory = root.clone();
                    if self.device_ui.pathspec_auto {
                        self.device_ui.pathspec = path.display().to_string();
                    }
                    // Read replaces only a clean editor, so nothing unsaved
                    // is lost.
                    self.device_ui.unconfirmed_save = None;
                    self.device_ui.file = None;
                    self.device_ui.file_revision = None;
                    self.device_ui.preview = None;
                    self.device_ui.clear_file_content();
                    self.device_ui.refused = Some(RefusedFile {
                        name: path.clone(),
                        refusal,
                    });
                    self.device_ui.panel = Panel::Files;
                    return Task::none();
                }
                match result {
                    Err(error) => {
                        self.device_ui.linked_file = None;
                        self.device_ui.linked_fragment = None;
                        let creating = matches!(
                            pending,
                            Some(Operation::Git {
                                operation: GitOperation::CreateWorktreeFromBranch { .. },
                                ..
                            })
                        );
                        let fell_back = self
                            .device_ui
                            .worktree_source
                            .as_mut()
                            .filter(|_| creating)
                            .and_then(|source| source.fall_back(&error));
                        self.device_ui.notice = Some(fell_back.unwrap_or(error));
                        if self.device_ui.open
                            && self.device_ui.worktree_source.is_some()
                            && creating
                        {
                            return iced::widget::operation::focus(widget::Id::new(
                                WORKTREE_BRANCH_ID,
                            ));
                        }
                    }
                    Ok(Reply::Directory { path, entries }) => {
                        if !read.path_edited {
                            self.device_ui.path = path.display().to_string();
                        }
                        if self.device_ui.directory != path && !read.pathspec_edited {
                            self.device_ui.pathspec.clear();
                            self.device_ui.pathspec_auto = true;
                        }
                        self.device_ui.replace_file_entries(path, entries);
                        self.device_ui.unconfirmed_save = None;
                        self.device_ui.file = None;
                        self.device_ui.refused = None;
                        self.device_ui.preview = None;
                        self.device_ui.output.clear();
                        self.device_ui.worktree_output.clear();
                        if let Some(file) = self.device_ui.linked_file.clone() {
                            // A linked file may resolve into a different worktree.
                            // Recheck removal against the owning device's path.
                            if self
                                .refuse_in_deleting_worktree(&self.device_ui.directory.join(&file))
                            {
                                self.device_ui.linked_file = None;
                                self.device_ui.linked_fragment = None;
                                return scroll_file_list(self.device_ui.file_list.scroll.current());
                            }
                            return Task::batch([
                                scroll_file_list(self.device_ui.file_list.scroll.current()),
                                self.update_device(Action::Read(file)),
                            ]);
                        }
                        if self.device_ui.panel != Panel::Files {
                            return self.update_device(Action::Panel(self.device_ui.panel));
                        }
                        return scroll_file_list(self.device_ui.file_list.scroll.current());
                    }
                    Ok(Reply::Text(text)) if matches!(&pending, Some(Operation::Read { .. })) => {
                        if let Some(Operation::Read { root, path }) = pending {
                            self.device_ui.directory = root;
                            if self.device_ui.pathspec_auto {
                                self.device_ui.pathspec = path.display().to_string();
                            }
                            self.device_ui.file = Some(path);
                        }
                        self.device_ui.refused = None;
                        self.device_ui.unconfirmed_save = None;
                        self.device_ui.file_revision = file_revision;
                        let linked = self.device_ui.linked_file.take().is_some();
                        let fragment = self.device_ui.linked_fragment.take();
                        // Markdown opens rendered, as in a repository pane,
                        // unless a link asked for a place in it, which only
                        // the text can show.
                        self.device_ui.preview = (self.device_ui.markdown() && fragment.is_none())
                            .then(|| Preview::of(&text, self.settings.syntax_theme()));
                        self.device_ui.load_file_content(text);
                        if let Some(fragment) = fragment {
                            self.device_ui.jump_to_fragment(&fragment);
                        }
                        self.device_ui.panel = Panel::Files;
                        if linked && self.device_ui.preview.is_none() {
                            return iced::widget::operation::focus(file_editor_id())
                                .map(cosmic::Action::App);
                        }
                    }
                    Ok(Reply::WorktreeCreated { path })
                        if matches!(
                            pending,
                            Some(Operation::Git {
                                operation: GitOperation::CreateWorktreeFromBranch { .. },
                                ..
                            })
                        ) =>
                    {
                        let Some(source) = self.device_ui.worktree_source.take() else {
                            return Task::none();
                        };
                        self.device_ui.open = false;
                        self.status =
                            Some(TransientNotice::success("Worktree created on the device."));
                        if let Some(project) = self
                            .sidebar_model
                            .projects
                            .iter_mut()
                            .find(|project| project.id == source.project_id)
                        {
                            // Its listing predates the new worktree: the
                            // entry waits for the read below, not for one
                            // already on its way.
                            project.reloading = true;
                            self.device_ui.entering = Some(ProjectEntry {
                                repository: source.repository.clone(),
                                path,
                                kind: ProjectEntryKind::CreatedWorktree,
                                held_registry: self
                                    .workspace_write_held()
                                    .then_some(self.workspace_model.identity),
                            });
                            return self.repository_load_task(
                                source.repository,
                                Some(source.project_id),
                                false,
                            );
                        }
                    }
                    Ok(Reply::Text(text)) => {
                        if matches!(
                            pending,
                            Some(Operation::Git {
                                operation: GitOperation::Commit { .. },
                                ..
                            })
                        ) && !self.device_ui.commit_message_edited
                        {
                            self.device_ui.commit_message.clear();
                        }
                        if matches!(
                            pending,
                            Some(Operation::Git {
                                operation: GitOperation::Worktrees
                                    | GitOperation::CreateWorktree { .. }
                                    | GitOperation::RemoveWorktree { .. },
                                ..
                            })
                        ) {
                            self.device_ui.worktree_output = text;
                        } else {
                            self.device_ui.output = text;
                        }
                    }
                    Ok(reply @ (Reply::Saved | Reply::SavedUnconfirmed { .. })) => {
                        let Some(Operation::Write { content, .. }) = pending else {
                            self.device_ui.notice = Some("Unexpected device response".into());
                            return Task::none();
                        };
                        self.device_ui.unconfirmed_save = None;
                        self.device_ui.set_original(content);
                        self.device_ui.file_revision = file_revision;
                        self.device_ui.notice = Some(match reply {
                            Reply::SavedUnconfirmed { error } => format!(
                                "Saved on device; durability could not be confirmed: {error}"
                            ),
                            _ => "Saved on device".into(),
                        });
                    }
                    Ok(Reply::Project { path, key, kind }) => {
                        // A name learned from the device's checkout listing
                        // outlives the metadata folder's name the key yields.
                        let fallback = crate::workspace_model::repository_display_name(
                            &key,
                            (kind == ProjectKind::Folder).then_some(key.as_path()),
                        );
                        let name = self
                            .sidebar_model
                            .projects
                            .iter()
                            .find(|project| project.repository == key && project.name != fallback)
                            .map(|project| &project.name)
                            .or_else(|| {
                                self.workspace_model
                                    .project(&key)
                                    .map(|project| &project.name)
                            })
                            .cloned()
                            .unwrap_or(fallback);
                        let request = Arc::new(workspace_model_sync::DeviceProjectPick::new(
                            self.workspace_model.identity,
                            key.clone(),
                        ));
                        read.queued_browse = queued_browse;
                        if !self.publish_picked_project(
                            key.clone(),
                            name,
                            kind,
                            closes.get(&key).copied().flatten(),
                            Some(Arc::clone(&request)),
                        ) {
                            return self.device_project_pick_refused(
                                read,
                                "Could not open the project. Try opening it again.".into(),
                            );
                        }
                        self.device_ui.busy = true;
                        self.device_ui.pending = pending;
                        self.device_ui.directory_read = (!self.device_ui.choosing).then_some(read);
                        self.device_ui.pending_project_pick = Some(PendingProjectPick {
                            request,
                            path,
                            kind,
                        });
                    }
                    Ok(_) => self.device_ui.notice = Some("Unexpected device response".into()),
                }
                return Task::none();
            }
            Action::ImageLoaded { generation, result } => {
                if generation != self.device_ui.generation {
                    return Task::none();
                }
                let Some(image) = self.device_ui.image.take() else {
                    return Task::none();
                };
                self.device_ui.busy = false;
                self.device_ui.pending = None;
                match result {
                    Ok(handle) => {
                        self.device_ui.open = false;
                        self.device_ui.viewed_entry = image.entry;
                        self.chat_ui.image_dialog = Some(chat_ui::images::Gallery::file(
                            image.path,
                            image.device.as_deref(),
                            handle,
                        ));
                    }
                    Err(error) => self.device_ui.notice = Some(error),
                }
                return Task::none();
            }
        };
        let Some(operation) = operation else {
            return Task::none();
        };
        if self.device_ui.busy {
            return Task::none();
        }
        self.start_device_operation(operation, DirectoryRead::default())
    }

    pub(super) fn check_device_project_pick_registry(&mut self) -> Task<Message> {
        let Some(pick) = self.device_ui.pending_project_pick.as_ref() else {
            return Task::none();
        };
        let current = self.workspace_model.identity;
        if pick.request.registry == crate::workspace_model::NO_REGISTRY
            || pick.request.registry == current
        {
            return Task::none();
        }
        self.fail_device_project_pick("The workspace changed. Open the project again.".into())
    }

    pub(super) fn fail_device_project_pick(&mut self, error: String) -> Task<Message> {
        let Some(pick) = self.device_ui.pending_project_pick.as_ref() else {
            return Task::none();
        };
        let request = Arc::clone(&pick.request);
        self.finish_device_project_pick(&request, self.workspace_model.identity, Err(error))
    }

    pub(super) fn finish_device_project_pick(
        &mut self,
        request: &Arc<workspace_model_sync::DeviceProjectPick>,
        registry: uuid::Uuid,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(PendingProjectPick {
            request: pick,
            path,
            kind,
        }) = self
            .device_ui
            .pending_project_pick
            .take_if(|pick| Arc::ptr_eq(&pick.request, request))
        else {
            return Task::none();
        };
        pick.withdraw();
        self.device_ui.busy = false;
        self.device_ui.pending = None;
        let mut read = self.device_ui.directory_read.take().unwrap_or_default();
        let key = &pick.repository;
        let result = if registry != self.workspace_model.identity {
            Err("The workspace changed. Open the project again.".into())
        } else {
            result.and_then(|()| {
                self.workspace_model
                    .project(key)
                    .map(|_| ())
                    .ok_or_else(|| "The project closed while it was opening. Open it again.".into())
            })
        };
        if let Err(error) = result {
            return self.device_project_pick_refused(read, error);
        }
        let queued_browse = read.queued_browse.take();
        let chose = std::mem::take(&mut self.device_ui.choosing);
        if !read.path_edited && queued_browse.is_none() {
            self.device_ui.path = path.display().to_string();
        }
        self.device_ui.directory = path.clone();
        if !read.pathspec_edited {
            self.device_ui.pathspec.clear();
            self.device_ui.pathspec_auto = true;
        }
        if !chose {
            // A chosen project's checkout becomes active as it is entered.
            self.active_workspace = Some(path.clone());
        }
        self.device_ui.unconfirmed_save = None;
        self.device_ui.file = None;
        self.device_ui.file_revision = None;
        self.device_ui.refused = None;
        self.device_ui.entries.clear();
        self.device_ui.file_list = FileList::default();
        self.device_ui.output.clear();
        self.device_ui.worktree_output.clear();
        self.device_ui.panel = Panel::Files;
        let reload = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| {
                project.repository == *key
                    && kind == ProjectKind::Git
                    && !project.reloading
                    && (project.device_primary.is_none()
                        || !project.worktrees.iter().any(|row| row.path == path))
            })
            .map(|project| {
                project.reloading = true;
                project.id
            });
        self.device_ui.entering = Some(ProjectEntry {
            repository: key.clone(),
            path,
            kind: if chose {
                ProjectEntryKind::Choose
            } else {
                ProjectEntryKind::Browse
            },
            held_registry: None,
        });
        // The chooser closes first, so it doesn't hold back the entry it
        // chose.
        if chose {
            self.device_ui.open = false;
            self.device_ui.notice = None;
        }
        let loaded = if let Some(project) = reload {
            self.repository_load_task(key.clone(), Some(project), false)
        } else {
            self.enter_chosen_device_project()
        };
        if chose {
            return loaded;
        }
        let path = queued_browse.unwrap_or_else(|| self.device_ui.directory.clone());
        Task::batch([
            loaded,
            self.start_device_operation(Operation::List { path }, read),
        ])
    }

    fn device_project_pick_refused(
        &mut self,
        mut read: DirectoryRead,
        error: String,
    ) -> Task<Message> {
        let browse = read.queued_browse.take().map_or_else(Task::none, |path| {
            self.device_ui.linked_file = None;
            self.device_ui.linked_fragment = None;
            self.start_device_operation(Operation::List { path }, read)
        });
        self.device_ui.notice = Some(error);
        browse
    }

    fn start_device_operation(
        &mut self,
        operation: Operation,
        read: DirectoryRead,
    ) -> Task<Message> {
        let checking_save = matches!(
            &operation,
            Operation::Write { root, path, .. }
                if self.device_ui.unconfirmed_save.as_ref().is_some_and(|save|
                    save.root == *root && save.path == *path)
        );
        self.send_device_operation(operation, read, checking_save)
    }

    fn send_device_operation(
        &mut self,
        operation: Operation,
        read: DirectoryRead,
        checking_save: bool,
    ) -> Task<Message> {
        self.device_ui.directory_read = (matches!(operation, Operation::List { .. })
            || (!self.device_ui.choosing && matches!(operation, Operation::Discover { .. })))
        .then_some(read);
        if let Operation::Git { operation, .. } = &operation {
            if matches!(operation, GitOperation::Commit { .. }) {
                self.device_ui.commit_message_edited = false;
            }
            self.device_ui.panel = match operation {
                GitOperation::Worktrees
                | GitOperation::CreateWorktree { .. }
                | GitOperation::RemoveWorktree { .. } => Panel::Worktrees,
                GitOperation::CreateWorktreeFromBranch { .. }
                | GitOperation::RecreateWorktree { .. } => self.device_ui.panel,
                _ => Panel::Changes,
            };
        }
        if matches!(operation, Operation::Discover { .. }) {
            let registry = self.workspace_model.identity;
            self.device_ui.project_discovery = Some(ProjectDiscovery {
                registry: (registry != crate::workspace_model::NO_REGISTRY).then_some(registry),
                closes: self.project_close_observations(),
            });
        }
        self.device_ui.busy = true;
        self.device_ui.pending = Some(operation.clone());
        self.device_ui.generation = self.device_ui.generation.wrapping_add(1);
        self.device_ui.notice = None;
        let generation = self.device_ui.generation;
        let writing_file = matches!(operation, Operation::Write { .. });
        if let Operation::Git {
            operation: GitOperation::RecreateWorktree { path, .. },
            ..
        } = &operation
        {
            // An older device couldn't decode it, so it isn't asked; and a
            // refusal is told apart from the device going unanswered.
            let path = path.clone();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::device_service::request_since(
                            operation,
                            crate::terminal_ipc::RECREATE_WORKTREE_PROTOCOL,
                            crate::device_service::recreate_outdated,
                        )
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(crate::device_service::Unanswered::Unreached(
                            error.to_string(),
                        ))
                    })
                },
                move |result| {
                    cosmic::Action::App(Message::Device(Action::Recreated { path, result }))
                },
            );
        }
        let operation = match operation {
            Operation::Write { root, path, .. } if checking_save => Operation::Read { root, path },
            operation => operation,
        };
        if writing_file && !checking_save {
            let file_revision = self.device_ui.file_revision;
            let save = Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::device_service::request_versioned_editor_save(
                            operation,
                            file_revision,
                        )
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(FileSaveFailure {
                            message: error.to_string(),
                            outcome_unknown: true,
                        })
                    })
                },
                move |result| {
                    let action = match result {
                        Ok(saved) => Action::EditorLoaded {
                            generation,
                            result: Ok(editor::Reply::Saved(saved)),
                        },
                        Err(failure) => Action::SaveFailed {
                            generation,
                            failure,
                        },
                    };
                    cosmic::Action::App(Message::Device(action))
                },
            );
            return Task::batch([
                iced::widget::operation::focus(file_editor_id()).map(cosmic::Action::App),
                save,
            ]);
        }
        if let Operation::Read { root, path } = operation {
            let read = Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::device_service::request_editor_read(root, path)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()))
                },
                move |result| {
                    let action = if checking_save {
                        Action::SaveVerified { generation, result }
                    } else {
                        Action::EditorLoaded {
                            generation,
                            result: result.map(editor::Reply::Read),
                        }
                    };
                    cosmic::Action::App(Message::Device(action))
                },
            );
            return if writing_file {
                Task::batch([
                    iced::widget::operation::focus(file_editor_id()).map(cosmic::Action::App),
                    read,
                ])
            } else {
                read
            };
        }
        let request: fn(Operation) -> Result<Reply, String> = match &operation {
            Operation::Git {
                operation: GitOperation::CreateWorktreeFromBranch { .. },
                ..
            } => crate::device_service::request_for_reader,
            // Read as the Files panel reads a folder, a page at a time.
            Operation::List { .. } => source_control_ui::device_folder_reply,
            _ => crate::device_service::request,
        };
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || request(operation))
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()))
            },
            move |result| {
                cosmic::Action::App(Message::Device(Action::Loaded { generation, result }))
            },
        )
    }

    /// Shows the device file `path` in `root` again in Files after a copy
    /// open in this computer's app saved it or found it changed, when Files
    /// shows it without edits of its own. With them, its next Save finds the
    /// file changed. Files may name the same file from another folder, such
    /// as a project's for a file deeper in it, so the whole paths compare.
    pub(super) fn reload_device_file_saved_elsewhere(
        &mut self,
        root: &std::path::Path,
        path: &std::path::Path,
    ) -> Task<Message> {
        let state = &self.device_ui;
        let Some(file) = state.file.clone() else {
            return Task::none();
        };
        if !state.open
            || state.busy
            || state.dirty()
            || state.directory.join(&file) != root.join(path)
        {
            return Task::none();
        }
        self.update_device(Action::Read(file))
    }

    fn finish_device_save_verification(
        &mut self,
        generation: u64,
        result: Result<editor::Loaded, String>,
    ) -> Task<Message> {
        if generation != self.device_ui.generation
            || !matches!(self.device_ui.pending, Some(Operation::Write { .. }))
        {
            return Task::none();
        }
        self.device_ui.busy = false;
        let Some(Operation::Write {
            root,
            path,
            expected,
            content,
        }) = self.device_ui.pending.take()
        else {
            return Task::none();
        };
        let editor::Loaded {
            text: observed,
            revision,
        } = match result {
            Ok(loaded) => loaded,
            Err(error) => {
                self.device_ui.notice = Some(format!(
                    "Could not verify the previous device save. {error}"
                ));
                return Task::none();
            }
        };
        let Some(revision) = revision else {
            self.device_ui.notice = Some(
                "Update cagents on the device to verify the previous save. Your edits are still in the editor.".into(),
            );
            return Task::none();
        };
        if observed != expected || Some(revision) != self.device_ui.file_revision {
            let matches_submission = self
                .device_ui
                .unconfirmed_save
                .as_ref()
                .is_some_and(|save| {
                    save.root == root
                        && save.path == path
                        && save
                            .submissions
                            .contains(&blake3::hash(observed.as_bytes()))
                });
            if !matches_submission {
                self.device_ui.notice = Some(
                    "The file changed on the device. Your edits are still in the editor.".into(),
                );
                return Task::none();
            }

            self.device_ui.unconfirmed_save = None;
            self.device_ui.set_original(observed.clone());
            self.device_ui.file_revision = Some(revision);
            if content == observed {
                self.device_ui.notice = Some("Saved text verified on device".into());
                return Task::none();
            }
        }
        // If the device still has the old baseline, an earlier write might
        // publish before this retry. Keep its submission until an advance
        // of the baseline or an acknowledgement rules it out.
        // Keep the snapshot from the Save action. Newer edits remain dirty.
        // The daemon compares both the verified bytes and file revision.
        self.send_device_operation(
            Operation::Write {
                root,
                path,
                expected: observed,
                content,
            },
            DirectoryRead::default(),
            false,
        )
    }

    /// Closes the device image over the window and gives the keyboard back
    /// where it came from: to the listed file it was chosen from, in the
    /// Files dialog it replaced, or else to the focused pane.
    pub(super) fn close_device_image(&mut self) -> Task<Message> {
        self.chat_ui.image_dialog = None;
        if let Some(entry) = self.device_ui.viewed_entry.take()
            && let Some(name) = entry.to_str()
            && let Some(index) = self
                .device_ui
                .entries
                .iter()
                .position(|listed| listed.name == name)
        {
            self.device_ui.open = true;
            let list = &mut self.device_ui.file_list;
            list.focused.set(Some(index));
            let offset = FILE_ROWS.reveal(
                index,
                list.viewport(),
                self.device_ui.entries.len(),
                list.scroll.current(),
            );
            list.scroll.scroll_to(offset);
            // The image took the list out of the widget tree. Mount the row
            // and restore its scroll position before returning focus to it.
            return scroll_file_list(offset).chain(
                iced::widget::operation::focus(entry_id(name))
                    .chain(crate::interaction::reveal_start(entry_row_id(name)))
                    .map(cosmic::Action::App),
            );
        }
        if self.daemon_health_ui.confirmation {
            return self.focus_daemon_health_after_cover();
        }
        // A pane another layer still covers keeps the keyboard where it is;
        // with no pane at all, the toolbar takes it.
        match self.workspace.focused() {
            Some(card) if self.card_holds_keyboard(card) => self.focus_pane_keyboard(card),
            Some(_) => Task::none(),
            None => iced::widget::operation::focus(widget::Id::new(TOOLBAR_FOCUS_ID))
                .map(cosmic::Action::App),
        }
    }

    /// Reads the device image at `path` to show over the window, chosen
    /// from the listed file `entry` or, with none, from a link.
    fn open_device_image(&mut self, path: PathBuf, entry: Option<PathBuf>) -> Task<Message> {
        if !path.is_absolute() {
            self.status = Some(TransientNotice::error(
                "The image needs an absolute device path.",
            ));
            return Task::none();
        }
        let device = crate::device::selected().map(|device| device.name.clone());
        self.device_ui.open = true;
        self.device_ui.configure = false;
        self.device_ui.notice = None;
        self.device_ui.linked_file = None;
        self.device_ui.linked_fragment = None;
        self.device_ui.directory_read = None;
        self.device_ui.generation = self.device_ui.generation.wrapping_add(1);
        let generation = self.device_ui.generation;
        self.device_ui.pending = Some(Operation::ReadImage {
            root: "/".into(),
            path: path.clone(),
        });
        self.device_ui.busy = true;
        let preview_path = path.clone();
        let preview_device = device.clone();
        let (task, handle) = Task::perform(
            chat_ui::images::file_preview(preview_path, preview_device),
            move |result| {
                cosmic::Action::App(Message::Device(Action::ImageLoaded { generation, result }))
            },
        )
        .abortable();
        self.device_ui.image = Some(ImageRequest {
            path,
            device,
            entry,
            task: handle.abort_on_drop(),
        });
        task
    }
    pub(super) fn device_status_control(&self) -> Element<'_, Message> {
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        let label = device_label(selected);
        let open = self.device_menu_open() && !self.modal_is_open();
        // While this window moves to another device, the control says where
        // it is going: the menu has closed, and nothing else shows the wait.
        let (leading, label): (Option<Element<'_, Message>>, String) =
            match &self.device_ui.switching {
                Some(target) => (
                    Some(crate::ui_controls::activity_spinner(
                        12.0,
                        design::accent_color,
                    )),
                    format!("Switching to {}…", device_label(target)),
                ),
                None => (None, label.to_owned()),
            };
        let control = widget::button::custom(
            widget::row::with_children(
                leading
                    .into_iter()
                    .chain([
                        design::caption(label.clone())
                            .wrapping(cosmic::iced::widget::text::Wrapping::None)
                            .into(),
                        widget::icon(Icon::ChevronUp.handle()).size(12).into(),
                    ])
                    .collect::<Vec<_>>(),
            )
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name(format!("Device: {label}. Choose a device"))
        .id(widget::Id::new(MENU_CONTROL_ID))
        .selected(open)
        .class(crate::ui_controls::control_style(open, None))
        .height(20)
        .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
        .on_press(Message::Device(Action::Menu(!open)));
        let anchor = crate::interaction::tooltip(control, "Choose the device this window works on");
        self.chrome_popover(chrome_ui::Popup::Device, anchor, open)
    }

    /// Whether the status bar's device chooser is open.
    pub(super) fn device_menu_open(&self) -> bool {
        self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Device)
    }

    pub(super) fn device_switch_banner(&self) -> Element<'_, Message> {
        let Some(opened) = &self.device_ui.ready_switch else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let enabled = !self.device_ui.busy && !self.modal_is_open();
        let description = widget::column::with_children(vec![
            design::heading(format!(
                "{} is open in another window",
                device_label(&opened.device)
            ))
            .into(),
            design::body(
                "Save or resolve your work here, then finish switching to close this window.",
            )
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        ])
        .spacing(space::XXS)
        .width(Length::Fill);
        let controls = widget::row::with_children(vec![
            crate::ui_controls::button::secondary("Keep both windows")
                .on_press_maybe(enabled.then_some(Message::Device(Action::KeepBothWindows)))
                .into(),
            crate::ui_controls::button::primary("Finish switching")
                .on_press_maybe(enabled.then_some(Message::Device(Action::FinishSwitch)))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        widget::container(
            widget::row::with_children(vec![description.into(), controls.into()])
                .spacing(space::M)
                .align_y(Alignment::Center),
        )
        .padding(space::M)
        .width(Length::Fill)
        .class(cosmic::theme::Container::Dialog(false))
        .into()
    }

    /// The device chooser: every saved device as a row that switches this
    /// window to it, with the open one checked, and the device actions
    /// beneath the list.
    pub(super) fn device_popover(&self) -> Element<'_, Message> {
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        let enabled = !self.device_ui.busy;
        let choices: Vec<Element<'_, Message>> = self
            .device_ui
            .devices
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let label = device_label(name);
                let current = name == selected;
                let (icon, detail) = if name == "local" {
                    (Icon::Display, "This computer")
                } else {
                    (
                        Icon::Server,
                        self.device_ui
                            .device_hosts
                            .get(name)
                            .map_or("SSH device", String::as_str),
                    )
                };
                // A menu's row: filled where the keyboard is, and marked
                // current by its check.
                let mut row = crate::ui_controls::list_row(Some(icon), label)
                    .caption(detail)
                    .menu()
                    .selected(current)
                    .name(if current {
                        format!("{label}, open in this window")
                    } else {
                        format!("Switch this window to {label}")
                    })
                    // Pressing the open device changes nothing, but the row
                    // stays live, so the device this window works on never
                    // looks unavailable.
                    .on_press_maybe(enabled.then_some(Message::Device(Action::Device(index))));
                if current {
                    row = row.trailing(
                        widget::icon(Icon::Check.handle())
                            .size(design::ROW_ICON_SIZE)
                            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                                cosmic::iced::widget::svg::Style {
                                    color: Some(design::accent_color(theme)),
                                }
                            }))),
                    );
                }
                let pop_out = crate::ui_controls::icon_button(
                    Icon::PopOut,
                    format!("Open {label} in a new window"),
                )
                .on_press_maybe(enabled.then(|| Message::Device(Action::OpenDeviceWindow(index))));
                widget::row::with_children(vec![row.into(), pop_out.into()])
                    .align_y(Alignment::Center)
                    .spacing(space::XXS)
                    .into()
            })
            .collect();
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::container(design::heading("Devices"))
                .padding(Padding::from([space::XXS, design::list::INSET]))
                .into(),
        ];
        if !enabled {
            rows.push(
                widget::container(
                    design::caption("Wait for the current device operation to finish.")
                        .wrapping(iced::widget::text::Wrapping::Word),
                )
                .padding(Padding::from([0.0, design::list::INSET]))
                .into(),
            );
        }
        rows.extend([
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(crate::ui_controls::pointer_moves_focus(
                    widget::column::with_children(choices)
                        .spacing(space::XXS)
                        .padding(design::with_vertical_rail(Padding::ZERO)),
                ))
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
                // The chooser is a popover, on the elevated surface.
                design::component_base,
            ))
            .max_height(280)
            .into(),
            design::horizontal_rule(),
            crate::ui_controls::list_row(Some(Icon::Plus), "Connect to a device…")
                .dense()
                .menu()
                .on_press_maybe(enabled.then_some(Message::Device(Action::Configure)))
                .into(),
        ]);
        if crate::device::is_remote() {
            rows.push(
                crate::ui_controls::list_row(Some(Icon::Folder), "Browse device files…")
                    .dense()
                    .menu()
                    .on_press_maybe(enabled.then_some(Message::Device(Action::Open)))
                    .into(),
            );
        }
        widget::container(widget::column::with_children(rows).spacing(space::XS))
            .width(POPOVER_WIDTH)
            .into()
    }

    pub(super) fn device_dialog(&self) -> Element<'_, Message> {
        // Use the tracked window geometry: Responsive hides its descendants from AccessKit.
        let padding = space::XXL;
        self.device_dialog_layout(iced::Size::new(
            (self.window_width - padding).max(1.0),
            (self.window_height - padding).max(1.0),
        ))
    }

    /// Opens the device dialog on what it shows in place of its tools, such
    /// as a device copy's comparison.
    pub(in crate::app) fn open_device_page(&mut self) {
        self.device_ui.open = true;
        self.chrome_ui.close_popup(chrome_ui::Popup::Device);
        self.device_ui.configure = false;
        self.device_ui.choosing = false;
    }

    fn device_dialog_layout(&self, size: iced::Size) -> Element<'_, Message> {
        let state = &self.device_ui;
        if let Some(source) = &state.worktree_source {
            return self.device_branch_worktree_layout(source);
        }
        if let Some(comparison) = self.device_copy_comparison_layout(size) {
            return comparison;
        }
        if let Some(image) = &state.image {
            // However long the path, Cancel stays in reach.
            return dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(vec![
                    design::heading("Opening image").into(),
                    design::body(image.path.display().to_string()).into(),
                    design::caption(image.device.as_deref().unwrap_or("This device")).into(),
                ])
                .spacing(space::M),
                crate::ui_controls::button::secondary("Cancel")
                    .on_press(Message::Device(Action::Close)),
                600.0,
                dialog_ui::MAX_HEIGHT,
            );
        }
        if state.choosing && !state.configure {
            return self.project_chooser_layout(size);
        }
        let narrow = size.width < 900.0;
        let action = |action| Message::Device(action);
        let button = |label: &str, value: Action| {
            let mut button = crate::ui_controls::button::secondary(label.to_owned());
            if !state.busy {
                button = button.on_press(action(value));
            }
            Element::from(button)
        };
        if state.configure {
            let mut rows = vec![
                design::title("Connect to a device").into(),
                design::body("Use an SSH host alias already configured on this computer. If the device doesn't have this computer's cagents, connecting offers to install or update it there.").into(),
                crate::ui_controls::field::text("Device name", &state.config_name)
                    .on_input(|value| Message::Device(Action::ConfigName(value)))
                    .into(),
                crate::ui_controls::field::text(
                    "SSH host alias (for example build-host)",
                    &state.config_host,
                )
                .on_input(|value| Message::Device(Action::ConfigHost(value)))
                .into(),
                crate::ui_controls::field::text(
                    "Remote cagents executable",
                    &state.config_executable,
                )
                .on_input(|value| Message::Device(Action::ConfigExecutable(value)))
                .into(),
            ];
            // What the last attempt said, such as an SSH error, sits above
            // the actions it is about; a long one scrolls with the fields.
            if let Some(notice) = &state.notice {
                rows.push(design::body(notice).into());
            }
            return dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(rows).spacing(space::M),
                widget::row::with_children(vec![
                    button("Close", Action::Close),
                    button("Save and switch device", Action::ConfigSave),
                ])
                .spacing(space::S),
                600.0,
                dialog_ui::MAX_HEIGHT,
            );
        }
        let icon = |name: Icon, label: &'static str, value: Action, enabled: bool| {
            let destructive = matches!(
                &value,
                Action::DiscardChanges | Action::Git(GitOperation::RemoveWorktree { .. })
            );
            let control = crate::ui_controls::icon_button(name, label)
                .on_press_maybe((!state.busy && enabled).then_some(action(value)));
            Element::from(if destructive {
                control.tone(design::Tone::Themed(design::destructive_color))
            } else {
                control
            })
        };
        let modes = crate::ui_controls::segmented_controls(
            [
                (Panel::Files, Icon::Folder, "Browse files"),
                (Panel::Changes, Icon::Diff, "Source control"),
                (Panel::Worktrees, Icon::Worktree, "Manage worktrees"),
            ]
            .into_iter()
            .map(|(panel, glyph, label)| {
                crate::ui_controls::icon_button(glyph, label)
                    .selected(state.panel == panel)
                    .on_press_maybe((!state.busy).then(|| action(Action::Panel(panel))))
                    .into()
            })
            .collect(),
        );
        let device = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                modes,
                design::heading(state.panel.label()).into(),
                design::caption(device).width(Length::Fill).into(),
                crate::ui_controls::icon_button(Icon::Close, "Close device tools")
                    .on_press_maybe(state.can_close().then_some(action(Action::Close)))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::M)
            .into(),
            widget::row::with_children(vec![
                icon(
                    Icon::ChevronUp,
                    "Parent directory",
                    Action::Visit(
                        state
                            .directory
                            .parent()
                            .unwrap_or(&state.directory)
                            .to_owned(),
                    ),
                    state.directory.parent().is_some(),
                ),
                crate::ui_controls::field::text("Directory", &state.path)
                    .id(widget::Id::new(DIRECTORY_ID))
                    .on_input(|value| Message::Device(Action::Path(value)))
                    .on_submit_maybe(
                        state
                            .can_browse()
                            .then_some(|_| Message::Device(Action::Browse)),
                    )
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Refresh, "Browse directory")
                    .on_press_maybe(state.can_browse().then_some(action(Action::Browse)))
                    .into(),
                icon(
                    Icon::OpenFolder,
                    self.workspace_write_hold_reason()
                        .unwrap_or("Open this folder as a project"),
                    Action::OpenProject,
                    !self.workspace_write_held(),
                ),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS)
            .into(),
        ];
        if state.path != state.directory.display().to_string()
            && !state.directory.as_os_str().is_empty()
        {
            rows.push(crate::interaction::tooltip(
                widget::row::with_children(vec![
                    design::caption("Current:").into(),
                    crate::ui_controls::FadeText::caption(state.directory.display().to_string())
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XS)
                .width(Length::Fill),
                format!(
                    "File and Git operations use {} until navigation succeeds",
                    state.directory.display()
                ),
            ));
        }
        // Copy warnings and choices from the notices behind the dialog.
        rows.extend(self.device_copy_banners());
        if let Some(notice) = &state.notice {
            rows.push(
                design::caption(notice)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        if let Some(caption) = state.queued_browse_caption() {
            rows.push(design::caption(caption).into());
        } else if state.busy {
            rows.push(design::caption("Connecting…").into());
        }
        rows.push(design::horizontal_rule());
        // The output and the file list sit directly on the dialog, between
        // its controls: what scrolls past their edges fades into it. Each
        // fills the height its controls leave, so no band is left below.
        let output = || {
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(
                        design::body(if state.panel == Panel::Worktrees {
                            &state.worktree_output
                        } else {
                            &state.output
                        })
                        .font(iced::Font::MONOSPACE)
                        .width(Length::Fill),
                    )
                    .padding(design::with_vertical_rail(Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Fill)
                .width(Length::Fill),
                design::dialog_base,
            )
        };
        let body: Element<'_, Message> = match state.panel {
            Panel::Files => widget::row::with_children(vec![
                self.device_file_list(narrow),
                self.device_file_viewer(),
            ])
            .spacing(space::L)
            .height(Length::Fill)
            .into(),
            Panel::Changes => widget::column::with_children(vec![
                widget::row::with_children(vec![
                    icon(
                        Icon::Refresh,
                        "Git status",
                        Action::Git(GitOperation::Status),
                        true,
                    ),
                    icon(
                        Icon::Diff,
                        "Working tree diff",
                        Action::Git(GitOperation::Diff { staged: false }),
                        true,
                    ),
                    icon(
                        Icon::Commit,
                        "Staged diff",
                        Action::Git(GitOperation::Diff { staged: true }),
                        true,
                    ),
                    crate::ui_controls::field::text("File path", &state.pathspec)
                        .on_input(|value| Message::Device(Action::Pathspec(value)))
                        .width(Length::Fill)
                        .into(),
                    icon(
                        Icon::Plus,
                        "Stage path",
                        Action::Git(GitOperation::Stage {
                            paths: vec![state.pathspec.clone().into()],
                        }),
                        !state.pathspec.trim().is_empty(),
                    ),
                    icon(
                        Icon::Minus,
                        "Unstage path",
                        Action::Git(GitOperation::Unstage {
                            paths: vec![state.pathspec.clone().into()],
                        }),
                        !state.pathspec.trim().is_empty(),
                    ),
                ])
                .align_y(Alignment::Center)
                .spacing(space::XS)
                .into(),
                widget::row::with_children(vec![
                    crate::ui_controls::field::text("Commit message", &state.commit_message)
                        .on_input(|value| Message::Device(Action::CommitMessage(value)))
                        .width(Length::Fill)
                        .into(),
                    icon(
                        Icon::Commit,
                        "Commit staged changes",
                        Action::Git(GitOperation::Commit {
                            message: state.commit_message.clone(),
                        }),
                        !state.commit_message.trim().is_empty(),
                    ),
                ])
                .align_y(Alignment::Center)
                .spacing(space::XS)
                .into(),
                output(),
            ])
            .spacing(space::M)
            .into(),
            Panel::Worktrees => widget::column::with_children(vec![
                widget::row::with_children(vec![
                    icon(
                        Icon::Refresh,
                        "List worktrees",
                        Action::Git(GitOperation::Worktrees),
                        true,
                    ),
                    crate::ui_controls::field::text("Worktree name", &state.worktree_name)
                        .on_input(|value| Message::Device(Action::WorktreeName(value)))
                        .width(Length::Fill)
                        .into(),
                    crate::ui_controls::field::text("New branch", &state.worktree_branch)
                        .on_input(|value| Message::Device(Action::WorktreeBranch(value)))
                        .width(Length::Fill)
                        .into(),
                    icon(
                        Icon::WorktreeAdd,
                        "Create worktree under .worktrees",
                        Action::Git(GitOperation::CreateWorktree {
                            name: state.worktree_name.clone(),
                            branch: state.worktree_branch.clone(),
                        }),
                        !state.worktree_name.trim().is_empty()
                            && !state.worktree_branch.trim().is_empty(),
                    ),
                    icon(
                        Icon::Minus,
                        "Remove clean worktree",
                        Action::Git(GitOperation::RemoveWorktree {
                            name: state.worktree_name.clone(),
                        }),
                        !state.worktree_name.trim().is_empty(),
                    ),
                ])
                .align_y(Alignment::Center)
                .spacing(space::XS)
                .into(),
                output(),
            ])
            .spacing(space::M)
            .into(),
        };
        // The dialog takes the window's height, up to a limit, and its body
        // fills what its controls leave: the file list and the file scroll on
        // their own, and the viewer reaches the dialog's bottom edge.
        // Status rows belong to the header so a reload does not replace the
        // body's scrollable or the focused row when a status appears.
        let header = widget::column::with_children(rows).spacing(space::M);
        dialog_ui::surface(
            widget::column::with_children([header.into(), body])
                .spacing(space::M)
                .height((size.height.min(FILE_DIALOG_MAX_HEIGHT) - 2.0 * space::L).max(240.0)),
            1100.0,
        )
    }

    /// The device folder's entries, a folder or file a press away.
    fn device_file_list(&self, narrow: bool) -> Element<'_, Message> {
        let state = &self.device_ui;
        let viewport = &state.file_list;
        // Only a listing that arrived can say the folder is empty: before
        // the first one, or when it failed, the notice says what happened.
        let listed = !state.directory.as_os_str().is_empty();
        let list: Element<'_, Message> = if state.entries.is_empty() && listed && !state.busy {
            widget::container(design::caption("This folder is empty"))
                .center_x(Length::Fill)
                .padding([space::L, 0.0])
                .into()
        } else {
            let rows = FILE_ROWS.keyed_column(
                viewport.built(state.entries.len()),
                state.entries.len(),
                viewport.keyboard_rows(state.busy),
                |index| {
                    let entry = &state.entries[index];
                    let key = *blake3::hash(entry.name.as_bytes()).as_bytes();
                    (key, self.device_file_row(entry))
                },
                |index| viewport.focused.set(index),
            );
            // Scrolling is told only when it would build other rows, not on
            // every frame it moves.
            FILE_ROWS.report_scroll(
                crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
                    widget::scrollable(rows)
                        .id(widget::Id::new(FILE_LIST_SCROLL))
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Fill),
                    design::dialog_base,
                )),
                &viewport.scroll,
                state.entries.len(),
                |offset, height| Message::Device(Action::FilesScrolled { offset, height }),
            )
        };
        widget::container(list)
            // About a quarter of a full-size dialog, so most names fit
            // whole and the file keeps the rest.
            .width(if narrow { 200 } else { 288 })
            .height(Length::Fill)
            .into()
    }

    fn device_file_row<'a>(
        &'a self,
        entry: &'a crate::device_service::Entry,
    ) -> Element<'a, Message> {
        let state = &self.device_ui;
        let value = if entry.directory {
            Action::Visit(state.directory.join(&entry.name))
        } else {
            Action::Read(entry.name.clone().into())
        };
        let glyph: Element<'_, Message> = if entry.directory {
            crate::file_icon::folder(false).into()
        } else {
            crate::file_icon::icon(Path::new(&entry.name)).into()
        };
        let selected = state
            .file
            .as_ref()
            .or(state.refused.as_ref().map(|refused| &refused.name))
            .is_some_and(|file| file == Path::new(&entry.name));
        let row = widget::button::custom(
            widget::row::with_children(vec![
                glyph,
                crate::ui_controls::file_label(&entry.name)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        )
        .id(entry_id(&entry.name))
        .name(entry.name.clone())
        .selected(selected)
        .class(crate::ui_controls::control_style(selected, None))
        .padding([FILE_ROW_PADDING_Y, space::S])
        .height(FILE_ROWS.height)
        .width(Length::Fill)
        // A link to a folder opens the folder it names. A linked
        // file stays unread: the device reads files only beneath
        // the folder shown.
        .on_press_maybe((!state.busy && can_open_entry(entry)).then_some(Message::Device(value)));
        // A long name is elided in the list; its whole name is a
        // hover away, and a linked file says why it can't be read.
        let row = if entry.symlink && !entry.directory {
            crate::interaction::disabled_tooltip(
                row,
                format!(
                    "{} is a linked file, which can't be opened here. Open the folder it points to.",
                    entry.name
                ),
            )
        } else if entry.directory {
            crate::interaction::tooltip(row, entry.name.as_str())
        } else {
            // Any file, text or not, opens in this computer's app
            // from its menu, without loading it here first.
            let name = entry.name.as_str();
            let busy = state.busy;
            crate::interaction::context_menu_lazy(
                crate::interaction::tooltip(row, name),
                move || {
                    let label = "Open in this computer's app";
                    let action = ListedFileMenu(name);
                    let item = if busy {
                        widget::menu::Item::ButtonDisabled(label, None, action)
                    } else {
                        widget::menu::Item::Button(label, None, action)
                    };
                    widget::menu::items(&std::collections::HashMap::new(), vec![item])
                },
            )
        };
        widget::container(row)
            .id(entry_row_id(&entry.name))
            .width(Length::Fill)
            .into()
    }

    /// The open file: its name and what can be done with it above its text,
    /// or above it rendered when it is Markdown.
    fn device_file_viewer(&self) -> Element<'_, Message> {
        let state = &self.device_ui;
        let action = |action| Message::Device(action);
        if let Some(refused) = &state.refused {
            return self.device_refused_file(refused);
        }
        let Some(file) = &state.file else {
            return widget::container(
                widget::column::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::TextFile, 32),
                    design::caption("Select a file to view it").into(),
                ])
                .spacing(space::M)
                .align_x(Alignment::Center),
            )
            .center(Length::Fill)
            .into();
        };
        let dirty = state.dirty();
        let name = file.display().to_string();
        let mut header: Vec<Element<'_, Message>> = vec![crate::interaction::tooltip(
            widget::row::with_children(vec![
                crate::file_icon::icon(file).into(),
                crate::ui_controls::FadeText::heading(name.clone())
                    .edge(crate::ui_controls::FadeEdge::for_file(&name))
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .width(Length::Fill),
            state.directory.join(file).display().to_string(),
        )];
        let editable = state.file_revision.is_some();
        if !editable {
            header.push(design::caption("Update cagents on the device to edit").into());
        } else if dirty {
            header.push(design::caption("Unsaved changes").into());
        }
        let previewing = state.preview.is_some();
        if state.markdown() {
            header.push(crate::ui_controls::segmented_controls(vec![
                crate::ui_controls::icon_button(Icon::Preview, "Preview Markdown")
                    .selected(previewing)
                    .on_press(action(Action::Preview(true)))
                    .into(),
                crate::ui_controls::icon_button(Icon::Edit, "Edit text")
                    .selected(!previewing)
                    .on_press(action(Action::Preview(false)))
                    .into(),
            ]));
        }
        // Save and discard stay in place whether or not they can act, and
        // say why when they can't.
        let unavailable = if state.busy {
            Some("Waiting for the device")
        } else if !dirty {
            Some("No unsaved changes")
        } else {
            None
        };
        let file_action = |glyph: Icon, label: &'static str, value: Action| {
            let discard = matches!(value, Action::DiscardChanges);
            let unavailable = if !discard && !editable {
                Some("Update cagents on the device to edit")
            } else {
                unavailable
            };
            let control = crate::ui_controls::icon_button(glyph, label)
                .selected(!discard && dirty)
                .on_press_maybe(unavailable.is_none().then(|| action(value)));
            let control = if discard {
                control.tone(design::Tone::Themed(design::destructive_color))
            } else {
                control
            };
            match unavailable {
                Some(reason) => crate::interaction::disabled_tooltip(control, reason),
                None => control.into(),
            }
        };
        header.push(crate::ui_controls::toolbar_actions(vec![
            file_action(
                Icon::RevertFile,
                "Discard unsaved changes",
                Action::DiscardChanges,
            ),
            file_action(Icon::Save, "Save on device", Action::Save),
            {
                let control =
                    crate::ui_controls::icon_button(Icon::PopOut, "Open in this computer's app")
                        .on_press_maybe((!state.busy).then(|| action(Action::OpenInSystemApp)));
                if state.busy {
                    crate::interaction::disabled_tooltip(control, "Waiting for the device")
                } else {
                    control.into()
                }
            },
        ]));
        let content: Element<'_, Message> = match &state.preview {
            Some(preview) => {
                // Rendered at the editor's size, as a repository pane's
                // preview is, so switching modes doesn't resize the text.
                let settings = design::markdown_settings(
                    &cosmic::theme::active(),
                    self.settings.editor_font_size(),
                );
                widget::container(
                    widget::scrollable(
                        widget::container(
                            crate::code_fence::view(&preview.items, settings, &preview.fences)
                                .map(|uri| Message::Device(Action::Link(uri))),
                        )
                        .padding(space::XL)
                        .max_width(900),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
                )
                .class(design::surface(None, [design::RADIUS_S; 4], true))
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
            }
            None => crate::ui_controls::field::editor(name, &state.content)
                .font(cagents_ui_terminal::monospace_font(
                    self.settings.editor_font_family(),
                ))
                .size(self.settings.editor_font_size())
                .id(file_editor_id())
                .on_action(|value| Message::Device(Action::Edit(value)))
                .height(Length::Fill)
                .into(),
        };
        widget::column::with_children(vec![
            widget::row::with_children(header)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            content,
        ])
        .spacing(space::S)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    /// A file Files can't show, in the open file's place: what it is, why it
    /// isn't shown, and this computer's app to open it in.
    fn device_refused_file<'a>(&'a self, refused: &'a RefusedFile) -> Element<'a, Message> {
        use crate::device_service::ReadRefusal;
        let busy = self.device_ui.busy;
        let reason = match refused.refusal {
            ReadRefusal::Binary => "This file isn't text, so Files can't show it.".to_owned(),
            ReadRefusal::NotUtf8 => {
                "This file isn't UTF-8 text, so Files can't show it.".to_owned()
            }
            ReadRefusal::TooLarge => format!(
                "This file is larger than {} KiB, the most Files can show and edit.",
                crate::device_service::MAX_TEXT_BYTES / 1024
            ),
        };
        let open = crate::ui_controls::button::primary("Open in this computer's app")
            .disabled_reason("Waiting for the device")
            .on_press_maybe(
                (!busy)
                    .then(|| Message::Device(Action::OpenListedInSystemApp(refused.name.clone()))),
            );
        let name = refused.name.display().to_string();
        widget::container(
            widget::column::with_children(vec![
                crate::file_icon::icon(&refused.name).size(32).into(),
                crate::ui_controls::FadeText::heading(name.clone())
                    .edge(crate::ui_controls::FadeEdge::for_file(&name))
                    .into(),
                design::caption(reason).into(),
                widget::container(open).padding([space::S, 0.0]).into(),
                design::caption("Edits made there stay on this computer.").into(),
            ])
            .spacing(space::S)
            .align_x(Alignment::Center)
            .max_width(420),
        )
        .center(Length::Fill)
        .into()
    }

    fn device_branch_worktree_layout<'a>(
        &'a self,
        source: &'a WorktreeSource,
    ) -> Element<'a, Message> {
        let state = &self.device_ui;
        let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
        let submit = Message::Device(Action::CreateWorktreeFromBranch);
        let ready = !state.busy && !source.branch.trim().is_empty();
        let default_folder = source.branch.trim().replace('/', "-");
        let folder_label = if default_folder.is_empty() {
            "Worktree folder (optional)".to_owned()
        } else {
            format!("Worktree folder (defaults to {default_folder})")
        };
        let mut branch = crate::ui_controls::field::text("topic/new-work", &source.branch)
            .id(widget::Id::new(WORKTREE_BRANCH_ID));
        let mut folder = crate::ui_controls::field::text("", &source.folder);
        if !state.busy {
            branch = branch.on_input(|value| Message::Device(Action::WorktreeBranch(value)));
            folder = folder.on_input(|value| Message::Device(Action::WorktreeName(value)));
        }
        if ready {
            branch = branch.on_submit(|_| Message::Device(Action::CreateWorktreeFromBranch));
            folder = folder.on_submit(|_| Message::Device(Action::CreateWorktreeFromBranch));
        }
        let heading = match &source.recreates {
            Some(recreation) => [
                design::title(format!("Recreate the {} worktree", recreation.name())),
                design::body(if source.restores_channel() {
                    format!(
                        "{device} makes worktrees only on a new branch, so name one. It starts \
                         from {}, in the folder the worktree was in.",
                        source.base
                    )
                } else {
                    format!(
                        "{device} makes worktrees only on a new branch, in the project's \
                         {} folder. It starts from {}, but not where the worktree was, so this \
                         channel won't have it again.",
                        crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY.trim_end_matches('/'),
                        source.base
                    )
                }),
            ],
            None => [
                design::title("New worktree"),
                design::body(format!("Starting from {} on {device}", source.base)),
            ],
        };
        let mut fields: Vec<Element<'a, Message>> = heading.map(Into::into).into();
        fields.extend([
            widget::column::with_children(vec![
                design::caption("New branch").into(),
                branch.width(Length::Fill).into(),
            ])
            .spacing(space::XS)
            .into(),
            widget::column::with_children(vec![
                design::caption(folder_label).into(),
                folder.width(Length::Fill).into(),
            ])
            .spacing(space::XS)
            .into(),
        ]);
        if let Some(notice) = &state.notice {
            fields.push(design::body(notice).into());
        }
        let create = crate::ui_controls::button::primary(match (state.busy, &source.recreates) {
            (true, _) => "Creating worktree…",
            (false, Some(_)) => "Recreate worktree",
            (false, None) => "Create worktree",
        })
        .on_press_maybe(ready.then_some(submit));
        let cancel = crate::ui_controls::button::secondary("Cancel")
            .on_press_maybe((!state.busy).then_some(Message::Device(Action::Close)));
        dialog_ui::scrolling_surface_with_actions(
            widget::column::with_children(fields).spacing(space::M),
            widget::row::with_children(vec![cancel.into(), create.into()]).spacing(space::S),
            600.0,
            dialog_ui::MAX_HEIGHT,
        )
    }
}

const WORKTREE_BRANCH_ID: &str = "device.worktree.branch";
/// The focus identity of the field naming the directory the dialog lists.
pub(super) const DIRECTORY_ID: &str = "device.directory";
const CHOOSER_FOLDER_ID: &str = "device.project-chooser.folder";

impl Cagents {
    /// Open repository in a device window: a folder chooser on the device,
    /// with one labelled way to finish.
    fn project_chooser_layout(&self, size: iced::Size) -> Element<'_, Message> {
        let state = &self.device_ui;
        let device = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("this device");
        let enabled = !state.busy;
        let browse = state.can_browse();
        let visit = |path: PathBuf| enabled.then_some(Message::Device(Action::Visit(path)));
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                design::heading(format!("Open a project on {device}"))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Close, "Cancel")
                    .on_press_maybe(state.can_close().then_some(Message::Device(Action::Close)))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::M)
            .into(),
            design::caption(format!(
                "Go to the project's folder on {device}, then open it."
            ))
            .into(),
            widget::row::with_children(vec![
                crate::ui_controls::icon_button(Icon::ChevronUp, "Parent folder")
                    .on_press_maybe(
                        state
                            .directory
                            .parent()
                            .and_then(|parent| visit(parent.to_owned())),
                    )
                    .into(),
                crate::ui_controls::field::text("Folder", &state.path)
                    .id(widget::Id::new(CHOOSER_FOLDER_ID))
                    .on_input(|value| Message::Device(Action::Path(value)))
                    .on_submit_maybe(browse.then_some(|_| Message::Device(Action::Browse)))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Refresh, "Go to folder")
                    .on_press_maybe(browse.then_some(Message::Device(Action::Browse)))
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS)
            .into(),
        ];
        // Where the device's other projects live is where another one most
        // likely is, after the home folder.
        let home = crate::device::home();
        let mut places: Vec<PathBuf> = home.into_iter().cloned().collect();
        for project in &self.sidebar_model.projects {
            if let Some(parent) = worktree_ui::project_main_checkout(project).parent()
                && !places.iter().any(|place| place == parent)
            {
                places.push(parent.to_owned());
            }
        }
        if !places.is_empty() {
            rows.push(
                widget::flex_row(
                    places
                        .into_iter()
                        .take(4)
                        .map(|place| {
                            let label = if Some(&place) == home {
                                "Home".to_owned()
                            } else {
                                place
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| place.display().to_string())
                            };
                            crate::interaction::tooltip(
                                crate::ui_controls::button::secondary(label)
                                    .icon(Icon::Folder)
                                    .on_press_maybe(visit(place.clone())),
                                place.display().to_string(),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(space::S as u16)
                .into(),
            );
        }
        if let Some(notice) = &state.notice {
            rows.push(design::caption(notice).into());
        }
        // An open waits on the device, and then on its daemon's registry;
        // Cancel withdraws it until it is applied.
        if let Some(caption) = state
            .opening_caption()
            .or_else(|| state.queued_browse_caption())
        {
            rows.push(design::caption(caption).into());
        } else if state.busy {
            rows.push(design::caption("Loading…").into());
        }
        // Only folders can be projects; files would only be noise here.
        let folders: Vec<Element<'_, Message>> = state
            .entries
            .iter()
            .filter(|entry| entry.directory)
            .map(|entry| {
                widget::button::custom(
                    widget::row::with_children(vec![
                        widget::icon(Icon::Folder.handle())
                            .size(design::ROW_ICON_SIZE)
                            .into(),
                        crate::ui_controls::file_label(&entry.name)
                            .width(Length::Fill)
                            .into(),
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                )
                .name(entry.name.clone())
                .class(crate::ui_controls::control_style(false, None))
                .padding([6.0, space::S])
                .width(Length::Fill)
                // Listing resolves a linked folder, so it can be followed.
                .on_press_maybe(visit(state.directory.join(&entry.name)))
                .into()
            })
            .collect();
        let list: Element<'_, Message> = if folders.is_empty() && !state.busy {
            widget::container(design::caption("No folders here"))
                .center(Length::Fill)
                .height(120)
                .into()
        } else {
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(folders)
                        .spacing(space::XXS)
                        .padding(design::with_vertical_rail(Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height((size.height - 360.0).clamp(160.0, 420.0)),
                design::dialog_base,
            )
        };
        rows.push(list);
        if let Some(reason) = self.workspace_write_hold_reason() {
            rows.push(design::caption(reason).into());
        }
        // Open project opens what the folder field names, typed or browsed.
        let folder = Path::new(state.path.trim())
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let open = crate::ui_controls::button::primary(match &folder {
            Some(name) => format!("Open {name}"),
            None => "Open project".into(),
        })
        .on_press_maybe(
            (enabled && !self.workspace_write_held() && !state.path.trim().is_empty())
                .then_some(Message::Device(Action::OpenProject)),
        );
        dialog_ui::scrolling_surface_with_actions(
            widget::column::with_children(rows).spacing(space::M),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe(state.can_close().then_some(Message::Device(Action::Close)))
                    .into(),
                open.into(),
            ])
            .spacing(space::S),
            640.0,
            dialog_ui::MAX_HEIGHT,
        )
    }
}

impl State {
    fn replace_file_entries(&mut self, path: PathBuf, entries: Vec<crate::device_service::Entry>) {
        if self.directory != path {
            self.file_list.reset_view();
        }
        let focused_name = self
            .file_list
            .focused
            .get()
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.name.as_str());
        let mut focused = None;
        self.file_list.focus_stops.clear();
        for (index, entry) in entries.iter().enumerate() {
            if can_open_entry(entry) {
                self.file_list.focus_stops.push(index);
            }
            if focused_name == Some(entry.name.as_str()) {
                focused = Some(index);
            }
        }
        self.file_list.focused.set(focused);
        let max_offset = FILE_ROWS.content(entries.len()) - self.file_list.viewport();
        let offset = self.file_list.scroll.current().min(max_offset.max(0.0));
        self.file_list.scroll.scroll_to(offset);
        self.directory = path;
        self.entries = entries;
    }

    fn jump_to_fragment(&mut self, fragment: &str) {
        let Some(coordinates) = fragment.strip_prefix('L') else {
            self.notice = Some(format!(
                "Opened file; this viewer cannot jump to heading #{fragment}"
            ));
            return;
        };
        let (line, column) = coordinates
            .split_once(':')
            .or_else(|| coordinates.split_once('C'))
            .unwrap_or((coordinates, "1"));
        let (Ok(line), Ok(column)) = (line.parse::<usize>(), column.parse::<usize>()) else {
            return;
        };
        let line = line
            .saturating_sub(1)
            .min(self.content.line_count().saturating_sub(1));
        // The native iced editor's cursor column is a UTF-8 byte index.
        let column = self.content.line(line).map_or(0, |text| {
            text.text
                .char_indices()
                .nth(column.saturating_sub(1))
                .map_or(text.text.len(), |(byte, _)| byte)
        });
        self.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
    }

    fn set_devices(&mut self, devices: Vec<crate::device::Device>) {
        self.devices = std::iter::once("local".into())
            .chain(devices.iter().map(|device| device.name.clone()))
            .collect();
        self.device_hosts = devices
            .into_iter()
            .map(|device| (device.name, device.host))
            .collect();
    }

    /// Whether the open file is Markdown, which can be previewed.
    fn markdown(&self) -> bool {
        self.file
            .as_deref()
            .is_some_and(|file| crate::editor::language::markdown_by_name(file) == Some(true))
    }

    /// Renders the preview again from the text, which was replaced.
    fn refresh_preview(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.preview.is_some() {
            self.preview = Some(Preview::of(&self.content.text(), theme));
        }
    }

    /// Highlights the preview's fences in `theme` from now on.
    pub(super) fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if let Some(preview) = &mut self.preview {
            preview.fences.sync(theme, [&preview.items]);
        }
    }

    fn sync_content_dirty(&mut self) {
        #[cfg(test)]
        {
            self.dirty_recomputes += 1;
        }
        self.content_dirty = !content_matches_str(&self.content, &self.original);
    }

    fn load_file_content(&mut self, text: String) {
        self.content = text_editor::Content::with_text(&text);
        self.original = text;
        self.content_dirty = false;
    }

    fn clear_file_content(&mut self) {
        self.original.clear();
        self.content = text_editor::Content::new();
        self.content_dirty = false;
    }

    fn discard_content_changes(&mut self) {
        self.content = text_editor::Content::with_text(&self.original);
        self.content_dirty = false;
    }

    fn set_original(&mut self, original: String) {
        self.original = original;
        self.sync_content_dirty();
    }

    #[cfg(test)]
    fn replace_content_text(&mut self, text: &str) {
        self.content = text_editor::Content::with_text(text);
        self.sync_content_dirty();
    }

    pub(super) fn dirty(&self) -> bool {
        self.file.is_some() && (self.unconfirmed_save.is_some() || self.content_dirty)
    }
    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    fn can_browse(&self) -> bool {
        !self.path.is_empty() && (!self.busy || self.directory_read.is_some())
    }

    /// What the chooser says while the folder it was asked to open opens.
    fn opening_caption(&self) -> Option<String> {
        let Some(Operation::Discover { path }) = self.pending.as_ref() else {
            return None;
        };
        if !self.choosing || !self.busy {
            return None;
        }
        let folder = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        Some(format!("Opening {folder}…"))
    }

    fn queued_browse_caption(&self) -> Option<String> {
        let path = self.directory_read.as_ref()?.queued_browse.as_deref()?;
        let folder = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        Some(format!("Waiting to go to {folder}…"))
    }
    /// Whether it asks where to create a worktree, in place of anything
    /// else it would show.
    pub(super) fn asks_for_worktree(&self) -> bool {
        self.worktree_source.is_some()
    }

    /// A read can be abandoned; a write or Git change must be seen through.
    pub(super) fn can_close(&self) -> bool {
        !self.busy
            || self.image.is_some()
            || matches!(
                self.pending,
                Some(Operation::List { .. } | Operation::Read { .. } | Operation::Discover { .. })
            )
    }
}

/// Which window a device window opens as.
enum Target {
    /// Another window, copying navigation from `source` on the same device.
    NewWindow { source: Option<String> },
    /// This window, on the other device. Named by its slot on this computer,
    /// when it has one, so it reopens there after a restart.
    Switch(Option<String>),
}

/// This window's slot on this computer: its own on this computer, or the one
/// a switch to the device it shows came from.
fn window_origin() -> Option<String> {
    let slot = crate::instance::window_slot();
    let Some(device) = crate::device::selected() else {
        return Some(slot.to_owned());
    };
    crate::device::placement::origin(&device.name, slot)
        .inspect_err(|error| tracing::warn!(%error, "could not read which window this is"))
        .ok()
        .flatten()
}

/// Opens the destination through the CLI. The source decides whether it can
/// close and commit the replacement's placement once the destination is ready.
fn open_device_window(name: &str, target: Target) -> Result<Option<OpenedSwitch>, OpenFailure> {
    let mut open = vec![
        "--device",
        name,
        "ui",
        crate::instance::CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT,
    ];
    let (result, opened_switch) = match target {
        Target::Switch(origin) => {
            let (window, opened) = OpenedSwitch::target(name, origin);
            open.extend(["--window", &window]);
            (cli_json(&open), Some(opened))
        }
        Target::NewWindow { source } => {
            open.push("--new-window");
            if let Some(source) = source.as_deref() {
                open.extend(["--source", source]);
            }
            (cli_json(&open), None)
        }
    };
    let (opened, output) = result.map_err(|error| OpenFailure::Other(error.to_string()))?;
    if opened {
        return Ok(opened_switch);
    }
    Err(diagnose(
        name,
        device_update_ui::error_message(&output).as_deref(),
        device_update_ui::reachability(&output),
    ))
}

/// Why device `name` did not open, given the reason its window reported:
/// what it needs from this computer, when that is the cause. Opening a
/// device window, a switch and a window reopening on its device all ask this.
pub(super) fn diagnose(
    name: &str,
    reason: Option<&str>,
    reachability: Option<crate::device::Reachability>,
) -> OpenFailure {
    diagnose_with(name, reason, reachability, cli_json)
}

/// [`diagnose`], asking the CLI through `json`.
fn diagnose_with(
    name: &str,
    reason: Option<&str>,
    reachability: Option<crate::device::Reachability>,
    json: impl Fn(&[&str]) -> std::io::Result<(bool, String)>,
) -> OpenFailure {
    let failed = || {
        reason.map_or_else(
            || format!("Could not connect to {name}. Check its SSH connection and cagents daemon."),
            sentence,
        )
    };
    // Probing a device that could not answer repeats the same wait.
    if let Some(reason) = reason.filter(|reason| {
        reachability.is_some()
            || crate::device::Reachability::from_legacy_message(name, reason).is_some()
    }) {
        return OpenFailure::Other(reason.to_owned());
    }
    // The update's own inspection tells what the device lacks, a missing
    // install included, and what it would refuse.
    let check = json(&["device", "update", name, "--check"]);
    if let Ok((_, checked)) = &check
        && let Some(checked) = device_update_ui::checked(checked)
    {
        return match (checked.need, checked.note) {
            (Some(need), _) => OpenFailure::Needs {
                need,
                blocked: None,
            },
            // Compatible, so something else failed, such as an executable
            // SSH commands cannot find.
            (None, Some(note)) => OpenFailure::Other(format!("{} {note}", failed())),
            (None, None) => OpenFailure::Other(failed()),
        };
    }
    // It would not inspect, so it would not update either: say why, and,
    // when the device's daemon tells, which side is older.
    let refusal = check
        .ok()
        .and_then(|(_, output)| device_update_ui::error_message(&output))
        .map(|reason| sentence(&reason));
    let status = json(&["--device", name, "daemon", "status"])
        .map(|(_, output)| output)
        .unwrap_or_default();
    match device_update_ui::mismatch(&status) {
        Some(actual) => OpenFailure::Needs {
            need: device_update_ui::Need::of_protocol(actual),
            blocked: Some(refusal.unwrap_or_else(|| {
                format!("This computer cannot update {name}; update cagents there.")
            })),
        },
        None => OpenFailure::Other(failed()),
    }
}

/// Runs this computer's CLI with `--json`: whether it succeeded, and the
/// JSON result it printed.
pub(super) fn cli_json(arguments: &[&str]) -> std::io::Result<(bool, String)> {
    let executable = crate::companion::Product::Cli.beside_current()?;
    let output = crate::descriptor_limit::companion(executable)
        .arg("--json")
        .args(arguments)
        .env_remove(crate::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(std::process::Stdio::null())
        .output()?;
    let success = output.status.success();
    Ok((
        success,
        json_result(success, &output.stdout, &output.stderr),
    ))
}

/// The CLI prints a success to stdout, but a failure's JSON to stderr, last,
/// after anything it logged on the way.
fn json_result(success: bool, stdout: &[u8], stderr: &[u8]) -> String {
    if success {
        return String::from_utf8_lossy(stdout).into_owned();
    }
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .find(|line| line.starts_with('{'))
        .unwrap_or_default()
        .to_owned()
}

/// `reason`, a CLI message, as a sentence that starts with a capital.
fn sentence(reason: &str) -> String {
    let mut characters = reason.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}
#[cfg(test)]
mod change_pane_integration;
#[cfg(all(test, target_os = "linux"))]
mod restore_read_integration;

#[cfg(test)]
mod tests;
